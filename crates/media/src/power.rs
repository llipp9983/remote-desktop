//! Keeping the display on while it is captured. With the display off (power
//! saving) desktop duplication delivers no image at all, so a viewer would wait
//! for a first picture that never comes.

use windows::Win32::System::Power::{SetThreadExecutionState, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED};
use windows::Win32::Foundation::POINT;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_MOVE, MOUSEINPUT,
};
use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, SetCursorPos};

/// Resets the display and sleep idle timers (turns a display that power
/// saving switched off back on). One-shot: call it again within the idle
/// timeout to keep it on; nothing lingers after capture stops.
pub fn keep_awake() {
    // SAFETY: plain call; no ES_CONTINUOUS, so no per-thread state is left.
    unsafe {
        SetThreadExecutionState(ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED);
    }
}

/// Moves the pointer one pixel and puts it back where it was: real input,
/// which wakes a display that `keep_awake` did not. `false` if the input was
/// not accepted (e.g. another desktop has the input).
pub fn nudge_display() -> bool {
    let mut at = POINT::default();
    // SAFETY: plain calls with valid arguments.
    unsafe {
        let had = GetCursorPos(&mut at).is_ok();
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT { dx: 1, dy: 0, mouseData: 0, dwFlags: MOUSEEVENTF_MOVE, time: 0, dwExtraInfo: 0 },
            },
        };
        let sent = SendInput(&[input], std::mem::size_of::<INPUT>() as i32) == 1;
        // Relative moves are accelerated: going back by -1 may not land on the
        // start, so the start is set again.
        if had {
            let _ = SetCursorPos(at.x, at.y);
        }
        sent
    }
}
