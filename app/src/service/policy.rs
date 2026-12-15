//! Pure decisions of the service: when to start, stop and restart the agent.
//! Time comes in as arguments so every rule is unit-tested.
use std::time::{Duration, Instant};

pub const NO_SESSION: u32 = 0xFFFF_FFFF;

/// `WTSGetActiveConsoleSessionId`'s value: [`NO_SESSION`] while no session is
/// attached to the console (e.g. during a session switch).
pub fn console_session(raw: u32) -> Option<u32> {
    (raw != NO_SESSION).then_some(raw)
}

/// Restart delays after the agent ended on its own (or failed to start).
const STEPS: [u64; 6] = [1, 2, 4, 8, 16, 30];
/// A run at least this long counts as healthy: the next delay starts over.
const HEALTHY_RUN: Duration = Duration::from_secs(60);

/// 1, 2, 4, 8, 16, 30, 30… seconds; back to 1 after a run of 60 s or more.
#[derive(Debug, Default)]
pub struct Backoff {
    step: usize,
}

impl Backoff {
    pub fn new() -> Backoff {
        Backoff::default()
    }

    /// Delay before the next start, given how long the last run lasted.
    pub fn next(&mut self, ran_for: Duration) -> Duration {
        if ran_for >= HEALTHY_RUN {
            self.step = 0;
        }
        let secs = STEPS[self.step.min(STEPS.len() - 1)];
        self.step = (self.step + 1).min(STEPS.len());
        Duration::from_secs(secs)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cmd {
    Start(u32),
    Stop,
    None,
}

/// Keeps at most one agent, in the console session.
///
/// Contract with the caller: after `Cmd::Start(s)` it calls `on_started(s, now)`
/// if the process was created, or `on_exited(now)` if creating it failed (that
/// counts as a crash: backoff applies). After `Cmd::Stop` it stops the agent and
/// calls `on_exited`.
#[derive(Debug, Default)]
pub struct Supervisor {
    /// Session and start time of the running agent.
    running: Option<(u32, Instant)>,
    /// A `Stop` was issued and its `on_exited` has not come yet.
    stopping: bool,
    /// While idle: earliest next start (`None` = right away).
    due: Option<Instant>,
    /// The service is stopping: nothing is started again.
    quit: bool,
    backoff: Backoff,
}

impl Supervisor {
    pub fn new() -> Supervisor {
        Supervisor {
            backoff: Backoff::new(),
            ..Supervisor::default()
        }
    }

    /// A session change notification or the periodic check. An agent in a
    /// session that is no longer the console is stopped (the restart in the new
    /// session follows its `on_exited`, without delay). No console session: a
    /// running agent is left alone. Idle: same as [`Supervisor::on_tick`].
    pub fn on_console(&mut self, console: Option<u32>, now: Instant) -> Cmd {
        if self.quit || self.stopping {
            return Cmd::None;
        }
        match (self.running, console) {
            (Some((s, _)), Some(c)) if s != c => {
                self.stopping = true;
                Cmd::Stop
            }
            (Some(_), _) => Cmd::None,
            (None, _) => self.on_tick(console, now),
        }
    }

    pub fn on_started(&mut self, session: u32, now: Instant) {
        self.running = Some((session, now));
        self.due = None;
    }

    /// The agent process ended (or could not be started). Stopped on purpose
    /// (session switch): restart right away. Otherwise: restart after the backoff.
    pub fn on_exited(&mut self, now: Instant) {
        let ran_for = self
            .running
            .take()
            .map(|(_, since)| now.saturating_duration_since(since))
            .unwrap_or(Duration::ZERO);
        if std::mem::take(&mut self.stopping) {
            self.due = None;
        } else {
            self.due = Some(now + self.backoff.next(ran_for));
        }
    }

    /// Starts an agent in the console session once the restart time has come.
    pub fn on_tick(&mut self, console: Option<u32>, now: Instant) -> Cmd {
        if self.quit || self.stopping || self.running.is_some() {
            return Cmd::None;
        }
        match console {
            Some(c) if self.due.is_none_or(|due| now >= due) => Cmd::Start(c),
            _ => Cmd::None,
        }
    }

    /// The service is stopping: stop a running agent; nothing starts afterwards.
    pub fn on_stop_requested(&mut self) -> Cmd {
        self.quit = true;
        if self.running.is_some() && !self.stopping {
            self.stopping = true;
            Cmd::Stop
        } else {
            Cmd::None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::OnceLock;

    fn t0() -> Instant {
        static T0: OnceLock<Instant> = OnceLock::new();
        *T0.get_or_init(Instant::now)
    }
    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn no_active_console_session() {
        assert_eq!(console_session(0xFFFF_FFFF), None);
        assert_eq!(console_session(1), Some(1));
    }

    #[test]
    fn backoff_grows_and_caps() {
        let mut b = Backoff::new();
        let s = Duration::from_secs(1);
        let got: Vec<u64> = (0..7).map(|_| b.next(s).as_secs()).collect();
        assert_eq!(got, [1, 2, 4, 8, 16, 30, 30]);
    }

    #[test]
    fn backoff_resets_after_a_long_run() {
        let mut b = Backoff::new();
        b.next(Duration::ZERO);
        b.next(Duration::ZERO);
        assert_eq!(b.next(Duration::from_secs(61)).as_secs(), 1);
    }

    #[test]
    fn starts_in_console_session_at_boot() {
        let mut s = Supervisor::new();
        assert_eq!(s.on_tick(Some(1), t0()), Cmd::Start(1));
    }

    #[test]
    fn session_switch_stops_then_starts_new() {
        let mut s = Supervisor::new();
        s.on_started(1, t0());
        assert_eq!(s.on_console(Some(2), t0()), Cmd::Stop);
        s.on_exited(t0());
        assert_eq!(s.on_tick(Some(2), t0()), Cmd::Start(2)); // a switch restarts without waiting
    }

    #[test]
    fn crash_restarts_with_backoff() {
        let mut s = Supervisor::new();
        s.on_started(1, t0());
        s.on_exited(t0() + ms(500));
        assert_eq!(s.on_tick(Some(1), t0() + ms(900)), Cmd::None);
        assert_eq!(s.on_tick(Some(1), t0() + ms(1600)), Cmd::Start(1));
    }

    #[test]
    fn no_console_session_waits() {
        let mut s = Supervisor::new();
        assert_eq!(s.on_tick(None, t0()), Cmd::None);
        assert_eq!(s.on_console(None, t0()), Cmd::None);
    }

    #[test]
    fn same_session_change_is_ignored() {
        let mut s = Supervisor::new();
        s.on_started(1, t0());
        assert_eq!(s.on_console(Some(1), t0()), Cmd::None);
    }

    #[test]
    fn nothing_starts_after_stop_requested() {
        let mut s = Supervisor::new();
        s.on_started(1, t0());
        assert_eq!(s.on_stop_requested(), Cmd::Stop);
        s.on_exited(t0());
        assert_eq!(
            s.on_tick(Some(1), t0() + Duration::from_secs(60)),
            Cmd::None
        );
    }

    #[test]
    fn failed_start_backs_off() {
        let mut s = Supervisor::new();
        assert_eq!(s.on_tick(Some(1), t0()), Cmd::Start(1));
        s.on_exited(t0()); // CreateProcessAsUserW failed
        assert_eq!(s.on_tick(Some(1), t0() + ms(500)), Cmd::None);
        assert_eq!(s.on_tick(Some(1), t0() + ms(1000)), Cmd::Start(1));
        s.on_exited(t0() + ms(1000));
        assert_eq!(s.on_tick(Some(1), t0() + ms(2900)), Cmd::None);
        assert_eq!(s.on_tick(Some(1), t0() + ms(3000)), Cmd::Start(1));
    }

    #[test]
    fn running_agent_stays_while_no_console_session() {
        let mut s = Supervisor::new();
        s.on_started(1, t0());
        assert_eq!(s.on_console(None, t0()), Cmd::None);
        assert_eq!(s.on_tick(None, t0()), Cmd::None);
        assert_eq!(s.on_console(Some(1), t0()), Cmd::None);
    }

    #[test]
    fn one_stop_per_switch() {
        let mut s = Supervisor::new();
        s.on_started(1, t0());
        assert_eq!(s.on_console(Some(2), t0()), Cmd::Stop);
        assert_eq!(s.on_console(Some(3), t0()), Cmd::None);
        assert_eq!(s.on_tick(Some(3), t0()), Cmd::None);
        s.on_exited(t0());
        assert_eq!(s.on_console(Some(3), t0()), Cmd::Start(3));
    }

    #[test]
    fn healthy_run_restarts_after_one_second() {
        let mut s = Supervisor::new();
        for i in 0..4 {
            s.on_started(1, t0());
            s.on_exited(t0() + ms(100 * i));
        }
        s.on_started(1, t0());
        s.on_exited(t0() + Duration::from_secs(120));
        let at = t0() + Duration::from_secs(120);
        assert_eq!(s.on_tick(Some(1), at + ms(999)), Cmd::None);
        assert_eq!(s.on_tick(Some(1), at + ms(1000)), Cmd::Start(1));
    }

    #[test]
    fn stop_requested_while_idle_or_switching() {
        let mut s = Supervisor::new();
        assert_eq!(s.on_stop_requested(), Cmd::None);
        assert_eq!(s.on_tick(Some(1), t0()), Cmd::None);
        assert_eq!(s.on_console(Some(1), t0()), Cmd::None);

        let mut s = Supervisor::new();
        s.on_started(1, t0());
        assert_eq!(s.on_console(Some(2), t0()), Cmd::Stop);
        assert_eq!(s.on_stop_requested(), Cmd::None); // the stop is already under way
        s.on_exited(t0());
        assert_eq!(s.on_tick(Some(2), t0()), Cmd::None);
    }
}
