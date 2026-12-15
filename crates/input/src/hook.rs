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
/// Left Ctrl scancode: the "menu mask" tapped before a lone Alt's release.
const SC_LCTRL: u16 = 0x1D;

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

fn is_mod(vk: u32) -> bool {
    matches!(
        vk,
        VK_SHIFT | VK_LSHIFT | VK_RSHIFT | VK_CONTROL | VK_LCONTROL | VK_RCONTROL | VK_MENU | VK_LMENU | VK_RMENU | VK_LWIN | VK_RWIN
    )
}

fn is_cas(vk: u32) -> bool {
    is_mod(vk) && vk != VK_LWIN && vk != VK_RWIN
}

/// What the hook should do with one keyboard event.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Decision {
    /// Events to send to the remote, in order.
    pub forward: Vec<InputEvent>,
    /// true = let the local OS see the event (CallNextHookEx); false = swallow.
    pub pass_local: bool,
    /// The game-mode hotkey (Ctrl+Alt+Shift+G) was pressed.
    pub hotkey: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Fwd {
    sc: u16,
    ext: bool,
    vk: u32,
    swallowed: bool,
}

/// Pure per-event state machine behind the hook (no OS calls).
#[derive(Debug, Default)]
pub struct KeyState {
    mods: Mods,
    /// Keys whose key-down was forwarded; their key-up is forwarded too so the
    /// remote never has a stuck key.
    forwarded: Vec<Fwd>,
    /// G swallowed by the hotkey; its key-up is swallowed as well.
    hotkey_g_down: bool,
    /// An Alt was forwarded with nothing else held and no other key has been
    /// forwarded since: releasing it alone would open the remote window's menu bar.
    lone_alt: bool,
}

fn is_alt(vk: u32) -> bool {
    matches!(vk, VK_MENU | VK_LMENU | VK_RMENU)
}

fn key_up(f: &Fwd) -> InputEvent {
    InputEvent::Key { scancode: f.sc, extended: f.ext, down: false }
}

impl KeyState {
    fn track(&mut self, vk: u32, down: bool) {
        let m = &mut self.mods;
        match vk {
            VK_SHIFT | VK_LSHIFT | VK_RSHIFT => m.shift = down,
            VK_CONTROL | VK_LCONTROL | VK_RCONTROL => m.ctrl = down,
            VK_MENU | VK_LMENU | VK_RMENU => m.alt = down,
            VK_LWIN | VK_RWIN => m.win = down,
            _ => {}
        }
    }

    /// Key-ups for everything forwarded and still held; clears tracking.
    /// Called automatically on the first event after the mode drops to 0.
    pub fn release_forwarded(&mut self) -> Vec<InputEvent> {
        let v = self.forwarded.iter().map(key_up).collect();
        self.forwarded.clear();
        self.mods = Mods::default();
        self.hotkey_g_down = false;
        self.lone_alt = false;
        v
    }

    pub fn on_key(&mut self, mode: u8, vk: u32, scancode: u16, extended: bool, down: bool) -> Decision {
        let key = Fwd { sc: scancode, ext: extended, vk, swallowed: false };
        let mut d = Decision { pass_local: true, ..Default::default() };
        if mode == 0 {
            // Focus lost / forwarding off: don't leave the remote with held keys.
            d.forward = self.release_forwarded();
            self.track(vk, down);
            return d;
        }
        let before = self.mods;
        self.track(vk, down);
        if !down {
            if vk == VK_G && self.hotkey_g_down {
                self.hotkey_g_down = false;
                d.pass_local = false;
                return d;
            }
            if let Some(i) = self.forwarded.iter().position(|f| f.sc == key.sc && f.ext == key.ext) {
                let f = self.forwarded.remove(i);
                if is_alt(f.vk) && std::mem::take(&mut self.lone_alt) && mode == 1 {
                    // RDP-style menu mask: a Ctrl tap between Alt down and up keeps
                    // the remote's menu bar from activating (windowed mode only; in
                    // full/game mode a lone Alt goes through untouched).
                    d.forward.push(InputEvent::Key { scancode: SC_LCTRL, extended: false, down: true });
                    d.forward.push(InputEvent::Key { scancode: SC_LCTRL, extended: false, down: false });
                }
                d.forward.push(key_up(&f));
                d.pass_local = !f.swallowed;
            }
            return d;
        }
        if vk == VK_G && self.hotkey_g_down {
            // Auto-repeat of the hotkey's G: keep swallowing, don't re-fire.
            d.pass_local = false;
            return d;
        }
        if vk == VK_G && self.mods.ctrl && self.mods.alt && self.mods.shift {
            self.hotkey_g_down = true;
            d.hotkey = true;
            d.pass_local = false;
            let (held, rest): (Vec<Fwd>, Vec<Fwd>) = self.forwarded.iter().partition(|f| is_cas(f.vk));
            d.forward = held.iter().map(key_up).collect();
            self.forwarded = rest;
            return d;
        }
        let judged = if is_mod(vk) { before } else { self.mods };
        if should_forward(vk, judged, mode) {
            let swallowed = !is_mod(vk) || (mode == 2 && (vk == VK_LWIN || vk == VK_RWIN));
            let f = Fwd { swallowed, ..key };
            let repeat = self.forwarded.iter().any(|g| g.sc == f.sc && g.ext == f.ext);
            if !repeat {
                self.lone_alt = is_alt(vk) && self.forwarded.is_empty();
            }
            self.forwarded.retain(|g| !(g.sc == f.sc && g.ext == f.ext));
            self.forwarded.push(f);
            d.forward.push(InputEvent::Key { scancode, extended, down: true });
            d.pass_local = !swallowed;
        }
        d
    }
}

