//! Test helper, compiled with the `testutil` feature. Other crates' tests enable it
//! with `link = { path = "../link", features = ["testutil"] }` in `[dev-dependencies]`.
use crate::quic::{
    accept_chosen, client_config_offering, client_endpoint, connect_any, server_config,
    server_endpoint,
};
use crate::{host_listen, viewer_connect_code, Approver, Link, LinkConfig};
use pairing::Identity;
use tokio::net::UdpSocket;
use async_trait::async_trait;
use pairing::Store;
use signal::MemorySignal;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use uuid::Uuid;

struct AlwaysApprove;

#[async_trait]
impl Approver for AlwaysApprove {
    async fn approve(&self, _peer_name: &str, _peer_id: Uuid) -> bool {
        true
    }
}

/// Registers a fresh viewer with a fresh host over `MemorySignal` + loopback UDP
/// (temp-dir stores, always-approve approver, no STUN) and returns the connected
/// `(host side, viewer side)` links. Host peer name is "host", viewer's is "viewer".
/// No stream has been opened yet: the viewer should open the control stream first.
/// Panics if the connection cannot be made.
pub async fn linked_pair() -> (Link, Link) {
    let signal = MemorySignal::new();
    let host_dir = tempfile::tempdir().expect("tempdir");
    let viewer_dir = tempfile::tempdir().expect("tempdir");
    let mut host_store = Store::open(host_dir.path()).expect("host store");
    host_store.identity_mut().name = "host".into();
    let mut viewer_store = Store::open(viewer_dir.path()).expect("viewer store");
    viewer_store.identity_mut().name = "viewer".into();
    let code = host_store.identity().code.clone();
    let viewer_store = Mutex::new(viewer_store);
    let cfg = LinkConfig {
        stun_servers: vec![],
        connect_timeout: Duration::from_secs(10),
        upnp: false,
        fixed_port: None,
    };
    let mut host = host_listen(
        Arc::new(Mutex::new(host_store)),
        signal.clone(),
        Arc::new(AlwaysApprove),
        cfg.clone(),
    )
    .await;
    let viewer = viewer_connect_code(&viewer_store, signal, &code, Box::new(|| {}), cfg)
        .await
        .expect("testutil: viewer connect");
    let host_link = tokio::time::timeout(Duration::from_secs(10), host.incoming().recv())
        .await
        .expect("testutil: host saw no connection")
        .expect("testutil: host closed");
    (host_link, viewer)
}

/// A connected `(host side, viewer side)` pair straight over loopback QUIC (no
/// signaling), the viewer offering `alpn` (e.g. only `rmt/1`, as an older viewer
/// does) to a current host. Peer names "host" / "viewer".
pub async fn linked_pair_offering(alpn: &[&[u8]]) -> (Link, Link) {
    let host = Identity::create("host");
    let viewer = Identity::create("viewer");
    let ssock = UdpSocket::bind("127.0.0.1:0").await.expect("bind");
    let saddr = ssock.local_addr().expect("addr");
    let server = server_endpoint(ssock, server_config(&host, viewer.fingerprint()).expect("cfg"))
        .expect("server endpoint");
    let ccfg = client_config_offering(&viewer, host.fingerprint(), alpn).expect("cfg");
    let client = client_endpoint(UdpSocket::bind("127.0.0.1:0").await.expect("bind"), ccfg)
        .expect("client endpoint");
    let t = Duration::from_secs(5);
    let targets = [saddr];
    let (c, s) = tokio::join!(connect_any(&client, &targets, t), accept_chosen(&server, t));
    let (c, s) = (c.expect("testutil: viewer connect"), s.expect("testutil: host accept"));
    // The endpoints must outlive the connections: leak them (tests only).
    std::mem::forget(server);
    std::mem::forget(client);
    (
        Link { conn: s, peer_id: viewer.device_id, peer_name: "viewer".into() },
        Link { conn: c, peer_id: host.device_id, peer_name: "host".into() },
    )
}
