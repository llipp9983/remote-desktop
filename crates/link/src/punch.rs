//! Candidate gathering and UDP hole punching.
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket as StdUdpSocket};
use std::time::Duration;
use tokio::net::UdpSocket;

pub const PUNCH_PAYLOAD: &[u8; 4] = b"RMTP";
const PUNCH_ROUNDS: usize = 10;
const PUNCH_GAP: Duration = Duration::from_millis(20);

/// Host candidates for a socket bound to `0.0.0.0:port`: the private IPv4 address of
/// the interface that carries the default route (found by "connecting" a throwaway
/// UDP socket, which sends nothing), then `127.0.0.1` so two programs on one PC (and
/// the loopback tests) always have a path. Peers on other PCs that try the loopback
/// candidate just hit their own machine, where the pinned-fingerprint QUIC handshake
/// cannot succeed, so it is harmless.
///
/// `dual` (the socket also takes IPv6): the global IPv6 address of the default
/// IPv6 route comes first. Phones on LTE/5G often reach a PC only over IPv6,
/// which has no NAT in the way.
pub fn local_candidates(port: u16, dual: bool) -> Vec<SocketAddr> {
    let mut out = Vec::new();
    if dual {
        if let Some(ip) = default_route_ipv6().filter(|ip| usable_v6(*ip)) {
            out.push(SocketAddr::new(IpAddr::V6(ip), port));
        }
    }
    if let Some(ip) = default_route_ipv4() {
        if ip.is_private() || ip.is_link_local() {
            out.push(SocketAddr::new(IpAddr::V4(ip), port));
        }
    }
    out.push(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port));
    out
}

/// A UDP socket on `port` (0 = any) that takes IPv4 and IPv6 (`[::]` with
/// `IPV6_V6ONLY` off); a plain `0.0.0.0` socket where IPv6 is not available.
pub fn bind_dual_stack(port: u16) -> std::io::Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let dual = (|| {
        let s = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
        s.set_only_v6(false)?;
        s.bind(&SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), port).into())?;
        Ok::<_, std::io::Error>(s)
    })();
    let std_sock: StdUdpSocket = match dual {
        Ok(s) => s.into(),
        // Taken: not a reason for an IPv4 socket on the same port (Windows
        // would allow it, and two sessions would share the port).
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => return Err(e),
        Err(_) => StdUdpSocket::bind((Ipv4Addr::UNSPECIFIED, port))?,
    };
    std_sock.set_nonblocking(true)?;
    UdpSocket::from_std(std_sock)
}

/// `addr` as a dual-stack socket sends to it: IPv4 as `::ffff:a.b.c.d`.
pub fn to_socket_family(addr: SocketAddr, dual: bool) -> SocketAddr {
    match addr {
        SocketAddr::V4(a) if dual => SocketAddr::new(IpAddr::V6(a.ip().to_ipv6_mapped()), a.port()),
        other => other,
    }
}

/// An IPv6 address worth giving a peer: global unicast (not loopback,
/// unspecified, link-local, multicast or IPv4-mapped).
pub fn usable_v6(ip: Ipv6Addr) -> bool {
    let first = ip.segments()[0];
    !ip.is_loopback()
        && !ip.is_unspecified()
        && !ip.is_multicast()
        && first & 0xffc0 != 0xfe80
        && ip.to_ipv4_mapped().is_none()
}

fn default_route_ipv6() -> Option<Ipv6Addr> {
    let s = StdUdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0)).ok()?;
    s.connect((Ipv6Addr::new(0x2001, 0x4860, 0x4860, 0, 0, 0, 0, 0x8888), 53)).ok()?;
    match s.local_addr().ok()?.ip() {
        IpAddr::V6(ip) => Some(ip),
        _ => None,
    }
}

pub(crate) fn default_route_ipv4() -> Option<Ipv4Addr> {
    let s = StdUdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    s.connect((Ipv4Addr::new(8, 8, 8, 8), 53)).ok()?;
    match s.local_addr().ok()?.ip() {
        IpAddr::V4(ip) if !ip.is_unspecified() && !ip.is_loopback() => Some(ip),
        _ => None,
    }
}

