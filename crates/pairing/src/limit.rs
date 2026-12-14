use crate::seal::PairError;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

pub struct RateLimiter {
    max: u32,
    per: Duration,
    failures: VecDeque<Instant>,
}

impl RateLimiter {
    pub fn new(max: u32, per: Duration) -> Self {
        RateLimiter { max, per, failures: VecDeque::new() }
    }

    fn prune(&mut self, now: Instant) {
        while let Some(&t) = self.failures.front() {
            if now.saturating_duration_since(t) >= self.per {
                self.failures.pop_front();
            } else {
                break;
            }
        }
    }

    pub fn check(&mut self, now: Instant) -> Result<(), PairError> {
        self.prune(now);
        if self.failures.len() as u32 >= self.max {
            Err(PairError::RateLimited)
        } else {
            Ok(())
        }
    }

    pub fn record_failure(&mut self, now: Instant) {
        self.failures.push_back(now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rate_limiter_blocks_sixth_failure_in_a_minute() {
        let mut l = RateLimiter::new(5, Duration::from_secs(60));
        let t = Instant::now();
        for _ in 0..5 {
            l.check(t).unwrap();
            l.record_failure(t);
        }
        assert_eq!(l.check(t).unwrap_err(), PairError::RateLimited);
        assert!(l.check(t + Duration::from_secs(61)).is_ok());
    }
}
