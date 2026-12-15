//! One logical [`Signal`] over several independent ones (one per broker): publishes
//! go to all of them, every topic is subscribed on all of them, and a payload that
//! arrives through more than one is delivered once (per topic, within
//! [`DEDUP_WINDOW`]). Two clients therefore meet as long as they share at least one
//! working broker, whichever broker each reached first.
use crate::{Signal, SignalError, Subscription};
use std::collections::hash_map::RandomState;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::BuildHasher;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

/// A payload seen on a topic within this window is a duplicate.
pub(crate) const DEDUP_WINDOW: Duration = Duration::from_secs(60);
/// Per-topic bound of remembered payload hashes (oldest forgotten first).
pub(crate) const DEDUP_CAP: usize = 256;

/// Recently delivered payload hashes of one topic.
struct Dedup {
    hasher: RandomState,
    order: VecDeque<(u64, Instant)>,
    seen: HashSet<u64>,
}

impl Dedup {
    fn new() -> Dedup {
        Dedup {
            hasher: RandomState::new(),
            order: VecDeque::new(),
            seen: HashSet::new(),
        }
    }

    /// `true` the first time `payload` is seen within the window.
    fn first(&mut self, payload: &[u8], now: Instant) -> bool {
        while let Some(&(h, t)) = self.order.front() {
            if now.duration_since(t) < DEDUP_WINDOW && self.order.len() < DEDUP_CAP {
                break;
            }
            self.order.pop_front();
            self.seen.remove(&h);
        }
        let h = self.hasher.hash_one(payload);
        if !self.seen.insert(h) {
            return false;
        }
        self.order.push_back((h, now));
        true
    }
}

struct Topic {
    /// Distinguishes a re-created entry from the one a subscribe started with.
    generation: u64,
    senders: Vec<mpsc::Sender<Vec<u8>>>,
    dedup: Dedup,
    /// One task per child subscription; aborting it drops (= releases) that child
    /// subscription.
    forwarders: Vec<JoinHandle<()>>,
}

impl Drop for Topic {
    fn drop(&mut self) {
        for f in &self.forwarders {
            f.abort();
        }
    }
}

type Topics = Arc<Mutex<HashMap<String, Topic>>>;

pub(crate) struct FanOut {
    children: Vec<Arc<dyn Signal>>,
    topics: Topics,
    next_generation: Mutex<u64>,
}

impl FanOut {
    pub(crate) fn new(children: Vec<Arc<dyn Signal>>) -> FanOut {
        FanOut {
            children,
            topics: Arc::new(Mutex::new(HashMap::new())),
            next_generation: Mutex::new(0),
        }
    }

    /// Topics with a live subscription.
    pub(crate) fn topic_count(&self) -> usize {
        self.topics.lock().unwrap().len()
    }

    fn local_subscription(&self, topic: &str, rx: mpsc::Receiver<Vec<u8>>) -> Subscription {
        let weak: Weak<Mutex<HashMap<String, Topic>>> = Arc::downgrade(&self.topics);
        let topic = topic.to_string();
        Subscription::new(rx, move || {
            let Some(topics) = weak.upgrade() else { return };
            let removed = {
                let mut map = topics.lock().unwrap();
                let empty = map.get_mut(&topic).is_some_and(|t| {
                    t.senders.retain(|s| !s.is_closed());
                    t.senders.is_empty()
                });
                if empty {
                    map.remove(&topic)
                } else {
                    None
                }
            };
            drop(removed); // aborts the forwarders outside the lock
        })
    }

