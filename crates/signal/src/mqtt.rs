//! MQTT signaling over public brokers. [`MqttSignal`] keeps one connection per
//! broker host (all of them at once, each reconnecting on its own) and fans out
//! over them (see `fanout`), so two PCs that reached different brokers first still
//! meet on any broker they share.
use crate::fanout::FanOut;
use crate::{prune_topic, Signal, SignalError, Subs, Subscription};
use async_trait::async_trait;
use rumqttc::{AsyncClient, Event, EventLoop, MqttOptions, Packet, QoS, Transport};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, Mutex};
use tokio::task::JoinHandle;
use tokio::time::timeout;

const CONNACK_TIMEOUT: Duration = Duration::from_secs(3);
const SUBACK_TIMEOUT: Duration = Duration::from_secs(5);
/// Bound on handing one request to a connection's event loop.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(1);
const RETRY_PAUSE: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrokerAddr {
    Tcp { host: String, port: u16 },
    Wss { url: String },
}

impl BrokerAddr {
    /// Host name, used to group a broker's TCP and WSS addresses.
    fn host(&self) -> &str {
        match self {
            BrokerAddr::Tcp { host, .. } => host,
            BrokerAddr::Wss { url } => {
                let rest = url.split_once("://").map_or(url.as_str(), |(_, r)| r);
                rest.split([':', '/']).next().unwrap_or(rest)
            }
        }
    }
}

/// Distinct broker hosts, each with its addresses in the listed order.
fn group_by_host(brokers: &[BrokerAddr]) -> Vec<Vec<BrokerAddr>> {
    let mut groups: Vec<Vec<BrokerAddr>> = Vec::new();
    for b in brokers {
        match groups.iter_mut().find(|g| g[0].host() == b.host()) {
            Some(g) => g.push(b.clone()),
            None => groups.push(vec![b.clone()]),
        }
    }
    groups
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

struct Inner {
    /// `None` while disconnected.
    client: StdMutex<Option<AsyncClient>>,
    connected: AtomicBool,
    subs: StdMutex<Subs>,
    /// One entry per SUBSCRIBE sent, in order; SUBACKs are matched FIFO.
    /// Never held across an await, so the event-loop task can always take it.
    waiters: StdMutex<VecDeque<oneshot::Sender<()>>>,
    /// Serializes subscribe / unsubscribe / resubscribe so queue order == wire order
    /// and a topic is never lost between "record" and "connect". Only user-facing
    /// tasks take it, never the event-loop task, so the poller always drains.
    sub_gate: Mutex<()>,
}

/// One broker host: connects (TCP address first, then WSS) and reconnects forever
/// in its own task; resubscribes every live topic after each (re)connect.
struct BrokerConn {
    inner: Arc<Inner>,
    unsub: mpsc::UnboundedSender<String>,
    tasks: Vec<JoinHandle<()>>,
}

impl Drop for BrokerConn {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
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
    fn client(&self) -> Option<AsyncClient> {
        self.client.lock().unwrap().clone()
    }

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

    /// After (re)connecting: subscribe every live topic again. Runs in its own task
    /// (not the poller) so awaiting a full request channel is safe.
    async fn resubscribe_all(self: Arc<Self>, client: AsyncClient) {
        let _gate = self.sub_gate.lock().await;
        let topics: Vec<String> = {
            let mut subs = self.subs.lock().unwrap();
            subs.retain(|_, v| {
                v.retain(|tx| !tx.is_closed());
                !v.is_empty()
            });
            subs.keys().cloned().collect()
        };
        for t in topics {
            let (tx, _rx) = oneshot::channel::<()>();
            self.waiters.lock().unwrap().push_back(tx); // dummy waiter swallows the SUBACK
            match timeout(REQUEST_TIMEOUT, client.subscribe(t, QoS::AtLeastOnce)).await {
                Ok(Ok(())) => {}
                _ => {
                    // Never sent: no SUBACK will come for this waiter (all pushes
                    // happen under `sub_gate`, so it is the last one).
                    self.waiters.lock().unwrap().pop_back();
                    return; // the next connect resubscribes
                }
            }
        }
    }

    /// The last receiver of `topic` was dropped (maybe): forget it and UNSUBSCRIBE.
    async fn release(&self, topic: String) {
        let _gate = self.sub_gate.lock().await;
        let removed = prune_topic(&mut self.subs.lock().unwrap(), &topic);
        if removed {
            if let Some(c) = self.client() {
                let _ = timeout(REQUEST_TIMEOUT, c.unsubscribe(topic)).await;
            }
        }
    }
}

async fn run(
    inner: Arc<Inner>,
    addrs: Vec<BrokerAddr>,
    first: mpsc::UnboundedSender<Result<(), String>>,
) {
    let mut first = Some(first);
    loop {
        match try_all(&addrs).await {
            Ok((client, mut el)) => {
                // Waiters of the previous connection will never see their SUBACK.
                inner.waiters.lock().unwrap().clear();
                *inner.client.lock().unwrap() = Some(client.clone());
                inner.connected.store(true, Ordering::Release);
                if let Some(f) = first.take() {
                    let _ = f.send(Ok(()));
                }
                tokio::spawn(inner.clone().resubscribe_all(client));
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
                        Err(_) => break,
                    }
                }
                // Connection lost: requests on the old client now fail fast (its
                // event loop is dropped), and nothing is sent until we reconnect.
                inner.connected.store(false, Ordering::Release);
                *inner.client.lock().unwrap() = None;
                drop(el);
            }
            Err(errs) => {
                if let Some(f) = first.take() {
                    let _ = f.send(Err(errs.join("; ")));
                }
                tokio::time::sleep(RETRY_PAUSE).await;
            }
        }
    }
}

