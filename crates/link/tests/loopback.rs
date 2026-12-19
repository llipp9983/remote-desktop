//! End-to-end connection tests over MemorySignal + loopback UDP (no STUN).
use async_trait::async_trait;
use link::{
    host_listen, probe_online, viewer_connect_code, viewer_connect_saved, Approver, ConnectError,
    HostHandle, Link, LinkConfig,
};
use pairing::Store;
use proto::{decode, device_topic, Control, DeviceCode, SignalMsg};
use signal::{MemorySignal, Signal};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tempfile::TempDir;
use uuid::Uuid;

fn cfg() -> LinkConfig {
    LinkConfig {
        stun_servers: vec![],
        connect_timeout: Duration::from_secs(5),
        upnp: false,
        fixed_port: None,
    }
}

struct CountingApprover {
    answer: bool,
    calls: AtomicUsize,
    /// `auto_accepted` notifications (host setting on, no prompt).
    auto: AtomicUsize,
    /// ... of which replaced an already trusted device.
    auto_replaced: AtomicUsize,
}

#[async_trait]
impl Approver for CountingApprover {
    async fn approve(&self, _peer_name: &str, _peer_id: Uuid) -> bool {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.answer
    }
    fn auto_accepted(&self, _peer_name: &str, _peer_id: Uuid, replaces: bool) {
        self.auto.fetch_add(1, Ordering::SeqCst);
        if replaces {
            self.auto_replaced.fetch_add(1, Ordering::SeqCst);
        }
    }
}

struct NeverApprover;

#[async_trait]
impl Approver for NeverApprover {
    async fn approve(&self, _peer_name: &str, _peer_id: Uuid) -> bool {
        std::future::pending().await
    }
}

struct Side {
    _dir: TempDir,
    store: Arc<Mutex<Store>>,
}

fn side(name: &str) -> Side {
    let dir = tempfile::tempdir().unwrap();
    let mut s = Store::open(dir.path()).unwrap();
    s.identity_mut().name = name.to_string();
    Side {
        _dir: dir,
        store: Arc::new(Mutex::new(s)),
    }
}

impl Side {
    fn code(&self) -> DeviceCode {
        self.store.lock().unwrap().identity().code.clone()
    }
    fn id(&self) -> Uuid {
        self.store.lock().unwrap().identity().device_id
    }
}

struct World {
    signal: Arc<MemorySignal>,
    host: Side,
    viewer: Side,
    approver: Arc<CountingApprover>,
    handle: HostHandle,
}

/// A host that asks before a new device connects (`auto_accept_code` off).
async fn world(approve: bool) -> World {
    world_with(approve, false).await
}

async fn world_with(approve: bool, auto_accept: bool) -> World {
    let signal = MemorySignal::new();
    let host = side("호스트PC");
    host.store
        .lock()
        .unwrap()
        .set_auto_accept_code(auto_accept)
        .unwrap();
    let viewer = side("뷰어PC");
    let approver = Arc::new(CountingApprover {
        answer: approve,
        calls: AtomicUsize::new(0),
        auto: AtomicUsize::new(0),
        auto_replaced: AtomicUsize::new(0),
    });
    let handle = host_listen(host.store.clone(), signal.clone(), approver.clone(), cfg()).await;
    World {
        signal,
        host,
        viewer,
        approver,
        handle,
    }
}

impl World {
    async fn code_connect(&self, code: &DeviceCode) -> Result<Link, ConnectError> {
        viewer_connect_code(
            &self.viewer.store,
            self.signal.clone(),
            code,
            Box::new(|| {}),
            cfg(),
        )
        .await
    }
    async fn saved_connect(&self) -> Result<Link, ConnectError> {
        let peer = self.viewer.store.lock().unwrap().peers()[0].clone();
        viewer_connect_saved(&self.viewer.store, self.signal.clone(), &peer, cfg()).await
    }
    async fn next_incoming(&mut self) -> Link {
        tokio::time::timeout(Duration::from_secs(5), self.handle.incoming().recv())
            .await
            .expect("host saw no connection")
            .expect("host closed")
    }
}

