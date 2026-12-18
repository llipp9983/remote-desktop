//! The clipboard thread: OLE, a message-only window that listens for
//! clipboard changes, and requests from other threads (left in a shared slot
//! that keeps only the newest put, then a posted `WM_APP` wakes the window).
use crate::vfile::{FileSource, VirtualFiles};
use crate::{hdrop, log, ClipError, LocalClip, MAX_IMAGE_BYTES, MAX_TEXT_UNITS};
use std::cell::RefCell;
use std::sync::{mpsc, Arc, Mutex, Once};
use std::time::Duration;
use tokio::sync::broadcast;
use windows::core::{w, PCWSTR};
use windows::core::Interface;
use windows::Win32::Foundation::{CLIPBRD_E_CANT_OPEN, HWND, LPARAM, LRESULT, S_OK, WPARAM};
use windows::Win32::System::DataExchange::{
    AddClipboardFormatListener, CloseClipboard, GetClipboardOwner, OpenClipboard,
    RemoveClipboardFormatListener,
};
use windows::Win32::System::Com::{CoDecrementMTAUsage, CoIncrementMTAUsage, IDataObject};
use windows::Win32::System::Ole::{OleInitialize, OleSetClipboard, OleUninitialize};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    GetWindowThreadProcessId, KillTimer, PostMessageW, PostQuitMessage, RegisterClassExW, SetTimer,
    HWND_MESSAGE, MSG, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_CLIPBOARDUPDATE, WM_TIMER, WNDCLASSEXW,
};

/// Posted to the window when commands are waiting.
const WM_WAKE: u32 = WM_APP;
/// The clipboard is held by another program: retries, and the pause between.
const OPEN_RETRIES: u32 = 5;
const OPEN_PAUSE: Duration = Duration::from_millis(50);
/// Changes queued per subscriber (a slow one skips the oldest).
const EVENTS: usize = 16;
const CLASS: PCWSTR = w!("RemoteClipboardWatcher");
/// A picture is read this long after the clipboard last changed: a program
/// that copies one through OLE (`OleSetClipboard` then `OleFlushClipboard`)
/// reports the change before the flush, and opening the clipboard then to
/// read the picture made its flush fail, so its copy failed.
const IMAGE_DELAY_MS: u32 = 250;
const IMAGE_TIMER: usize = 1;

/// What to put on the clipboard.
pub(crate) enum Put {
    Text { text: String, private: bool },
    Files(Arc<dyn FileSource>),
    Image(Vec<u8>),
}

/// Work waiting for the thread. Bounded by construction: a newer put
/// replaces one not applied yet.
#[derive(Default)]
struct Pending {
    put: Option<Put>,
    quit: bool,
}

/// What the clip handles share: the thread's window, events and pending work.
/// Dropping it ends the thread.
pub(crate) struct Shared {
    pub(crate) events: broadcast::Sender<LocalClip>,
    pending: Arc<Mutex<Pending>>,
    /// The message-only window (`HWND` is not `Send`).
    hwnd: isize,
}

impl Shared {
    pub(crate) fn start() -> Result<Shared, ClipError> {
        let (events, _) = broadcast::channel(EVENTS);
        let pending = Arc::new(Mutex::new(Pending::default()));
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let (tx, work) = (events.clone(), pending.clone());
        std::thread::Builder::new()
            .name("clip".into())
            .spawn(move || run(ready_tx, work, tx))
            .map_err(|e| ClipError::Start(e.to_string()))?;
        let hwnd = ready_rx
            .recv()
            .map_err(|_| ClipError::Start("the thread ended".into()))??;
        Ok(Shared {
            events,
            pending,
            hwnd,
        })
    }

    pub(crate) fn set_text(&self, text: String, private: bool) {
        self.put(Put::Text { text, private });
    }

    pub(crate) fn put(&self, put: Put) {
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).put = Some(put);
        self.wake();
    }

    fn wake(&self) {
        // SAFETY: posting to a window of another thread; a window that is
        // already gone only makes the call fail.
        _ = unsafe { PostMessageW(Some(HWND(self.hwnd as _)), WM_WAKE, WPARAM(0), LPARAM(0)) };
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).quit = true;
        self.wake();
    }
}

