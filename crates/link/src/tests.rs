//! Host-side limits that need crate internals (crafting valid sealed offers).
use super::*;
use pairing::TrustedDevice;
use signal::MemorySignal;
use std::net::Ipv4Addr;

struct Yes;

#[async_trait]
impl Approver for Yes {
    async fn approve(&self, _: &str, _: Uuid) -> bool {
        true
    }
}

/// A host with `n` registered (fake) devices.
async fn host_with_devices(
    n: usize,
) -> (
    Arc<MemorySignal>,
    HostHandle,
    Uuid,
    Vec<TrustedDevice>,
    tempfile::TempDir,
) {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let devices: Vec<TrustedDevice> = (0..n)
        .map(|i| TrustedDevice {
            device_id: Uuid::new_v4(),
            name: format!("dev{i}"),
            fingerprint: [i as u8; 32],
            pair_secret: [100 + i as u8; 32],
        })
        .collect();
    for d in &devices {
        store.add_trusted(d.clone()).unwrap();
    }
    let host_id = store.identity().device_id;
    let signal = MemorySignal::new();
    let cfg = LinkConfig {
        stun_servers: vec![],
        connect_timeout: Duration::from_secs(5),
        upnp: false,
        fixed_port: None,
    };
    let h = host_listen(
        Arc::new(Mutex::new(store)),
        signal.clone(),
        Arc::new(Yes),
        cfg,
    )
    .await;
    (signal, h, host_id, devices, dir)
}

/// Sends one valid saved-connect Offer (fresh session) whose candidates go nowhere,
/// so the host session stays open; returns the reply subscription.
async fn offer(signal: &MemorySignal, host_id: Uuid, d: &TrustedDevice) -> signal::Subscription {
    let rt = new_reply_topic();
    let rx = signal.subscribe(&rt).await.unwrap();
    let session: u64 = rand::random();
    let key = key_from_pair_secret(&d.pair_secret, session);
    let body = SealedBody::Offer {
        device_id: d.device_id,
        name: d.name.clone(),
        fingerprint: d.fingerprint,
        candidates: vec!["127.0.0.1:9".parse().unwrap()],
    };
    let msg = sealed(&key, session, Some(d.device_id), Some(rt), &body);
    signal
        .publish(&device_topic(&host_id), encode(&msg))
        .await
        .unwrap();
    rx
}

async fn answered(mut rx: signal::Subscription) -> bool {
    matches!(
        tokio::time::timeout(Duration::from_millis(1500), rx.recv()).await,
        Ok(Some(b)) if matches!(decode::<SignalMsg>(&b), Ok(SignalMsg::Sealed { .. }))
    )
}

async fn count_answers(rxs: Vec<signal::Subscription>) -> usize {
    let mut n = 0;
    for rx in rxs {
        n += answered(rx).await as usize;
    }
    n
}

#[tokio::test]
async fn at_most_two_concurrent_saved_sessions_per_device() {
    let (signal, _h, host_id, devs, _dir) = host_with_devices(1).await;
    let mut rxs = Vec::new();
    for _ in 0..4 {
        rxs.push(offer(&signal, host_id, &devs[0]).await);
    }
    assert_eq!(count_answers(rxs).await, 2);
}

#[tokio::test]
async fn at_most_eight_concurrent_saved_sessions_overall() {
    let (signal, _h, host_id, devs, _dir) = host_with_devices(5).await;
    let mut rxs = Vec::new();
    for d in &devs {
        for _ in 0..2 {
            rxs.push(offer(&signal, host_id, d).await);
        }
    }
    assert_eq!(count_answers(rxs).await, 8);
}

#[test]
fn sealed_envelope_fields_are_authenticated() {
    let key = [5u8; 32];
    let from = Some(Uuid::new_v4());
    let rt = Some("rmt/v1/r/0123456789abcdef".to_string());
    let SignalMsg::Sealed { body, .. } =
        sealed(&key, 7, from, rt.clone(), &SealedBody::Ping { nonce: 1 })
    else {
        unreachable!()
    };
    let ok = |s: u64, f: Option<Uuid>, r: Option<String>| {
        open_body(&key, s, f, r.as_deref(), &body).is_some()
    };
    assert!(ok(7, from, rt.clone()));
    assert!(!ok(8, from, rt.clone()));
    assert!(!ok(7, Some(Uuid::new_v4()), rt.clone()));
    assert!(!ok(7, None, rt.clone()));
    assert!(!ok(7, from, Some("rmt/v1/r/attacker".into())));
    assert!(!ok(7, from, None));
}

// ---------------------------------------------------------------- code sessions

/// A host that asks before a new device connects, so an accepted offer is
/// answered with `PendingApproval`.
async fn host_with_code() -> (Arc<MemorySignal>, HostHandle, DeviceCode, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    store.set_auto_accept_code(false).unwrap();
    let code = store.identity().code.clone();
    let signal = MemorySignal::new();
    let cfg = LinkConfig {
        stun_servers: vec![],
        connect_timeout: Duration::from_secs(5),
        upnp: false,
        fixed_port: None,
    };
    let h = host_listen(
        Arc::new(Mutex::new(store)),
        signal.clone(),
        Arc::new(Yes),
        cfg,
    )
    .await;
    (signal, h, code, dir)
}

