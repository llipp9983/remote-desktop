//! The clipboard thread: OLE, a message-only window that listens for
//! clipboard changes, and commands from other threads (sent over a channel,
//! then a posted `WM_APP` wakes the window).
use crate::{hdrop, log, ClipError, LocalClip};
use std::cell::RefCell;
use std::sync::{mpsc, Once};
use std::time::Duration;
use tokio::sync::broadcast;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::DataExchange::{
    AddClipboardFormatListener, CloseClipboard, GetClipboardOwner, OpenClipboard,
    RemoveClipboardFormatListener,
};
use windows::Win32::System::Ole::{OleInitialize, OleUninitialize};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    GetWindowThreadProcessId, PostMessageW, PostQuitMessage, RegisterClassExW, HWND_MESSAGE, MSG,
    WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_CLIPBOARDUPDATE, WNDCLASSEXW,
};

/// Posted to the window when commands are waiting.
const WM_WAKE: u32 = WM_APP;
/// The clipboard is held by another program: retries, and the pause between.
const OPEN_RETRIES: u32 = 5;
const OPEN_PAUSE: Duration = Duration::from_millis(50);
/// Changes queued per subscriber (a slow one skips the oldest).
const EVENTS: usize = 16;
const CLASS: PCWSTR = w!("RemoteClipboardWatcher");

pub(crate) enum Cmd {
    SetText(String),
    Quit,
}

/// What the clip handles share: the thread's window and channels. Dropping it
/// ends the thread.
pub(crate) struct Shared {
    pub(crate) events: broadcast::Sender<LocalClip>,
    cmds: mpsc::Sender<Cmd>,
    /// The message-only window (`HWND` is not `Send`).
    hwnd: isize,
}

impl Shared {
    pub(crate) fn start() -> Result<Shared, ClipError> {
        let (events, _) = broadcast::channel(EVENTS);
        let (cmds, cmd_rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let tx = events.clone();
        std::thread::Builder::new()
            .name("clip".into())
            .spawn(move || run(ready_tx, cmd_rx, tx))
            .map_err(|e| ClipError::Start(e.to_string()))?;
        let hwnd = ready_rx
            .recv()
            .map_err(|_| ClipError::Start("the thread ended".into()))??;
        Ok(Shared { events, cmds, hwnd })
    }

    pub(crate) fn send(&self, cmd: Cmd) {
        if self.cmds.send(cmd).is_ok() {
            // SAFETY: posting to a window of another thread; a window that is
            // already gone only makes the call fail.
            _ = unsafe { PostMessageW(Some(HWND(self.hwnd as _)), WM_WAKE, WPARAM(0), LPARAM(0)) };
        }
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        self.send(Cmd::Quit);
    }
}

/// The thread's own state, for the window procedure.
struct State {
    hwnd: HWND,
    pid: u32,
    events: broadcast::Sender<LocalClip>,
    cmds: mpsc::Receiver<Cmd>,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

fn run(
    ready: mpsc::SyncSender<Result<isize, ClipError>>,
    cmds: mpsc::Receiver<Cmd>,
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
    STATE.with(|s| {
        *s.borrow_mut() = Some(State {
            hwnd,
            // SAFETY: plain query.
            pid: unsafe { GetCurrentProcessId() },
            events,
            cmds,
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
    // SAFETY: matches the OleInitialize above.
    unsafe { OleUninitialize() };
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
    if owner_pid() == pid {
        return;
    }
    let read = with_open(hwnd, || {
        if hdrop::has_files() {
            hdrop::read_files().map(|f| (!f.is_empty()).then_some(LocalClip::Files(f)))
        } else if hdrop::has_text() {
            hdrop::read_text().map(|t| Some(LocalClip::Text(t)))
        } else {
            Ok(None)
        }
    });
    match read {
        // No subscriber is not an error.
        Ok(Some(c)) => _ = events.send(c),
        Ok(None) => {}
        Err(e) => log(&format!("clip: cannot read the clipboard: {e}")),
    }
}

fn on_commands() {
    loop {
        let next = STATE.with(|s| s.borrow().as_ref().map(|s| (s.hwnd, s.cmds.try_recv())));
        let Some((hwnd, Ok(cmd))) = next else {
            return;
        };
        match cmd {
            Cmd::SetText(text) => {
                if let Err(e) = with_open(hwnd, || hdrop::write_text(&text)) {
                    log(&format!("clip: cannot put text on the clipboard: {e}"));
                }
            }
            Cmd::Quit => {
                // SAFETY: our own window, on its thread; the loop then ends.
                unsafe {
                    _ = RemoveClipboardFormatListener(hwnd);
                    _ = DestroyWindow(hwnd);
                    PostQuitMessage(0);
                }
                return;
            }
        }
    }
}
