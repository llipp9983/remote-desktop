//! Real clipboard round trips. Every test holds `LOCK` (the clipboard is one
//! per session) and puts the user's clipboard text back when it ends. Another
//! process is played by `powershell Set-Clipboard`.
use clip::{Clipboard, LocalClip};
use std::path::PathBuf;
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio::sync::broadcast::error::TryRecvError;
use tokio::sync::broadcast::Receiver;

static LOCK: Mutex<()> = Mutex::new(());

/// Runs `script` with `input` on stdin (UTF-8); its stdout, or why it failed.
fn try_powershell(script: &str, input: &str) -> Result<String, String> {
    let mut child = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command"])
        .arg(format!(
            "[Console]::InputEncoding = [Text.Encoding]::UTF8; \
             [Console]::OutputEncoding = [Text.Encoding]::UTF8; {script}"
        ))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(input.as_bytes()).map_err(|e| e.to_string())?;
    drop(stdin);
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).into_owned());
    }
    String::from_utf8(out.stdout).map_err(|e| e.to_string())
}

fn powershell(script: &str) -> String {
    try_powershell(script, "").unwrap_or_else(|e| panic!("powershell failed: {e}"))
}

/// The clipboard text, exactly (no newline added).
fn clipboard_text() -> String {
    powershell("[Console]::Out.Write((Get-Clipboard -Raw))")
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
    let text = clipboard_text();
    let saved = (!text.is_empty()).then_some(text);
    Guard {
        saved,
        _lock: lock,
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        // Through stdin: no command line length limit. Never panics here.
        if let Some(s) = &self.saved {
            let restore = "Set-Clipboard -Value ([Console]::In.ReadToEnd())";
            if let Err(e) = try_powershell(restore, s) {
                eprintln!("could not restore the clipboard text: {e}");
            }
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
    assert_eq!(clipboard_text(), "내가 올림");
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

/// Another process puts `text` on the clipboard with one extra format
/// `marker` holding `data` raw (plain Win32 from C#: WinForms fails to flush
/// such a data object).
fn set_with_marker(text: &str, marker: &str, data: &[u8]) {
    let bytes: Vec<String> = data.iter().map(|b| b.to_string()).collect();
    powershell(&format!(
        r#"Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class Clip {{
    [DllImport("user32.dll", SetLastError = true)] static extern bool OpenClipboard(IntPtr h);
    [DllImport("user32.dll")] static extern bool EmptyClipboard();
    [DllImport("user32.dll")] static extern bool CloseClipboard();
    [DllImport("user32.dll")] static extern IntPtr SetClipboardData(uint f, IntPtr m);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern uint RegisterClipboardFormatW(string n);
    [DllImport("kernel32.dll")] static extern IntPtr GlobalAlloc(uint f, UIntPtr n);
    [DllImport("kernel32.dll")] static extern IntPtr GlobalLock(IntPtr m);
    [DllImport("kernel32.dll")] static extern bool GlobalUnlock(IntPtr m);
    static void Put(uint f, byte[] b) {{
        IntPtr m = GlobalAlloc(2, (UIntPtr)b.Length);
        Marshal.Copy(b, 0, GlobalLock(m), b.Length);
        GlobalUnlock(m);
        if (SetClipboardData(f, m) == IntPtr.Zero) throw new Exception("SetClipboardData");
    }}
    public static void Set(string text, string marker, byte[] data) {{
        for (int i = 0; !OpenClipboard(IntPtr.Zero); i++) {{
            if (i == 50) throw new Exception("OpenClipboard");
            System.Threading.Thread.Sleep(20);
        }}
        try {{
            EmptyClipboard();
            Put(RegisterClipboardFormatW(marker), data);
            Put(13, System.Text.Encoding.Unicode.GetBytes(text + "\0"));
        }} finally {{ CloseClipboard(); }}
    }}
}}
'@
[Clip]::Set({}, {}, [byte[]]@({}))"#,
        quote(text),
        quote(marker),
        bytes.join(",")
    ));
}

#[test]
fn private_markers_are_reported() {
    let _g = guard();
    let clip = Clipboard::start().unwrap();
    let mut rx = clip.subscribe();
    let text_event = |c: &LocalClip| matches!(c, LocalClip::Text(_) | LocalClip::PrivateText(_));
    set_with_marker("암호1", "CanIncludeInClipboardHistory", &[0, 0, 0, 0]);
    let got = wait_for(&mut rx, Duration::from_secs(3), text_event);
    assert_eq!(got, Some(LocalClip::PrivateText("암호1".into())));
    set_with_marker("암호2", "ExcludeClipboardContentFromMonitorProcessing", &[1]);
    let got = wait_for(&mut rx, Duration::from_secs(3), text_event);
    assert_eq!(got, Some(LocalClip::PrivateText("암호2".into())));
    // History allowed (1) is ordinary text.
    set_with_marker("보통", "CanIncludeInClipboardHistory", &[1, 0, 0, 0]);
    let got = wait_for(&mut rx, Duration::from_secs(3), text_event);
    assert_eq!(got, Some(LocalClip::Text("보통".into())));
}

#[test]
fn private_text_carries_its_markers() {
    let _g = guard();
    let clip = Clipboard::start().unwrap();
    let markers = "Add-Type -AssemblyName System.Windows.Forms; \
        $o = [System.Windows.Forms.Clipboard]::GetDataObject(); \
        foreach ($f in 'CanIncludeInClipboardHistory','CanUploadToCloudClipboard') { \
          $v = $o.GetData($f); \
          if ($v) { [Console]::Out.Write($f + '=' + ($v.ToArray() -join ',') + ';') } \
        }";
    clip.set_private_text("비밀".into());
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(clipboard_text(), "비밀");
    assert_eq!(
        powershell(markers),
        "CanIncludeInClipboardHistory=0,0,0,0;CanUploadToCloudClipboard=0,0,0,0;"
    );
    clip.set_text("공개".into());
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(clipboard_text(), "공개");
    assert_eq!(powershell(markers), "");
}

#[test]
fn only_the_newest_pending_text_is_applied() {
    let _g = guard();
    let clip = Clipboard::start().unwrap();
    for i in 0..200 {
        clip.set_text(format!("text {i}"));
    }
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(clipboard_text(), "text 199");
}
