//! Minimal RFC 5389 STUN Binding client.
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;
use tokio::net::UdpSocket;

pub const MAGIC_COOKIE: u32 = 0x2112_A442;

const BINDING_REQUEST: u16 = 0x0001;
const BINDING_SUCCESS: u16 = 0x0101;
const ATTR_MAPPED_ADDRESS: u16 = 0x0001;
const ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;
const HEADER_LEN: usize = 20;
const RETRANSMIT: Duration = Duration::from_millis(500);

/// A Binding Request with no attributes: type, length 0, magic cookie, transaction id.
pub fn binding_request(txid: &[u8; 12]) -> [u8; 20] {
    let mut b = [0u8; HEADER_LEN];
    b[0..2].copy_from_slice(&BINDING_REQUEST.to_be_bytes());
    b[4..8].copy_from_slice(&MAGIC_COOKIE.to_be_bytes());
    b[8..20].copy_from_slice(txid);
    b
}

/// Extracts the mapped address from a Binding Success Response for `txid`.
/// Prefers XOR-MAPPED-ADDRESS, falls back to MAPPED-ADDRESS.
pub fn parse_binding_response(buf: &[u8], txid: &[u8; 12]) -> Option<SocketAddr> {
    if buf.len() < HEADER_LEN
        || u16::from_be_bytes([buf[0], buf[1]]) != BINDING_SUCCESS
        || buf[4..8] != MAGIC_COOKIE.to_be_bytes()
        || &buf[8..20] != txid
    {
        return None;
    }
    let len = u16::from_be_bytes([buf[2], buf[3]]) as usize;
    let attrs = buf.get(HEADER_LEN..HEADER_LEN + len)?;
    let mut plain = None;
    let mut i = 0;
    while i + 4 <= attrs.len() {
        let typ = u16::from_be_bytes([attrs[i], attrs[i + 1]]);
        let alen = u16::from_be_bytes([attrs[i + 2], attrs[i + 3]]) as usize;
        let val = attrs.get(i + 4..i + 4 + alen)?;
        match typ {
            ATTR_XOR_MAPPED_ADDRESS => return parse_address(val, Some(txid)),
            ATTR_MAPPED_ADDRESS => plain = parse_address(val, None),
            _ => {}
        }
        i += 4 + alen.div_ceil(4) * 4;
    }
    plain
}

/// Address attribute body: reserved, family, port, address. `xor` = XOR-MAPPED form.
fn parse_address(v: &[u8], xor: Option<&[u8; 12]>) -> Option<SocketAddr> {
    if v.len() < 4 {
        return None;
    }
    let cookie = MAGIC_COOKIE.to_be_bytes();
    let mut port = u16::from_be_bytes([v[2], v[3]]);
    if xor.is_some() {
        port ^= (MAGIC_COOKIE >> 16) as u16;
    }
    match v[1] {
        0x01 => {
            let mut a: [u8; 4] = v.get(4..8)?.try_into().ok()?;
            if xor.is_some() {
                a.iter_mut().zip(cookie).for_each(|(b, k)| *b ^= k);
            }
            Some(SocketAddr::new(Ipv4Addr::from(a).into(), port))
        }
        0x02 => {
            let mut a: [u8; 16] = v.get(4..20)?.try_into().ok()?;
            if let Some(txid) = xor {
                let key = cookie.iter().chain(txid.iter());
                a.iter_mut().zip(key).for_each(|(b, k)| *b ^= k);
            }
            Some(SocketAddr::new(Ipv6Addr::from(a).into(), port))
        }
        _ => None,
    }
}