/// The viewer opens the control stream and sends Hello; the host reads it.
async fn assert_control_stream(viewer: &Link, host: &Link, viewer_id: Uuid) {
    let (mut tx, _rx) = viewer.conn.open_bi().await.unwrap();
    tx.write_all(&proto::encode(&Control::Hello {
        device_id: viewer_id,
        name: "뷰어PC".into(),
    }))
    .await
    .unwrap();
    tx.finish().unwrap();
    let (_htx, mut hrx) = host.conn.accept_bi().await.unwrap();
    let bytes = hrx.read_to_end(1024).await.unwrap();
    assert_eq!(
        proto::decode::<Control>(&bytes).unwrap(),
        Control::Hello {
            device_id: viewer_id,
            name: "뷰어PC".into()
        }
    );
}

#[tokio::test]
async fn code_connect_then_saved_connect() {
    let mut w = world(true).await;
    let v = w.code_connect(&w.host.code()).await.expect("code connect");
    let h = w.next_incoming().await;
    assert_eq!(v.peer_name, "호스트PC");
    assert_eq!(v.peer_id, w.host.id());
    assert_eq!(h.peer_name, "뷰어PC");
    assert_eq!(h.peer_id, w.viewer.id());
    assert_control_stream(&v, &h, w.viewer.id()).await;
    assert_eq!(w.viewer.store.lock().unwrap().peers().len(), 1);
    assert_eq!(w.host.store.lock().unwrap().trusted().len(), 1);
    {
        let vs = w.viewer.store.lock().unwrap();
        let hs = w.host.store.lock().unwrap();
        assert_eq!(vs.peers()[0].pair_secret, hs.trusted()[0].pair_secret);
        assert_eq!(vs.peers()[0].fingerprint, hs.identity().fingerprint());
        assert_eq!(hs.trusted()[0].fingerprint, vs.identity().fingerprint());
    }
    v.conn.close(0u32.into(), b"bye");
    drop((v, h));

    let v2 = w.saved_connect().await.expect("saved connect");
    let h2 = w.next_incoming().await;
    assert_eq!(v2.peer_name, "호스트PC");
    assert_eq!(h2.peer_id, w.viewer.id());
    assert_control_stream(&v2, &h2, w.viewer.id()).await;
}

#[tokio::test]
async fn wrong_code_reports_wrong_code_within_10s() {
    let w = world(true).await;
    let mut other = DeviceCode::generate();
    while other == w.host.code() {
        other = DeviceCode::generate();
    }
    // Deliver the attempt to the host's topic but with the wrong password.
    let start = Instant::now();
    let err = wrong_password_connect(&w, &other).await;
    assert_eq!(err, ConnectError::WrongCode);
    assert!(start.elapsed() < Duration::from_secs(10));
    assert_eq!(w.approver.calls.load(Ordering::SeqCst), 0);
    assert!(w.viewer.store.lock().unwrap().peers().is_empty());
    assert!(w.host.store.lock().unwrap().trusted().is_empty());
}

/// Typing a wrong code normally lands on an empty topic (=> Offline). To exercise
/// the host's WrongCode path the test bridges the wrong code's topic to the host's.
async fn wrong_password_connect(w: &World, wrong: &DeviceCode) -> ConnectError {
    let mut rx = w.signal.subscribe(&wrong.topic()).await.unwrap();
    let sig = w.signal.clone();
    let host_topic = w.host.code().topic();
    let bridge = tokio::spawn(async move {
        while let Some(m) = rx.recv().await {
            sig.publish(&host_topic, m).await.unwrap();
        }
    });
    let r = w.code_connect(wrong).await;
    bridge.abort();
    r.expect_err("wrong code must fail")
}

#[tokio::test]
async fn rate_limited_after_five_wrong_codes() {
    let w = world(true).await;
    let mut wrong = DeviceCode::generate();
    while wrong == w.host.code() {
        wrong = DeviceCode::generate();
    }
    for _ in 0..5 {
        assert_eq!(
            wrong_password_connect(&w, &wrong).await,
            ConnectError::WrongCode
        );
    }
    assert_eq!(
        wrong_password_connect(&w, &wrong).await,
        ConnectError::RateLimited
    );
    // Even the right code is refused while limited.
    assert_eq!(
        w.code_connect(&w.host.code()).await.unwrap_err(),
        ConnectError::RateLimited
    );
}

