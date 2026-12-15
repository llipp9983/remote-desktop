//! Host sessions running on this PC (someone controls it): admission limits and
//! revocation. Shared by the network task (admits / finishes sessions) and the UI
//! (banner, [끊기], removing a trusted device).
use pairing::Store;
use proto::ByeReason;
use session::HostStop;
use std::sync::Mutex;
use uuid::Uuid;

/// At most this many viewers control this PC at once.
pub const MAX_HOST_SESSIONS: usize = 2;

/// Someone is controlling this PC.
pub struct HostSessionInfo {
    pub id: u64,
    pub peer_id: Uuid,
    pub name: String,
    pub stop: HostStop,
}

#[derive(Debug)]
pub enum Admit {
    /// Run it with this id and stop handle.
    Accepted { id: u64, stop: HostStop },
    /// Already [`MAX_HOST_SESSIONS`] other viewers.
    Full,
    /// The app is exiting.
    Closed,
}

#[derive(Default)]
pub struct HostRegistry {
    sessions: Vec<HostSessionInfo>,
    next_id: u64,
    closed: bool,
}

impl HostRegistry {
    /// A new connection from `peer_id`. One session per viewer device: an older one
    /// from the same device is stopped and replaced. Sessions already stopping do
    /// not count against the limit.
    pub fn admit(&mut self, peer_id: Uuid, name: &str) -> Admit {
        if self.closed {
            return Admit::Closed;
        }
        let others = self
            .sessions
            .iter()
            .filter(|s| s.peer_id != peer_id && !s.stop.is_cancelled())
            .count();
        if others >= MAX_HOST_SESSIONS {
            return Admit::Full;
        }
        for s in self.sessions.iter().filter(|s| s.peer_id == peer_id) {
            s.stop.cancel(); // the same device reconnected: the old session is stale
        }
        self.next_id += 1;
        let stop = HostStop::new();
        self.sessions.push(HostSessionInfo {
            id: self.next_id,
            peer_id,
            name: name.to_string(),
            stop: stop.clone(),
        });
        Admit::Accepted {
            id: self.next_id,
            stop,
        }
    }

    /// The session ended (however).
    pub fn finish(&mut self, id: u64) {
        self.sessions.retain(|s| s.id != id);
    }

    /// Ends every session of `peer_id` with `Bye{NotTrusted}`; returns how many.
    pub fn revoke(&mut self, peer_id: &Uuid) -> usize {
        let mine: Vec<&HostSessionInfo> = self
            .sessions
            .iter()
            .filter(|s| &s.peer_id == peer_id)
            .collect();
        for s in &mine {
            s.stop.cancel_with(ByeReason::NotTrusted);
        }
        mine.len()
    }

    /// [끊기] in the banner.
    pub fn stop(&mut self, id: u64) {
        if let Some(s) = self.sessions.iter().find(|s| s.id == id) {
            s.stop.cancel();
        }
    }

    /// App exit: stop everything and admit nothing new.
    pub fn close(&mut self) {
        self.closed = true;
        for s in &self.sessions {
            s.stop.cancel();
        }
    }

    pub fn is_empty(&self) -> bool {
        self.sessions.is_empty()
    }

    /// (id, name) of every session, for the banner.
    pub fn list(&self) -> Vec<(u64, String)> {
        self.sessions
            .iter()
            .map(|s| (s.id, s.name.clone()))
            .collect()
    }
}

/// Removes a trusted device: it can no longer connect, and its live sessions end
/// at once (the viewer is told its registration was removed).
pub fn remove_trusted(
    store: &Mutex<Store>,
    hosts: &Mutex<HostRegistry>,
    id: &Uuid,
) -> Result<usize, String> {
    let r = store
        .lock()
        .unwrap()
        .remove_trusted(id)
        .map_err(|e| e.to_string());
    let n = hosts.lock().unwrap().revoke(id);
    r.map(|()| n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pairing::TrustedDevice;

    fn accepted(a: Admit) -> (u64, HostStop) {
        match a {
            Admit::Accepted { id, stop } => (id, stop),
            other => panic!("expected Accepted, got {other:?}"),
        }
    }

    #[test]
    fn removing_a_trusted_device_cancels_its_active_session() {
        let dir = std::env::temp_dir().join(format!("remote-hosts-{}", Uuid::new_v4()));
        let mut s = Store::open(&dir).unwrap();
        let dev = TrustedDevice {
            device_id: Uuid::new_v4(),
            name: "노트북".into(),
            fingerprint: [1; 32],
            pair_secret: [2; 32],
        };
        s.add_trusted(dev.clone()).unwrap();
        let store = Mutex::new(s);
        let hosts = Mutex::new(HostRegistry::default());
        let (_, theirs) = accepted(hosts.lock().unwrap().admit(dev.device_id, "노트북"));
        let (_, other) = accepted(hosts.lock().unwrap().admit(Uuid::new_v4(), "다른 PC"));

        assert_eq!(remove_trusted(&store, &hosts, &dev.device_id), Ok(1));
        assert!(theirs.is_cancelled());
        assert_eq!(theirs.reason(), Some(ByeReason::NotTrusted));
        assert!(!other.is_cancelled(), "other devices keep their sessions");
        assert!(store.lock().unwrap().find_trusted(&dev.device_id).is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn same_device_replaces_its_old_session() {
        let mut h = HostRegistry::default();
        let dev = Uuid::new_v4();
        let (id1, old) = accepted(h.admit(dev, "a"));
        let (id2, new) = accepted(h.admit(dev, "a"));
        assert_ne!(id1, id2);
        assert!(old.is_cancelled() && !new.is_cancelled());
        assert_eq!(old.reason(), Some(ByeReason::User));
    }

    #[test]
    fn at_most_two_viewers_at_once() {
        let mut h = HostRegistry::default();
        let (id1, _) = accepted(h.admit(Uuid::new_v4(), "a"));
        accepted(h.admit(Uuid::new_v4(), "b"));
        assert!(matches!(h.admit(Uuid::new_v4(), "c"), Admit::Full));
        // A stopping session no longer counts; a finished one is gone.
        h.stop(id1);
        accepted(h.admit(Uuid::new_v4(), "d"));
        h.finish(id1);
        assert_eq!(h.list().len(), 2);
        h.close();
        assert!(matches!(h.admit(Uuid::new_v4(), "e"), Admit::Closed));
    }
}
