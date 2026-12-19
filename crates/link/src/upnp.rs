//! UPnP (IGD) port mapping for host sessions: the home router forwards the
//! session's UDP port, so a phone behind its carrier's NAT (LTE/5G), which can
//! only dial out, can still reach the PC.
use igd_next::aio::tokio::{search_gateway, Tokio};
use igd_next::aio::Gateway;
use igd_next::{PortMappingProtocol, SearchOptions};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::timeout;

/// How long a mapping lives if it is never removed (the router drops it then).
const LEASE_SECS: u32 = 3600;
/// How often a mapping in use is asked for again (half the lease).
const RENEW: Duration = Duration::from_secs(LEASE_SECS as u64 / 2);
/// Longest a removal may take.
const REMOVE_BUDGET: Duration = Duration::from_secs(2);
const DESCRIPTION: &str = "ONVIA";

/// The router found by [`discover`], or none. Cheap to clone.
#[derive(Clone, Default)]
pub struct Upnp {
    gw: Option<Arc<Gateway<Tokio>>>,
}

/// What a mapping needs from the router (a trait so tests use a fake).
#[async_trait::async_trait]
trait Forward: Send + Sync {
    /// Forwards UDP `external` to `lan` (again: renews the lease).
    async fn add(&self, external: u16, lan: SocketAddrV4) -> bool;
    async fn remove(&self, external: u16);
}

#[async_trait::async_trait]
impl Forward for Gateway<Tokio> {
    async fn add(&self, external: u16, lan: SocketAddrV4) -> bool {
        self.add_port(PortMappingProtocol::UDP, external, SocketAddr::V4(lan), LEASE_SECS, DESCRIPTION)
            .await
            .is_ok()
    }
    async fn remove(&self, external: u16) {
        let _ = self.remove_port(PortMappingProtocol::UDP, external).await;
    }
}

/// One forwarded port. It comes off the router when [`Mapping::remove`] or
/// [`Mapping::hold_until`] ends, or when it is dropped (in the background).
pub struct Mapping {
    /// The router's public address and the forwarded port: a candidate for the peer.
    pub public: SocketAddr,
    /// `None` once removed.
    fwd: Option<Arc<dyn Forward>>,
    external_port: u16,
    lan: SocketAddrV4,
}

/// Finds the router on the local network, giving up after `budget`.
pub async fn discover(budget: Duration) -> Upnp {
    let mut opts = SearchOptions::default();
    opts.timeout = Some(budget);
    opts.single_search_timeout = Some(budget);
    match timeout(budget, search_gateway(opts)).await {
        Ok(Ok(gw)) => Upnp { gw: Some(Arc::new(gw)) },
        _ => Upnp::none(),
    }
}

/// A public IPv4 address a phone can dial: not private, loopback, link-local,
/// unspecified, or carrier-grade NAT (`100.64.0.0/10`, the router itself is
/// behind the ISP's NAT then and a mapping would not help).
pub fn usable_external(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    let carrier_nat = a == 100 && (64..128).contains(&b);
    !(ip.is_private() || ip.is_loopback() || ip.is_link_local() || ip.is_unspecified() || carrier_nat)
}

impl Upnp {
    pub fn none() -> Upnp {
        Upnp { gw: None }
    }

    pub fn found(&self) -> bool {
        self.gw.is_some()
    }

    /// Forwards UDP port `lan.port()` of the router to `lan` (the same
    /// external port, or any the router picks if that one is taken), within
    /// `budget`. `None` if there is no router, it refuses, or its public
    /// address is not [`usable_external`].
    pub async fn map(&self, lan: SocketAddrV4, budget: Duration) -> Option<Mapping> {
        let gw = self.gw.clone()?;
        timeout(budget, async move {
            let IpAddr::V4(ext) = gw.get_external_ip().await.ok()? else { return None };
            if !usable_external(ext) {
                return None;
            }
            let port = if gw.add(lan.port(), lan).await {
                lan.port()
            } else {
                gw.add_any_port(PortMappingProtocol::UDP, SocketAddr::V4(lan), LEASE_SECS, DESCRIPTION).await.ok()?
            };
            Some(Mapping::new(gw, SocketAddr::from((ext, port)), port, lan))
        })
        .await
        .unwrap_or_else(|_| {
            // Out of time, maybe after the router took the forward: take it
            // back (nothing happens if it is not there).
            if let Some(gw) = self.gw.clone() {
                tokio::spawn(async move { timeout(REMOVE_BUDGET, Forward::remove(&*gw, lan.port())).await });
            }
            None
        })
    }
}