/// Default host setting: a correct code alone connects, with no prompt and no
/// "waiting for approval" on the viewer; the device is then trusted.
#[tokio::test]
async fn auto_accept_connects_by_code_without_asking() {
    let mut w = world_with(false, true).await;
    let waits = Arc::new(AtomicUsize::new(0));
    let w2 = waits.clone();
    let v = viewer_connect_code(
        &w.viewer.store,
        w.signal.clone(),
        &w.host.code(),
        Box::new(move || {
            w2.fetch_add(1, Ordering::SeqCst);
        }),
        cfg(),
    )
    .await
    .expect("code connect");
    let _h = w.next_incoming().await;
    assert_eq!(w.approver.calls.load(Ordering::SeqCst), 0);
    assert_eq!(w.approver.auto.load(Ordering::SeqCst), 1);
    assert_eq!(waits.load(Ordering::SeqCst), 0);
    let viewer_id = w.viewer.id();
    let t = w.host.store.lock().unwrap().find_trusted(&viewer_id).cloned();
    assert_eq!(t.expect("trusted").name, "뷰어PC");
    drop(v);
    let v = w.saved_connect().await.expect("saved connect");
    let _h = w.next_incoming().await;
    assert_eq!(w.approver.calls.load(Ordering::SeqCst), 0);
    assert_eq!(w.approver.auto.load(Ordering::SeqCst), 1);
    assert_eq!(w.approver.auto_replaced.load(Ordering::SeqCst), 0);
    drop(v);
    // The same device pairing by code again replaces its trusted entry.
    let _v = w.code_connect(&w.host.code()).await.expect("code connect again");
    let _h = w.next_incoming().await;
    assert_eq!(w.approver.auto.load(Ordering::SeqCst), 2);
    assert_eq!(w.approver.auto_replaced.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn first_connect_asks_approval_once_saved_connect_never() {
    let mut w = world(true).await;
    let waits = Arc::new(AtomicUsize::new(0));
    let w2 = waits.clone();
    let v = viewer_connect_code(
        &w.viewer.store,
        w.signal.clone(),
        &w.host.code(),
        Box::new(move || {
            w2.fetch_add(1, Ordering::SeqCst);
        }),
        cfg(),
    )
    .await
    .expect("code connect");
    let _h = w.next_incoming().await;
    assert_eq!(w.approver.calls.load(Ordering::SeqCst), 1);
    assert_eq!(waits.load(Ordering::SeqCst), 1);
    drop(v);
    for _ in 0..2 {
        let _v = w.saved_connect().await.expect("saved connect");
        let _h = w.next_incoming().await;
    }
    assert_eq!(w.approver.calls.load(Ordering::SeqCst), 1);
    assert_eq!(waits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn denied_approval_reports_denied_and_stores_nothing() {
    let w = world(false).await;
    assert_eq!(
        w.code_connect(&w.host.code()).await.unwrap_err(),
        ConnectError::Denied
    );
    assert_eq!(w.approver.calls.load(Ordering::SeqCst), 1);
    assert!(w.viewer.store.lock().unwrap().peers().is_empty());
    assert!(w.host.store.lock().unwrap().trusted().is_empty());
}

#[tokio::test(start_paused = true)]
async fn approval_timeout_is_denial() {
    let signal = MemorySignal::new();
    let host = side("호스트PC");
    host.store
        .lock()
        .unwrap()
        .set_auto_accept_code(false)
        .unwrap();
    let viewer = side("뷰어PC");
    let _h = host_listen(
        host.store.clone(),
        signal.clone(),
        Arc::new(NeverApprover),
        cfg(),
    )
    .await;
    let start = tokio::time::Instant::now();
    let r = viewer_connect_code(
        &viewer.store,
        signal.clone(),
        &host.code(),
        Box::new(|| {}),
        cfg(),
    )
    .await;
    assert_eq!(r.unwrap_err(), ConnectError::Denied);
    let waited = start.elapsed();
    assert!(
        waited >= Duration::from_secs(60) && waited < Duration::from_secs(70),
        "{waited:?}"
    );
    assert!(host.store.lock().unwrap().trusted().is_empty());
}

#[tokio::test]
async fn offline_host_reports_code_not_found_within_10s() {
    let signal = MemorySignal::new();
    let host = side("호스트PC"); // never listens
    let viewer = side("뷰어PC");
    let start = Instant::now();
    let r = viewer_connect_code(
        &viewer.store,
        signal.clone(),
        &host.code(),
        Box::new(|| {}),
        cfg(),
    )
    .await;
    assert_eq!(r.unwrap_err(), ConnectError::CodeNotFound);
    assert!(start.elapsed() < Duration::from_secs(10));
}

#[tokio::test]
async fn mistyped_code_reports_code_not_found_within_10s() {
    let w = world(true).await; // host is online, but the typed code is another one
    let mut typo = DeviceCode::generate();
    while typo == w.host.code() {
        typo = DeviceCode::generate();
    }
    let start = Instant::now();
    assert_eq!(
        w.code_connect(&typo).await.unwrap_err(),
        ConnectError::CodeNotFound
    );
    assert!(start.elapsed() < Duration::from_secs(10));
    assert_eq!(w.approver.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn offline_saved_host_reports_offline() {
    let mut w = world(true).await;
    let _v = w.code_connect(&w.host.code()).await.unwrap();
    let _h = w.next_incoming().await;
    drop(w.handle);
    let peer = w.viewer.store.lock().unwrap().peers()[0].clone();
    let start = Instant::now();
    let r = viewer_connect_saved(&w.viewer.store, w.signal.clone(), &peer, cfg()).await;
    assert_eq!(r.unwrap_err(), ConnectError::Offline);
    assert!(start.elapsed() < Duration::from_secs(10));
}

#[tokio::test]
async fn removed_device_is_rejected() {
    let mut w = world(true).await;
    let _v = w.code_connect(&w.host.code()).await.unwrap();
    let _h = w.next_incoming().await;
    let vid = w.viewer.id();
    w.host.store.lock().unwrap().remove_trusted(&vid).unwrap();
    assert_eq!(
        w.saved_connect().await.unwrap_err(),
        ConnectError::NotTrusted
    );
}

#[tokio::test]
async fn regenerated_code_old_code_fails_saved_still_works() {
    let mut w = world(true).await;
    let old = w.host.code();
    let _v = w.code_connect(&old).await.unwrap();
    let _h = w.next_incoming().await;
    {
        let mut s = w.host.store.lock().unwrap();
        s.identity_mut().regenerate_code();
        s.save_identity().unwrap();
    }
    w.handle.code_changed();
    tokio::time::sleep(Duration::from_millis(200)).await; // let the host resubscribe

    // A different viewer with the old code gets nowhere.
    let stranger = side("낯선PC");
    let r = viewer_connect_code(
        &stranger.store,
        w.signal.clone(),
        &old,
        Box::new(|| {}),
        cfg(),
    )
    .await;
    assert_eq!(r.unwrap_err(), ConnectError::CodeNotFound);

    // The new code works for the stranger...
    let new = w.host.code();
    let s = viewer_connect_code(
        &stranger.store,
        w.signal.clone(),
        &new,
        Box::new(|| {}),
        cfg(),
    )
    .await;
    assert!(s.is_ok(), "{s:?}");
    let _h2 = w.next_incoming().await;

    // ...and the already-registered viewer still connects without a code.
    let _v2 = w
        .saved_connect()
        .await
        .expect("saved connect after regenerate");
    let _h3 = w.next_incoming().await;
}

#[tokio::test]
async fn probe_online_true_then_false_after_host_stops() {
    let mut w = world(true).await;
    let _v = w.code_connect(&w.host.code()).await.unwrap();
    let _h = w.next_incoming().await;
    let me = w.viewer.store.lock().unwrap().identity().clone();
    let peer = w.viewer.store.lock().unwrap().peers()[0].clone();
    assert!(probe_online(w.signal.clone(), &me, &peer, Duration::from_secs(2)).await);
    drop(w.handle);
    assert!(!probe_online(w.signal.clone(), &me, &peer, Duration::from_secs(1)).await);
}

#[tokio::test]
async fn testutil_pair_is_connected() {
    let (host, viewer) = link::testutil::linked_pair().await;
    let (mut tx, _rx) = viewer.conn.open_bi().await.unwrap();
    tx.write_all(b"hi").await.unwrap();
    tx.finish().unwrap();
    let (_t, mut rx) = host.conn.accept_bi().await.unwrap();
    assert_eq!(rx.read_to_end(16).await.unwrap(), b"hi");
    assert_ne!(host.peer_id, viewer.peer_id);
    assert!(
        viewer.conn.max_datagram_size().is_some(),
        "datagrams enabled"
    );
}

// ---------------------------------------------------------------- replay / tamper

async fn quiet(rx: &mut signal::Subscription, d: Duration) -> bool {
    tokio::time::timeout(d, rx.recv()).await.is_err()
}

/// Registers the viewer, then taps the host's device topic like a broker eavesdropper.
async fn registered_with_tap() -> (World, signal::Subscription, String) {
    let mut w = world(true).await;
    let _v = w.code_connect(&w.host.code()).await.unwrap();
    let _h = w.next_incoming().await;
    let topic = device_topic(&w.host.id());
    let tap = w.signal.subscribe(&topic).await.unwrap();
    (w, tap, topic)
}

#[tokio::test]
async fn replayed_saved_offer_is_ignored() {
    let (mut w, mut tap, topic) = registered_with_tap().await;
    let _v = w.saved_connect().await.unwrap();
    let _h = w.next_incoming().await;
    let raw = tap.recv().await.unwrap();
    let Ok(SignalMsg::Sealed {
        reply_topic: Some(rt),
        ..
    }) = decode::<SignalMsg>(&raw)
    else {
        panic!("expected a sealed offer")
    };
    let mut replies = w.signal.subscribe(&rt).await.unwrap();
    w.signal.publish(&topic, raw).await.unwrap();
    assert!(
        quiet(&mut replies, Duration::from_secs(1)).await,
        "replay must get no Answer"
    );
    assert!(
        w.handle.incoming().try_recv().is_err(),
        "replay must not start a session"
    );
}

#[tokio::test]
async fn tampered_reply_topic_does_not_open() {
    let (mut w, mut tap, topic) = registered_with_tap().await;
    let _v = w.saved_connect().await.unwrap();
    let _h = w.next_incoming().await;
    let raw = tap.recv().await.unwrap();
    let Ok(SignalMsg::Sealed {
        session,
        from,
        body,
        ..
    }) = decode::<SignalMsg>(&raw)
    else {
        panic!("expected a sealed offer")
    };
    let evil = "rmt/v1/r/00000000attacker".to_string();
    let mut replies = w.signal.subscribe(&evil).await.unwrap();
    let forged = SignalMsg::Sealed {
        session,
        from,
        reply_topic: Some(evil),
        body,
    };
    w.signal
        .publish(&topic, proto::encode(&forged))
        .await
        .unwrap();
    // The body no longer authenticates, so the host treats it like a bad seal.
    let got = tokio::time::timeout(Duration::from_secs(2), replies.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        decode::<SignalMsg>(&got).unwrap(),
        SignalMsg::Rejected { session }
    );
    assert!(quiet(&mut replies, Duration::from_millis(500)).await);
}

#[tokio::test]
async fn replayed_ping_gets_no_pong() {
    let (w, mut tap, topic) = registered_with_tap().await;
    let me = w.viewer.store.lock().unwrap().identity().clone();
    let peer = w.viewer.store.lock().unwrap().peers()[0].clone();
    assert!(probe_online(w.signal.clone(), &me, &peer, Duration::from_secs(2)).await);
    let raw = tap.recv().await.unwrap();
    let Ok(SignalMsg::Sealed {
        reply_topic: Some(rt),
        ..
    }) = decode::<SignalMsg>(&raw)
    else {
        panic!("expected a sealed ping")
    };
    let mut replies = w.signal.subscribe(&rt).await.unwrap();
    w.signal.publish(&topic, raw).await.unwrap();
    assert!(
        quiet(&mut replies, Duration::from_secs(1)).await,
        "replayed ping must get no Pong"
    );
}

/// Every probe/connect subscribes a fresh reply topic; it must be released again.
#[tokio::test]
async fn probes_and_connects_do_not_leak_subscriptions() {
    let mut w = world(true).await;
    let v = w.code_connect(&w.host.code()).await.expect("code connect");
    let _h = w.next_incoming().await;
    let base = w.signal.topic_count();
    let (me, peer) = {
        let s = w.viewer.store.lock().unwrap();
        (s.identity().clone(), s.peers()[0].clone())
    };
    for _ in 0..10 {
        assert!(probe_online(w.signal.clone(), &me, &peer, Duration::from_secs(2)).await);
    }
    assert_eq!(w.signal.topic_count(), base, "probes leaked subscriptions");
    v.conn.close(0u32.into(), b"bye");
    let _v2 = w.saved_connect().await.expect("saved connect");
    let _h2 = w.next_incoming().await;
    assert_eq!(
        w.signal.topic_count(),
        base,
        "connect leaked a subscription"
    );
}
