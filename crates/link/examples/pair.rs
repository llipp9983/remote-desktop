//! Manual internet check over the public MQTT brokers and real STUN.
//!
//!   cargo run -p link --example pair -- host
//!   cargo run -p link --example pair -- connect K7M2-9QXP-4HTD   (first registration)
//!   cargo run -p link --example pair -- saved                    (reconnect, no code)
//!
//! Stores live in %TEMP%\rmt-pair-host and %TEMP%\rmt-pair-viewer, so both halves
//! can also run on one PC. The host approves every request automatically.
use async_trait::async_trait;
use link::{host_listen, viewer_connect_code, viewer_connect_saved, Approver, Link, LinkConfig};
use pairing::Store;
use proto::{Control, DeviceCode};
use signal::{default_brokers, MqttSignal, Signal};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use uuid::Uuid;

struct AutoApprove;

#[async_trait]
impl Approver for AutoApprove {
    async fn approve(&self, peer_name: &str, peer_id: Uuid) -> bool {
        println!("approval asked for {peer_name} ({peer_id}): approving");
        true
    }
}

fn open_store(role: &str) -> Store {
    let mut s = Store::open(&std::env::temp_dir().join(format!("rmt-pair-{role}"))).expect("store");
    let base = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "PC".into());
    s.identity_mut().name = format!("{base}-{role}");
    s
}

async fn signal() -> Arc<dyn Signal> {
    MqttSignal::connect(&default_brokers())
        .await
        .expect("no MQTT broker reachable")
}

async fn host() {
    let store = open_store("host");
    println!("host code: {}", store.identity().code.display());
    let mut h = host_listen(
        Arc::new(Mutex::new(store)),
        signal().await,
        Arc::new(AutoApprove),
        LinkConfig::default(),
    )
    .await;
    println!("listening...");
    while let Some(link) = h.incoming().recv().await {
        println!(
            "connected to {} ({:?})",
            link.peer_name,
            link.conn.remote_address()
        );
        tokio::spawn(async move {
            match link.conn.accept_bi().await {
                Ok((_tx, mut rx)) => match rx
                    .read_to_end(4096)
                    .await
                    .map(|b| proto::decode::<Control>(&b))
                {
                    Ok(Ok(c)) => println!("control from viewer: {c:?}"),
                    other => println!("control stream error: {other:?}"),
                },
                Err(e) => println!("no control stream: {e}"),
            }
        });
    }
}

async fn say_hello(link: &Link, store: &Mutex<Store>) {
    let (id, name) = {
        let s = store.lock().unwrap();
        (s.identity().device_id, s.identity().name.clone())
    };
    let (mut tx, _rx) = link.conn.open_bi().await.expect("open control stream");
    tx.write_all(&proto::encode(&Control::Hello {
        device_id: id,
        name,
    }))
    .await
    .expect("write");
    tx.finish().expect("finish");
    let _ = tokio::time::timeout(Duration::from_secs(1), tx.stopped()).await;
}

async fn connect(code: &str) {
    let code = DeviceCode::parse(code).expect("bad code");
    let store = Mutex::new(open_store("viewer"));
    let waiting = Box::new(|| println!("waiting for the host to approve..."));
    match viewer_connect_code(
        &store,
        signal().await,
        &code,
        waiting,
        LinkConfig::default(),
    )
    .await
    {
        Ok(link) => {
            println!(
                "connected to {} ({:?})",
                link.peer_name,
                link.conn.remote_address()
            );
            say_hello(&link, &store).await;
        }
        Err(e) => println!("failed: {e}"),
    }
}

async fn saved() {
    let store = Mutex::new(open_store("viewer"));
    let Some(peer) = store.lock().unwrap().peers().first().cloned() else {
        println!("no saved peer; run `connect <code>` first");
        return;
    };
    match viewer_connect_saved(&store, signal().await, &peer, LinkConfig::default()).await {
        Ok(link) => {
            println!(
                "connected to {} ({:?}) without a code",
                link.peer_name,
                link.conn.remote_address()
            );
            say_hello(&link, &store).await;
        }
        Err(e) => println!("failed: {e}"),
    }
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["host"] => host().await,
        ["connect", code] => connect(code).await,
        ["saved"] => saved().await,
        _ => eprintln!("usage: pair host | pair connect <CODE> | pair saved"),
    }
}
