//! [`DesktopInjector`]: SendInput on a dedicated thread that follows the input
//! desktop.
//!
//! `SendInput` only reaches the desktop the calling thread is attached to, and a
//! thread can only change desktop while it owns no windows or hooks. So the
//! injector lives on its own window-less thread `"input-inject"`; before injecting
//! it re-checks the input desktop (at most every [`RECHECK`], or right after a
//! failed `SendInput`) and moves onto it with [`desktop::follow_input_desktop`].
//! Every event is forwarded and injected as soon as it arrives (no batching).

use crate::{Injector, Rect};
use proto::InputEvent;
use std::sync::mpsc::{channel, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Longest time between two input desktop checks while events flow.
pub const RECHECK: Duration = Duration::from_millis(50);

enum Cmd {
    Inject(InputEvent),
    ReleaseAll,
    SetMonitor(Rect),
    #[cfg(test)]
    TrackKey(u16, bool),
    #[cfg(test)]
    PressedCount(Sender<usize>),
}

/// An [`Injector`] owned by a dedicated thread that follows the input desktop
/// (Default <-> Winlogon). Calls return immediately; errors are logged by the
/// thread. Drop releases everything still held and joins the thread.
pub struct DesktopInjector {
    tx: Option<Sender<Cmd>>,
    thread: Option<JoinHandle<()>>,
    #[cfg(test)]
    exited: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

/// Runs `follow_input_desktop` when due; logs an error once until it works again.
struct Follower {
    last_check: Option<Instant>,
    retry_now: bool,
    error_logged: bool,
}

impl Follower {
    fn before_send(&mut self) {
        let due = self.retry_now || self.last_check.is_none_or(|t| t.elapsed() >= RECHECK);
        if !due {
            return;
        }
        self.last_check = Some(Instant::now());
        self.retry_now = false;
        match desktop::follow_input_desktop() {
            Ok(switched) => {
                if switched {
                    eprintln!("input: moved to the input desktop");
                }
                self.error_logged = false;
            }
            Err(e) => {
                if !self.error_logged {
                    eprintln!("input: cannot follow the input desktop: {e}");
                    self.error_logged = true;
                }
            }
        }
    }
}

impl DesktopInjector {
    pub fn new(monitor: Rect) -> DesktopInjector {
        let (tx, rx) = channel::<Cmd>();
        #[cfg(test)]
        let exited = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        #[cfg(test)]
        let exited_in_thread = exited.clone();
        let thread = std::thread::Builder::new()
            .name("input-inject".into())
            .spawn(move || {
                let mut inj = Injector::new(monitor);
                let mut follow = Follower {
                    last_check: None,
                    retry_now: false,
                    error_logged: false,
                };
                for cmd in rx {
                    match cmd {
                        Cmd::Inject(ev) => {
                            follow.before_send();
                            if let Err(e) = inj.inject(&ev) {
                                eprintln!("input: inject {ev:?}: {e}");
                                follow.retry_now = true;
                            }
                        }
                        Cmd::ReleaseAll => {
                            follow.before_send();
                            inj.release_all();
                        }
                        Cmd::SetMonitor(r) => inj.set_monitor(r),
                        #[cfg(test)]
                        Cmd::TrackKey(sc, ext) => inj.track_key_for_test(sc, ext),
                        #[cfg(test)]
                        Cmd::PressedCount(reply) => _ = reply.send(inj.pressed_count_for_test()),
                    }
                }
                // Channel closed: `Drop for Injector` releases anything still held.
                drop(inj);
                #[cfg(test)]
                exited_in_thread.store(true, std::sync::atomic::Ordering::SeqCst);
            })
            .expect("spawn input-inject thread");
        DesktopInjector {
            tx: Some(tx),
            thread: Some(thread),
            #[cfg(test)]
            exited,
        }
    }

    fn send(&self, cmd: Cmd) {
        if let Some(tx) = &self.tx {
            // Fails only if the thread is gone (it panicked); nothing to do then.
            _ = tx.send(cmd);
        }
    }

    pub fn inject(&self, ev: &InputEvent) {
        self.send(Cmd::Inject(ev.clone()));
    }

    /// Release every key and button injected and not released yet.
    pub fn release_all(&self) {
        self.send(Cmd::ReleaseAll);
    }

    pub fn set_monitor(&mut self, monitor: Rect) {
        self.send(Cmd::SetMonitor(monitor));
    }

    #[cfg(test)]
    fn track_key_for_test(&self, scancode: u16, extended: bool) {
        self.send(Cmd::TrackKey(scancode, extended));
    }

    #[cfg(test)]
    fn pressed_count_for_test(&self) -> usize {
        let (tx, rx) = channel();
        self.send(Cmd::PressedCount(tx));
        rx.recv().expect("inject thread answers")
    }

    #[cfg(test)]
    fn exited_flag_for_test(&self) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
        self.exited.clone()
    }
}

impl Drop for DesktopInjector {
    fn drop(&mut self) {
        self.release_all();
        self.tx = None;
        if let Some(t) = self.thread.take() {
            _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Rect;
    use proto::InputEvent;
    use std::time::{Duration, Instant};

    const SCREEN: Rect = Rect {
        x: 0,
        y: 0,
        w: 1920,
        h: 1080,
    };

    #[test]
    fn release_all_reaches_the_inject_thread() {
        let inj = DesktopInjector::new(SCREEN);
        inj.track_key_for_test(0x2A, false);
        assert_eq!(inj.pressed_count_for_test(), 1);
        inj.release_all();
        assert_eq!(inj.pressed_count_for_test(), 0);
    }

    #[test]
    fn drop_joins_the_thread() {
        let inj = DesktopInjector::new(SCREEN);
        let exited = inj.exited_flag_for_test();
        let dropper = std::thread::spawn(move || drop(inj));
        let end = Instant::now() + Duration::from_secs(1);
        while !dropper.is_finished() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(dropper.is_finished(), "drop did not return within 1 s");
        assert!(
            exited.load(std::sync::atomic::Ordering::SeqCst),
            "inject thread still running"
        );
    }

    #[test]
    #[ignore]
    fn inject_moves_cursor_via_thread() {
        use windows::Win32::Foundation::POINT;
        use windows::Win32::UI::WindowsAndMessaging::{
            GetCursorPos, GetSystemMetrics, SetCursorPos, SM_CXSCREEN, SM_CYSCREEN,
        };
        let (w, h) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
        let mut orig = POINT::default();
        unsafe { GetCursorPos(&mut orig).unwrap() };
        let inj = DesktopInjector::new(Rect { x: 0, y: 0, w, h });
        inj.inject(&InputEvent::MouseAbs { x: 32768, y: 32768 });
        std::thread::sleep(Duration::from_millis(100));
        let mut p = POINT::default();
        unsafe { GetCursorPos(&mut p).unwrap() };
        unsafe { _ = SetCursorPos(orig.x, orig.y) };
        assert!((p.x - w / 2).abs() <= 2, "x {} vs {}", p.x, w / 2);
        assert!((p.y - h / 2).abs() <= 2, "y {} vs {}", p.y, h / 2);
    }
}
