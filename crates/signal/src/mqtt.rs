use crate::{Signal, SignalError};
use async_trait::async_trait;
use rumqttc::{AsyncClient, Event, EventLoop, MqttOptions, Packet, QoS, Transport};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, Mutex};
use tokio::task::JoinHandle;
use tokio::time::timeout;

const CONNACK_TIMEOUT: Duration = Duration::from_secs(3);
const SUBACK_TIMEOUT: Duration = Duration::from_secs(5);
const RETRY_PAUSE: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrokerAddr {
    Tcp { host: String, port: u16 },
    Wss { url: String },
}

pub fn default_brokers() -> Vec<BrokerAddr> {
    vec![
        BrokerAddr::Tcp { host: "broker.emqx.io".into(), port: 1883 },
        BrokerAddr::Tcp { host: "broker.hivemq.com".into(), port: 1883 },
        BrokerAddr::Wss { url: "wss://broker.emqx.io:8084/mqtt".into() },
        BrokerAddr::Wss { url: "wss://broker.hivemq.com:8884/mqtt".into() },
        BrokerAddr::Tcp { host: "test.mosquitto.org".into(), port: 1883 },
    ]
}

type Subs = HashMap<String, Vec<mpsc::Sender<Vec<u8>>>>;

struct Inner {
    client: StdMutex<AsyncClient>,
    subs: StdMutex<Subs>,
    /// One entry per SUBSCRIBE sent, in order; SUBACKs are matched FIFO.
    /// Never held across an await, so the event-loop task can always take it.
    waiters: StdMutex<VecDeque<oneshot::Sender<()>>>,
    /// Serializes "push waiter + send SUBSCRIBE" so queue order == wire order.
    /// Only user-facing tasks take it, never the event-loop task, so a full
    /// request channel can always be drained by the poller.
    sub_gate: Mutex<()>,
}

pub struct MqttSignal {
    inner: Arc<Inner>,
    task: JoinHandle<()>,
}

impl Drop for MqttSignal {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn make_options(addr: &BrokerAddr) -> MqttOptions {
    let id = format!("remote-{:016x}", rand::random::<u64>());
    let mut opts = match addr {
        BrokerAddr::Tcp { host, port } => MqttOptions::new(id, host.clone(), *port),
        BrokerAddr::Wss { url } => {
            let port = url
                .rsplit_once(':')
                .and_then(|(_, rest)| rest.split('/').next())
                .and_then(|p| p.parse().ok())
                .unwrap_or(443);
            let mut o = MqttOptions::new(id, url.clone(), port);
            o.set_transport(Transport::wss_with_default_config());
            o
        }
    };
    opts.set_keep_alive(Duration::from_secs(30));
    opts.set_clean_session(true);
    opts
}

/// Try one broker: succeed only if CONNACK arrives within 3 seconds.
async fn attempt(addr: &BrokerAddr) -> Result<(AsyncClient, EventLoop), String> {
    let (client, mut el) = AsyncClient::new(make_options(addr), 64);
    let wait = async {
        loop {
            match el.poll().await {
                Ok(Event::Incoming(Packet::ConnAck(ack))) => {
                    return if ack.code == rumqttc::ConnectReturnCode::Success {
                        Ok(())
                    } else {
                        Err(format!("connack refused: {:?}", ack.code))
                    };
                }
                Ok(_) => {}
                Err(e) => return Err(e.to_string()),
            }
        }
    };
    match timeout(CONNACK_TIMEOUT, wait).await {
        Ok(Ok(())) => Ok((client, el)),
        Ok(Err(e)) => Err(e),
        Err(_) => Err("no CONNACK within 3s".into()),
    }
}

async fn try_all(brokers: &[BrokerAddr]) -> Result<(AsyncClient, EventLoop), Vec<String>> {
    let mut errors = Vec::new();
    for b in brokers {
        match attempt(b).await {
            Ok(v) => return Ok(v),
            Err(e) => errors.push(format!("{b:?}: {e}")),
        }
    }
    Err(errors)
}

impl Inner {
    fn dispatch(&self, topic: &str, payload: &[u8]) {
        let mut subs = self.subs.lock().unwrap();
        if let Some(list) = subs.get_mut(topic) {
            list.retain(|tx| match tx.try_send(payload.to_vec()) {
                Ok(()) => true,
                Err(mpsc::error::TrySendError::Full(_)) => true,
                Err(mpsc::error::TrySendError::Closed(_)) => false,
            });
        }
    }