/// SpakeHello for `session` on the code topic; returns the host's derived keys.
async fn spake(
    signal: &MemorySignal,
    code: &DeviceCode,
    session: u64,
    rt: &str,
    replies: &mut signal::Subscription,
) -> SessionKeys {
    let (s, hello) = Spake::start(code);
    let msg = SignalMsg::SpakeHello {
        session,
        reply_topic: rt.to_string(),
        msg: hello,
    };
    signal.publish(&code.topic(), encode(&msg)).await.unwrap();
    loop {
        let b = tokio::time::timeout(Duration::from_secs(2), replies.recv())
            .await
            .expect("no SpakeReply")
            .unwrap();
        if let Ok(SignalMsg::SpakeReply { session: s2, msg }) = decode(&b) {
            assert_eq!(s2, session);
            return s.finish(&msg).unwrap();
        }
    }
}

async fn send_offer(signal: &MemorySignal, code: &DeviceCode, session: u64, keys: &SessionKeys) {
    let offer = SealedBody::Offer {
        device_id: Uuid::new_v4(),
        name: "viewer".into(),
        fingerprint: [9; 32],
        candidates: vec!["127.0.0.1:9".parse().unwrap()],
    };
    let msg = sealed(&keys.seal_key, session, None, None, &offer);
    signal.publish(&code.topic(), encode(&msg)).await.unwrap();
}

/// `true` once the host answers the offer with a sealed `PendingApproval`.
async fn got_pending_approval(replies: &mut signal::Subscription, key: &[u8; 32]) -> bool {
    let deadline = Instant::now() + Duration::from_secs(2);
    while let Some(m) = recv_until(replies, deadline).await {
        if let SignalMsg::Sealed {
            session,
            from,
            reply_topic,
            body,
        } = m
        {
            if open_body(key, session, from, reply_topic.as_deref(), &body)
                == Some(SealedBody::PendingApproval)
            {
                return true;
            }
        }
    }
    false
}

#[tokio::test]
async fn duplicate_spake_hello_does_not_replace_pending_keys() {
    let (signal, _h, code, _dir) = host_with_code().await;
    let rt = new_reply_topic();
    let mut replies = signal.subscribe(&rt).await.unwrap();
    let session: u64 = rand::random();
    let keys = spake(&signal, &code, session, &rt, &mut replies).await;
    // A second hello for the same session (e.g. an attacker replaying the session id).
    let (_, other) = Spake::start(&DeviceCode::generate());
    let dup = SignalMsg::SpakeHello {
        session,
        reply_topic: rt.clone(),
        msg: other,
    };
    signal.publish(&code.topic(), encode(&dup)).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    send_offer(&signal, &code, session, &keys).await;
    assert!(got_pending_approval(&mut replies, &keys.seal_key).await);
}

#[tokio::test]
async fn garbage_sealed_does_not_drop_the_pending_session() {
    let (signal, _h, code, _dir) = host_with_code().await;
    let rt = new_reply_topic();
    let mut replies = signal.subscribe(&rt).await.unwrap();
    let session: u64 = rand::random();
    let keys = spake(&signal, &code, session, &rt, &mut replies).await;
    let junk = SignalMsg::Sealed {
        session,
        from: None,
        reply_topic: None,
        body: vec![0; 64],
    };
    signal.publish(&code.topic(), encode(&junk)).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    send_offer(&signal, &code, session, &keys).await;
    assert!(got_pending_approval(&mut replies, &keys.seal_key).await);
}

#[tokio::test]
async fn stun_names_resolve_per_call_and_bad_ones_are_skipped() {
    let servers = vec![
        "no-such-host.invalid:3478".to_string(),
        "not an address".to_string(),
        "127.0.0.1:3478".to_string(),
    ];
    let got = resolve_stun(&servers, Duration::from_secs(3)).await;
    assert_eq!(got, vec!["127.0.0.1:3478".parse::<SocketAddr>().unwrap()]);
    assert!(resolve_stun(&[], Duration::from_secs(1)).await.is_empty());
}

#[test]
fn peer_names_are_capped_and_sanitized() {
    assert_eq!(sanitize_name("거실 PC"), "거실 PC");
    assert_eq!(sanitize_name("a\nb\r\tc\u{202e}d\u{0}"), "abcd");
    let long = "가".repeat(100);
    assert_eq!(sanitize_name(&long).chars().count(), MAX_NAME_CHARS);
    assert_eq!(sanitize_name("  \n "), UNNAMED_DEVICE);
}

