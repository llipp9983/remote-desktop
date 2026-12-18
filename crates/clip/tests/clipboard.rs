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

/// Runs `script` (idempotent), trying again while another program holds
/// the clipboard (PowerShell gives up at once then).
fn powershell(script: &str) -> String {
    let mut tries = 0;
    loop {
        match try_powershell(script, "") {
            Ok(out) => return out,
            Err(e) if e.contains("Requested Clipboard operation did not succeed") && tries < 3 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(200));
            }
            Err(e) => panic!("powershell failed: {e}"),
        }
    }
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

/// The size and RGBA pixels of a PNG.
fn png_pixels(png_bytes: &[u8]) -> (u32, u32, Vec<u8>) {
    let mut dec = png::Decoder::new(std::io::Cursor::new(png_bytes));
    dec.set_transformations(png::Transformations::normalize_to_color8());
    let mut r = dec.read_info().unwrap();
    let mut buf = vec![0; r.output_buffer_size().unwrap()];
    let info = r.next_frame(&mut buf).unwrap();
    assert_eq!(info.color_type, png::ColorType::Rgba);
    buf.truncate(info.buffer_size());
    (info.width, info.height, buf)
}

#[test]
fn other_process_picture_is_reported_as_png() {
    let _g = guard();
    let clip = Clipboard::start().unwrap();
    let mut rx = clip.subscribe();
    // A 3x2 picture, red at the top left, blue at the bottom right.
    powershell(
        "Add-Type -AssemblyName System.Windows.Forms, System.Drawing; \
         $b = New-Object System.Drawing.Bitmap 3, 2; \
         for ($x = 0; $x -lt 3; $x++) { for ($y = 0; $y -lt 2; $y++) { $b.SetPixel($x, $y, [System.Drawing.Color]::White) } }; \
         $b.SetPixel(0, 0, [System.Drawing.Color]::FromArgb(255, 0, 0)); \
         $b.SetPixel(2, 1, [System.Drawing.Color]::FromArgb(0, 0, 255)); \
         [System.Windows.Forms.Clipboard]::SetImage($b)",
    );
    let got = wait_for(&mut rx, Duration::from_secs(3), |c| matches!(c, LocalClip::Image(_)));
    let Some(LocalClip::Image(png)) = got else { panic!("no picture reported: {got:?}") };
    let (w, h, px) = png_pixels(&png);
    assert_eq!((w, h), (3, 2));
    assert_eq!(px[..4], [255, 0, 0, 255], "top left");
    assert_eq!(px[20..24], [0, 0, 255, 255], "bottom right");
    assert_eq!(px[4..8], [255, 255, 255, 255]);
}

