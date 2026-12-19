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
const DESCRIPTION: &str = "ONVIA";

/// The router found by [`discover`], or none. Cheap to clone.
#[derive(Clone, Default)]
pub struct Upnp {
    gw: Option<Arc<Gateway<Tokio>>>,
}

/// One forwarded port; [`Mapping::remove`] takes it off the router.
pub struct Mapping {
    /// The router's public address and the forwarded port: a candidate for the peer.
    pub public: SocketAddr,
    gw: Arc<Gateway<Tokio>>,
    external_port: u16,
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
            let local = SocketAddr::V4(lan);
            let port = match gw.add_port(PortMappingProtocol::UDP, lan.port(), local, LEASE_SECS, DESCRIPTION).await {
                Ok(()) => lan.port(),
                Err(_) => gw.add_any_port(PortMappingProtocol::UDP, local, LEASE_SECS, DESCRIPTION).await.ok()?,
            };
            Some(Mapping { public: SocketAddr::from((ext, port)), gw, external_port: port })
        })
        .await
        .ok()
        .flatten()
    }
}

impl Mapping {
    pub async fn remove(self) {
        let _ = timeout(Duration::from_secs(2), self.gw.remove_port(PortMappingProtocol::UDP, self.external_port)).await;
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
