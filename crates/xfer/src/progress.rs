//! Transfer progress shared with the UI, speed and byte counts for display.

use std::collections::VecDeque;
use std::sync::atomic::AtomicU64;
use std::time::{Duration, Instant};

/// Bytes done of bytes total; updated by the transfer, read by the UI.
#[derive(Debug, Default)]
pub struct Progress {
    pub done: AtomicU64,
    pub total: AtomicU64,
}

/// Window the speed is averaged over.
const WINDOW: Duration = Duration::from_secs(1);

/// Speed over the most recent second, from `(time, bytes done)` samples.
#[derive(Debug, Default)]
pub struct SpeedMeter {
    samples: VecDeque<(Instant, u64)>,
}

impl SpeedMeter {
    pub fn new() -> SpeedMeter {
        SpeedMeter::default()
    }

    /// Adds a sample; returns bytes per second over the last second (0 until
    /// two samples fall within it).
    pub fn sample(&mut self, now: Instant, done: u64) -> f64 {
        self.samples.push_back((now, done));
        while self.samples.front().is_some_and(|&(t, _)| now.saturating_duration_since(t) > WINDOW) {
            self.samples.pop_front();
        }
        let &(t0, d0) = self.samples.front().expect("just pushed");
        let secs = now.saturating_duration_since(t0).as_secs_f64();
        if secs <= 0.0 {
            return 0.0;
        }
        done.saturating_sub(d0) as f64 / secs
    }
}

/// `"512 B"`, `"1.5 KB"`, `"12.3 MB"`, `"1.2 GB"` (1024-based).
pub fn fmt_bytes(n: u64) -> String {
    const UNITS: [(&str, u64); 3] = [("GB", 1 << 30), ("MB", 1 << 20), ("KB", 1 << 10)];
    for (unit, size) in UNITS {
        if n >= size {
            return format!("{:.1} {unit}", n as f64 / size as f64);
        }
    }
    format!("{n} B")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speed_over_one_second_window() {
        let t0 = Instant::now();
        let mut m = SpeedMeter::new();
        assert_eq!(m.sample(t0, 0), 0.0);
        let half = m.sample(t0 + Duration::from_millis(500), 5_000_000);
        assert!((half - 10_000_000.0).abs() < 1.0, "{half}");
        let one = m.sample(t0 + Duration::from_secs(1), 10_000_000);
        assert!((one - 10_000_000.0).abs() < 1.0, "{one}");
        assert_eq!(m.sample(t0 + Duration::from_secs(3), 10_000_000), 0.0);
    }

    #[test]
    fn bytes_formatting() {
        assert_eq!(fmt_bytes(0), "0 B");
        assert_eq!(fmt_bytes(512), "512 B");
        assert_eq!(fmt_bytes(1023), "1023 B");
        assert_eq!(fmt_bytes(1536), "1.5 KB");
        assert_eq!(fmt_bytes(12_897_485), "12.3 MB");
        assert_eq!(fmt_bytes(1_288_490_189), "1.2 GB");
        assert_eq!(fmt_bytes(5 << 40), "5120.0 GB");
    }
}
