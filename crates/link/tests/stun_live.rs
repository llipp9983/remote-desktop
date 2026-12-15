//! Live STUN check against the default public servers (needs internet): `cargo test -p link -- --ignored`.
use link::{resolve_stun, stun_public_addr, LinkConfig};
use std::time::Duration;

#[tokio::test]
#[ignore]
async fn default_stun_servers_report_a_public_address() {
    let cfg = LinkConfig::default();
    let servers = resolve_stun(&cfg.stun_servers, Duration::from_secs(3)).await;
    assert!(!servers.is_empty(), "STUN names did not resolve");
    let sock = tokio::net::UdpSocket::bind("0.0.0.0:0").await.unwrap();
    let addr = stun_public_addr(&sock, &servers, Duration::from_secs(3)).await;
    assert!(addr.is_some());
}
