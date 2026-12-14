//! Host-side limits that need crate internals (crafting valid sealed offers).
use super::*;
use pairing::TrustedDevice;
use signal::MemorySignal;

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
async fn offer(signal: &MemorySignal, host_id: Uuid, d: &TrustedDevice) -> mpsc::Receiver<Vec<u8>> {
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

async fn answered(mut rx: mpsc::Receiver<Vec<u8>>) -> bool {
    matches!(
        tokio::time::timeout(Duration::from_millis(1500), rx.recv()).await,
        Ok(Some(b)) if matches!(decode::<SignalMsg>(&b), Ok(SignalMsg::Sealed { .. }))
    )
}

async fn count_answers(rxs: Vec<mpsc::Receiver<Vec<u8>>>) -> usize {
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