impl BrokerConn {
    /// Starts connecting in the background; reports the first round's outcome on
    /// `first` (then keeps retrying / reconnecting on its own).
    fn spawn(addrs: Vec<BrokerAddr>, first: mpsc::UnboundedSender<Result<(), String>>) -> Arc<BrokerConn> {
        let inner = Arc::new(Inner {
            client: StdMutex::new(None),
            connected: AtomicBool::new(false),
            subs: StdMutex::new(HashMap::new()),
            waiters: StdMutex::new(VecDeque::new()),
            sub_gate: Mutex::new(()),
        });
        let (unsub, mut unsub_rx) = mpsc::unbounded_channel::<String>();
        let releaser = {
            let inner = inner.clone();
            tokio::spawn(async move {
                while let Some(t) = unsub_rx.recv().await {
                    inner.release(t).await;
                }
            })
        };
        let runner = tokio::spawn(run(inner.clone(), addrs, first));
        Arc::new(BrokerConn {
            inner,
            unsub,
            tasks: vec![runner, releaser],
        })
    }
}

#[async_trait]
impl Signal for BrokerConn {
    async fn publish(&self, topic: &str, payload: Vec<u8>) -> Result<(), SignalError> {
        let client = self.inner.client().ok_or(SignalError::Closed)?;
        match timeout(REQUEST_TIMEOUT, client.publish(topic, QoS::AtLeastOnce, false, payload)).await {
            Ok(Ok(())) => Ok(()),
            _ => Err(SignalError::Closed),
        }
    }

