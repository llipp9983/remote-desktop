use crate::InputError;
use proto::InputEvent;
use std::cell::RefCell;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::thread::JoinHandle;
use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::*;

const VK_SHIFT: u32 = 0x10;
const VK_CONTROL: u32 = 0x11;
const VK_MENU: u32 = 0x12;
const VK_TAB: u32 = 0x09;
const VK_ESCAPE: u32 = 0x1B;
const VK_DELETE: u32 = 0x2E;
const VK_G: u32 = 0x47;
const VK_LWIN: u32 = 0x5B;
const VK_RWIN: u32 = 0x5C;
const VK_LSHIFT: u32 = 0xA0;
const VK_RSHIFT: u32 = 0xA1;
const VK_LCONTROL: u32 = 0xA2;
const VK_RCONTROL: u32 = 0xA3;
const VK_LMENU: u32 = 0xA4;
const VK_RMENU: u32 = 0xA5;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Mods {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub win: bool,
}

/// Decide whether a key press should be captured and sent to the remote PC.
/// `mode`: 0 = off, 1 = normal (window focused), 2 = full (fullscreen / game mode).
pub fn should_forward(vk: u32, mods: Mods, mode: u8) -> bool {
    if mode == 0 || mode > 2 {
        return false;
    }
    // App hotkey (game mode toggle) always stays local.
    if vk == VK_G && mods.ctrl && mods.alt && mods.shift {
        return false;
    }
    // Ctrl+Alt+Del can't be intercepted; never try to forward its Del.
    if vk == VK_DELETE && mods.ctrl && mods.alt {
        return false;
    }
    if mode == 1 {
        if vk == VK_LWIN || vk == VK_RWIN || mods.win {
            return false;
        }
        if mods.alt && (vk == VK_TAB || vk == VK_ESCAPE) {
            return false;
        }
    }
    true
}

struct HookState {
    tx: Sender<InputEvent>,
    mode: Arc<AtomicU8>,
    mods: Mods,
    /// (scancode, extended) pairs whose key-down was forwarded; their key-up
    /// must be forwarded too so the remote never has a stuck key.
    forwarded: Vec<(u16, bool)>,
}

thread_local! {
    static STATE: RefCell<Option<HookState>> = const { RefCell::new(None) };
}

fn track_mods(m: &mut Mods, vk: u32, down: bool) {
    match vk {
        VK_SHIFT | VK_LSHIFT | VK_RSHIFT => m.shift = down,
        VK_CONTROL | VK_LCONTROL | VK_RCONTROL => m.ctrl = down,
        VK_MENU | VK_LMENU | VK_RMENU => m.alt = down,
        VK_LWIN | VK_RWIN => m.win = down,
        _ => {}
    }
}

