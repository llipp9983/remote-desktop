//! The notification-area (tray) icon: the main window's [X] hides it there.
//! Click: show the window again. Right-click: [ONVIA 열기] / [종료].
//! A thread of its own runs a message-only window for the icon's messages.
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::OnceLock;
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    Show,
    Quit,
}

const WM_TRAY: u32 = WM_APP + 1;
/// Posted to the icon's window: show the "still running" balloon.
const WM_NOTE: u32 = WM_APP + 2;
const ID_OPEN: usize = 1;
const ID_QUIT: usize = 2;

struct Shared {
    tx: Sender<Event>,
    wake: Box<dyn Fn() + Send + Sync>,
}
static SHARED: OnceLock<Shared> = OnceLock::new();
/// Sent by Explorer when it (re)starts: the icon must be added again.
static TASKBAR_CREATED: OnceLock<u32> = OnceLock::new();

pub struct Tray {
    hwnd: isize,
    pub events: Receiver<Event>,
}

impl Tray {
    /// Adds the icon. `wake` is called after each event (repaint the app).
    pub fn start(wake: impl Fn() + Send + Sync + 'static) -> Option<Tray> {
        let (tx, events) = channel();
        if SHARED.set(Shared { tx, wake: Box::new(wake) }).is_err() {
            return None; // one tray per process
        }
        let (htx, hrx) = channel();
        std::thread::Builder::new()
            .name("tray".into())
            .spawn(move || unsafe { run(htx) })
            .ok()?;
        let hwnd = hrx.recv().ok()??;
        Some(Tray { hwnd, events })
    }

    /// The balloon that says ONVIA keeps running here. `hidden`: the icon is
    /// behind the taskbar's ^ (the balloon says where, and how to keep it shown).
    pub fn note_still_running(&self, hidden: bool) {
        unsafe {
            let _ = PostMessageW(Some(HWND(self.hwnd as _)), WM_NOTE, WPARAM(hidden as usize), LPARAM(0));
        }
    }

    /// Whether Windows keeps the icon among the hidden icons (behind ^), as it
    /// does with new icons by default. Only the person can move it out.
    pub fn icon_hidden(&self) -> bool {
        #[repr(C)]
        struct Id {
            size: u32,
            hwnd: isize,
            id: u32,
            guid: windows::core::GUID,
        }
        #[link(name = "shell32")]
        extern "system" {
            fn Shell_NotifyIconGetRect(id: *const Id, rect: *mut windows::Win32::Foundation::RECT) -> i32;
        }
        let id = Id { size: std::mem::size_of::<Id>() as u32, hwnd: self.hwnd, id: 1, guid: Default::default() };
        let mut rect = Default::default();
        // S_FALSE (1): the icon is in the overflow area; the rect is the ^ button.
        unsafe { Shell_NotifyIconGetRect(&id, &mut rect) == 1 }
    }

    /// Takes the icon away now (before the process ends).
    pub fn remove(&self) {
        unsafe {
            let _ = SendMessageW(HWND(self.hwnd as _), WM_CLOSE, None, None);
        }
    }
}

fn data(hwnd: HWND) -> NOTIFYICONDATAW {
    let mut d = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        ..Default::default()
    };
    d.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    d.uCallbackMessage = WM_TRAY;
    unsafe {
        let module = GetModuleHandleW(None).unwrap_or_default();
        // Icon resource 1 (remote.rc), at the small-icon size.
        if let Ok(h) = LoadImageW(
            Some(module.into()),
            PCWSTR(1 as _),
            IMAGE_ICON,
            GetSystemMetrics(SM_CXSMICON),
            GetSystemMetrics(SM_CYSMICON),
            LR_DEFAULTCOLOR,
        ) {
            d.hIcon = HICON(h.0);
        }
    }
    copy(&mut d.szTip, "ONVIA");
    d
}

