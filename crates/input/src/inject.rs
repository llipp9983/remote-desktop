use crate::map::{abs_to_sendinput, Rect};
use crate::InputError;
use proto::{InputEvent, MouseBtn};
use std::sync::Mutex;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

#[derive(Default)]
struct Pressed {
    keys: Vec<(u16, bool)>,
    buttons: Vec<MouseBtn>,
}

/// Injects remote input events with SendInput. Tracks what it pressed so
/// `release_all` can undo it when the session ends.
pub struct Injector {
    monitor: Rect,
    pressed: Mutex<Pressed>,
}

fn virtual_desk() -> Rect {
    unsafe {
        Rect {
            x: GetSystemMetrics(SM_XVIRTUALSCREEN),
            y: GetSystemMetrics(SM_YVIRTUALSCREEN),
            w: GetSystemMetrics(SM_CXVIRTUALSCREEN),
            h: GetSystemMetrics(SM_CYVIRTUALSCREEN),
        }
    }
}

fn mouse_input(dx: i32, dy: i32, data: u32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT { dx, dy, mouseData: data, dwFlags: flags, time: 0, dwExtraInfo: crate::hook::INJECT_TAG },
        },
    }
}

fn key_input(scancode: u16, extended: bool, down: bool) -> INPUT {
    let mut flags = KEYEVENTF_SCANCODE;
    if extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if !down {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT { wVk: VIRTUAL_KEY(0), wScan: scancode, dwFlags: flags, time: 0, dwExtraInfo: crate::hook::INJECT_TAG },
        },
    }
}

fn button_input(button: MouseBtn, down: bool) -> INPUT {
    let (flag, data) = match (button, down) {
        (MouseBtn::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
        (MouseBtn::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
        (MouseBtn::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
        (MouseBtn::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
        (MouseBtn::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
        (MouseBtn::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
        (MouseBtn::X1, true) => (MOUSEEVENTF_XDOWN, 1),
        (MouseBtn::X1, false) => (MOUSEEVENTF_XUP, 1),
        (MouseBtn::X2, true) => (MOUSEEVENTF_XDOWN, 2),
        (MouseBtn::X2, false) => (MOUSEEVENTF_XUP, 2),
    };
    mouse_input(0, 0, data, flag)
}

fn send(inputs: &[INPUT]) -> Result<(), InputError> {
    if inputs.is_empty() {
        return Ok(());
    }
    let n = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
    if n as usize == inputs.len() {
        Ok(())
    } else {
        Err(InputError::SendInput(n, inputs.len() as u32))
    }
}

impl Injector {
    pub fn new(monitor: Rect) -> Injector {
        Injector { monitor, pressed: Mutex::new(Pressed::default()) }
    }

    pub fn set_monitor(&mut self, monitor: Rect) {
        self.monitor = monitor;
    }

    pub fn inject(&self, ev: &InputEvent) -> Result<(), InputError> {
        match *ev {
            InputEvent::MouseAbs { x, y } => {
                let (ax, ay) = abs_to_sendinput(x, y, self.monitor, virtual_desk());
                send(&[mouse_input(
                    ax,
                    ay,
                    0,
                    MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                )])
            }
            InputEvent::MouseRel { dx, dy } => send(&[mouse_input(dx, dy, 0, MOUSEEVENTF_MOVE)]),
            InputEvent::MouseButton { button, down } => {
                {
                    let mut p = self.pressed.lock().unwrap();
                    p.buttons.retain(|b| *b != button);
                    if down {
                        p.buttons.push(button);
                    }
                }
                send(&[button_input(button, down)])
            }
            InputEvent::Wheel { dx, dy } => {
                let mut v = Vec::new();
                if dy != 0 {
                    v.push(mouse_input(0, 0, dy as i32 as u32, MOUSEEVENTF_WHEEL));
                }
                if dx != 0 {
                    v.push(mouse_input(0, 0, dx as i32 as u32, MOUSEEVENTF_HWHEEL));
                }
                send(&v)
            }
            InputEvent::Key { scancode, extended, down } => {
                {
                    let mut p = self.pressed.lock().unwrap();
                    p.keys.retain(|k| *k != (scancode, extended));
                    if down {
                        p.keys.push((scancode, extended));
                    }
                }
                send(&[key_input(scancode, extended, down)])
            }
        }
    }

    /// Release every key and button this injector pressed and has not released.
    pub fn release_all(&self) {
        let (keys, buttons) = {
            let mut p = self.pressed.lock().unwrap();
            (std::mem::take(&mut p.keys), std::mem::take(&mut p.buttons))
        };
        let mut v: Vec<INPUT> = keys.into_iter().map(|(sc, ext)| key_input(sc, ext, false)).collect();
        v.extend(buttons.into_iter().map(|b| button_input(b, false)));
        let _ = send(&v);
    }

    /// Records a key as pressed without sending it (tests of the tracking).
    #[cfg(test)]
    pub(crate) fn track_key_for_test(&self, scancode: u16, extended: bool) {
        self.pressed.lock().unwrap().keys.push((scancode, extended));
    }

    /// Keys plus buttons currently tracked as pressed.
    #[cfg(test)]
    pub(crate) fn pressed_count_for_test(&self) -> usize {
        let p = self.pressed.lock().unwrap();
        p.keys.len() + p.buttons.len()
    }
}

impl Drop for Injector {
    fn drop(&mut self) {
        self.release_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::POINT;

    #[test]
    fn release_all_clears_tracking() {
        let inj = Injector::new(Rect { x: 0, y: 0, w: 1920, h: 1080 });
        {
            let mut p = inj.pressed.lock().unwrap();
            p.keys.push((0x2A, false));
        }
        inj.release_all();
        assert!(inj.pressed.lock().unwrap().keys.is_empty());
    }

    #[test]
    #[ignore]
    fn inject_moves_cursor() {
        let (w, h) = unsafe {
            (GetSystemMetrics(windows::Win32::UI::WindowsAndMessaging::SM_CXSCREEN),
             GetSystemMetrics(windows::Win32::UI::WindowsAndMessaging::SM_CYSCREEN))
        };
        let mut orig = POINT::default();
        unsafe { windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut orig).unwrap() };
        let inj = Injector::new(Rect { x: 0, y: 0, w, h });
        inj.inject(&InputEvent::MouseAbs { x: 32768, y: 32768 }).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(100));
        let mut p = POINT::default();
        unsafe { windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut p).unwrap() };
        unsafe { let _ = windows::Win32::UI::WindowsAndMessaging::SetCursorPos(orig.x, orig.y); }
        assert!((p.x - w / 2).abs() <= 2, "x {} vs {}", p.x, w / 2);
        assert!((p.y - h / 2).abs() <= 2, "y {} vs {}", p.y, h / 2);
    }
}