    pub(crate) async fn publish(&self, topic: &str, payload: Vec<u8>) -> Result<(), SignalError> {
        // Concurrently; the first success answers, the rest finish in the background
        // (a slow broker must not delay signaling over the others).
        let (tx, mut rx) = mpsc::channel(self.children.len().max(1));
        for c in &self.children {
            let (c, topic, payload, tx) =
                (c.clone(), topic.to_string(), payload.clone(), tx.clone());
            tokio::spawn(async move {
                let _ = tx.send(c.publish(&topic, payload).await).await;
            });
        }
        drop(tx);
        let mut last = SignalError::Closed;
        while let Some(r) = rx.recv().await {
            match r {
                Ok(()) => return Ok(()),
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    /// Returns once every child has subscribed (each child bounds its own wait;
    /// a disconnected child records the topic and subscribes when it connects).
    pub(crate) async fn subscribe(&self, topic: &str) -> Result<Subscription, SignalError> {
        let (tx, rx) = mpsc::channel(64);
        let generation = {
            let mut map = self.topics.lock().unwrap();
            if let Some(t) = map.get_mut(topic) {
                // Child subscriptions already exist (or are being made).
                t.senders.push(tx);
                return Ok(self.local_subscription(topic, rx));
            }
            let generation = {
                let mut g = self.next_generation.lock().unwrap();
                *g += 1;
                *g
            };
            map.insert(
                topic.to_string(),
                Topic {
                    generation,
                    senders: vec![tx],
                    dedup: Dedup::new(),
                    forwarders: Vec::new(),
                },
            );
            generation
        };
        let sub = self.local_subscription(topic, rx);

        let mut set = tokio::task::JoinSet::new();
        for c in &self.children {
            let (c, t) = (c.clone(), topic.to_string());
            set.spawn(async move { c.subscribe(&t).await });
        }
        let mut forwarders = Vec::new();
        let mut last_err = None;
        while let Some(r) = set.join_next().await {
            match r {
                Ok(Ok(child)) => forwarders.push(tokio::spawn(forward(
                    Arc::downgrade(&self.topics),
                    topic.to_string(),
                    child,
                ))),
                Ok(Err(e)) => last_err = Some(e),
                Err(e) => last_err = Some(SignalError::Other(e.to_string())),
            }
        }
        if forwarders.is_empty() {
            if let Some(e) = last_err {
                drop(sub);
                return Err(e);
            }
        }
        let mut map = self.topics.lock().unwrap();
        match map.get_mut(topic) {
            Some(t) if t.generation == generation => t.forwarders.extend(forwarders),
            // Every receiver was dropped meanwhile: release the child subscriptions.
            _ => forwarders.iter().for_each(JoinHandle::abort),
        }
        drop(map);
        Ok(sub)
    }
}

/// Moves one child subscription's messages to the topic's receivers, once each.
async fn forward(
    topics: Weak<Mutex<HashMap<String, Topic>>>,
    topic: String,
    mut child: Subscription,
) {
    while let Some(payload) = child.recv().await {
        let Some(topics) = topics.upgrade() else {
            return;
        };
        let mut map = topics.lock().unwrap();
        let Some(t) = map.get_mut(&topic) else { return };
        if !t.dedup.first(&payload, Instant::now()) {
            continue;
        }
        t.senders.retain(|tx| match tx.try_send(payload.clone()) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(_)) => true,
            Err(mpsc::error::TrySendError::Closed(_)) => false,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MemorySignal;
    use tokio::time::timeout;

    fn fan(children: &[&Arc<MemorySignal>]) -> FanOut {
        FanOut::new(
            children
                .iter()
                .map(|c| (*c).clone() as Arc<dyn Signal>)
                .collect(),
        )
    }

    async fn next(sub: &mut Subscription) -> Vec<u8> {
        timeout(Duration::from_secs(1), sub.recv())
            .await
            .expect("timeout")
            .expect("closed")
    }

    async fn quiet(sub: &mut Subscription) -> bool {
        timeout(Duration::from_millis(150), sub.recv())
            .await
            .is_err()
    }

    /// Two clients that reached different brokers first (and one that reached only
    /// one broker) still exchange messages through the broker they share.
    #[tokio::test]
    async fn clients_with_different_primary_brokers_meet() {
        let (a, b) = (MemorySignal::new(), MemorySignal::new());
        let only_a = fan(&[&a]); // B unreachable for this client
        let b_first = fan(&[&b, &a]);
        let mut rx = b_first.subscribe("t").await.unwrap();
        only_a.publish("t", b"hello".to_vec()).await.unwrap();
        let got = timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got, b"hello");

        let mut rx2 = only_a.subscribe("u").await.unwrap();
        b_first.publish("u", b"back".to_vec()).await.unwrap();
        let got = timeout(Duration::from_secs(1), rx2.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got, b"back");
    }

    #[tokio::test]
    async fn duplicates_via_two_brokers_arrive_once() {
        let (a, b) = (MemorySignal::new(), MemorySignal::new());
        let sender = fan(&[&a, &b]);
        let receiver = fan(&[&b, &a]);
        let mut rx = receiver.subscribe("t").await.unwrap();
        sender.publish("t", b"one".to_vec()).await.unwrap();
        // The publish fans out concurrently; let both copies land.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(next(&mut rx).await, b"one");
        assert!(quiet(&mut rx).await, "duplicate delivered");
        sender.publish("t", b"two".to_vec()).await.unwrap();
        assert_eq!(next(&mut rx).await, b"two");
        assert!(quiet(&mut rx).await, "duplicate delivered");
    }

    #[tokio::test]
    async fn dropping_the_last_receiver_unsubscribes_every_broker() {
        let (a, b) = (MemorySignal::new(), MemorySignal::new());
        let f = fan(&[&a, &b]);
        let r1 = f.subscribe("t").await.unwrap();
        let r2 = f.subscribe("t").await.unwrap();
        assert_eq!(
            (a.topic_count(), b.topic_count(), f.topic_count()),
            (1, 1, 1)
        );
        drop(r1);
        assert_eq!(f.topic_count(), 1);
        drop(r2);
        assert_eq!(f.topic_count(), 0);
        // Aborted forwarders drop their child subscriptions on the next runtime turn.
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!((a.topic_count(), b.topic_count()), (0, 0));
    }

    #[test]
    fn dedup_window_and_cap() {
        let mut d = Dedup::new();
        let t0 = Instant::now();
        assert!(d.first(b"x", t0));
        assert!(!d.first(b"x", t0 + Duration::from_secs(1)));
        assert!(d.first(b"x", t0 + DEDUP_WINDOW + Duration::from_secs(1)));
        for i in 0..(DEDUP_CAP as u32 * 2) {
            d.first(&i.to_le_bytes(), t0 + DEDUP_WINDOW * 2);
        }
        assert!(d.seen.len() <= DEDUP_CAP && d.order.len() <= DEDUP_CAP);
    }
}
