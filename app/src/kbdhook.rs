//! The viewer's keyboard hook runs in its own process (`remote.exe --kbd-hook`).
//!
//! Windows did not call a low-level keyboard hook at all while a window of the
//! hook's own process was in front (Windows 10: zero calls with the session
//! window focused, even for a hook installed a moment before; normal calls
//! from a separate process at the same time). The session window is exactly
//! when keys must be caught, so the hook lives in a window-less child.
//!
//! Wire: the viewer writes one byte per message to the child's stdin (`0`–`2`
//! = mode, [`ASK_STATS`] = report counters); the child writes [`REC`]-byte
//! records to its stdout. The child exits when its stdin closes (the viewer
//! closed it or died).
use input::{Hotkey, KeyboardHook};
use proto::InputEvent;
use std::io::{self, Read, Write};
use std::os::windows::process::CommandExt;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU32, AtomicU8, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// The child's command-line switch.
pub const ARG: &str = "--kbd-hook";
/// Stdin byte asking the child for a [`Rec::Stats`] record.
const ASK_STATS: u8 = 0x10;
/// Bytes per child -> viewer record: kind, then two little-endian u32.
const REC: usize = 9;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// One child -> viewer message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rec {
    Key { scancode: u16, extended: bool, down: bool },
    Hotkey(Hotkey),
    /// Key events the hook was called with, and how many of them another
    /// program injected.
    Stats { seen: u32, injected: u32 },
}

fn hotkey_code(h: Hotkey) -> u32 {
    match h {
        Hotkey::Game => 1,
        Hotkey::Fullscreen => 2,
        Hotkey::SecureAttention => 3,
    }
}

pub fn encode(r: Rec) -> [u8; REC] {
    let (kind, a, b) = match r {
        Rec::Key { scancode, extended, down } => {
            (1u8, scancode as u32 | (extended as u32) << 16 | (down as u32) << 17, 0)
        }
        Rec::Hotkey(h) => (2, hotkey_code(h), 0),
        Rec::Stats { seen, injected } => (3, seen, injected),
    };
    let mut out = [0u8; REC];
    out[0] = kind;
    out[1..5].copy_from_slice(&a.to_le_bytes());
    out[5..9].copy_from_slice(&b.to_le_bytes());
    out
}

pub fn decode(buf: &[u8; REC]) -> Option<Rec> {
    let a = u32::from_le_bytes(buf[1..5].try_into().ok()?);
    let b = u32::from_le_bytes(buf[5..9].try_into().ok()?);
    match buf[0] {
        1 => Some(Rec::Key { scancode: a as u16, extended: a & 1 << 16 != 0, down: a & 1 << 17 != 0 }),
        2 => Some(Rec::Hotkey(match a {
            1 => Hotkey::Game,
            2 => Hotkey::Fullscreen,
            3 => Hotkey::SecureAttention,
            _ => return None,
        })),
        3 => Some(Rec::Stats { seen: a, injected: b }),
        _ => None,
    }
}

/// `remote.exe --kbd-hook`: hooks the keyboard until stdin closes. Exit code
/// 0 = stdin closed, 1 = the hook could not be installed.
pub fn run_child() -> i32 {
    let out = Arc::new(Mutex::new(io::stdout()));
    let write = {
        let out = out.clone();
        move |r: Rec| {
            let mut o = out.lock().unwrap();
            // The viewer gone: stdin closes too and the loop below ends.
            let _ = o.write_all(&encode(r)).and_then(|_| o.flush());
        }
    };
    let mode = Arc::new(AtomicU8::new(0));
    let (tx, rx) = mpsc::channel::<InputEvent>();
    let w = write.clone();
    // `--kbd-hook <viewer pid>`: keys are taken only while the viewer is in front.
    let owner = std::env::args()
        .skip_while(|a| a != ARG)
        .nth(1)
        .and_then(|p| p.parse::<u32>().ok());
    let hook = match KeyboardHook::install_for(tx, mode.clone(), Box::new(move |h| w(Rec::Hotkey(h))), owner) {
        Ok(h) => h,
        Err(_) => return 1,
    };
    let w = write.clone();
    std::thread::spawn(move || {
        for ev in rx {
            if let InputEvent::Key { scancode, extended, down } = ev {
                w(Rec::Key { scancode, extended, down });
            }
        }
    });
    let mut stdin = io::stdin();
    let mut b = [0u8; 1];
    while matches!(stdin.read(&mut b), Ok(1)) {
        match b[0] {
            m @ 0..=2 => mode.store(m, Ordering::SeqCst),
            ASK_STATS => {
                let st = hook.stats();
                write(Rec::Stats {
                    seen: st.seen.load(Ordering::Relaxed),
                    injected: st.injected.load(Ordering::Relaxed),
                });
            }
            _ => {}
        }
    }
    0
}

/// The viewer's handle on a `--kbd-hook` child: keys go to `tx`, hotkeys to
/// `on_hotkey` (on the reader thread; keep it cheap). Drop ends the child.
pub struct HookProcess {
    child: Child,
    stdin: Option<ChildStdin>,
    reader: Option<JoinHandle<()>>,
    mode: u8,
    forwarded: Arc<AtomicU32>,
    stats: Arc<Mutex<Option<(u32, u32)>>>,
    /// Keys pressed on the remote PC and not released yet: released when this
    /// hook process ends (else a Shift held at that moment stays down there).
    held: Arc<Mutex<Vec<(u16, bool)>>>,
    tx: Sender<InputEvent>,
}