/// The thread's own state, for the window procedure.
struct State {
    hwnd: HWND,
    pid: u32,
    events: broadcast::Sender<LocalClip>,
    pending: Arc<Mutex<Pending>>,
    /// Our virtual files, while we put them on the clipboard last.
    files: Option<IDataObject>,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

fn run(
    ready: mpsc::SyncSender<Result<isize, ClipError>>,
    pending: Arc<Mutex<Pending>>,
    events: broadcast::Sender<LocalClip>,
) {
    let fail = |what: &str, e: windows::core::Error| {
        _ = ready.send(Err(ClipError::Start(format!("{what}: {e}"))));
    };
    // SAFETY: once per thread; undone below before the thread ends.
    if let Err(e) = unsafe { OleInitialize(None) } {
        return fail("OleInitialize", e);
    }
    let hwnd = match create_window() {
        Ok(h) => h,
        Err(e) => {
            // SAFETY: matches the OleInitialize above.
            unsafe { OleUninitialize() };
            return fail("window", e);
        }
    };
    // SAFETY: our own window, on this thread.
    if let Err(e) = unsafe { AddClipboardFormatListener(hwnd) } {
        // SAFETY: our own window; matches the OleInitialize above.
        unsafe {
            _ = DestroyWindow(hwnd);
            OleUninitialize();
        }
        return fail("AddClipboardFormatListener", e);
    }
    // Keeps the process MTA alive while this thread runs: virtual files'
    // streams live there (so Explorer's reads never run on this thread).
    // SAFETY: undone below before the thread ends.
    let mta = match unsafe { CoIncrementMTAUsage() } {
        Ok(cookie) => Some(cookie),
        Err(e) => {
            log(&format!("clip: no MTA for copied files: {e}"));
            None
        }
    };
    STATE.with(|s| {
        *s.borrow_mut() = Some(State {
            hwnd,
            // SAFETY: plain query.
            pid: unsafe { GetCurrentProcessId() },
            events,
            pending,
            files: None,
        })
    });
    _ = ready.send(Ok(hwnd.0 as isize));
    let mut msg = MSG::default();
    // SAFETY: a standard message loop on the thread that owns the window.
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            DispatchMessageW(&msg);
        }
    }
    STATE.with(|s| s.borrow_mut().take());
    // SAFETY: matches the OleInitialize and CoIncrementMTAUsage above.
    unsafe {
        OleUninitialize();
        if let Some(cookie) = mta {
            _ = CoDecrementMTAUsage(cookie);
        }
    }
}

fn create_window() -> windows::core::Result<HWND> {
    static REGISTER: Once = Once::new();
    REGISTER.call_once(|| {
        let class = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            lpszClassName: CLASS,
            ..Default::default()
        };
        // SAFETY: a valid class description with a static name. A failure
        // shows up as CreateWindowExW failing.
        unsafe { RegisterClassExW(&class) };
    });
    // SAFETY: a message-only window of the class registered above.
    unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            CLASS,
            w!(""),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            None,
            None,
        )
    }
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_CLIPBOARDUPDATE => {
            on_update();
            LRESULT(0)
        }
        WM_WAKE => {
            on_commands();
            LRESULT(0)
        }
        WM_TIMER if wp.0 == IMAGE_TIMER => {
            // SAFETY: our own window's timer.
            _ = unsafe { KillTimer(Some(hwnd), IMAGE_TIMER) };
            on_image_due();
            LRESULT(0)
        }
        // SAFETY: default handling of a message for our window.
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

/// The process that owns the clipboard now (0 = none).
fn owner_pid() -> u32 {
    let mut pid = 0;
    // SAFETY: plain queries; a stale window handle only yields 0.
    unsafe {
        if let Ok(owner) = GetClipboardOwner() {
            GetWindowThreadProcessId(owner, Some(&mut pid));
        }
    }
    pid
}

/// Runs `f` with the clipboard open (retrying while another program holds it).
fn with_open<T>(hwnd: HWND, f: impl FnOnce() -> windows::core::Result<T>) -> windows::core::Result<T> {
    let mut tries = 0;
    loop {
        // SAFETY: our own window; closed below.
        match unsafe { OpenClipboard(Some(hwnd)) } {
            Ok(()) => break,
            Err(_) if tries < OPEN_RETRIES => {
                tries += 1;
                std::thread::sleep(OPEN_PAUSE);
            }
            Err(e) => return Err(e),
        }
    }
    let r = f();
    // SAFETY: opened above on this thread.
    _ = unsafe { CloseClipboard() };
    r
}

/// The clipboard changed: report it unless this process made the change.
fn on_update() {
    let Some((hwnd, pid, events)) =
        STATE.with(|s| s.borrow().as_ref().map(|s| (s.hwnd, s.pid, s.events.clone())))
    else {
        return;
    };
    // Our virtual files (and their source) are released once something else
    // is on the clipboard, even a copy made elsewhere in this process.
    if !files_are_current() {
        set_files(None);
    }
    if owner_pid() == pid {
        // We made the change: nothing to report.
        return;
    }
    if events.receiver_count() == 0 {
        // Nobody listens (no session): nothing to read.
        return;
    }
    if !hdrop::has_files() && !hdrop::has_text() {
        if hdrop::has_image() {
            // Read it once the copy is done (a newer change restarts the wait).
            // SAFETY: our own window, on its thread.
            unsafe { SetTimer(Some(hwnd), IMAGE_TIMER, IMAGE_DELAY_MS, None) };
        }
        return;
    }
    // Text or files now: a picture copied before is not read any more.
    // SAFETY: our own window's timer (none running is fine).
    _ = unsafe { KillTimer(Some(hwnd), IMAGE_TIMER) };
    let read = with_open(hwnd, || {
        if hdrop::has_files() {
            hdrop::read_files().map(|f| (!f.is_empty()).then_some(LocalClip::Files(f)))
        } else if hdrop::has_text() {
            let Some(text) = hdrop::read_text(MAX_TEXT_UNITS)? else {
                log("clip: clipboard text too long; not synced");
                return Ok(None);
            };
            Ok(Some(match hdrop::is_private() {
                true => LocalClip::PrivateText(text),
                false => LocalClip::Text(text),
            }))
        } else {
            Ok(None)
        }
    });
    report(read, &events);
}