fn copy(dst: &mut [u16], text: &str) {
    let src: Vec<u16> = text.encode_utf16().take(dst.len() - 1).collect();
    dst[..src.len()].copy_from_slice(&src);
    dst[src.len()] = 0;
}

fn add(hwnd: HWND) {
    unsafe {
        let _ = Shell_NotifyIconW(NIM_ADD, &data(hwnd));
    }
}

fn send(e: Event) {
    if let Some(s) = SHARED.get() {
        let _ = s.tx.send(e);
        (s.wake)();
    }
}

unsafe fn run(ready: Sender<Option<isize>>) {
    let module = GetModuleHandleW(None).unwrap_or_default();
    let class = w!("ONVIA.Tray");
    let wc = WNDCLASSW { lpfnWndProc: Some(proc), hInstance: module.into(), lpszClassName: class, ..Default::default() };
    RegisterClassW(&wc);
    let _ = TASKBAR_CREATED.set(RegisterWindowMessageW(w!("TaskbarCreated")));
    let hwnd = match CreateWindowExW(
        WINDOW_EX_STYLE(0),
        class,
        w!("ONVIA tray"),
        WINDOW_STYLE(0),
        0,
        0,
        0,
        0,
        Some(HWND_MESSAGE),
        None,
        Some(module.into()),
        None,
    ) {
        Ok(h) => h,
        Err(e) => {
            crate::log!("tray: cannot create its window: {e}");
            let _ = ready.send(None);
            return;
        }
    };
    add(hwnd);
    let _ = ready.send(Some(hwnd.0 as isize));
    let mut msg = MSG::default();
    while GetMessageW(&mut msg, None, 0, 0).as_bool() {
        let _ = TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_TRAY => {
            match lp.0 as u32 {
                WM_LBUTTONUP | WM_LBUTTONDBLCLK => send(Event::Show),
                WM_RBUTTONUP | WM_CONTEXTMENU => menu(hwnd),
                _ => {}
            }
            LRESULT(0)
        }
        WM_NOTE => {
            let mut d = data(hwnd);
            d.uFlags = NIF_INFO;
            d.dwInfoFlags = NIIF_INFO;
            copy(&mut d.szInfoTitle, "ONVIA는 알림 영역에서 계속 실행됩니다");
            copy(
                &mut d.szInfo,
                if wp.0 != 0 {
                    "작업 표시줄 오른쪽 아래 ^ 를 누르면 ONVIA 아이콘이 있습니다. 그 아이콘을 시계 옆으로 끌어 두면 항상 보입니다."
                } else {
                    "다른 컴퓨터에서 계속 연결할 수 있습니다. 시계 옆 ONVIA 아이콘을 누르면 창이 다시 열립니다."
                },
            );
            let _ = Shell_NotifyIconW(NIM_MODIFY, &d);
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = Shell_NotifyIconW(NIM_DELETE, &data(hwnd));
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        m if Some(&m) == TASKBAR_CREATED.get() => {
            add(hwnd);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

unsafe fn menu(hwnd: HWND) {
    let Ok(m) = CreatePopupMenu() else { return };
    let _ = AppendMenuW(m, MF_STRING, ID_OPEN, &HSTRING::from("ONVIA 열기"));
    let _ = AppendMenuW(m, MF_SEPARATOR, 0, None);
    let _ = AppendMenuW(m, MF_STRING, ID_QUIT, &HSTRING::from("종료"));
    let _ = SetMenuDefaultItem(m, ID_OPEN as u32, 0);
    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    // The menu closes on a click elsewhere only if our window is in front.
    let _ = SetForegroundWindow(hwnd);
    let chosen = TrackPopupMenu(m, TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY, pt.x, pt.y, None, hwnd, None);
    let _ = DestroyMenu(m);
    match chosen.0 as usize {
        ID_OPEN => send(Event::Show),
        ID_QUIT => send(Event::Quit),
        _ => {}
    }
}
