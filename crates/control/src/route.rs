//! Who gets an approval prompt, and the approval state machine. Pure.

use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClientInfo {
    pub id: u64,
    pub session: u32,
}

/// Only the clients in the console session (the person in front of the PC). None
/// there, or no console session: nobody, so the approval is denied at once.
pub fn approval_targets(clients: &[ClientInfo], console: Option<u32>) -> Vec<u64> {
    let Some(con) = console else {
        return Vec::new();
    };
    clients.iter().filter(|c| c.session == con).map(|c| c.id).collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub approval: u64,
    pub allow: bool,
    /// Other targets that must be sent `ApprovalClosed`.
    pub close_for: Vec<u64>,
}

#[derive(Debug, Default)]
pub struct Approvals {
    next: u64,
    pending: HashMap<u64, Vec<u64>>,
}

impl Approvals {
    pub fn new() -> Self {
        Self::default()
    }

    /// `None` when there is nobody to ask (deny at once).
    pub fn open(&mut self, targets: Vec<u64>) -> Option<u64> {
        if targets.is_empty() {
            return None;
        }
        self.next += 1;
        let id = self.next;
        self.pending.insert(id, targets);
        Some(id)
    }

    /// The first answer from a target wins; others (late, unknown) are ignored.
    pub fn answer(&mut self, approval: u64, from: u64, allow: bool) -> Option<Resolved> {
        if !self.pending.get(&approval)?.contains(&from) {
            return None;
        }
        let targets = self.pending.remove(&approval)?;
        let close_for = targets.into_iter().filter(|&t| t != from).collect();
        Some(Resolved { approval, allow, close_for })
    }

    /// Drops the client from every approval; approvals left with no target are denied.
    pub fn client_gone(&mut self, client: u64) -> Vec<Resolved> {
        let mut done = Vec::new();
        for (&id, targets) in self.pending.iter_mut() {
            targets.retain(|&t| t != client);
            if targets.is_empty() {
                done.push(id);
            }
        }
        done.sort_unstable();
        for id in &done {
            self.pending.remove(id);
        }
        done.into_iter().map(|approval| Resolved { approval, allow: false, close_for: Vec::new() }).collect()
    }

    /// Timeout: denied, closed for every target.
    pub fn cancel(&mut self, approval: u64) -> Option<Resolved> {
        let close_for = self.pending.remove(&approval)?;
        Some(Resolved { approval, allow: false, close_for })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_console_clients_are_asked() {
        let c = [
            ClientInfo { id: 1, session: 1 },
            ClientInfo { id: 2, session: 2 },
            ClientInfo { id: 3, session: 2 },
        ];
        assert_eq!(approval_targets(&c, Some(2)), vec![2, 3]);
        // No client on the console, or no console session: nobody (deny at once).
        assert!(approval_targets(&c, Some(5)).is_empty());
        assert!(approval_targets(&c, None).is_empty());
        assert!(approval_targets(&[], Some(1)).is_empty());
    }

    #[test]
    fn no_targets_means_no_approval() {
        assert_eq!(Approvals::new().open(vec![]), None);
    }

    #[test]
    fn first_answer_wins_and_closes_others() {
        let mut a = Approvals::new();
        let id = a.open(vec![2, 3]).unwrap();
        let r = a.answer(id, 3, true).unwrap();
        assert_eq!((r.allow, r.close_for), (true, vec![2]));
        assert!(a.answer(id, 2, false).is_none());
    }

    #[test]
    fn answer_from_non_target_is_ignored() {
        let mut a = Approvals::new();
        let id = a.open(vec![2]).unwrap();
        assert!(a.answer(id, 9, true).is_none());
        let r = a.answer(id, 2, false).unwrap();
        assert!(!r.allow);
        assert!(r.close_for.is_empty());
    }

    #[test]
    fn all_targets_gone_denies() {
        let mut a = Approvals::new();
        let id = a.open(vec![2, 3]).unwrap();
        assert!(a.client_gone(2).is_empty());
        let r = a.client_gone(3);
        assert_eq!(r.len(), 1);
        assert_eq!((r[0].approval, r[0].allow), (id, false));
    }

    #[test]
    fn cancel_closes_for_every_target() {
        let mut a = Approvals::new();
        let id = a.open(vec![2, 3]).unwrap();
        assert_eq!(a.cancel(id), Some(Resolved { approval: id, allow: false, close_for: vec![2, 3] }));
        assert_eq!(a.cancel(id), None);
    }
}
