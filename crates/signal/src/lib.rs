//! Rendezvous / message exchange: `Signal` trait with in-memory and MQTT implementations.

mod fanout;
mod mqtt;

pub use mqtt::{default_brokers, BrokerAddr, MqttSignal};

use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use tokio::sync::mpsc;

#[derive(Debug, thiserror::Error)]
pub enum SignalError {
    #[error("connect failed: {0}")]
    Connect(String),
    #[error("signal closed")]
    Closed,
    #[error("{0}")]
    Other(String),
}

#[async_trait]
pub trait Signal: Send + Sync {
    async fn publish(&self, topic: &str, payload: Vec<u8>) -> Result<(), SignalError>;
    /// Messages published on `topic` from now on. Dropping the returned
    /// [`Subscription`] releases it; once the last one for a topic is gone the
    /// implementation unsubscribes (so short-lived reply topics never pile up).
    async fn subscribe(&self, topic: &str) -> Result<Subscription, SignalError>;
}

type DropHook = Box<dyn FnOnce() + Send + Sync>;

/// Receiving end of one [`Signal::subscribe`]. Dropping it closes the channel and
/// tells the signal implementation, which unsubscribes when no receiver is left.
pub struct Subscription {
    rx: mpsc::Receiver<Vec<u8>>,
    on_drop: Option<DropHook>,
}

impl std::fmt::Debug for Subscription {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Subscription").finish_non_exhaustive()
    }
}

impl Subscription {
    /// `on_drop` runs (synchronously, after the channel is closed) when the
    /// subscription is dropped. It must not block.
    pub fn new(rx: mpsc::Receiver<Vec<u8>>, on_drop: impl FnOnce() + Send + Sync + 'static) -> Self {
        Subscription {
            rx,
            on_drop: Some(Box::new(on_drop)),
        }
    }

    /// Next message; `None` once the signal is gone.
    pub async fn recv(&mut self) -> Option<Vec<u8>> {
        self.rx.recv().await
    }

    pub fn try_recv(&mut self) -> Result<Vec<u8>, mpsc::error::TryRecvError> {
        self.rx.try_recv()
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        // Close first so the sender side reports `is_closed()` inside the hook.
        self.rx.close();
        if let Some(f) = self.on_drop.take() {
            f();
        }
    }
}

type Subs = HashMap<String, Vec<mpsc::Sender<Vec<u8>>>>;

/// Removes closed senders of `topic`; drops the topic once none is left.
/// Returns `true` if the topic was removed.
fn prune_topic(subs: &mut Subs, topic: &str) -> bool {
    if let Some(list) = subs.get_mut(topic) {
        list.retain(|tx| !tx.is_closed());
        if list.is_empty() {
            subs.remove(topic);
            return true;
        }
    }
    false
}

/// In-process Signal for tests. Messages published with no subscriber are discarded.
pub struct MemorySignal {
    subs: Arc<Mutex<Subs>>,
}