#[test]
fn set_image_reaches_other_programs() {
    let _g = guard();
    let clip = Clipboard::start().unwrap();
    // A 2x1 PNG: green, then half-see-through black.
    let mut png_bytes = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut png_bytes, 2, 1);
        enc.set_color(png::ColorType::Rgba);
        let mut w = enc.write_header().unwrap();
        w.write_image_data(&[0, 200, 0, 255, 0, 0, 0, 128]).unwrap();
    }
    clip.set_image(png_bytes);
    let end = Instant::now() + Duration::from_secs(3);
    let mut out = String::new();
    while Instant::now() < end {
        out = powershell(
            "Add-Type -AssemblyName System.Windows.Forms; \
             $i = [System.Windows.Forms.Clipboard]::GetImage(); \
             if ($i) { $p = $i.GetPixel(0, 0); [Console]::Out.Write(\"$($i.Width)x$($i.Height) $($p.R),$($p.G),$($p.B)\") }",
        );
        if !out.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(out, "2x1 0,200,0");
    let formats = powershell(
        "Add-Type -AssemblyName System.Windows.Forms; \
         [Console]::Out.Write(([System.Windows.Forms.Clipboard]::GetDataObject().GetFormats() -join ','))",
    );
    assert!(formats.split(',').any(|f| f == "PNG"), "{formats}");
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

// ---- Virtual files (Task 8): read back in this process with OleGetClipboard.
// Another process (Explorer) is the Task 10 manual check: PowerShell's
// Get-Clipboard cannot read virtual files.

use clip::FileSource;
use proto::EntryHeader;
use std::io::{self, Cursor, Read};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use windows::core::{HRESULT, PCWSTR};
use windows::Win32::Foundation::{DV_E_FORMATETC, DV_E_LINDEX, HGLOBAL};
use windows::Win32::System::Com::{
    IDataObject, IStream, DVASPECT_CONTENT, FORMATETC, STATFLAG_NONAME, STATSTG, STGMEDIUM, TYMED_HGLOBAL,
    TYMED_ISTREAM,
};
use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
use windows::Win32::System::Ole::{OleGetClipboard, OleInitialize, OleUninitialize, ReleaseStgMedium};
use windows::Win32::UI::Shell::{
    CFSTR_FILECONTENTS, CFSTR_FILEDESCRIPTORW, CFSTR_PREFERREDDROPEFFECT, FD_PROGRESSUI, FILEDESCRIPTORW,
};

/// A `FileSource` in memory; counts `manifest` calls.
struct Mem {
    entries: Vec<(EntryHeader, Vec<u8>)>,
    manifests: AtomicUsize,
}

impl Mem {
    fn new(entries: Vec<(EntryHeader, Vec<u8>)>) -> Arc<Mem> {
        Arc::new(Mem {
            entries,
            manifests: AtomicUsize::new(0),
        })
    }
}

impl FileSource for Mem {
    fn manifest(&self) -> io::Result<Vec<EntryHeader>> {
        self.manifests.fetch_add(1, Ordering::SeqCst);
        Ok(self.entries.iter().map(|(h, _)| h.clone()).collect())
    }
    fn open(&self, index: u32) -> io::Result<Box<dyn Read + Send>> {
        let (_, data) = self.entries.get(index as usize).ok_or(io::ErrorKind::NotFound)?;
        Ok(Box::new(Cursor::new(data.clone())))
    }
}

fn file(path: &str, data: Vec<u8>) -> (EntryHeader, Vec<u8>) {
    let h = EntryHeader {
        path: path.into(),
        dir: false,
        size: data.len() as u64,
        mtime_ms: 1_700_000_000_000,
    };
    (h, data)
}

fn dir(path: &str) -> (EntryHeader, Vec<u8>) {
    let h = EntryHeader {
        path: path.into(),
        dir: true,
        size: 0,
        mtime_ms: 1_700_000_000_000,
    };
    (h, Vec::new())
}

/// OLE on the test thread for as long as it lives (drop interfaces first).
struct Ole;

fn ole() -> Ole {
    // SAFETY: undone in Drop on the same thread.
    unsafe { OleInitialize(None) }.unwrap();
    Ole
}

impl Drop for Ole {
    fn drop(&mut self) {
        // SAFETY: matches OleInitialize in `ole`.
        unsafe { OleUninitialize() };
    }
}

fn cf(name: PCWSTR) -> u16 {
    // SAFETY: static NUL-terminated name.
    unsafe { RegisterClipboardFormatW(name) as u16 }
}

fn fmt(name: PCWSTR, lindex: i32, tymed: u32) -> FORMATETC {
    FORMATETC {
        cfFormat: cf(name),
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex,
        tymed,
    }
}

/// The clipboard's data object once it offers the file descriptor (the put is
/// done on the clipboard thread, so wait for it).
fn clipboard_files() -> IDataObject {
    let end = Instant::now() + Duration::from_secs(3);
    let want = fmt(CFSTR_FILEDESCRIPTORW, -1, TYMED_HGLOBAL.0 as u32);
    loop {
        // SAFETY: OLE is initialized on this thread.
        if let Ok(obj) = unsafe { OleGetClipboard() } {
            // SAFETY: a valid FORMATETC.
            if unsafe { obj.QueryGetData(&want) }.is_ok() {
                return obj;
            }
        }
        assert!(Instant::now() < end, "the virtual files never reached the clipboard");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// (cItems, descriptors) of FILEGROUPDESCRIPTORW.
fn descriptors(obj: &IDataObject) -> (u32, Vec<FILEDESCRIPTORW>) {
    let f = fmt(CFSTR_FILEDESCRIPTORW, -1, TYMED_HGLOBAL.0 as u32);
    // SAFETY: a valid FORMATETC; the HGLOBAL is read within its size while
    // locked, then released with ReleaseStgMedium.
    unsafe {
        let mut m: STGMEDIUM = obj.GetData(&f).unwrap();
        let mem: HGLOBAL = m.u.hGlobal;
        let size = GlobalSize(mem);
        let p = GlobalLock(mem) as *const u8;
        assert!(!p.is_null() && size >= 4);
        let count = std::ptr::read_unaligned(p as *const u32);
        let one = std::mem::size_of::<FILEDESCRIPTORW>();
        assert!(size >= 4 + count as usize * one);
        let list = (0..count as usize)
            .map(|i| std::ptr::read_unaligned(p.add(4 + i * one) as *const FILEDESCRIPTORW))
            .collect();
        _ = GlobalUnlock(mem);
        ReleaseStgMedium(&mut m);
        (count, list)
    }
}

fn name(d: &FILEDESCRIPTORW) -> String {
    let n = d.cFileName;
    let end = n.iter().position(|&u| u == 0).unwrap_or(n.len());
    String::from_utf16_lossy(&n[..end])
}

fn contents(obj: &IDataObject, lindex: i32) -> windows::core::Result<IStream> {
    let f = fmt(CFSTR_FILECONTENTS, lindex, TYMED_ISTREAM.0 as u32);
    // SAFETY: a valid FORMATETC; the medium's stream reference is taken over.
    unsafe {
        let m = obj.GetData(&f)?;
        assert_eq!(m.tymed, TYMED_ISTREAM.0 as u32);
        Ok(std::mem::ManuallyDrop::into_inner(m.u.pstm).expect("no stream"))
    }
}

/// Reads `s` to its end in 64 KiB calls.
fn read_all(s: &IStream) -> windows::core::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let mut got = 0u32;
        // SAFETY: the buffer is valid for its length.
        let hr: HRESULT = unsafe { s.Read(buf.as_mut_ptr().cast(), buf.len() as u32, Some(&mut got)) };
        hr.ok()?;
        out.extend_from_slice(&buf[..got as usize]);
        if got == 0 {
            return Ok(out);
        }
    }
}

#[test]
fn descriptor_lists_safe_entries_only() {
    let _g = guard();
    let clip = Clipboard::start().unwrap();
    let _ole = ole();
    let src = Mem::new(vec![
        dir("사진"),
        file("사진/a.jpg", b"12345".to_vec()),
        file("../evil.txt", b"x".to_vec()),
        file("CON", b"x".to_vec()),
    ]);
    clip.set_virtual_files(src);
    let obj = clipboard_files();
    let (count, list) = descriptors(&obj);
    assert_eq!(count, 2);
    assert_eq!(name(&list[0]), "사진");
    assert_eq!(name(&list[1]), "사진\\a.jpg");
    assert_ne!(list[0].dwFileAttributes & 0x10, 0, "folder attribute");
    assert_eq!(list[1].dwFileAttributes & 0x10, 0);
    for d in &list {
        let flags = d.dwFlags;
        assert_ne!(flags & FD_PROGRESSUI.0 as u32, 0);
    }
    let (high, low) = (list[1].nFileSizeHigh, list[1].nFileSizeLow);
    assert_eq!(((high as u64) << 32) | low as u64, 5);
    // Copy is the preferred effect.
    let f = fmt(CFSTR_PREFERREDDROPEFFECT, -1, TYMED_HGLOBAL.0 as u32);
    // SAFETY: as in `descriptors`.
    unsafe {
        let mut m = obj.GetData(&f).unwrap();
        let p = GlobalLock(m.u.hGlobal) as *const u32;
        assert_eq!(std::ptr::read_unaligned(p), 1);
        _ = GlobalUnlock(m.u.hGlobal);
        ReleaseStgMedium(&mut m);
    }
}

#[test]
fn contents_stream_reads_bytes_and_size() {
    let _g = guard();
    let clip = Clipboard::start().unwrap();
    let _ole = ole();
    let data: Vec<u8> = (0..3 * 1024 * 1024u32).map(|i| (i % 251) as u8).collect();
    clip.set_virtual_files(Mem::new(vec![file("big.bin", data.clone())]));
    let obj = clipboard_files();
    let s = contents(&obj, 0).unwrap();
    let mut st = STATSTG::default();
    // SAFETY: a valid STATSTG to fill; no name asked for.
    unsafe { s.Stat(&mut st, STATFLAG_NONAME) }.unwrap();
    assert_eq!(st.cbSize, 3 * 1024 * 1024);
    assert!(read_all(&s).unwrap() == data, "bytes differ");
}

#[test]
fn manifest_called_once() {
    let _g = guard();
    let clip = Clipboard::start().unwrap();
    let _ole = ole();
    let src = Mem::new(vec![file("a.txt", b"a".to_vec())]);
    clip.set_virtual_files(src.clone());
    let obj = clipboard_files();
    assert_eq!(src.manifests.load(Ordering::SeqCst), 0, "fetched before asked");
    descriptors(&obj);
    descriptors(&obj);
    assert_eq!(src.manifests.load(Ordering::SeqCst), 1);
}

#[test]
fn folder_has_no_contents() {
    let _g = guard();
    let clip = Clipboard::start().unwrap();
    let _ole = ole();
    clip.set_virtual_files(Mem::new(vec![dir("폴더"), file("폴더/b.txt", b"b".to_vec())]));
    let obj = clipboard_files();
    descriptors(&obj);
    // Our object answers DV_E_LINDEX (unit test in vfile.rs); the OLE
    // clipboard's wrapper hands it on as DV_E_FORMATETC.
    let e = contents(&obj, 0).expect_err("a folder has no contents");
    assert!([DV_E_LINDEX, DV_E_FORMATETC].contains(&e.code()), "{e}");
    assert_eq!(read_all(&contents(&obj, 1).unwrap()).unwrap(), b"b");
    assert!(contents(&obj, 2).is_err(), "no entry 2");
}

/// A reader that fails on its first read.
struct Broken;

impl Read for Broken {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        Err(io::Error::new(io::ErrorKind::ConnectionReset, "peer gone"))
    }
}