/// Opens NAT mappings toward the peer: sends `b"RMTP"` to every target 10 times,
/// 20 ms apart. Send errors are ignored (some candidates are unreachable by design).
pub async fn punch(sock: &UdpSocket, targets: &[SocketAddr]) {
    let dual = sock.local_addr().is_ok_and(|a| a.is_ipv6());
    for round in 0..PUNCH_ROUNDS {
        for t in targets {
            let _ = sock.send_to(PUNCH_PAYLOAD, to_socket_family(*t, dual)).await;
        }
        if round + 1 < PUNCH_ROUNDS {
            tokio::time::sleep(PUNCH_GAP).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn dual_stack_socket_takes_v4_and_v6() {
        let sock = bind_dual_stack(0).unwrap();
        let port = sock.local_addr().unwrap().port();
        let dual = sock.local_addr().unwrap().is_ipv6();
        let v4 = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        v4.send_to(b"4", ("127.0.0.1", port)).await.unwrap();
        let mut buf = [0u8; 4];
        let wait = Duration::from_secs(2);
        let (n, from) = tokio::time::timeout(wait, sock.recv_from(&mut buf)).await.unwrap().unwrap();
        assert_eq!(&buf[..n], b"4");
        assert_eq!(from.ip().to_canonical(), IpAddr::V4(Ipv4Addr::LOCALHOST));
        if dual {
            if let Ok(v6) = UdpSocket::bind("[::1]:0").await {
                v6.send_to(b"6", ("::1", port)).await.unwrap();
                let (n, _) = tokio::time::timeout(wait, sock.recv_from(&mut buf)).await.unwrap().unwrap();
                assert_eq!(&buf[..n], b"6");
            }
            // And it reaches IPv4 peers given as plain IPv4 addresses.
            let to = to_socket_family(v4.local_addr().unwrap(), true);
            sock.send_to(b"x", to).await.unwrap();
            let (n, _) = tokio::time::timeout(wait, v4.recv_from(&mut buf)).await.unwrap().unwrap();
            assert_eq!(&buf[..n], b"x");
        }
    }

    #[test]
    fn ipv6_candidate_is_global_only() {
        assert!(usable_v6("2001:db8::1".parse().unwrap()));
        assert!(usable_v6("2406:5900:1:2::3".parse().unwrap()));
        assert!(!usable_v6("fe80::1".parse().unwrap()));
        assert!(!usable_v6("::1".parse().unwrap()));
        assert!(!usable_v6("::".parse().unwrap()));
        assert!(!usable_v6("::ffff:1.2.3.4".parse().unwrap()));
    }

    #[test]
    fn socket_family_maps_ipv4_only_on_a_dual_socket() {
        let a: SocketAddr = "1.2.3.4:5".parse().unwrap();
        assert_eq!(to_socket_family(a, false), a);
        assert_eq!(to_socket_family(a, true), "[::ffff:1.2.3.4]:5".parse::<SocketAddr>().unwrap());
        let b: SocketAddr = "[2001:db8::1]:5".parse().unwrap();
        assert_eq!(to_socket_family(b, true), b);
    }

    #[test]
    fn candidates_include_loopback_last_and_keep_port() {
        let c = local_candidates(4242, false);
        assert!(c.iter().all(|a| a.port() == 4242 && a.is_ipv4()));
        assert_eq!(c.last().unwrap().ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
    }

    #[tokio::test]
    async fn punch_sends_ten_rmtp_per_target() {
        let a = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let b = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        punch(&a, &[b.local_addr().unwrap()]).await;
        let mut buf = [0u8; 16];
        for _ in 0..10 {
            let (n, from) = b.recv_from(&mut buf).await.unwrap();
            assert_eq!(&buf[..n], PUNCH_PAYLOAD);
            assert_eq!(from, a.local_addr().unwrap());
        }
    }
}