impl MemorySignal {
    pub fn new() -> Arc<MemorySignal> {
        Arc::new(MemorySignal {
            subs: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    /// Topics with a live subscription.
    pub fn topic_count(&self) -> usize {
        self.subs.lock().unwrap().len()
    }
}

#[async_trait]
impl Signal for MemorySignal {
    async fn publish(&self, topic: &str, payload: Vec<u8>) -> Result<(), SignalError> {
        let mut subs = self.subs.lock().unwrap();
        if let Some(list) = subs.get_mut(topic) {
            // Drop closed receivers; a full receiver just misses the message.
            list.retain(|tx| match tx.try_send(payload.clone()) {
                Ok(()) => true,
                Err(mpsc::error::TrySendError::Full(_)) => true,
                Err(mpsc::error::TrySendError::Closed(_)) => false,
            });
            if list.is_empty() {
                subs.remove(topic);
            }
        }
        Ok(())
    }

    async fn subscribe(&self, topic: &str) -> Result<Subscription, SignalError> {
        let (tx, rx) = mpsc::channel(64);
        self.subs
            .lock()
            .unwrap()
            .entry(topic.to_string())
            .or_default()
            .push(tx);
        let weak: Weak<Mutex<Subs>> = Arc::downgrade(&self.subs);
        let topic = topic.to_string();
        Ok(Subscription::new(rx, move || {
            if let Some(subs) = weak.upgrade() {
                prune_topic(&mut subs.lock().unwrap(), &topic);
            }
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::time::timeout;

    #[tokio::test]
    async fn memory_pubsub_delivers() {
        let s = MemorySignal::new();
        let mut rx = s.subscribe("t").await.unwrap();
        s.publish("t", b"hello".to_vec()).await.unwrap();
        let got = timeout(Duration::from_secs(1), rx.recv()).await.unwrap().unwrap();
        assert_eq!(got, b"hello");
    }

    #[tokio::test]
    async fn memory_ignores_before_subscribe() {
        let s = MemorySignal::new();
        s.publish("t", b"early".to_vec()).await.unwrap();
        let mut rx = s.subscribe("t").await.unwrap();
        assert!(timeout(Duration::from_millis(100), rx.recv()).await.is_err());
        s.publish("t", b"late".to_vec()).await.unwrap();
        assert_eq!(rx.recv().await.unwrap(), b"late");
    }

    #[tokio::test]
    async fn memory_topics_isolated() {
        let s = MemorySignal::new();
        let mut a = s.subscribe("a").await.unwrap();
        let mut b = s.subscribe("b").await.unwrap();
        s.publish("a", b"x".to_vec()).await.unwrap();
        assert_eq!(a.recv().await.unwrap(), b"x");
        assert!(timeout(Duration::from_millis(100), b.recv()).await.is_err());
    }

    #[tokio::test]
    async fn memory_unsubscribes_when_last_receiver_drops() {
        let s = MemorySignal::new();
        let a = s.subscribe("t").await.unwrap();
        let mut b = s.subscribe("t").await.unwrap();
        assert_eq!(s.topic_count(), 1);
        drop(a);
        assert_eq!(s.topic_count(), 1, "one receiver is still alive");
        s.publish("t", b"x".to_vec()).await.unwrap();
        assert_eq!(b.recv().await.unwrap(), b"x");
        drop(b);
        assert_eq!(s.topic_count(), 0);
    }

    #[tokio::test]
    #[ignore]
    async fn mqtt_live_roundtrip() {
        let brokers = default_brokers();
        let a = MqttSignal::connect(&brokers).await.unwrap();
        let b = MqttSignal::connect(&brokers).await.unwrap();
        assert!(a.connected_brokers() >= 1);
        let topic = format!("remote-test/{:016x}", rand::random::<u64>());
        let mut rx = b.subscribe(&topic).await.unwrap();
        let r = timeout(Duration::from_secs(10), async {
            a.publish(&topic, b"ping".to_vec()).await.unwrap();
            rx.recv().await
        })
        .await
        .expect("timeout")
        .expect("closed");
        assert_eq!(r, b"ping");
        // Sent over every connected broker, delivered once.
        assert!(timeout(Duration::from_secs(2), rx.recv()).await.is_err(), "duplicate");
        assert_eq!(b.topic_count(), 1);
        drop(rx);
        assert_eq!(b.topic_count(), 0);
    }

    #[tokio::test]
    #[ignore]
    async fn mqtt_live_wss_roundtrip() {
        let brokers: Vec<_> = default_brokers()
            .into_iter()
            .filter(|b| matches!(b, BrokerAddr::Wss { .. }))
            .collect();
        let a = MqttSignal::connect(&brokers).await.unwrap();
        let b = MqttSignal::connect(&brokers).await.unwrap();
        let topic = format!("remote-test/{:016x}", rand::random::<u64>());
        let r = timeout(Duration::from_secs(10), async {
            let mut rx = b.subscribe(&topic).await.unwrap();
            a.publish(&topic, b"ping".to_vec()).await.unwrap();
            rx.recv().await
        })
        .await
        .expect("timeout")
        .expect("closed");
        assert_eq!(r, b"ping");
    }

    /// Many concurrent subscribes (> request-channel capacity) must not deadlock.
    /// Public brokers throttle/refuse some subscriptions, so only liveness and
    /// "something delivered" are asserted, not every message.
    #[tokio::test]
    #[ignore]
    async fn mqtt_live_many_topics() {
        let brokers = default_brokers();
        let a = MqttSignal::connect(&brokers).await.unwrap();
        let b = MqttSignal::connect(&brokers).await.unwrap();
        let base = format!("remote-test/{:016x}", rand::random::<u64>());
        timeout(Duration::from_secs(30), async {
            let mut handles = Vec::new();
            for i in 0..150u8 {
                let b = b.clone();
                let t = format!("{base}/{i}");
                handles.push(tokio::spawn(async move { b.subscribe(&t).await.unwrap() }));
            }
            let mut rxs = Vec::new();
            for h in handles {
                rxs.push(h.await.unwrap());
            }
            for i in 0..150u8 {
                a.publish(&format!("{base}/{i}"), vec![i]).await.unwrap();
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
            let mut got = 0;
            for (i, rx) in rxs.iter_mut().enumerate() {
                if let Ok(v) = rx.try_recv() {
                    assert_eq!(v, vec![i as u8]);
                    got += 1;
                }
            }
            assert!(got >= 1, "nothing delivered");
        })
        .await
        .expect("timeout (deadlock?)");
    }
}
