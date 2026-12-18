use crate::InputError;
use proto::InputEvent;
use std::cell::RefCell;
use std::sync::atomic::{AtomicIsize, AtomicU32, AtomicU8, Ordering};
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
const VK_F: u32 = 0x46;
const VK_END: u32 = 0x23;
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

/// `dwExtraInfo` of every event our own injector sends: the hook skips only
/// these (a host on the same PC must not loop), and forwards input other
/// programs inject (a PC driven through another remote tool still works).
pub const INJECT_TAG: usize = 0x524D_5444; // "RMTD"

/// The viewer's own key combinations: they never reach the remote PC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hotkey {
    /// Ctrl+Alt+Shift+G: game mode on/off.
    Game,
    /// Ctrl+Alt+Shift+F: fullscreen on/off.
    Fullscreen,
    /// Ctrl+Alt+End: Ctrl+Alt+Del on the remote PC (the local one cannot be stopped).
    SecureAttention,
}

impl Hotkey {
    /// The hotkey `vk` makes with `mods` held, if any.
    pub fn of(vk: u32, mods: Mods) -> Option<Hotkey> {
        match vk {
            VK_G if mods.ctrl && mods.alt && mods.shift => Some(Hotkey::Game),
            VK_F if mods.ctrl && mods.alt && mods.shift => Some(Hotkey::Fullscreen),
            VK_END if mods.ctrl && mods.alt => Some(Hotkey::SecureAttention),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Mods {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub win: bool,
}

/// Decide whether a key press should be captured and sent to the remote PC.
/// `mode`: 0 = off, 1 = normal (window focused), 2 = full (fullscreen / game mode).
/// The Windows key goes to the remote PC whenever the window is focused (Win+Tab
/// and the like work there); in a normal window Alt+Tab and Alt+Esc stay local
/// so the user can always switch away.
pub fn should_forward(vk: u32, mods: Mods, mode: u8) -> bool {
    if mode == 0 || mode > 2 {
        return false;
    }
    // The viewer's own hotkeys always stay local.
    if Hotkey::of(vk, mods).is_some() {
        return false;
    }
    // Ctrl+Alt+Del can't be intercepted; never try to forward its Del.
    if vk == VK_DELETE && mods.ctrl && mods.alt {
        return false;
    }
    if mode == 1 && mods.alt && (vk == VK_TAB || vk == VK_ESCAPE) {
        return false;
    }
    true
}

fn is_mod(vk: u32) -> bool {
    matches!(
        vk,
        VK_SHIFT | VK_LSHIFT | VK_RSHIFT | VK_CONTROL | VK_LCONTROL | VK_RCONTROL | VK_MENU | VK_LMENU | VK_RMENU | VK_LWIN | VK_RWIN
    )
}

/// A Shift with the extended flag. Two things look like this:
/// - the keyboard's own "fake shift" (E0 2A / E0 AA, E0 36 / E0 B6) wrapped
///   around a navigation key pressed with NumLock on or Shift held: not a real
///   key, never to reach the remote (sent, Shift+Home would lose its Shift);
/// - on some PCs, the real right Shift (the hook reports it extended).
///
/// [`KeyState`] tells them apart by what is next to it: a fake one comes
/// right before or right after an extended navigation key ([`FAKE_GAP`]).
pub fn is_extended_shift(vk: u32, scancode: u16, extended: bool) -> bool {
    extended && matches!(vk, VK_SHIFT | VK_LSHIFT | VK_RSHIFT) && matches!(scancode, 0x2A | 0x36)
}

/// The keys the keyboard wraps in fake shifts (with the extended flag):
/// PgUp, PgDn, End, Home, the arrows, Insert, Delete, numpad /.
fn is_nav(vk: u32) -> bool {
    matches!(vk, 0x21..=0x28 | 0x2D | 0x2E | 0x6F)
}

/// Longest time (ms, the hook's clock) between a fake shift and its
/// navigation key: the keyboard sends them together, a person never types
/// Shift and an arrow this close. The clock ticks in about 16 ms steps.
pub const FAKE_GAP: u32 = 16;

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
    /// One of the viewer's hotkeys was pressed.
    pub hotkey: Option<Hotkey>,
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
    /// The key swallowed by a hotkey (vk); its repeats and key-up are swallowed too.
    hotkey_down: Option<u32>,
    /// An Alt was forwarded with nothing else held and no other key has been
    /// forwarded since: releasing it alone would open the remote window's menu bar.
    lone_alt: bool,
    /// The previous event: (vk, extended, time).
    prev: Option<(u32, bool, u32)>,
    /// An extended Shift forwarded as real by the previous event: undone if a
    /// navigation key follows at once (it was fake after all).
    maybe_fake: Option<MaybeFake>,
    /// Time for [`on_key`](Self::on_key) (no clock): 100 ms per event.
    clock: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MaybeFake {
    vk: u32,
    sc: u16,
    down: bool,
    time: u32,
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
        self.hotkey_down = None;
        self.lone_alt = false;
        v
    }

    /// [`on_key_at`](Self::on_key_at) with events 100 ms apart (tests).
    pub fn on_key(&mut self, mode: u8, vk: u32, scancode: u16, extended: bool, down: bool) -> Decision {
        self.clock = self.clock.wrapping_add(100);
        self.on_key_at(mode, vk, scancode, extended, down, self.clock)
    }

    /// One keyboard event; `time` = the hook's timestamp (ms).
    pub fn on_key_at(&mut self, mode: u8, vk: u32, scancode: u16, extended: bool, down: bool, time: u32) -> Decision {
        let prev = self.prev.replace((vk, extended, time));
        let maybe_fake = self.maybe_fake.take();
        let close = |t: u32| time.wrapping_sub(t) <= FAKE_GAP;
        if is_extended_shift(vk, scancode, extended) {
            if prev.is_some_and(|(pvk, pext, pt)| pext && is_nav(pvk) && close(pt)) {
                // Right after a navigation key: the keyboard's fake shift.
                return Decision { pass_local: true, ..Default::default() };
            }
            // A real Shift (or a fake one before its navigation key, undone
            // then). Sent as the plain key: the remote PC has no use for the flag.
            let d = self.decide(mode, vk, scancode, false, down);
            if mode != 0 && d.forward.last() == Some(&InputEvent::Key { scancode, extended: false, down }) {
                self.maybe_fake = Some(MaybeFake { vk, sc: scancode, down, time });
            }
            return d;
        }
        let mut undo = Vec::new();
        if let Some(f) = maybe_fake.filter(|f| extended && down && is_nav(vk) && close(f.time)) {
            // The Shift just sent was the keyboard's fake one: take it back.
            self.track(f.vk, !f.down);
            if f.down {
                self.forwarded.retain(|g| !(g.sc == f.sc && !g.ext));
            } else {
                self.forwarded.push(Fwd { sc: f.sc, ext: false, vk: f.vk, swallowed: false });
            }
            undo.push(InputEvent::Key { scancode: f.sc, extended: false, down: !f.down });
        }
        let mut d = self.decide(mode, vk, scancode, extended, down);
        if !undo.is_empty() {
            undo.append(&mut d.forward);
            d.forward = undo;
        }
        d
    }

    fn decide(&mut self, mode: u8, vk: u32, scancode: u16, extended: bool, down: bool) -> Decision {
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
            if self.hotkey_down == Some(vk) {
                self.hotkey_down = None;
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
        if self.hotkey_down == Some(vk) {
            // Auto-repeat of the hotkey's key: keep swallowing, don't re-fire.
            d.pass_local = false;
            return d;
        }
        if let Some(h) = Hotkey::of(vk, self.mods) {
            self.hotkey_down = Some(vk);
            d.hotkey = Some(h);
            d.pass_local = false;
            let (held, rest): (Vec<Fwd>, Vec<Fwd>) = self.forwarded.iter().partition(|f| is_cas(f.vk));
            d.forward = held.iter().map(key_up).collect();
            self.forwarded = rest;
            return d;
        }
        let judged = if is_mod(vk) { before } else { self.mods };
        if should_forward(vk, judged, mode) {
            let swallowed = !is_mod(vk) || vk == VK_LWIN || vk == VK_RWIN;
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

/// What the hook saw, for the log (a keyboard that "does nothing" must leave a trace).
#[derive(Debug, Default)]
pub struct KeyStats {
    /// Key events the hook was called with (ours skipped).
    pub seen: AtomicU32,
    /// Of those, injected by another program (another remote tool, a macro app).
    pub injected: AtomicU32,
    /// Events sent to the remote PC.
    pub forwarded: AtomicU32,
    /// Lines written to the keyboard log (capped at [`MOD_LOG_LIMIT`]).
    pub logged: AtomicU32,
}

/// The scancode to send for a key: the hook's own, or when it is 0 (keys sent
/// by a program as a virtual-key only, e.g. keyboard-security or remote-
/// management software re-sending what is typed) the one Windows maps the key
/// to. `mapped` is `MapVirtualKeyW(vk, MAPVK_VK_TO_VSC_EX)`: `0xE0xx` for an
/// extended key. Sent as 0, the remote PC would press nothing.
pub fn fill_scancode(scancode: u16, extended: bool, mapped: u32) -> (u16, bool) {
    if scancode != 0 || mapped == 0 {
        return (scancode, extended);
    }
    ((mapped & 0xFF) as u16, extended || mapped & 0xFF00 == 0xE000)
}

/// Lines for the keyboard log (the hook process's stderr) about modifier keys
/// only: letters and digits are never written.
const MOD_LOG_LIMIT: u32 = 400;

fn diag(line: std::fmt::Arguments) {
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() % 100_000_000)
        .unwrap_or(0);
    eprintln!("[{:>5}.{:03}] {line}", t / 1000 % 100_000, t % 1000);
}

/// Whether the hook must skip this event: only input our own injector sent.
pub fn is_own_injection(flags: u32, extra_info: usize) -> bool {
    flags & LLKHF_INJECTED.0 != 0 && extra_info == INJECT_TAG
}

struct HookState {
    tx: Sender<InputEvent>,
    mode: Arc<AtomicU8>,
    /// The viewer's process and its session window (0 = not known yet): keys
    /// are taken only while that window is in the foreground (see
    /// [`effective_mode`]).
    owner: Option<(u32, Arc<AtomicIsize>)>,
    keys: KeyState,
    on_hotkey: Box<dyn Fn(Hotkey) + Send + 'static>,
    stats: Arc<KeyStats>,
}

thread_local! {
    static STATE: RefCell<Option<HookState>> = const { RefCell::new(None) };
}

/// The mode the hook acts on. With an `owner` pid, 0 unless the foreground
/// window (`foreground` = its pid and handle) is the owner's, and, once the
/// session's `window` is known (non-zero), that very window: the viewer tells
/// its mode only when it redraws, which can come late after another window
/// took the focus (another program's, or the viewer's other session window);
/// meanwhile keys typed there would go to this session's remote PC.
pub fn effective_mode(mode: u8, owner: Option<u32>, window: isize, foreground: Option<(u32, isize)>) -> u8 {
    let Some(o) = owner else { return mode };
    match foreground {
        Some((pid, hwnd)) if pid == o && (window == 0 || hwnd == window) => mode,
        _ => 0,
    }
}

/// The foreground window's process and handle, if any.
fn foreground_window() -> Option<(u32, isize)> {
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
    unsafe {
        let w = GetForegroundWindow();
        if w.is_invalid() {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(w, Some(&mut pid));
        (pid != 0).then_some((pid, w.0 as isize))
    }
}

unsafe extern "system" fn hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let kb = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
        if !is_own_injection(kb.flags.0, kb.dwExtraInfo) {
            let msg = wparam.0 as u32;
            let down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
            let up = msg == WM_KEYUP || msg == WM_SYSKEYUP;
            if down || up {
                let swallow = STATE.with(|s| {
                    let mut s = s.borrow_mut();
                    let Some(st) = s.as_mut() else { return false };
                    st.stats.seen.fetch_add(1, Ordering::Relaxed);
                    if kb.flags.0 & LLKHF_INJECTED.0 != 0 {
                        st.stats.injected.fetch_add(1, Ordering::Relaxed);
                    }
                    let raw_ext = kb.flags.0 & LLKHF_EXTENDED.0 != 0;
                    let mapped = if kb.scanCode == 0 {
                        windows::Win32::UI::Input::KeyboardAndMouse::MapVirtualKeyW(
                            kb.vkCode,
                            windows::Win32::UI::Input::KeyboardAndMouse::MAPVK_VK_TO_VSC_EX,
                        )
                    } else {
                        0
                    };
                    let (sc, ext) = fill_scancode(kb.scanCode as u16, raw_ext, mapped);
                    let (pid, window) = match &st.owner {
                        Some((p, w)) => (Some(*p), w.load(Ordering::Relaxed)),
                        None => (None, 0),
                    };
                    let mode = effective_mode(st.mode.load(Ordering::Relaxed), pid, window, foreground_window());
                    let d = st.keys.on_key_at(mode, kb.vkCode, sc, ext, down, kb.time);
                    if (is_mod(kb.vkCode) || kb.scanCode == 0)
                        && st.stats.logged.fetch_add(1, Ordering::Relaxed) < MOD_LOG_LIMIT
                    {
                        let what = if is_mod(kb.vkCode) || !(0x30..=0x5A).contains(&kb.vkCode) {
                            format!("vk 0x{:02X}", kb.vkCode)
                        } else {
                            "a letter/digit".to_string()
                        };
                        diag(format_args!(
                            "{} {what} sc 0x{:02X}{}{} flags 0x{:02X} extra 0x{:X} mode {mode} -> {} sent{}",
                            if down { "down" } else { "up" },
                            kb.scanCode,
                            if raw_ext { " ext" } else { "" },
                            if kb.scanCode == 0 { format!(" (filled 0x{sc:02X}{})", if ext { " ext" } else { "" }) } else { String::new() },
                            kb.flags.0,
                            kb.dwExtraInfo,
                            d.forward.len(),
                            if d.pass_local { "" } else { ", swallowed" },
                        ));
                    }
                    let mut ok = true;
                    for ev in d.forward {
                        if st.tx.send(ev).is_err() {
                            ok = false;
                        } else {
                            st.stats.forwarded.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    if let Some(h) = d.hotkey {
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (st.on_hotkey)(h)));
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
    stats: Arc<KeyStats>,
}

impl KeyboardHook {
    /// `on_hotkey` runs on the hook thread when one of the [`Hotkey`]s is pressed
    /// (mode != 0, once per press, not on auto-repeat); it must not panic (a
    /// panic is caught and ignored) and must be cheap and non-blocking (e.g. set a flag / send
    /// on a channel). When the mode drops to 0, keys still held on the remote
    /// are released on the next keyboard event.
    pub fn install(
        tx: Sender<InputEvent>,
        mode: Arc<AtomicU8>,
        on_hotkey: Box<dyn Fn(Hotkey) + Send + 'static>,
    ) -> Result<KeyboardHook, InputError> {
        Self::install_for(tx, mode, on_hotkey, None)
    }

    /// [`install`](Self::install), taking keys only while a window of process
    /// `owner.0` is in the foreground, and only window `owner.1` once that is
    /// non-zero (`None`: whatever the foreground).
    pub fn install_for(
        tx: Sender<InputEvent>,
        mode: Arc<AtomicU8>,
        on_hotkey: Box<dyn Fn(Hotkey) + Send + 'static>,
        owner: Option<(u32, Arc<AtomicIsize>)>,
    ) -> Result<KeyboardHook, InputError> {
        let stats = Arc::new(KeyStats::default());
        let st = stats.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<u32, String>>();
        let thread = std::thread::Builder::new()
            .name("kbd-hook".into())
            .spawn(move || unsafe {
                STATE.with(|s| *s.borrow_mut() = Some(HookState { tx, mode, owner, keys: KeyState::default(), on_hotkey, stats: st }));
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
            Ok(Ok(thread_id)) => Ok(KeyboardHook { thread_id, thread: Some(thread), stats }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(InputError::Hook(e))
            }
            Err(_) => Err(InputError::Hook("hook thread died".into())),
        }
    }
}

impl KeyboardHook {
    /// Counters of what this hook saw.
    pub fn stats(&self) -> &KeyStats {
        &self.stats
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
    #[test]
    fn missing_scancode_is_filled_from_the_key() {
        use super::fill_scancode;
        // A hardware key keeps its own scancode.
        assert_eq!(fill_scancode(0x2A, false, 0), (0x2A, false));
        assert_eq!(fill_scancode(0x2A, false, 0x36), (0x2A, false));
        // Left Shift sent as a virtual key only: scancode 0 -> 0x2A.
        assert_eq!(fill_scancode(0, false, 0x2A), (0x2A, false));
        // An extended key (Right Ctrl: E0 1D).
        assert_eq!(fill_scancode(0, false, 0xE01D), (0x1D, true));
        // Nothing to map to: left as it is.
        assert_eq!(fill_scancode(0, false, 0), (0, false));
    }

    use super::*;
    const VK_LWIN: u32 = 0x5B;
    const VK_A: u32 = 0x41;
    const VK_G: u32 = 0x47;
    const VK_TAB: u32 = 0x09;
    const VK_ESCAPE: u32 = 0x1B;
    const VK_DELETE: u32 = 0x2E;
    const NONE: Mods = Mods { ctrl: false, alt: false, shift: false, win: false };

    #[test]
    fn mode1_win_and_a_forwarded() {
        assert!(should_forward(VK_LWIN, NONE, 1));
        assert!(should_forward(VK_TAB, Mods { win: true, ..NONE }, 1));
        assert!(should_forward(VK_A, NONE, 1));
    }

    #[test]
    fn mode1_win_tab_goes_to_the_remote_only() {
        let mut k = KeyState::default();
        let d = k.on_key(1, VK_LWIN, 0x5B, true, true);
        assert_eq!(d.forward, vec![InputEvent::Key { scancode: 0x5B, extended: true, down: true }]);
        assert!(!d.pass_local, "the local Start menu must not open");
        let d = k.on_key(1, VK_TAB, SC_TAB, false, true);
        assert_eq!(d.forward, vec![key(SC_TAB, true)]);
        assert!(!d.pass_local);
        let d = k.on_key(1, VK_TAB, SC_TAB, false, false);
        assert_eq!(d.forward, vec![key(SC_TAB, false)]);
        let d = k.on_key(1, VK_LWIN, 0x5B, true, false);
        assert_eq!(d.forward, vec![InputEvent::Key { scancode: 0x5B, extended: true, down: false }]);
        assert!(!d.pass_local);
    }

    #[test]
    fn hotkeys_are_recognised() {
        let cas = Mods { ctrl: true, alt: true, shift: true, win: false };
        let ca = Mods { ctrl: true, alt: true, ..NONE };
        assert_eq!(Hotkey::of(VK_G, cas), Some(Hotkey::Game));
        assert_eq!(Hotkey::of(0x46, cas), Some(Hotkey::Fullscreen));
        assert_eq!(Hotkey::of(0x23, ca), Some(Hotkey::SecureAttention));
        assert_eq!(Hotkey::of(0x46, ca), None, "Ctrl+Alt+F is the remote's");
        assert_eq!(Hotkey::of(0x23, Mods { ctrl: true, ..NONE }), None, "Ctrl+End is the remote's");
        assert!(!should_forward(0x46, cas, 2));
        assert!(!should_forward(0x23, ca, 1));
    }

    #[test]
    fn ctrl_alt_end_fires_secure_attention_and_releases_mods() {
        let mut k = KeyState::default();
        k.on_key(2, VK_LCONTROL, 0x1D, false, true);
        k.on_key(2, VK_LMENU, SC_ALT, false, true);
        let d = k.on_key(2, 0x23, 0x4F, true, true);
        assert_eq!(d.hotkey, Some(Hotkey::SecureAttention));
        assert!(!d.pass_local);
        assert_eq!(d.forward, vec![key(0x1D, false), key(SC_ALT, false)]);
        let d = k.on_key(2, 0x23, 0x4F, true, false);
        assert!(!d.pass_local && d.forward.is_empty() && d.hotkey.is_none());
    }

    #[test]
    fn fullscreen_hotkey_in_fullscreen() {
        let mut k = KeyState::default();
        for (vk, sc) in [(VK_LCONTROL, 0x1D), (VK_LMENU, SC_ALT), (VK_LSHIFT, 0x2A)] {
            k.on_key(2, vk, sc, false, true);
        }
        let d = k.on_key(2, 0x46, 0x21, false, true);
        assert_eq!(d.hotkey, Some(Hotkey::Fullscreen));
        assert!(!d.pass_local);
    }

    #[test]
    fn only_our_own_injections_are_skipped() {
        let injected = LLKHF_INJECTED.0;
        assert!(is_own_injection(injected, INJECT_TAG));
        assert!(!is_own_injection(injected, 0), "another remote tool's keys are forwarded");
        assert!(!is_own_injection(0, 0), "a real keyboard");
        assert!(!is_own_injection(0, INJECT_TAG), "not injected at all");
    }

    /// Drives the real hook with SendInput (as another remote tool would) and
    /// checks the keys are forwarded and the game hotkey fires. Presses Ctrl,
    /// Alt and Shift on this PC for a moment (G and A are swallowed). Run alone:
    /// `cargo test -p input live_hook -- --ignored`.
    #[test]
    #[ignore]
    fn live_hook_forwards_other_programs_keys_and_fires_hotkey() {
        use windows::Win32::UI::Input::KeyboardAndMouse::*;
        fn k(sc: u16, up: bool) -> INPUT {
            let mut f = KEYEVENTF_SCANCODE;
            if up {
                f |= KEYEVENTF_KEYUP;
            }
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: VIRTUAL_KEY(0), wScan: sc, dwFlags: f, time: 0, dwExtraInfo: 0 } },
            }
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let fired = Arc::new(std::sync::Mutex::new(Vec::new()));
        let f2 = fired.clone();
        let hook = KeyboardHook::install(tx, Arc::new(AtomicU8::new(2)), Box::new(move |h| f2.lock().unwrap().push(h))).unwrap();
        let seq = [k(0x1E, false), k(0x1E, true), k(0x1D, false), k(0x38, false), k(0x2A, false), k(0x22, false), k(0x22, true), k(0x2A, true), k(0x38, true), k(0x1D, true)];
        let n = unsafe { SendInput(&seq, std::mem::size_of::<INPUT>() as i32) };
        assert_eq!(n as usize, seq.len());
        let end = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while fired.lock().unwrap().is_empty() && std::time::Instant::now() < end {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert_eq!(*fired.lock().unwrap(), vec![Hotkey::Game]);
        let got: Vec<InputEvent> = rx.try_iter().collect();
        assert_eq!(got[..2], [key(0x1E, true), key(0x1E, false)], "A forwarded: {got:?}");
        assert!(hook.stats().injected.load(Ordering::Relaxed) >= 10);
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
        let hook = KeyboardHook::install(tx, Arc::new(AtomicU8::new(0)), Box::new(|_| {})).unwrap();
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
        assert_eq!(d.hotkey, Some(Hotkey::Game));
        assert!(!d.pass_local);
        assert_eq!(d.forward, vec![key(0x1D, false), key(SC_ALT, false), key(0x2A, false)]);
        let d = k.on_key(1, VK_G, 0x22, false, false);
        assert!(!d.pass_local && d.forward.is_empty() && d.hotkey.is_none());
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
        assert!(k.on_key(1, VK_G, 0x22, false, true).hotkey.is_some());
        let d = k.on_key(1, VK_G, 0x22, false, true);
        assert!(d.hotkey.is_none() && !d.pass_local && d.forward.is_empty());
        k.on_key(1, VK_G, 0x22, false, false);
        assert!(k.on_key(1, VK_G, 0x22, false, true).hotkey.is_some());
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
    fn fake_shift_around_home_keeps_shift_held() {
        const VK_HOME: u32 = 0x24;
        let mut k = KeyState::default();
        let home = |down| InputEvent::Key { scancode: 0x47, extended: true, down };
        // Shift held, then Home with NumLock on: the keyboard wraps Home in a
        // fake Shift up / fake Shift down (Shift's scancode, extended), all at once.
        assert_eq!(k.on_key_at(1, VK_LSHIFT, 0x2A, false, true, 1000).forward, vec![key(0x2A, true)]);
        let fake_up = k.on_key_at(1, VK_LSHIFT, 0x2A, true, false, 1200);
        assert!(fake_up.pass_local);
        // Home comes in the same tick: the release is taken back first.
        let d = k.on_key_at(1, VK_HOME, 0x47, true, true, 1200);
        assert_eq!(d.forward, vec![key(0x2A, true), home(true)]);
        k.on_key_at(1, VK_HOME, 0x47, true, false, 1300);
        let fake_down = k.on_key_at(1, VK_LSHIFT, 0x2A, true, true, 1300);
        assert!(fake_down.forward.is_empty() && fake_down.pass_local);
        // The real release reaches the remote; nothing stays held there.
        assert_eq!(k.on_key_at(1, VK_LSHIFT, 0x2A, false, false, 1500).forward, vec![key(0x2A, false)]);
        assert!(k.release_forwarded().is_empty());
    }

    #[test]
    fn fake_shift_with_numlock_alone_leaves_nothing_held() {
        const VK_END: u32 = 0x23;
        let mut k = KeyState::default();
        // No Shift held: fake Shift down, End, End up, fake Shift up.
        k.on_key_at(1, VK_LSHIFT, 0x2A, true, true, 500);
        let d = k.on_key_at(1, VK_END, 0x4F, true, true, 500);
        assert_eq!(d.forward, vec![key(0x2A, false), InputEvent::Key { scancode: 0x4F, extended: true, down: true }]);
        k.on_key_at(1, VK_END, 0x4F, true, false, 600);
        assert!(k.on_key_at(1, VK_LSHIFT, 0x2A, true, false, 616).forward.is_empty());
        assert!(k.release_forwarded().is_empty());
    }

    #[test]
    fn extended_right_shift_is_sent() {
        // Some PCs report the real right Shift with the extended flag: it is a
        // real key, sent plain, and Shift+1 reaches the remote as Shift+1.
        let mut k = KeyState::default();
        assert_eq!(k.on_key_at(1, 0xA1, 0x36, true, true, 0).forward, vec![key(0x36, true)]);
        assert_eq!(k.on_key_at(1, 0xA1, 0x36, true, true, 500).forward, vec![key(0x36, true)], "auto-repeat");
        assert_eq!(k.on_key_at(1, 0x31, 0x02, false, true, 600).forward, vec![key(0x02, true)]);
        k.on_key_at(1, 0x31, 0x02, false, false, 700);
        assert_eq!(k.on_key_at(1, 0xA1, 0x36, true, false, 800).forward, vec![key(0x36, false)]);
        assert!(k.release_forwarded().is_empty());
        // Held Shift + arrow typed by a person (far apart): Shift stays down.
        k.on_key_at(1, 0xA1, 0x36, true, true, 1000);
        let d = k.on_key_at(1, 0x25, 0x4B, true, true, 1080);
        assert_eq!(d.forward, vec![InputEvent::Key { scancode: 0x4B, extended: true, down: true }]);
    }

    #[test]
    fn keys_are_taken_only_while_the_viewer_is_in_front() {
        assert_eq!(effective_mode(1, Some(10), 0, Some((10, 5))), 1);
        assert_eq!(effective_mode(2, Some(10), 0, Some((10, 5))), 2);
        assert_eq!(effective_mode(1, Some(10), 0, Some((11, 5))), 0, "another program in front");
        assert_eq!(effective_mode(2, Some(10), 0, None), 0, "no foreground window");
        assert_eq!(effective_mode(1, None, 0, Some((11, 5))), 1, "no owner: the mode as told");
    }

    #[test]
    fn two_session_windows_each_take_only_their_own_keys() {
        // One viewer process (pid 10), session windows 5 and 6, each with its
        // own hook. Window 6 is in front; window 5 was not redrawn since it
        // lost the focus, so its hook was never told mode 0.
        assert_eq!(effective_mode(1, Some(10), 5, Some((10, 6))), 0, "the other session's window");
        assert_eq!(effective_mode(1, Some(10), 6, Some((10, 6))), 1);
        assert_eq!(effective_mode(1, Some(10), 6, Some((11, 6))), 0, "same handle, another process");
    }

    #[test]
    fn extended_shift_is_recognised() {
        assert!(!is_extended_shift(0xA1, 0x36, false));
        assert!(is_extended_shift(0xA1, 0x36, true));
        assert!(!is_extended_shift(0x24, 0x47, true), "Home itself is not a Shift");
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