    /// After (re)connecting: drop stale waiters and subscribe every known topic again.
    /// Runs in its own task (not the poller) so awaiting a full request channel is safe.
    async fn resubscribe_all(self: Arc<Self>, client: AsyncClient) {
        let _gate = self.sub_gate.lock().await;
        let topics: Vec<String> = {
            let mut subs = self.subs.lock().unwrap();
            subs.retain(|_, v| !v.is_empty());
            subs.keys().cloned().collect()
        };
        self.waiters.lock().unwrap().clear();
        for t in topics {
            let (tx, _rx) = oneshot::channel::<()>();
            self.waiters.lock().unwrap().push_back(tx); // dummy waiter swallows the SUBACK
            if client.subscribe(t, QoS::AtLeastOnce).await.is_err() {
                return;
            }
        }
    }
}

async fn run(inner: Arc<Inner>, brokers: Vec<BrokerAddr>, mut el: EventLoop) {
    loop {
        match el.poll().await {
            Ok(Event::Incoming(Packet::Publish(p))) => inner.dispatch(&p.topic, &p.payload),
            Ok(Event::Incoming(Packet::SubAck(_))) => {
                let w = inner.waiters.lock().unwrap().pop_front();
                if let Some(tx) = w {
                    let _ = tx.send(());
                }
            }
            Ok(_) => {}
            Err(_) => {
                // Connection lost: fail over again in the listed order, forever.
                loop {
                    match try_all(&brokers).await {
                        Ok((client, new_el)) => {
                            el = new_el;
                            *inner.client.lock().unwrap() = client.clone();
                            tokio::spawn(inner.clone().resubscribe_all(client));
                            break;
                        }
                        Err(_) => tokio::time::sleep(RETRY_PAUSE).await,
                    }
                }
            }
        }
    }
}

impl MqttSignal {
    pub async fn connect(brokers: &[BrokerAddr]) -> Result<Arc<MqttSignal>, SignalError> {
        #[allow(deprecated)] // only the ring provider is built; no PQ needed
        let _ = rustls::crypto::ring::default_provider().install_default();
        let (client, el) = try_all(brokers)
            .await
            .map_err(|errs| SignalError::Connect(errs.join("; ")))?;
        let inner = Arc::new(Inner {
            client: StdMutex::new(client),
            subs: StdMutex::new(HashMap::new()),
            waiters: StdMutex::new(VecDeque::new()),
            sub_gate: Mutex::new(()),
        });
        let task = tokio::spawn(run(inner.clone(), brokers.to_vec(), el));
        Ok(Arc::new(MqttSignal { inner, task }))
    }

    fn client(&self) -> AsyncClient {
        self.inner.client.lock().unwrap().clone()
    }
}

#[async_trait]
impl Signal for MqttSignal {
    async fn publish(&self, topic: &str, payload: Vec<u8>) -> Result<(), SignalError> {
        self.client()
            .publish(topic, QoS::AtLeastOnce, false, payload)
            .await
            .map_err(|_| SignalError::Closed)
    }

    /// Returns after the broker's SUBACK (or 5s, whichever first), so a publish
    /// made right after `subscribe` returns is not missed.
    async fn subscribe(&self, topic: &str) -> Result<mpsc::Receiver<Vec<u8>>, SignalError> {
        let (tx, rx) = mpsc::channel(64);
        let already = {
            let mut subs = self.inner.subs.lock().unwrap();
            let list = subs.entry(topic.to_string()).or_default();
            list.retain(|s| !s.is_closed());
            let already = !list.is_empty();
            list.push(tx);
            already
        };
        if already {
            return Ok(rx); // broker subscription already active
        }
        let (ack_tx, ack_rx) = oneshot::channel::<()>();
        {
            let _gate = self.inner.sub_gate.lock().await;
            self.inner.waiters.lock().unwrap().push_back(ack_tx);
            self.client()
                .subscribe(topic, QoS::AtLeastOnce)
                .await
                .map_err(|_| SignalError::Closed)?;
        }
        // Any SUBACK (or the timeout) releases us; reason codes are not inspected because
        // public brokers may answer out of order, which would misattribute failures.
        let _ = timeout(SUBACK_TIMEOUT, ack_rx).await;
        Ok(rx)
    }
}