struct Failing;

impl FileSource for Failing {
    fn manifest(&self) -> io::Result<Vec<EntryHeader>> {
        Ok(vec![file("a.txt", vec![0; 10]).0, file("short.txt", vec![0; 10]).0])
    }
    fn open(&self, index: u32) -> io::Result<Box<dyn Read + Send>> {
        Ok(match index {
            0 => Box::new(Broken),
            // Ends before its declared size: the peer cancelled.
            _ => Box::new(Cursor::new(vec![7u8; 4])),
        })
    }
}

#[test]
fn reader_error_becomes_e_fail() {
    let _g = guard();
    let clip = Clipboard::start().unwrap();
    let _ole = ole();
    clip.set_virtual_files(Arc::new(Failing));
    let obj = clipboard_files();
    descriptors(&obj);
    let e = read_all(&contents(&obj, 0).unwrap()).expect_err("the read must fail");
    assert_eq!(e.code(), windows::Win32::Foundation::E_FAIL);
    let e = read_all(&contents(&obj, 1).unwrap()).expect_err("a short file must fail");
    assert_eq!(e.code(), windows::Win32::Foundation::E_FAIL);
}

#[test]
fn own_virtual_files_are_not_reported() {
    let _g = guard();
    let clip = Clipboard::start().unwrap();
    let mut rx = clip.subscribe();
    let _ole = ole();
    let src = Mem::new(vec![file("a.txt", b"a".to_vec())]);
    clip.set_virtual_files(src.clone());
    drop(clipboard_files());
    assert_eq!(wait_for(&mut rx, Duration::from_secs(1), |_| true), None);
    assert_eq!(src.manifests.load(Ordering::SeqCst), 0);
}