/// Sends a Binding Request to every server (IPv4 ones only when `sock` is IPv4)
/// (re-sent every 500 ms) and returns the first mapped address seen before `timeout`. Unrelated
/// datagrams and socket errors (e.g. Windows ICMP resets) are skipped.
pub async fn stun_public_addr(
    sock: &UdpSocket,
    servers: &[SocketAddr],
    timeout: Duration,
) -> Option<SocketAddr> {
    // A dual-stack socket reaches IPv4 servers as `::ffff:a.b.c.d` (and its
    // replies come from that form); an IPv4 socket only reaches IPv4 servers.
    let dual = sock.local_addr().ok()?.is_ipv6();
    let servers: Vec<SocketAddr> = servers
        .iter()
        .filter(|s| dual || s.is_ipv4())
        .map(|s| crate::punch::to_socket_family(*s, dual))
        .collect();
    if servers.is_empty() {
        return None;
    }
    let txid: [u8; 12] = rand::random();
    let req = binding_request(&txid);
    let wait = async {
        let mut resend = tokio::time::interval(RETRANSMIT);
        let mut buf = [0u8; 576];
        loop {
            tokio::select! {
                _ = resend.tick() => {
                    for s in &servers {
                        let _ = sock.send_to(&req, s).await;
                    }
                }
                r = sock.recv_from(&mut buf) => {
                    if let Ok((n, from)) = r {
                        if servers.contains(&from) {
                            if let Some(a) = parse_binding_response(&buf[..n], &txid) {
                                return a;
                            }
                        }
                    }
                }
            }
        }
    };
    tokio::time::timeout(timeout, wait).await.ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const TXID: [u8; 12] = [
        0xb7, 0xe7, 0xa7, 0x01, 0xbc, 0x34, 0xd6, 0x86, 0xfa, 0x87, 0xdf, 0xae,
    ];

    /// A Binding success response with XOR-MAPPED-ADDRESS = `a` (IPv4).
    fn response_for(txid: &[u8], a: std::net::SocketAddrV4) -> Vec<u8> {
        let mut r = vec![0x01, 0x01, 0x00, 0x0c];
        r.extend_from_slice(&MAGIC_COOKIE.to_be_bytes());
        r.extend_from_slice(txid);
        r.extend_from_slice(&[0x00, 0x20, 0x00, 0x08, 0x00, 0x01]);
        r.extend_from_slice(&(a.port() ^ (MAGIC_COOKIE >> 16) as u16).to_be_bytes());
        r.extend_from_slice(&(u32::from(*a.ip()) ^ MAGIC_COOKIE).to_be_bytes());
        r
    }

    #[tokio::test]
    async fn dual_stack_socket_asks_an_ipv4_stun_server() {
        let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr().unwrap();
        let answer = tokio::spawn(async move {
            let mut buf = [0u8; 64];
            let (n, from) = server.recv_from(&mut buf).await.unwrap();
            assert_eq!(n, 20);
            let public = "203.0.113.7:4000".parse().unwrap();
            server.send_to(&response_for(&buf[8..20], public), from).await.unwrap();
        });
        let sock = crate::punch::bind_dual_stack(0).unwrap();
        let got = stun_public_addr(&sock, &[addr], Duration::from_secs(2)).await;
        let asked = tokio::time::timeout(Duration::from_millis(100), answer).await;
        assert!(asked.is_ok(), "the IPv4 server was never asked");
        assert_eq!(got, Some("203.0.113.7:4000".parse().unwrap()));
    }

    #[test]
    fn binding_request_format() {
        let r = binding_request(&TXID);
        assert_eq!(&r[0..2], &[0x00, 0x01]); // Binding Request
        assert_eq!(&r[2..4], &[0x00, 0x00]); // no attributes
        assert_eq!(&r[4..8], &MAGIC_COOKIE.to_be_bytes());
        assert_eq!(&r[8..20], &TXID);
    }

    /// RFC 5769 section 2.2 sample IPv4 response (SOFTWARE + XOR-MAPPED-ADDRESS;
    /// the integrity/fingerprint attributes are omitted and the length adjusted).
    #[test]
    fn parses_xor_mapped_ipv4() {
        let mut b = vec![0x01, 0x01, 0x00, 0x1c, 0x21, 0x12, 0xa4, 0x42];
        b.extend_from_slice(&TXID);
        b.extend_from_slice(&[0x80, 0x22, 0x00, 0x0b]);
        b.extend_from_slice(b"test vector ");
        b.extend_from_slice(&[
            0x00, 0x20, 0x00, 0x08, 0x00, 0x01, 0xa1, 0x47, 0xe1, 0x12, 0xa6, 0x43,
        ]);
        assert_eq!(
            parse_binding_response(&b, &TXID),
            Some("192.0.2.1:32853".parse().unwrap())
        );
    }

    /// RFC 5769 section 2.3 sample IPv6 response (same trimming).
    #[test]
    fn parses_xor_mapped_ipv6() {
        let mut b = vec![0x01, 0x01, 0x00, 0x28, 0x21, 0x12, 0xa4, 0x42];
        b.extend_from_slice(&TXID);
        b.extend_from_slice(&[0x80, 0x22, 0x00, 0x0b]);
        b.extend_from_slice(b"test vector ");
        b.extend_from_slice(&[
            0x00, 0x20, 0x00, 0x14, 0x00, 0x02, 0xa1, 0x47, 0x01, 0x13, 0xa9, 0xfa, 0xa5, 0xd3,
            0xf1, 0x79, 0xbc, 0x25, 0xf4, 0xb5, 0xbe, 0xd2, 0xb9, 0xd9,
        ]);
        assert_eq!(
            parse_binding_response(&b, &TXID),
            Some(
                "[2001:db8:1234:5678:11:2233:4455:6677]:32853"
                    .parse()
                    .unwrap()
            )
        );
    }

    #[test]
    fn rejects_wrong_txid_or_type() {
        let mut b = vec![0x01, 0x01, 0x00, 0x0c, 0x21, 0x12, 0xa4, 0x42];
        b.extend_from_slice(&TXID);
        b.extend_from_slice(&[
            0x00, 0x20, 0x00, 0x08, 0x00, 0x01, 0xa1, 0x47, 0xe1, 0x12, 0xa6, 0x43,
        ]);
        assert!(parse_binding_response(&b, &TXID).is_some());
        let mut other = TXID;
        other[0] ^= 1;
        assert_eq!(parse_binding_response(&b, &other), None);
        let mut req = b.clone();
        req[1] = 0x01;
        req[0] = 0x00; // a request, not a success response
        assert_eq!(parse_binding_response(&req, &TXID), None);
        assert_eq!(parse_binding_response(&b[..10], &TXID), None);
        assert_eq!(parse_binding_response(b"RMTP", &TXID), None);
    }
}