    /// Returns after the broker's SUBACK (or 5 s, whichever first), so a publish
    /// made right after `subscribe` returns is not missed. While disconnected the
    /// topic is only recorded (the next connect subscribes it) and this returns at once.
    async fn subscribe(&self, topic: &str) -> Result<Subscription, SignalError> {
        let (tx, rx) = mpsc::channel(64);
        let unsub = self.unsub.clone();
        let t = topic.to_string();
        let sub = Subscription::new(rx, move || {
            let _ = unsub.send(t);
        });
        let ack_rx = {
            let _gate = self.inner.sub_gate.lock().await;
            let already = {
                let mut subs = self.inner.subs.lock().unwrap();
                let list = subs.entry(topic.to_string()).or_default();
                list.retain(|s| !s.is_closed());
                let already = !list.is_empty();
                list.push(tx);
                already
            };
            if already {
                return Ok(sub); // broker subscription already active
            }
            let Some(client) = self.inner.client() else {
                return Ok(sub);
            };
            let (ack_tx, ack_rx) = oneshot::channel::<()>();
            self.inner.waiters.lock().unwrap().push_back(ack_tx);
            match timeout(REQUEST_TIMEOUT, client.subscribe(topic, QoS::AtLeastOnce)).await {
                Ok(Ok(())) => ack_rx,
                _ => {
                    // Never sent: drop our waiter so later SUBACKs stay matched (all
                    // pushes happen under `sub_gate`, so it is the last one).
                    self.inner.waiters.lock().unwrap().pop_back();
                    return Ok(sub); // the reconnect resubscribes
                }
            }
        };
        // Any SUBACK (or the timeout) releases us; reason codes are not inspected because
        // public brokers may answer out of order, which would misattribute failures.
        let _ = timeout(SUBACK_TIMEOUT, ack_rx).await;
        Ok(sub)
    }
}

/// Signaling over every reachable public broker at once.
pub struct MqttSignal {
    fan: FanOut,
    conns: Vec<Arc<BrokerConn>>,
}

impl MqttSignal {
    /// Connects to every distinct broker host concurrently (each host: its TCP
    /// address, then its WSS address). Succeeds as soon as one broker is connected;
    /// the others keep trying in the background. Fails only if every host failed
    /// its first round.
    pub async fn connect(brokers: &[BrokerAddr]) -> Result<Arc<MqttSignal>, SignalError> {
        #[allow(deprecated)] // only the ring provider is built; no PQ needed
        let _ = rustls::crypto::ring::default_provider().install_default();
        let groups = group_by_host(brokers);
        if groups.is_empty() {
            return Err(SignalError::Connect("no brokers".into()));
        }
        let (first_tx, mut first_rx) = mpsc::unbounded_channel();
        let conns: Vec<Arc<BrokerConn>> = groups
            .into_iter()
            .map(|g| BrokerConn::spawn(g, first_tx.clone()))
            .collect();
        drop(first_tx);
        let mut errors = Vec::new();
        loop {
            match first_rx.recv().await {
                Some(Ok(())) => break,
                Some(Err(e)) => errors.push(e),
                None => return Err(SignalError::Connect(errors.join("; "))),
            }
        }
        let fan = FanOut::new(conns.iter().map(|c| c.clone() as Arc<dyn Signal>).collect());
        Ok(Arc::new(MqttSignal { fan, conns }))
    }

    /// Brokers connected right now.
    pub fn connected_brokers(&self) -> usize {
        self.conns
            .iter()
            .filter(|c| c.inner.connected.load(Ordering::Acquire))
            .count()
    }

    /// Topics with a live subscription.
    pub fn topic_count(&self) -> usize {
        self.fan.topic_count()
    }
}

#[async_trait]
impl Signal for MqttSignal {
    async fn publish(&self, topic: &str, payload: Vec<u8>) -> Result<(), SignalError> {
        self.fan.publish(topic, payload).await
    }

    async fn subscribe(&self, topic: &str) -> Result<Subscription, SignalError> {
        self.fan.subscribe(topic).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_brokers_group_into_three_hosts_tcp_first() {
        let g = group_by_host(&default_brokers());
        let hosts: Vec<&str> = g.iter().map(|g| g[0].host()).collect();
        assert_eq!(hosts, ["broker.emqx.io", "broker.hivemq.com", "test.mosquitto.org"]);
        assert!(matches!(g[0][0], BrokerAddr::Tcp { .. }));
        assert!(matches!(g[0][1], BrokerAddr::Wss { .. }));
        assert_eq!(g[1].len(), 2);
        assert_eq!(g[2].len(), 1);
    }
}