#[tokio::test]
async fn viewer_and_host_connect_over_dual_stack() {
    let (sock, cands) = session_socket(&[], Duration::from_secs(1), None).await.unwrap();
    let local = sock.local_addr().unwrap();
    if local.is_ipv6() {
        // Plain IPv4 candidates (never `::ffff:` forms) so old peers read them.
        assert!(cands.iter().all(|c| c.ip().to_canonical() == c.ip()), "{cands:?}");
        assert!(cands.iter().any(|c| c.ip() == std::net::IpAddr::V4(Ipv4Addr::LOCALHOST)));
    }
    // Both ends on such sockets still pair and connect.
    let (viewer, host) = crate::testutil::linked_pair().await;
    assert!(viewer.conn.remote_address().ip().to_canonical().is_loopback());
    assert!(host.conn.remote_address().ip().to_canonical().is_loopback());
}

#[tokio::test]
async fn ipv6_candidate_does_not_block_ipv4_viewer() {
    // A 0.2.13 host: dual-stack socket. A 0.2.12 viewer: IPv4-only socket,
    // handed the host's IPv6 candidate first (unreachable for it).
    let host = Identity::create("host");
    let viewer = Identity::create("viewer");
    let hsock = punch::bind_dual_stack(0).unwrap();
    let port = hsock.local_addr().unwrap().port();
    let server = quic::server_endpoint(hsock, quic::server_config(&host, viewer.fingerprint()).unwrap()).unwrap();
    let vsock = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await.unwrap();
    let targets: Vec<SocketAddr> =
        vec!["[2001:db8::1]:9".parse().unwrap(), SocketAddr::from((Ipv4Addr::LOCALHOST, port))];
    let started = Instant::now();
    let host_fp = host.fingerprint();
    let (c, s) = tokio::join!(
        viewer_quic(vsock, &viewer, host_fp, &targets),
        quic::accept_chosen(&server, QUIC_TIMEOUT)
    );
    assert!(c.is_ok() && s.is_some(), "old viewer could not connect");
    assert!(started.elapsed() < QUIC_TIMEOUT);
}

#[tokio::test]
async fn fixed_port_sessions_take_the_next_free_port() {
    let (p, held) = port_run(MAX_FIXED_SESSIONS);
    drop(held);
    let socks: Vec<_> = (0..MAX_FIXED_SESSIONS).map(|_| bind_session(Some(p)).unwrap()).collect();
    for (i, s) in socks.iter().enumerate() {
        assert_eq!(s.local_addr().unwrap().port(), p + i as u16);
    }
    assert!(bind_session(Some(p)).is_err(), "no port left");
    assert_ne!(bind_session(None).unwrap().local_addr().unwrap().port(), 0);
    // Two sessions, plus one spare so a viewer can reconnect before its
    // old session times out.
    assert_eq!(MAX_FIXED_SESSIONS, 3);
}

/// A port p with p..p+n all held by the returned sockets (so tests running
/// alongside cannot take them).
fn port_run(n: u16) -> (u16, Vec<UdpSocket>) {
    loop {
        let first = punch::bind_dual_stack(0).unwrap();
        let p = first.local_addr().unwrap().port();
        if p >= u16::MAX - n {
            continue;
        }
        let mut held = vec![first];
        for i in 1..n {
            match punch::bind_dual_stack(p + i) {
                Ok(s) => held.push(s),
                Err(_) => break,
            }
        }
        if held.len() == n as usize {
            return (p, held);
        }
    }
}

#[tokio::test]
async fn no_free_fixed_port_answers_busy() {
    let (p, _held) = port_run(MAX_FIXED_SESSIONS);
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let d = TrustedDevice { device_id: Uuid::new_v4(), name: "d".into(), fingerprint: [1; 32], pair_secret: [2; 32] };
    store.add_trusted(d.clone()).unwrap();
    let host_id = store.identity().device_id;
    let signal = MemorySignal::new();
    let cfg = LinkConfig { stun_servers: vec![], connect_timeout: Duration::from_secs(5), upnp: false, fixed_port: Some(p) };
    let _h = host_listen(Arc::new(Mutex::new(store)), signal.clone(), Arc::new(Yes), cfg).await;

    let rt = new_reply_topic();
    let mut rx = signal.subscribe(&rt).await.unwrap();
    let session: u64 = rand::random();
    let key = key_from_pair_secret(&d.pair_secret, session);
    let body = SealedBody::Offer { device_id: d.device_id, name: d.name.clone(), fingerprint: d.fingerprint, candidates: vec![] };
    let msg = sealed(&key, session, Some(d.device_id), Some(rt.clone()), &body);
    signal.publish(&device_topic(&host_id), encode(&msg)).await.unwrap();

    let b = tokio::time::timeout(Duration::from_millis(1500), rx.recv()).await.unwrap().unwrap();
    let SignalMsg::Sealed { body, .. } = decode::<SignalMsg>(&b).unwrap() else { panic!("not sealed") };
    let reply = open_body(&key, session, None, None, &body).expect("opens");
    assert_eq!(reply, SealedBody::Reject { reason: RejectReason::Busy });
    assert!(matches!(ConnectError::from(RejectReason::Busy), ConnectError::Busy));
}