unsafe extern "system" fn hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let kb = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
        if kb.flags.0 & LLKHF_INJECTED.0 == 0 {
            let msg = wparam.0 as u32;
            let down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
            let up = msg == WM_KEYUP || msg == WM_SYSKEYUP;
            if down || up {
                let swallow = STATE.with(|s| {
                    let mut s = s.borrow_mut();
                    let Some(st) = s.as_mut() else { return false };
                    let vk = kb.vkCode;
                    let key = (kb.scanCode as u16, kb.flags.0 & LLKHF_EXTENDED.0 != 0);
                    // Modifiers as they were before this event, so a modifier's
                    // own press is judged without itself counting.
                    let before = st.mods;
                    track_mods(&mut st.mods, vk, down);
                    let fwd = if down {
                        let mods = if matches!(vk, VK_SHIFT | VK_LSHIFT | VK_RSHIFT | VK_CONTROL | VK_LCONTROL | VK_RCONTROL | VK_MENU | VK_LMENU | VK_RMENU | VK_LWIN | VK_RWIN) {
                            before
                        } else {
                            st.mods
                        };
                        should_forward(vk, mods, st.mode.load(Ordering::Relaxed))
                    } else {
                        st.forwarded.contains(&key)
                    };
                    if !fwd {
                        return false;
                    }
                    if down {
                        if !st.forwarded.contains(&key) {
                            st.forwarded.push(key);
                        }
                    } else {
                        st.forwarded.retain(|k| *k != key);
                    }
                    let _ = st.tx.send(InputEvent::Key { scancode: key.0, extended: key.1, down });
                    true
                });
                if swallow {
                    return LRESULT(1);
                }
            }
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

/// Low-level keyboard hook running on its own message-loop thread.
pub struct KeyboardHook {
    thread_id: u32,
    thread: Option<JoinHandle<()>>,
}

impl KeyboardHook {
    pub fn install(tx: Sender<InputEvent>, mode: Arc<AtomicU8>) -> Result<KeyboardHook, InputError> {
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<u32, String>>();
        let thread = std::thread::Builder::new()
            .name("kbd-hook".into())
            .spawn(move || unsafe {
                STATE.with(|s| {
                    *s.borrow_mut() = Some(HookState { tx, mode, mods: Mods::default(), forwarded: Vec::new() })
                });
                let hmod = GetModuleHandleW(None).ok().map(|h| h.into());
                let hook = match SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook_proc), hmod, 0) {
                    Ok(h) => h,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e.to_string()));
                        return;
                    }
                };
                let _ = ready_tx.send(Ok(GetCurrentThreadId()));
                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                let _ = UnhookWindowsHookEx(hook);
                STATE.with(|s| *s.borrow_mut() = None);
            })
            .map_err(|e| InputError::Hook(e.to_string()))?;
        match ready_rx.recv() {
            Ok(Ok(thread_id)) => Ok(KeyboardHook { thread_id, thread: Some(thread) }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(InputError::Hook(e))
            }
            Err(_) => Err(InputError::Hook("hook thread died".into())),
        }
    }
}

impl Drop for KeyboardHook {
    fn drop(&mut self) {
        unsafe {
            let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const VK_LWIN: u32 = 0x5B;
    const VK_A: u32 = 0x41;
    const VK_G: u32 = 0x47;
    const VK_TAB: u32 = 0x09;
    const VK_ESCAPE: u32 = 0x1B;
    const VK_DELETE: u32 = 0x2E;
    const NONE: Mods = Mods { ctrl: false, alt: false, shift: false, win: false };

    #[test]
    fn mode1_win_blocked_a_forwarded() {
        assert!(!should_forward(VK_LWIN, NONE, 1));
        assert!(should_forward(VK_A, NONE, 1));
    }
    #[test]
    fn mode1_alt_tab_and_alt_esc_pass_local() {
        let alt = Mods { alt: true, ..NONE };
        assert!(!should_forward(VK_TAB, alt, 1));
        assert!(!should_forward(VK_ESCAPE, alt, 1));
        assert!(should_forward(VK_TAB, NONE, 1));
    }
    #[test]
    fn mode2_forwards_win_and_alt_tab() {
        assert!(should_forward(VK_LWIN, NONE, 2));
        assert!(should_forward(VK_TAB, Mods { alt: true, ..NONE }, 2));
    }
    #[test]
    fn game_mode_hotkey_never_forwarded() {
        let m = Mods { ctrl: true, alt: true, shift: true, win: false };
        assert!(!should_forward(VK_G, m, 1));
        assert!(!should_forward(VK_G, m, 2));
        assert!(should_forward(VK_G, NONE, 2));
    }
    #[test]
    fn install_and_drop_hook() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let hook = KeyboardHook::install(tx, Arc::new(AtomicU8::new(0))).unwrap();
        drop(hook);
    }
    #[test]
    fn mode0_never_forwards() {
        assert!(!should_forward(VK_A, NONE, 0));
        assert!(!should_forward(VK_LWIN, NONE, 0));
    }
    #[test]
    fn ctrl_alt_del_not_forwarded() {
        let m = Mods { ctrl: true, alt: true, ..NONE };
        assert!(!should_forward(VK_DELETE, m, 2));
    }
}