#[test]
fn files_are_released_when_another_program_copies() {
    let _g = guard();
    let clip = Clipboard::start().unwrap();
    let _ole = ole();
    let src = Mem::new(vec![file("a.txt", b"a".to_vec())]);
    clip.set_virtual_files(src.clone());
    drop(clipboard_files());
    assert!(Arc::strong_count(&src) > 1, "held while on the clipboard");
    powershell("Set-Clipboard -Value '다른 프로그램'");
    let end = Instant::now() + Duration::from_secs(3);
    while Arc::strong_count(&src) > 1 {
        assert!(Instant::now() < end, "the file source is still held");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A file whose first read blocks until `release` is signalled (or 15 s);
/// the read reports the name of the thread it runs on.
struct Stalled {
    entered: std::sync::mpsc::SyncSender<Option<String>>,
    release: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
}

struct StalledReader {
    entered: std::sync::mpsc::SyncSender<Option<String>>,
    release: std::sync::mpsc::Receiver<()>,
    done: bool,
}

impl Read for StalledReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.done {
            return Ok(0);
        }
        _ = self.entered.try_send(std::thread::current().name().map(String::from));
        _ = self.release.recv_timeout(Duration::from_secs(15));
        self.done = true;
        buf[0] = b'x';
        Ok(1)
    }
}