fn report(read: windows::core::Result<Option<LocalClip>>, events: &broadcast::Sender<LocalClip>) {
    match read {
        // No subscriber is not an error.
        Ok(Some(c)) => _ = events.send(c),
        Ok(None) => {}
        Err(e) => log(&format!("clip: cannot read the clipboard: {e}")),
    }
}

/// The wait after a picture was copied is over: read it, if the clipboard
/// still holds only a picture from another process. (Text and files go
/// first: programs like Excel put a picture of what was copied next to its
/// text.)
fn on_image_due() {
    let Some((hwnd, pid, events)) =
        STATE.with(|s| s.borrow().as_ref().map(|s| (s.hwnd, s.pid, s.events.clone())))
    else {
        return;
    };
    if owner_pid() == pid || events.receiver_count() == 0 || hdrop::has_files() || hdrop::has_text() {
        return;
    }
    let read = with_open(hwnd, || {
        if !hdrop::has_image() {
            return Ok(None);
        }
        let png = hdrop::read_image(MAX_IMAGE_BYTES)?;
        if png.is_none() {
            log("clip: clipboard picture too big or not readable; not synced");
        }
        Ok(png.map(LocalClip::Image))
    });
    report(read, &events);
}

/// `OleSetClipboard`, retrying while another program holds the clipboard.
/// Never flushed: virtual files stay delayed until pasted.
fn ole_set(obj: Option<&IDataObject>) -> windows::core::Result<()> {
    let mut tries = 0;
    loop {
        // SAFETY: on the OLE (STA) thread, which keeps the object alive in
        // `State::files` while it is on the clipboard.
        match unsafe { OleSetClipboard(obj) } {
            Err(e) if e.code() == CLIPBRD_E_CANT_OPEN && tries < OPEN_RETRIES => {
                tries += 1;
                std::thread::sleep(OPEN_PAUSE);
            }
            r => return r,
        }
    }
}

/// Our virtual files are what the clipboard holds now.
fn files_are_current() -> bool {
    let Some(files) = STATE.with(|s| s.borrow().as_ref().and_then(|s| s.files.clone())) else {
        return false;
    };
    // `windows`' wrapper folds S_FALSE ("not current") into Ok: call it raw.
    windows::core::link!("ole32.dll" "system" fn OleIsCurrentClipboard(pdataobj: *mut core::ffi::c_void) -> windows::core::HRESULT);
    // SAFETY: a live data object of ours, on the OLE thread that set it.
    unsafe { OleIsCurrentClipboard(files.as_raw()) == S_OK }
}

/// Replaces our virtual files on record (released once off the clipboard).
fn set_files(files: Option<IDataObject>) {
    STATE.with(|s| {
        if let Some(s) = s.borrow_mut().as_mut() {
            s.files = files;
        }
    });
}

/// Applies the pending work: the newest put only, then a quit.
fn on_commands() {
    let Some((hwnd, pending)) = STATE.with(|s| s.borrow().as_ref().map(|s| (s.hwnd, s.pending.clone())))
    else {
        return;
    };
    let (put, quit) = {
        let mut p = pending.lock().unwrap_or_else(|e| e.into_inner());
        (p.put.take(), p.quit)
    };
    match put {
        Some(Put::Text { text, private }) => {
            // Emptying the clipboard releases virtual files put before.
            set_files(None);
            if let Err(e) = with_open(hwnd, || hdrop::write_text(&text, private)) {
                log(&format!("clip: cannot put text on the clipboard: {e}"));
            }
        }
        Some(Put::Image(png)) => {
            set_files(None);
            if let Err(e) = with_open(hwnd, || hdrop::write_image(&png)) {
                log(&format!("clip: cannot put a picture on the clipboard: {e}"));
            }
        }
        Some(Put::Files(src)) => {
            let obj = VirtualFiles::object(src);
            match ole_set(Some(&obj)) {
                Ok(()) => set_files(Some(obj)),
                Err(e) => {
                    set_files(None);
                    log(&format!("clip: cannot put files on the clipboard: {e}"));
                }
            }
        }
        None => {}
    }
    if quit {
        // Our virtual files cannot outlive this thread (flushing would fetch
        // them all): take them off the clipboard if they are still on it.
        // (Only ours: never a copy made since, even in this process.)
        if files_are_current() {
            if let Err(e) = ole_set(None) {
                log(&format!("clip: cannot take files off the clipboard: {e}"));
            }
        }
        set_files(None);
        // SAFETY: our own window, on its thread; the loop then ends.
        unsafe {
            _ = RemoveClipboardFormatListener(hwnd);
            _ = DestroyWindow(hwnd);
            PostQuitMessage(0);
        }
    }
}
