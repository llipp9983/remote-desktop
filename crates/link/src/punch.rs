//! Candidate gathering and UDP hole punching.
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket as StdUdpSocket};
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
pub fn local_candidates(port: u16) -> Vec<SocketAddr> {
    let mut out = Vec::new();
    if let Some(ip) = default_route_ipv4() {
        if ip.is_private() || ip.is_link_local() {
            out.push(SocketAddr::new(IpAddr::V4(ip), port));
        }
    }
    out.push(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port));
    out
}

fn default_route_ipv4() -> Option<Ipv4Addr> {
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
    for round in 0..PUNCH_ROUNDS {
        for t in targets {
            let _ = sock.send_to(PUNCH_PAYLOAD, t).await;
        }
        if round + 1 < PUNCH_ROUNDS {
            tokio::time::sleep(PUNCH_GAP).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidates_include_loopback_last_and_keep_port() {
        let c = local_candidates(4242);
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