impl FileSource for Stalled {
    fn manifest(&self) -> io::Result<Vec<EntryHeader>> {
        Ok(vec![file("slow.bin", vec![0]).0])
    }
    fn open(&self, _: u32) -> io::Result<Box<dyn Read + Send>> {
        let release = self.release.lock().unwrap().take().ok_or(io::ErrorKind::Other)?;
        Ok(Box::new(StalledReader {
            entered: self.entered.clone(),
            release,
            done: false,
        }))
    }
}

/// Set in the child process that plays Explorer.
const PASTER: &str = "CLIP_TEST_PASTER";

/// Explorer's part, in a process of its own (in this process OLE hands back
/// our object itself, so its calls would never cross apartments): reads file
/// 0 of the clipboard's virtual files and prints `read <bytes>`. Does nothing
/// unless started by `stalled_read_does_not_block_the_clipboard_thread`.
#[test]
fn paster_child() {
    if std::env::var_os(PASTER).is_none() {
        return;
    }
    let _ole = ole();
    let obj = clipboard_files();
    descriptors(&obj);
    match read_all(&contents(&obj, 0).unwrap()) {
        Ok(b) => println!("read {}", String::from_utf8_lossy(&b)),
        Err(e) => println!("failed {e}"),
    }
}

#[test]
fn stalled_read_does_not_block_the_clipboard_thread() {
    let _g = guard();
    let clip = Clipboard::start().unwrap();
    let mut rx = clip.subscribe();
    let (entered_tx, entered) = std::sync::mpsc::sync_channel(1);
    let (release, release_rx) = std::sync::mpsc::channel();
    clip.set_virtual_files(Arc::new(Stalled {
        entered: entered_tx,
        release: Mutex::new(Some(release_rx)),
    }));
    let paster = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "paster_child", "--nocapture", "--test-threads=1"])
        .env(PASTER, "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let thread = entered.recv_timeout(Duration::from_secs(10)).expect("the read never started");
    // Another program copies while the read waits for "the network": its
    // EmptyClipboard waits on our clipboard thread (WM_DESTROYCLIPBOARD).
    let start = Instant::now();
    powershell("Set-Clipboard -Value '읽는 중 복사'");
    let got = wait_for(&mut rx, Duration::from_secs(5), |c| matches!(c, LocalClip::Text(_)));
    let took = start.elapsed();
    _ = release.send(());
    let out = paster.wait_with_output().unwrap();
    assert_ne!(thread.as_deref(), Some("clip"), "the read ran on the clipboard thread");
    assert_eq!(got, Some(LocalClip::Text("읽는 중 복사".into())));
    assert!(took < Duration::from_secs(6), "the copy waited for the read: {took:?}");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("read x"),
        "paster: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn quit_leaves_a_later_copy_of_this_process_alone() {
    let _g = guard();
    let clip = Clipboard::start().unwrap();
    let other = Clipboard::start().unwrap();
    let _ole = ole();
    let src = Mem::new(vec![file("a.txt", b"a".to_vec())]);
    clip.set_virtual_files(src.clone());
    drop(clipboard_files());
    // Another window of this process (say egui) copies text.
    other.set_text("이 프로세스의 복사".into());
    let end = Instant::now() + Duration::from_secs(3);
    while Arc::strong_count(&src) > 1 {
        assert!(Instant::now() < end, "the file source is still held");
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(clip);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(clipboard_text(), "이 프로세스의 복사");
}