/// Updates `held` for one key record.
fn track_held(held: &mut Vec<(u16, bool)>, scancode: u16, extended: bool, down: bool) {
    held.retain(|k| *k != (scancode, extended));
    if down {
        held.push((scancode, extended));
    }
}

/// The hook process's stderr: `<data dir>\kbd-hook.log` (how modifier keys
/// arrived; started over past 256 KB), or nothing.
fn hook_log() -> Stdio {
    let path = crate::data_dir().join("kbd-hook.log");
    let big = std::fs::metadata(&path).map(|m| m.len() > 256 << 10).unwrap_or(false);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(!big)
        .write(true)
        .truncate(big)
        .open(&path);
    match file {
        Ok(mut f) => {
            use std::io::Write;
            let _ = writeln!(f, "--- hook started (ONVIA {})", env!("CARGO_PKG_VERSION"));
            Stdio::from(f)
        }
        Err(_) => Stdio::null(),
    }
}

impl HookProcess {
    pub fn start(tx: Sender<InputEvent>, on_hotkey: Box<dyn Fn(Hotkey) + Send + 'static>) -> io::Result<HookProcess> {
        let exe = std::env::current_exe()?;
        let mut child = Command::new(exe)
            .arg(ARG)
            .arg(std::process::id().to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(hook_log())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()?;
        let mut stdout = child.stdout.take().expect("piped");
        let stdin = child.stdin.take();
        let forwarded = Arc::new(AtomicU32::new(0));
        let stats = Arc::new(Mutex::new(None));
        let held = Arc::new(Mutex::new(Vec::new()));
        let (fw, st, hd, rtx) = (forwarded.clone(), stats.clone(), held.clone(), tx.clone());
        let reader = std::thread::Builder::new().name("kbd-hook-reader".into()).spawn(move || {
            let mut buf = [0u8; REC];
            while stdout.read_exact(&mut buf).is_ok() {
                match decode(&buf) {
                    Some(Rec::Key { scancode, extended, down }) => {
                        track_held(&mut hd.lock().unwrap(), scancode, extended, down);
                        if rtx.send(InputEvent::Key { scancode, extended, down }).is_err() {
                            break;
                        }
                        fw.fetch_add(1, Ordering::Relaxed);
                    }
                    Some(Rec::Hotkey(h)) => {
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| on_hotkey(h)));
                    }
                    Some(Rec::Stats { seen, injected }) => *st.lock().unwrap() = Some((seen, injected)),
                    None => {}
                }
            }
        })?;
        Ok(HookProcess { child, stdin, reader: Some(reader), mode: 0, forwarded, stats, held, tx })
    }

    /// Tells the child the forwarding mode (0 off, 1 window, 2 full); sent
    /// only when it changes.
    pub fn set_mode(&mut self, mode: u8) {
        if mode != self.mode {
            self.mode = mode;
            self.send(mode);
        }
    }

    fn send(&mut self, byte: u8) {
        if let Some(s) = &mut self.stdin {
            if s.write_all(&[byte]).and_then(|_| s.flush()).is_err() {
                self.stdin = None;
            }
        }
    }

    /// Whether the child still runs.
    pub fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// One log line of counters (waits up to 300 ms for the child's).
    pub fn stats_line(&mut self) -> String {
        *self.stats.lock().unwrap() = None;
        self.send(ASK_STATS);
        let end = Instant::now() + Duration::from_millis(300);
        let got = loop {
            if let Some(v) = *self.stats.lock().unwrap() {
                break Some(v);
            }
            if Instant::now() >= end {
                break None;
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        let sent = self.forwarded.load(Ordering::Relaxed);
        match got {
            Some((seen, injected)) => {
                format!("{seen} key event(s) seen ({injected} from another program), {sent} sent")
            }
            None => format!("hook process not answering, {sent} sent"),
        }
    }
}

impl Drop for HookProcess {
    fn drop(&mut self) {
        self.stdin = None; // EOF: the child exits
        let end = Instant::now() + Duration::from_millis(500);
        while matches!(self.child.try_wait(), Ok(None)) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(r) = self.reader.take() {
            let _ = r.join();
        }
        for (scancode, extended) in std::mem::take(&mut *self.held.lock().unwrap()) {
            let _ = self.tx.send(InputEvent::Key { scancode, extended, down: false });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_round_trip() {
        for r in [
            Rec::Key { scancode: 0x1E, extended: false, down: true },
            Rec::Key { scancode: 0x5B, extended: true, down: false },
            Rec::Key { scancode: 0xE11D, extended: true, down: true },
            Rec::Hotkey(Hotkey::Game),
            Rec::Hotkey(Hotkey::Fullscreen),
            Rec::Hotkey(Hotkey::SecureAttention),
            Rec::Stats { seen: 123_456, injected: 7 },
        ] {
            assert_eq!(decode(&encode(r)), Some(r));
        }
    }

    #[test]
    fn held_keys_follow_presses_and_releases() {
        let mut h = Vec::new();
        track_held(&mut h, 0x2A, false, true);
        track_held(&mut h, 0x1E, false, true);
        track_held(&mut h, 0x2A, false, true); // auto-repeat
        track_held(&mut h, 0x1E, false, false);
        assert_eq!(h, vec![(0x2A, false)]);
        track_held(&mut h, 0x2A, false, false);
        assert!(h.is_empty());
    }

    #[test]
    fn bad_records_are_ignored() {
        assert_eq!(decode(&[9, 0, 0, 0, 0, 0, 0, 0, 0]), None);
        assert_eq!(decode(&[2, 9, 0, 0, 0, 0, 0, 0, 0]), None);
    }
}