struct HookState {
    tx: Sender<InputEvent>,
    mode: Arc<AtomicU8>,
    keys: KeyState,
    on_hotkey: Box<dyn Fn() + Send + 'static>,
}

thread_local! {
    static STATE: RefCell<Option<HookState>> = const { RefCell::new(None) };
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
                    let ext = kb.flags.0 & LLKHF_EXTENDED.0 != 0;
                    let mode = st.mode.load(Ordering::Relaxed);
                    let d = st.keys.on_key(mode, kb.vkCode, kb.scanCode as u16, ext, down);
                    let mut ok = true;
                    for ev in d.forward {
                        if st.tx.send(ev).is_err() {
                            ok = false;
                        }
                    }
                    if d.hotkey {
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (st.on_hotkey)()));
                    }
                    // Receiver gone: don't swallow keys nobody will receive.
                    !d.pass_local && ok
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
    /// `on_hotkey` runs on the hook thread when Ctrl+Alt+Shift+G is pressed
    /// (mode != 0, once per press, not on auto-repeat); it must not panic (a
    /// panic is caught and ignored) and must be cheap and non-blocking (e.g. set a flag / send
    /// on a channel). When the mode drops to 0, keys still held on the remote
    /// are released on the next keyboard event.
    pub fn install(
        tx: Sender<InputEvent>,
        mode: Arc<AtomicU8>,
        on_hotkey: Box<dyn Fn() + Send + 'static>,
    ) -> Result<KeyboardHook, InputError> {
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<u32, String>>();
        let thread = std::thread::Builder::new()
            .name("kbd-hook".into())
            .spawn(move || unsafe {
                STATE.with(|s| *s.borrow_mut() = Some(HookState { tx, mode, keys: KeyState::default(), on_hotkey }));
                // Force creation of this thread's message queue before signalling
                // ready, so PostThreadMessageW from Drop can't fail.
                let mut msg = MSG::default();
                let _ = PeekMessageW(&mut msg, None, WM_USER, WM_USER, PM_NOREMOVE);
                let hmod = GetModuleHandleW(None).ok().map(|h| h.into());
                let hook = match SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook_proc), hmod, 0) {
                    Ok(h) => h,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e.to_string()));
                        return;
                    }
                };
                let _ = ready_tx.send(Ok(GetCurrentThreadId()));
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
        let posted = unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)).is_ok() };
        if let Some(t) = self.thread.take() {
            // If the post failed the thread would never exit; don't hang on join.
            if posted {
                let _ = t.join();
            }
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
        let hook = KeyboardHook::install(tx, Arc::new(AtomicU8::new(0)), Box::new(|| {})).unwrap();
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

    const VK_LMENU: u32 = 0xA4;
    const VK_LCONTROL: u32 = 0xA2;
    const VK_LSHIFT: u32 = 0xA0;
    const SC_ALT: u16 = 0x38;
    const SC_TAB: u16 = 0x0F;
    const SC_CTRL: u16 = 0x1D;

    fn key(sc: u16, down: bool) -> InputEvent {
        InputEvent::Key { scancode: sc, extended: false, down }
    }

    #[test]
    fn mode1_alt_tab_alt_forwarded_and_local_tab_local_only() {
        let mut k = KeyState::default();
        let d = k.on_key(1, VK_LMENU, SC_ALT, false, true);
        assert_eq!(d.forward, vec![key(SC_ALT, true)]);
        assert!(d.pass_local);
        let d = k.on_key(1, VK_TAB, SC_TAB, false, true);
        assert!(d.forward.is_empty());
        assert!(d.pass_local);
        // The remote saw a lone Alt (Tab stayed local): mask it so its menu bar
        // does not activate.
        let d = k.on_key(1, VK_LMENU, SC_ALT, false, false);
        assert_eq!(d.forward, vec![key(SC_CTRL, true), key(SC_CTRL, false), key(SC_ALT, false)]);
        assert!(d.pass_local);
    }

    #[test]
    fn mode1_lone_alt_tap_is_masked_with_ctrl() {
        let mut k = KeyState::default();
        k.on_key(1, VK_LMENU, SC_ALT, false, true);
        k.on_key(1, VK_LMENU, SC_ALT, false, true); // auto-repeat
        let d = k.on_key(1, VK_LMENU, SC_ALT, false, false);
        assert_eq!(d.forward, vec![key(SC_CTRL, true), key(SC_CTRL, false), key(SC_ALT, false)]);
        // Alt+A: a real chord, no mask.
        k.on_key(1, VK_LMENU, SC_ALT, false, true);
        k.on_key(1, VK_A, 0x1E, false, true);
        k.on_key(1, VK_A, 0x1E, false, false);
        let d = k.on_key(1, VK_LMENU, SC_ALT, false, false);
        assert_eq!(d.forward, vec![key(SC_ALT, false)]);
        // Shift held first (e.g. Alt+Shift): not a lone tap.
        k.on_key(1, VK_LSHIFT, 0x2A, false, true);
        k.on_key(1, VK_LMENU, SC_ALT, false, true);
        let d = k.on_key(1, VK_LMENU, SC_ALT, false, false);
        assert_eq!(d.forward, vec![key(SC_ALT, false)]);
    }

    #[test]
    fn mode2_lone_alt_tap_is_not_masked() {
        let mut k = KeyState::default();
        k.on_key(2, VK_LMENU, SC_ALT, false, true);
        let d = k.on_key(2, VK_LMENU, SC_ALT, false, false);
        assert_eq!(d.forward, vec![key(SC_ALT, false)]);
    }

    #[test]
    fn hotkey_swallows_g_and_releases_modifiers() {
        let mut k = KeyState::default();
        for (vk, sc) in [(VK_LCONTROL, 0x1D), (VK_LMENU, SC_ALT), (VK_LSHIFT, 0x2A)] {
            let d = k.on_key(1, vk, sc, false, true);
            assert!(d.pass_local && d.forward == vec![key(sc, true)]);
        }
        let d = k.on_key(1, VK_G, 0x22, false, true);
        assert!(d.hotkey);
        assert!(!d.pass_local);
        assert_eq!(d.forward, vec![key(0x1D, false), key(SC_ALT, false), key(0x2A, false)]);
        let d = k.on_key(1, VK_G, 0x22, false, false);
        assert!(!d.pass_local && d.forward.is_empty() && !d.hotkey);
        // Later modifier releases were already sent to the remote; local only.
        let d = k.on_key(1, VK_LCONTROL, 0x1D, false, false);
        assert!(d.pass_local && d.forward.is_empty());
    }

    #[test]
    fn hotkey_does_not_refire_on_auto_repeat() {
        let mut k = KeyState::default();
        for (vk, sc) in [(VK_LCONTROL, 0x1D), (VK_LMENU, SC_ALT), (VK_LSHIFT, 0x2A)] {
            k.on_key(1, vk, sc, false, true);
        }
        assert!(k.on_key(1, VK_G, 0x22, false, true).hotkey);
        let d = k.on_key(1, VK_G, 0x22, false, true);
        assert!(!d.hotkey && !d.pass_local && d.forward.is_empty());
        k.on_key(1, VK_G, 0x22, false, false);
        assert!(k.on_key(1, VK_G, 0x22, false, true).hotkey);
    }

    #[test]
    fn mode2_win_forwarded_not_local() {
        let mut k = KeyState::default();
        let d = k.on_key(2, VK_LWIN, 0x5B, true, true);
        assert_eq!(d.forward, vec![InputEvent::Key { scancode: 0x5B, extended: true, down: true }]);
        assert!(!d.pass_local);
        let d = k.on_key(2, VK_LWIN, 0x5B, true, false);
        assert!(!d.pass_local && d.forward.len() == 1);
    }

    #[test]
    fn mode_drop_to_zero_releases_forwarded() {
        let mut k = KeyState::default();
        k.on_key(1, VK_A, 0x1E, false, true);
        let d = k.on_key(0, VK_A, 0x1E, false, false);
        assert_eq!(d.forward, vec![key(0x1E, false)]);
        assert!(d.pass_local);
        assert!(k.release_forwarded().is_empty());
    }
}
