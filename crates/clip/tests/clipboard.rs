//! Real clipboard round trips. Every test holds `LOCK` (the clipboard is one
//! per session) and puts the user's clipboard text back when it ends. Another
//! process is played by `powershell Set-Clipboard`.
use clip::{Clipboard, LocalClip};
use std::path::PathBuf;
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio::sync::broadcast::error::TryRecvError;
use tokio::sync::broadcast::Receiver;

static LOCK: Mutex<()> = Mutex::new(());

fn powershell(script: &str) -> String {
    let out = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command"])
        .arg(format!(
            "[Console]::OutputEncoding = [Text.Encoding]::UTF8; {script}"
        ))
        .output()
        .expect("powershell");
    assert!(
        out.status.success(),
        "powershell failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

/// A PowerShell single-quoted string literal.
fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// Holds the lock; puts the clipboard text found at the start back on drop
/// (other formats, e.g. a picture, are not kept).
struct Guard {
    saved: Option<String>,
    _lock: std::sync::MutexGuard<'static, ()>,
}

fn guard() -> Guard {
    let lock = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let text = powershell("Get-Clipboard -Raw");
    let saved = (!text.trim_end_matches(['\r', '\n']).is_empty())
        .then(|| text.strip_suffix("\r\n").unwrap_or(&text).to_string());
    Guard {
        saved,
        _lock: lock,
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        if let Some(s) = &self.saved {
            powershell(&format!("Set-Clipboard -Value {}", quote(s)));
        }
    }
}

/// The first event `want` accepts within `limit`.
fn wait_for(
    rx: &mut Receiver<LocalClip>,
    limit: Duration,
    want: impl Fn(&LocalClip) -> bool,
) -> Option<LocalClip> {
    let end = Instant::now() + limit;
    while Instant::now() < end {
        match rx.try_recv() {
            Ok(c) if want(&c) => return Some(c),
            Ok(_) | Err(TryRecvError::Lagged(_)) => {}
            Err(TryRecvError::Empty) => std::thread::sleep(Duration::from_millis(20)),
            Err(TryRecvError::Closed) => return None,
        }
    }
    None
}

#[test]
fn other_process_text_is_reported() {
    let _g = guard();
    let clip = Clipboard::start().unwrap();
    let mut rx = clip.subscribe();
    powershell("Set-Clipboard -Value '원격 테스트 123'");
    let got = wait_for(&mut rx, Duration::from_secs(3), |c| {
        matches!(c, LocalClip::Text(_))
    });
    assert_eq!(got, Some(LocalClip::Text("원격 테스트 123".into())));
}

#[test]
fn own_set_text_is_not_reported() {
    let _g = guard();
    let clip = Clipboard::start().unwrap();
    let mut rx = clip.subscribe();
    clip.set_text("내가 올림".into());
    let got = wait_for(&mut rx, Duration::from_secs(1), |_| true);
    assert_eq!(got, None);
    assert_eq!(powershell("Get-Clipboard -Raw").trim_end(), "내가 올림");
}

#[test]
fn other_process_files_are_reported() {
    let _g = guard();
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.txt");
    let b = dir.path().join("b.txt");
    std::fs::write(&a, "a").unwrap();
    std::fs::write(&b, "b").unwrap();
    let clip = Clipboard::start().unwrap();
    let mut rx = clip.subscribe();
    powershell(&format!(
        "Set-Clipboard -LiteralPath {},{}",
        quote(&a.to_string_lossy()),
        quote(&b.to_string_lossy())
    ));
    let got = wait_for(&mut rx, Duration::from_secs(3), |c| {
        matches!(c, LocalClip::Files(_))
    });
    let Some(LocalClip::Files(files)) = got else {
        panic!("no files reported: {got:?}");
    };
    let canon = |p: &PathBuf| std::fs::canonicalize(p).unwrap();
    let mut files: Vec<PathBuf> = files.iter().map(canon).collect();
    files.sort();
    let mut want = vec![canon(&a), canon(&b)];
    want.sort();
    assert_eq!(files, want);
}