impl Mapping {
    fn new(fwd: Arc<dyn Forward>, public: SocketAddr, external_port: u16, lan: SocketAddrV4) -> Mapping {
        Mapping { public, fwd: Some(fwd), external_port, lan }
    }

    pub async fn remove(mut self) {
        if let Some(f) = self.fwd.take() {
            let _ = timeout(REMOVE_BUDGET, f.remove(self.external_port)).await;
        }
    }

    /// Keeps the forward (renewing its lease) until `closed` finishes, then
    /// removes it.
    pub async fn hold_until(self, closed: impl std::future::Future<Output = ()>) {
        tokio::pin!(closed);
        loop {
            tokio::select! {
                () = &mut closed => break,
                () = tokio::time::sleep(RENEW) => {
                    if let Some(f) = &self.fwd {
                        let _ = timeout(REMOVE_BUDGET, f.add(self.external_port, self.lan)).await;
                    }
                }
            }
        }
        self.remove().await;
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        let Some(f) = self.fwd.take() else { return };
        let port = self.external_port;
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move { timeout(REMOVE_BUDGET, f.remove(port)).await });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, SocketAddrV4};
    use std::time::{Duration, Instant};

    /// Looks for this network's router and asks its public address; maps
    /// nothing. Run alone: `cargo test -p link real_router -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore]
    async fn real_router_answers() {
        let u = discover(Duration::from_secs(3)).await;
        println!("router found: {}", u.found());
        if let Some(gw) = &u.gw {
            println!("router: {}", gw.addr);
            match gw.get_external_ip().await {
                Ok(IpAddr::V4(ip)) => println!("public address usable: {}", usable_external(ip)),
                other => println!("public address: {other:?}"),
            }
        }
    }

    #[derive(Default)]
    struct FakeRouter {
        adds: std::sync::Mutex<u32>,
        removed: std::sync::Mutex<Vec<u16>>,
    }

    #[async_trait::async_trait]
    impl Forward for FakeRouter {
        async fn add(&self, _external: u16, _lan: SocketAddrV4) -> bool {
            *self.adds.lock().unwrap() += 1;
            true
        }
        async fn remove(&self, external: u16) {
            self.removed.lock().unwrap().push(external);
        }
    }

    fn fake_mapping(r: &Arc<FakeRouter>) -> Mapping {
        let lan = SocketAddrV4::new(Ipv4Addr::new(192, 168, 0, 2), 4000);
        Mapping::new(r.clone(), SocketAddr::from(([211, 234, 10, 5], 4000)), 4000, lan)
    }

    #[tokio::test]
    async fn a_mapping_dropped_on_an_early_return_is_removed() {
        let r = Arc::new(FakeRouter::default());
        drop(fake_mapping(&r));
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(*r.removed.lock().unwrap(), [4000]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_held_mapping_is_renewed_until_the_connection_closes() {
        let r = Arc::new(FakeRouter::default());
        let (close, closed) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(fake_mapping(&r).hold_until(async move {
            let _ = closed.await;
        }));
        tokio::time::sleep(RENEW * 2 + Duration::from_secs(1)).await;
        assert_eq!(*r.adds.lock().unwrap(), 2);
        assert!(r.removed.lock().unwrap().is_empty());
        close.send(()).unwrap();
        task.await.unwrap();
        assert_eq!(*r.removed.lock().unwrap(), [4000], "removed once, not again on drop");
    }

    #[test]
    fn carrier_nat_external_ip_is_not_a_candidate() {
        for bad in ["10.0.0.1", "172.20.0.1", "192.168.0.1", "100.64.0.1", "100.127.255.254", "127.0.0.1", "0.0.0.0", "169.254.1.1"] {
            assert!(!usable_external(bad.parse().unwrap()), "{bad}");
        }
        for good in ["211.234.10.5", "100.128.0.1", "100.63.255.255"] {
            assert!(usable_external(good.parse().unwrap()), "{good}");
        }
    }

    #[tokio::test]
    async fn no_gateway_costs_at_most_the_budget() {
        let lan = SocketAddrV4::new(Ipv4Addr::new(192, 168, 0, 2), 4000);
        let started = Instant::now();
        assert!(Upnp::none().map(lan, Duration::from_secs(1)).await.is_none());
        assert!(started.elapsed() < Duration::from_millis(50));
        let started = Instant::now();
        let _ = discover(Duration::from_millis(300)).await;
        assert!(started.elapsed() < Duration::from_millis(500));
    }
}
