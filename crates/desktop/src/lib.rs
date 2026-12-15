//! Following the input desktop.
//!
//! Windows shows the lock/login screen and the UAC prompt on the `Winlogon`
//! desktop and the user's session on `Default`. A thread can only capture
//! (DXGI duplication) or inject (`SendInput`) on the desktop it is attached to,
//! so the host's capture and input threads call [`follow_input_desktop`] to move
//! onto whichever desktop currently receives input.
//!
//! Without the rights to open the input desktop (a non-SYSTEM process while
//! `Winlogon` is up) nothing changes: [`decide`] keeps the current desktop.

use std::cell::Cell;
use windows::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE, HANDLE};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, GetThreadDesktop, GetUserObjectInformationW, OpenInputDesktop, SetThreadDesktop,
    DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, DESKTOP_CREATEWINDOW, DESKTOP_HOOKCONTROL,
    DESKTOP_JOURNALPLAYBACK, DESKTOP_READOBJECTS, DESKTOP_SWITCHDESKTOP, DESKTOP_WRITEOBJECTS,
    HDESK, UOI_NAME,
};
use windows::Win32::System::Threading::GetCurrentThreadId;

/// What a thread should do about the input desktop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Stay on the current desktop.
    Keep,
    /// Attach to the input desktop.
    Switch,
}

#[derive(Debug, thiserror::Error)]
pub enum DesktopError {
    #[error("OpenInputDesktop: {0}")]
    Open(windows::core::Error),
    #[error("SetThreadDesktop: {0}")]
    Set(windows::core::Error),
}

/// Pure decision. `thread` = name of the calling thread's desktop, `input` = name
/// of the input desktop. An unknown input desktop (`None`: no right to open it)
/// keeps the current one; names equal ignoring case keep; otherwise switch.
pub fn decide(thread: Option<&str>, input: Option<&str>) -> Action {
    match (thread, input) {
        (_, None) => Action::Keep,
        (Some(t), Some(i)) if t.eq_ignore_ascii_case(i) => Action::Keep,
        _ => Action::Switch,
    }
}

fn desktop_name(desk: HDESK) -> Option<String> {
    let mut buf = [0u16; 256];
    let mut needed = 0u32;
    unsafe {
        GetUserObjectInformationW(
            HANDLE(desk.0),
            UOI_NAME,
            Some(buf.as_mut_ptr().cast()),
            std::mem::size_of_val(&buf) as u32,
            Some(&mut needed),
        )
        .ok()?;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..len]))
}

/// Name of the desktop receiving input (`Default`, `Winlogon`...), or `None` when
/// this process may not open it.
pub fn input_desktop_name() -> Option<String> {
    let access =
        DESKTOP_ACCESS_FLAGS(GENERIC_READ.0 | DESKTOP_READOBJECTS.0 | DESKTOP_SWITCHDESKTOP.0);
    let desk = unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, access) }.ok()?;
    let name = desktop_name(desk);
    unsafe { _ = CloseDesktop(desk) };
    name
}

/// Name of the calling thread's desktop.
pub fn thread_desktop_name() -> Option<String> {
    // The handle from GetThreadDesktop must not be closed.
    let desk = unsafe { GetThreadDesktop(GetCurrentThreadId()) }.ok()?;
    desktop_name(desk)
}

/// A desktop handle this thread opened and attached to; closed when replaced or
/// when the thread ends (closing fails harmlessly while still in use).
struct Owned(Cell<Option<HDESK>>);

impl Drop for Owned {
    fn drop(&mut self) {
        if let Some(d) = self.0.take() {
            unsafe { _ = CloseDesktop(d) };
        }
    }
}

thread_local! {
    static ATTACHED: Owned = const { Owned(Cell::new(None)) };
}

/// Moves the calling thread onto the input desktop if it is on another one
/// (see [`decide`]). `Ok(true)` = switched, `Ok(false)` = nothing to do.
///
/// The calling thread must not own any window or hook: `SetThreadDesktop` fails
/// (`ERROR_BUSY`) for such threads.
pub fn follow_input_desktop() -> Result<bool, DesktopError> {
    match decide(
        thread_desktop_name().as_deref(),
        input_desktop_name().as_deref(),
    ) {
        Action::Keep => Ok(false),
        Action::Switch => attach_to_input_desktop().map(|()| true),
    }
}

/// Opens the input desktop and attaches the calling thread to it, even when it is
/// already on that desktop. Same thread rule as [`follow_input_desktop`].
pub fn attach_to_input_desktop() -> Result<(), DesktopError> {
    let access = DESKTOP_ACCESS_FLAGS(
        DESKTOP_READOBJECTS.0
            | DESKTOP_WRITEOBJECTS.0
            | DESKTOP_CREATEWINDOW.0
            | DESKTOP_HOOKCONTROL.0
            | DESKTOP_JOURNALPLAYBACK.0
            | DESKTOP_SWITCHDESKTOP.0
            | GENERIC_WRITE.0,
    );
    let desk = unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, access) }
        .map_err(DesktopError::Open)?;
    if let Err(e) = unsafe { SetThreadDesktop(desk) } {
        unsafe { _ = CloseDesktop(desk) };
        return Err(DesktopError::Set(e));
    }
    ATTACHED.with(|a| {
        if let Some(old) = a.0.replace(Some(desk)) {
            unsafe { _ = CloseDesktop(old) };
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_input_desktop_keeps_current() {
        assert_eq!(decide(Some("Default"), None), Action::Keep);
    }

    #[test]
    fn same_desktop_keeps() {
        assert_eq!(decide(Some("Default"), Some("default")), Action::Keep);
    }

    #[test]
    fn uac_or_lock_screen_switches() {
        assert_eq!(decide(Some("Default"), Some("Winlogon")), Action::Switch);
        assert_eq!(decide(Some("Winlogon"), Some("Default")), Action::Switch);
        assert_eq!(decide(None, Some("Default")), Action::Switch);
    }

    #[test]
    fn this_thread_is_on_default() {
        assert_eq!(
            thread_desktop_name()
                .as_deref()
                .map(str::to_lowercase)
                .as_deref(),
            Some("default")
        );
    }

    #[test]
    fn follow_on_same_desktop_is_noop() {
        assert!(!follow_input_desktop().unwrap());
    }

    /// `attach_to_input_desktop` really calls `SetThreadDesktop`: it works on a
    /// window-less thread and fails with `ERROR_BUSY` on one that owns a window.
    #[test]
    fn attach_needs_a_thread_without_windows() {
        use windows::core::w;
        use windows::Win32::Foundation::ERROR_BUSY;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, WINDOW_STYLE,
        };
        std::thread::spawn(|| attach_to_input_desktop().unwrap())
            .join()
            .unwrap();
        std::thread::spawn(|| unsafe {
            let h = CreateWindowExW(
                Default::default(),
                w!("STATIC"),
                w!(""),
                WINDOW_STYLE(0),
                0,
                0,
                1,
                1,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let r = attach_to_input_desktop();
            _ = DestroyWindow(h);
            match r {
                Err(DesktopError::Set(e)) => assert_eq!(e.code(), ERROR_BUSY.to_hresult()),
                other => panic!("expected SetThreadDesktop ERROR_BUSY, got {other:?}"),
            }
        })
        .join()
        .unwrap();
    }
}
