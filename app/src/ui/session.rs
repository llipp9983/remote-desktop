//! One viewer session = one OS window (deferred viewport, title = peer name):
//! the letterboxed picture, the hover bar at the top centre, stats, mouse input
//! from egui events, keyboard input from the low-level hook, game mode, and
//! sending files (drop onto the window or [파일 보내기 ▾]) with a progress panel.
//!
//! The window is a *deferred* viewport: it paints on its own (driven by the
//! session's `on_frame` -> `request_repaint_of(viewport)`), independent of the
//! main window's frame pacing (which eframe throttles while it is minimized).
//! Its state lives in `Arc<Mutex<Inner>>`, shared with the viewport callback.
use super::picker::{self, PickKind};
use super::transfers::{label_of, Transfers};
use super::theme;
use crate::log;
use crate::render;
use eframe::egui;
use crate::kbdhook::HookProcess;
use input::Hotkey;
use proto::{features, InputEvent, MonitorInfo, MouseBtn, StreamKind};
use crate::clipsync::ClipBridge;
use session::{EndReason, Streams, ViewerSession};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use uuid::Uuid;
use xfer::{CancellationToken, Progress, PushError};

/// Hover zone at the top centre of the window that reveals the bar.
const BAR_ZONE_HEIGHT: f32 = 40.0;
const BAR_ZONE_HALF_WIDTH: f32 = 220.0;
/// How long the "how to get out" notice stays after entering game mode or fullscreen.
const MODE_HINT: Duration = Duration::from_secs(3);
pub const GAME_HINT_TEXT: &str = "게임 모드 — Ctrl+Alt+Shift+G로 해제";
pub const FULLSCREEN_HINT_TEXT: &str = "전체화면 — Ctrl+Alt+Shift+F로 해제";
/// Frame rates offered in the bar (the host's monitor caps what it delivers).
const FPS_CHOICES: [u32; 6] = [30, 60, 90, 120, 144, 240];
/// The bar's last choices, for the next session window of this run.
static LAST_FPS: AtomicU32 = AtomicU32::new(60);
static LAST_VOLUME: AtomicU32 = AtomicU32::new(crate::sound::DEFAULT_VOLUME);
static LAST_MUTED: AtomicBool = AtomicBool::new(false);
/// Height of the menu bar across the top of the window.
const BAR_HEIGHT: f32 = 34.0;
/// No picture yet: ask the host for one this often; after `NO_PICTURE_AFTER`
/// say so (with [다시 연결]) instead of "화면을 받는 중…".
const ASK_PICTURE_EVERY: Duration = Duration::from_secs(3);
const NO_PICTURE_AFTER: Duration = Duration::from_secs(15);

/// Shortest time between two restarts of a keyboard hook process that ended.
const HOOK_REINSTALL_GAP: Duration = Duration::from_secs(2);
/// Shortest time between two "key reached the window" log lines.
const MISSED_LOG_GAP: Duration = Duration::from_secs(10);

/// Hotkey bits set by the hook thread, taken by the window's pass.
const HK_GAME: u8 = 1;
const HK_FULLSCREEN: u8 = 2;
const HK_SAS: u8 = 4;

fn hotkey_bit(h: Hotkey) -> u8 {
    match h {
        Hotkey::Game => HK_GAME,
        Hotkey::Fullscreen => HK_FULLSCREEN,
        Hotkey::SecureAttention => HK_SAS,
    }
}

/// The viewer's hotkey an egui key press makes, if any: the same combinations
/// as the hook's (used when they reach the window, i.e. the hook missed them).
pub fn egui_hotkey(key: egui::Key, m: egui::Modifiers) -> Option<Hotkey> {
    match key {
        egui::Key::G if m.ctrl && m.alt && m.shift => Some(Hotkey::Game),
        egui::Key::F if m.ctrl && m.alt && m.shift => Some(Hotkey::Fullscreen),
        egui::Key::End if m.ctrl && m.alt => Some(Hotkey::SecureAttention),
        _ => None,
    }
}

/// Whether a key press that reached the window while keys go to the remote PC
/// shows the hook missed it (the hook swallows every forwarded key except
/// these, which stay local on purpose: Alt+Tab, Alt+Esc, Ctrl+Alt+Del).
pub fn hook_missed(key: egui::Key) -> bool {
    !matches!(key, egui::Key::Tab | egui::Key::Escape | egui::Key::Delete)
}

/// The foreground window's handle, if it belongs to this process.
fn own_foreground_window() -> Option<isize> {
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
    unsafe {
        let w = GetForegroundWindow();
        if w.is_invalid() {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(w, Some(&mut pid));
        (pid == std::process::id()).then_some(w.0 as isize)
    }
}

/// Starts the keyboard hook process: keys go to `tx`, hotkeys set bits in
/// `hotkeys` and wake the window.
fn install_hook(
    tx: &std::sync::mpsc::Sender<InputEvent>,
    hotkeys: &Arc<AtomicU8>,
    ctx: &egui::Context,
    viewport: egui::ViewportId,
) -> Option<HookProcess> {
    let (hk, hk_ctx) = (hotkeys.clone(), ctx.clone());
    match HookProcess::start(
        tx.clone(),
        Box::new(move |h| {
            hk.fetch_or(hotkey_bit(h), Ordering::SeqCst);
            hk_ctx.request_repaint_of(viewport);
        }),
    ) {
        Ok(h) => Some(h),
        Err(e) => {
            log!("viewer: keyboard hook unavailable: {e}");
            None
        }
    }
}

fn log_key_stats(hook: &mut HookProcess, why: &str) {
    log!("viewer: keyboard {why}: {}", hook.stats_line());
}
/// egui scrolls ~50 points per wheel notch for pixel deltas.
const POINTS_PER_NOTCH: f32 = 50.0;
const WHEEL_DELTA: f32 = 120.0;
/// How long the "update needed" notice stays after a refused drop.
const NOTICE: Duration = Duration::from_secs(3);
/// Repaint cadence while a send runs (progress and speed).
const PROGRESS_REPAINT: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quality {
    Sharp,
    Auto,
    Fast,
}

impl Quality {
    pub fn label(self) -> &'static str {
        match self {
            Quality::Sharp => "선명",
            Quality::Auto => "자동",
            Quality::Fast => "빠름",
        }
    }
    pub fn kbps(self) -> u32 {
        match self {
            Quality::Sharp => 30_000,
            Quality::Auto => 20_000,
            Quality::Fast => 8_000,
        }
    }
}

/// Tooltip of the disabled [Ctrl+Alt+Del] button.
const SAS_UNAVAILABLE: &str = "상대 컴퓨터에 ONVIA가 설치되어 있어야 보낼 수 있습니다";

/// [Ctrl+Alt+Del] button state from the host's `HostCaps` (`None` = not received,
/// e.g. an older host): `(enabled, tooltip while disabled)`.
pub fn sas_button(caps: Option<bool>) -> (bool, Option<&'static str>) {
    match caps {
        Some(true) => (true, None),
        _ => (false, Some(SAS_UNAVAILABLE)),
    }
}

/// The [모니터 N] buttons from the host's `Monitors` (list in screen order, device
/// shown): `(label, device, shown now)`. None for fewer than two monitors or
/// before the host sent its list (older hosts never do).
pub fn monitor_buttons(m: Option<&(Vec<MonitorInfo>, String)>) -> Vec<(String, String, bool)> {
    let Some((list, current)) = m else {
        return Vec::new();
    };
    if list.len() < 2 {
        return Vec::new();
    }
    list.iter()
        .enumerate()
        .map(|(i, mon)| {
            (
                session::monitors::label(list, i),
                mon.device.clone(),
                mon.device == *current,
            )
        })
        .collect()
}

/// `buttons` in the order the person dragged them into (devices not in
/// `order`, e.g. a monitor plugged in since, keep their place after the rest).
pub fn in_order(mut buttons: Vec<(String, String, bool)>, order: &[String]) -> Vec<(String, String, bool)> {
    buttons.sort_by_key(|b| order.iter().position(|d| *d == b.1).unwrap_or(usize::MAX));
    buttons
}

/// Where the dragged button (now at `from`) goes when the pointer is at `x`:
/// past the middle of a neighbour, it takes that neighbour's place.
pub fn drop_index(centers: &[f32], from: usize, x: f32) -> usize {
    centers.iter().enumerate().filter(|&(i, &c)| i != from && c < x).count()
}

fn monitor_order_file(dir: &std::path::Path) -> PathBuf {
    dir.join("monitor-order.json")
}

pub fn load_monitor_order(dir: &std::path::Path, peer: Uuid) -> Vec<String> {
    std::fs::read_to_string(monitor_order_file(dir))
        .ok()
        .and_then(|s| serde_json::from_str::<std::collections::HashMap<String, Vec<String>>>(&s).ok())
        .and_then(|mut m| m.remove(&peer.to_string()))
        .unwrap_or_default()
}

pub fn save_monitor_order(dir: &std::path::Path, peer: Uuid, order: &[String]) {
    let file = monitor_order_file(dir);
    let mut m: std::collections::HashMap<String, Vec<String>> =
        std::fs::read_to_string(&file).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    m.insert(peer.to_string(), order.to_vec());
    if let Ok(json) = serde_json::to_string_pretty(&m) {
        let _ = std::fs::write(file, json);
    }
}

/// Tooltip of the disabled [파일 보내기 ▾] and what a refused drop says.
pub const UPDATE_NEEDED: &str = "상대 컴퓨터의 ONVIA를 새 버전으로 업데이트해야 파일을 보낼 수 있습니다";
/// Shown over the picture while files are dragged over the window.
pub const DROP_HINT: &str = "여기에 놓으면 상대 PC 바탕화면으로 보냅니다";

/// [파일 보내기 ▾] state from the host's `Features` (`None` = nothing
/// announced): `(enabled, tooltip while disabled)`.
pub fn send_enabled(peer_features: Option<u32>) -> (bool, Option<&'static str>) {
    match peer_features {
        Some(bits) if bits & features::PUSH != 0 => (true, None),
        _ => (false, Some(UPDATE_NEEDED)),
    }
}

/// [`send_enabled`], but while it is not settled yet whether the host
/// announces `Features` (session start) the button is just off, with no
/// tooltip: nothing is known yet.
pub fn send_button(pending: bool, peer_features: Option<u32>) -> (bool, Option<&'static str>) {
    match pending {
        true => (false, None),
        false => send_enabled(peer_features),
    }
}

/// How a send ended without a [`PushError`] of its own.
#[derive(Debug)]
enum SendFail {
    Push(PushError),
    /// The host does not take pushes (its `Features` lack them).
    Unsupported,
}

impl From<PushError> for SendFail {
    fn from(e: PushError) -> SendFail {
        SendFail::Push(e)
    }
}

pub fn end_text(r: EndReason) -> &'static str {
    match r {
        EndReason::HostClosed => "상대 컴퓨터에서 연결을 끊었습니다",
        EndReason::HostError => "상대 컴퓨터에서 오류가 발생했습니다",
        EndReason::NetworkLost => "연결이 끊어졌습니다",
        EndReason::Revoked => "이 컴퓨터에서 등록이 해제되었습니다. 코드로 다시 연결하세요",
    }
}

/// What the window asks the app to do after a pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowAction {
    None,
    Close,
    Reconnect,
    /// 도움말 → 업데이트 확인: check now, in the main window.
    CheckUpdate,
}

/// The picture of the remote screen for the list of computers: a few seconds
/// in (the screen has settled), then every half minute.
const THUMB_FIRST: Duration = Duration::from_secs(4);
const THUMB_EVERY: Duration = Duration::from_secs(30);

pub struct SessionWindow {
    pub id: u64,
    pub viewport: egui::ViewportId,
    pub peer_id: Uuid,
    pub name: String,
    inner: Arc<Mutex<Inner>>,
}

/// A send that was added but not started yet.
struct PendingSend {
    paths: Vec<PathBuf>,
    /// Set when the push begins (see `Transfers::started_flag`).
    started: Arc<AtomicBool>,
    progress: Arc<Progress>,
    cancel: CancellationToken,
}

/// Per-window state, shared with the deferred viewport callback.
struct Inner {
    id: u64,
    viewport: egui::ViewportId,
    ctx: egui::Context,
    /// Runs the window's file sends.
    rt: tokio::runtime::Handle,
    transfers: Transfers,
    pending: HashMap<u64, PendingSend>,
    /// Finished sends, from their tasks.
    sent_tx: mpsc::Sender<(u64, Result<Vec<String>, SendFail>)>,
    sent_rx: mpsc::Receiver<(u64, Result<Vec<String>, SendFail>)>,
    /// Paths chosen in a picker, from its thread.
    picked_tx: mpsc::Sender<Vec<PathBuf>>,
    picked_rx: mpsc::Receiver<Vec<PathBuf>>,
    /// Show [`UPDATE_NEEDED`] until then (files dropped on an older host).
    notice_until: Option<Instant>,
    /// The progress panel's rect of the last pass (no clicks reach the remote).
    panel_rect: Option<egui::Rect>,
    session: Option<Arc<ViewerSession>>,
    /// Clipboard sync with the host (ends with the session or the window).
    clip: Option<ClipBridge>,
    /// The keyboard hook (a child process, see [`crate::kbdhook`]).
    hook: Option<HookProcess>,
    /// The hook's sender (kept to reinstall a hook that stopped catching keys).
    key_tx: Option<std::sync::mpsc::Sender<InputEvent>>,
    /// Mode of the previous pass (keys reaching the window count as missed only
    /// when the hook already had them in the pass before).
    prev_mode: u8,
    hotkeys: Arc<AtomicU8>,
    hook_reinstalled: Option<Instant>,
    missed_logged: Option<Instant>,
    fullscreen: bool,
    game: bool,
    /// "How to get out" notice and until when it shows.
    hint: Option<(&'static str, Instant)>,
    /// The bar's 화질 list or 파일 보내기 menu is open: keep the bar up (the list hangs below it) and
    /// send no mouse input to the remote until it closes.
    menu_open: bool,
    quality: Quality,
    /// The host's sound (volume and mute set from the bar).
    sound: Arc<crate::sound::Sound>,
    /// Frames a second asked of the host; told once its features are known.
    fps: u32,
    fps_sent: bool,
    /// Unsent fractions of relative mouse motion / wheel notches.
    rel_rest: egui::Vec2,
    wheel_rest: egui::Vec2,
    /// Picture rect of the last pass (pointer events are mapped against it).
    video_rect: Option<egui::Rect>,
    bar_rect: Option<egui::Rect>,
    first_frame_logged: bool,
    /// When the window opened, and the last time a picture was asked for while
    /// none had arrived.
    opened_at: Instant,
    asked_at: Option<Instant>,
    /// The monitor buttons' order for this computer (device names), set by dragging.
    monitor_order: Vec<String>,
    /// The monitor button being dragged.
    monitor_drag: Option<String>,
    peer_id: Uuid,
    /// When the next picture for the list of computers is due.
    thumb_at: Instant,
    /// Buttons pressed on the remote and not released yet.
    held: Vec<MouseBtn>,
    /// Set by the viewport callback, taken by the main window's pass.
    action: WindowAction,
    /// Debug: (window start, passes painted, new frames painted, last frame).
    #[cfg(debug_assertions)]
    paint_stats: (Instant, u32, u32, Option<Arc<media::Nv12Frame>>),
    /// Debug: frames decoded (counted in `on_frame`).
    #[cfg(debug_assertions)]
    decoded: Arc<std::sync::atomic::AtomicU32>,
}

impl SessionWindow {
    /// `viewport`: reuse an existing window (reconnect); `None` opens a new one.
    /// `rt`: the network runtime (file sends run on it). `clip`: the session's
    /// clipboard sync, kept until the window shuts down.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: u64,
        viewport: Option<egui::ViewportId>,
        session: ViewerSession,
        peer_id: Uuid,
        name: String,
        clip: Option<ClipBridge>,
        sound: Arc<crate::sound::Sound>,
        ctx: &egui::Context,
        rt: tokio::runtime::Handle,
    ) -> SessionWindow {
        // The last session's choices carry over (this run of the program).
        sound.set_volume(LAST_VOLUME.load(Ordering::Relaxed));
        sound.set_muted(LAST_MUTED.load(Ordering::Relaxed));
        let viewport = viewport.unwrap_or_else(|| egui::ViewportId::from_hash_of(("session", id)));
        let session = Arc::new(session);
        let repaint_ctx = ctx.clone();
        #[cfg(debug_assertions)]
        let decoded = Arc::new(std::sync::atomic::AtomicU32::new(0));
        #[cfg(debug_assertions)]
        let counter = decoded.clone();
        session.on_frame(Box::new(move || {
            #[cfg(debug_assertions)]
            counter.fetch_add(1, Ordering::Relaxed);
            repaint_ctx.request_repaint_of(viewport)
        }));

        // Keyboard: hook -> forwarding thread -> session (no wait for a UI pass).
        let hotkeys = Arc::new(AtomicU8::new(0));
        let (tx, rx) = std::sync::mpsc::channel::<InputEvent>();
        let weak: Weak<ViewerSession> = Arc::downgrade(&session);
        let _ = std::thread::Builder::new()
            .name("kbd-forward".into())
            .spawn(move || {
                for ev in rx {
                    match weak.upgrade() {
                        Some(s) => s.send_input(ev),
                        None => break,
                    }
                }
            });
        let hook = install_hook(&tx, &hotkeys, ctx, viewport);
        let (sent_tx, sent_rx) = mpsc::channel();
        let (picked_tx, picked_rx) = mpsc::channel();
        let inner = Inner {
            id,
            viewport,
            ctx: ctx.clone(),
            rt,
            transfers: Transfers::default(),
            pending: HashMap::new(),
            sent_tx,
            sent_rx,
            picked_tx,
            picked_rx,
            notice_until: None,
            panel_rect: None,
            session: Some(session),
            clip,
            hook,
            key_tx: Some(tx),
            prev_mode: 0,
            hotkeys,
            hook_reinstalled: None,
            missed_logged: None,
            fullscreen: false,
            game: false,
            hint: None,
            menu_open: false,
            quality: Quality::Auto,
            sound,
            fps: LAST_FPS.load(Ordering::Relaxed),
            fps_sent: false,
            rel_rest: egui::Vec2::ZERO,
            wheel_rest: egui::Vec2::ZERO,
            video_rect: None,
            bar_rect: None,
            first_frame_logged: false,
            opened_at: Instant::now(),
            asked_at: None,
            monitor_order: load_monitor_order(&crate::data_dir(), peer_id),
            monitor_drag: None,
            peer_id,
            thumb_at: Instant::now() + THUMB_FIRST,
            held: Vec::new(),
            action: WindowAction::None,
            #[cfg(debug_assertions)]
            paint_stats: (Instant::now(), 0, 0, None),
            #[cfg(debug_assertions)]
            decoded,
        };
        SessionWindow {
            id,
            viewport,
            peer_id,
            name,
            inner: Arc::new(Mutex::new(inner)),
        }
    }

    /// Replaces the session after [다시 연결] (same window).
    pub fn replace(&mut self, new: SessionWindow) {
        let old = std::mem::replace(self, new);
        old.shutdown();
    }

    /// Stops the hook and closes the session (says `Bye`).
    pub fn shutdown(self) {
        self.inner.lock().unwrap().shutdown();
    }

    /// Registers the deferred viewport for this pass of the main window and
    /// returns what the window asked for since the last pass.
    pub fn show(&self, ctx: &egui::Context) -> WindowAction {
        let builder = egui::ViewportBuilder::default()
            .with_title(&self.name)
            .with_icon(super::theme::window_icon())
            .with_inner_size([1280.0, 760.0])
            .with_min_inner_size([320.0, 200.0]);
        let inner = self.inner.clone();
        ctx.show_viewport_deferred(self.viewport, builder, move |ui, _class| {
            let mut g = inner.lock().unwrap();
            let a = g.ui(ui);
            if a != WindowAction::None {
                g.action = a;
                ui.ctx().request_repaint_of(egui::ViewportId::ROOT);
            }
        });
        std::mem::replace(&mut self.inner.lock().unwrap().action, WindowAction::None)
    }
}

impl Inner {
    fn shutdown(&mut self) {
        use super::watchdog::phase;
        phase("closing a session: file sends");
        self.transfers.cancel_all();
        self.pending.clear();
        phase("closing a session: held keys");
        self.release_held();
        phase("closing a session: clipboard");
        drop(self.clip.take());
        if let Some(mut h) = self.hook.take() {
            phase("closing a session: keyboard hook");
            h.set_mode(0);
            log_key_stats(&mut h, "at the end");
            drop(h); // ends the hook process; the forwarder then ends
        }
        self.key_tx = None;
        phase("closing a session: connection");
        if let Some(s) = self.session.take() {
            if let Ok(s) = Arc::try_unwrap(s) {
                s.close();
            } // else: the forwarder still holds it for a moment; its drop closes it
        }
    }

    /// No picture yet: ask again every few seconds (a lost first picture), and
    /// say in the log how far the connection got.
    fn no_picture_yet(&mut self, waited: Duration) {
        let Some(s) = &self.session else { return };
        if waited >= ASK_PICTURE_EVERY && self.asked_at.is_none_or(|t| t.elapsed() >= ASK_PICTURE_EVERY) {
            let first = self.asked_at.is_none();
            self.asked_at = Some(Instant::now());
            s.request_keyframe();
            let st = s.stats();
            if first || waited >= NO_PICTURE_AFTER && waited < NO_PICTURE_AFTER + ASK_PICTURE_EVERY {
                log!(
                    "viewer: no picture after {:.0} s: {:.0} kbps received, rtt {:.0} ms, monitors {}, features {:?}; asked for a full picture",
                    waited.as_secs_f32(),
                    st.kbps,
                    st.rtt_ms,
                    s.monitors().map(|m| m.0.len()).unwrap_or(0),
                    s.peer_features(),
                );
            }
        }
    }

    fn ended(&self) -> Option<EndReason> {
        self.session.as_ref().and_then(|s| s.end_reason())
    }

    /// Sends button-up for everything still held on the remote.
    fn release_held(&mut self) {
        let held = std::mem::take(&mut self.held);
        if let Some(s) = &self.session {
            for button in held {
                s.send_input(InputEvent::MouseButton {
                    button,
                    down: false,
                });
            }
        }
    }

    fn set_game(&mut self, ctx: &egui::Context, on: bool) {
        if self.game == on {
            return;
        }
        self.game = on;
        self.rel_rest = egui::Vec2::ZERO;
        if on {
            ctx.send_viewport_cmd(egui::ViewportCommand::CursorGrab(egui::CursorGrab::Locked));
            ctx.send_viewport_cmd(egui::ViewportCommand::CursorVisible(false));
            self.hint = Some((GAME_HINT_TEXT, Instant::now() + MODE_HINT));
        } else {
            ctx.send_viewport_cmd(egui::ViewportCommand::CursorGrab(egui::CursorGrab::None));
            ctx.send_viewport_cmd(egui::ViewportCommand::CursorVisible(true));
            if self.hint.is_some_and(|(t, _)| t == GAME_HINT_TEXT) {
                self.hint = None;
            }
        }
    }

    fn set_fullscreen(&mut self, ctx: &egui::Context, on: bool) {
        if self.fullscreen != on && on {
            self.hint = Some((FULLSCREEN_HINT_TEXT, Instant::now() + MODE_HINT));
        } else if !on && self.hint.is_some_and(|(t, _)| t == FULLSCREEN_HINT_TEXT) {
            self.hint = None;
        }
        self.fullscreen = on;
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(on));
    }

    /// Acts on one of the viewer's hotkeys (from the hook, or from the window
    /// when the hook missed it).
    fn on_hotkey(&mut self, ctx: &egui::Context, h: Hotkey) {
        match h {
            Hotkey::Game => {
                let on = !self.game;
                self.set_game(ctx, on);
            }
            Hotkey::Fullscreen => {
                let on = !self.fullscreen;
                self.set_fullscreen(ctx, on);
            }
            Hotkey::SecureAttention => match &self.session {
                Some(s) if s.host_caps() == Some(true) => s.send_secure_attention(),
                _ => log!("viewer: Ctrl+Alt+End: the host cannot send Ctrl+Alt+Del"),
            },
        }
    }

    /// Keys that reached the window while the hook should have sent them to
    /// the remote PC: act on the viewer's hotkeys among them and log the rest
    /// (rarely); restart the hook process only if it ended.
    fn check_hook(&mut self, ui: &egui::Ui, mode: u8) {
        let presses: Vec<(egui::Key, egui::Modifiers)> = ui.input(|i| {
            i.events
                .iter()
                .filter_map(|e| match e {
                    egui::Event::Key { key, pressed: true, repeat: false, modifiers, .. } => Some((*key, *modifiers)),
                    _ => None,
                })
                .collect()
        });
        let watching = mode >= 1 && self.prev_mode >= 1;
        self.prev_mode = mode;
        if !watching {
            return;
        }
        for (key, m) in presses {
            if let Some(h) = egui_hotkey(key, m) {
                self.on_hotkey(ui.ctx(), h);
            } else if hook_missed(key)
                && self.missed_logged.is_none_or(|t| t.elapsed() >= MISSED_LOG_GAP)
            {
                // A clue only: restarting a live hook would drop the keys it
                // holds on the remote PC (a stuck Shift).
                self.missed_logged = Some(Instant::now());
                log!("viewer: keyboard: {key:?} (mods {m:?}) reached the window, mode {mode}");
            }
        }
        let dead = self.hook.as_mut().is_none_or(|h| !h.alive());
        let due = self.hook_reinstalled.is_none_or(|t| t.elapsed() >= HOOK_REINSTALL_GAP);
        if !dead || !due {
            return;
        }
        self.hook_reinstalled = Some(Instant::now());
        if let Some(mut old) = self.hook.take() {
            log_key_stats(&mut old, "hook process ended");
        }
        if let Some(tx) = &self.key_tx {
            self.hook = install_hook(tx, &self.hotkeys, ui.ctx(), self.viewport);
            if let Some(h) = &mut self.hook {
                h.set_mode(mode);
                log!("viewer: keyboard hook restarted");
            }
        }
    }

    /// Queues a send of `paths` (it starts when nothing else is sending).
    fn start_push(&mut self, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        let label = label_of(&paths);
        let (id, progress, cancel) = self.transfers.add(label.clone());
        log!("viewer: send '{label}' ({} item(s)) added", paths.len());
        let started = self.transfers.started_flag(id).expect("just added");
        self.pending.insert(
            id,
            PendingSend {
                paths,
                started,
                progress,
                cancel,
            },
        );
        self.start_next();
    }

    /// Takes the results of finished sends and starts the next one waiting.
    fn poll_sends(&mut self) {
        while let Ok((id, r)) = self.sent_rx.try_recv() {
            match &r {
                Ok(saved) => log!("viewer: send {id} done: {saved:?}"),
                Err(e) => log!("viewer: send {id} ended: {e:?}"),
            }
            match r {
                Ok(saved) => self.transfers.finish(id, Ok(saved)),
                Err(SendFail::Push(e)) => self.transfers.finish(id, Err(e)),
                Err(SendFail::Unsupported) => self.transfers.fail(id, UPDATE_NEEDED),
            }
        }
        while let Ok(paths) = self.picked_rx.try_recv() {
            self.start_push(paths);
        }
        // Sends cancelled before their task started are not started.
        let dropped: Vec<u64> =
            self.pending.iter().filter(|(_, p)| p.cancel.is_cancelled()).map(|(id, _)| *id).collect();
        for id in dropped {
            self.pending.remove(&id);
            self.transfers.finish(id, Err(PushError::Cancelled));
        }
        self.start_next();
    }

    /// Starts the running send if its task has not started yet, and then any
    /// send that becomes the running one.
    fn start_next(&mut self) {
        loop {
            let id = match self.transfers.running_id() {
                Some(id) if self.pending.contains_key(&id) => id,
                Some(_) => return, // its task runs
                None => match self.transfers.next_waiting() {
                    Some(id) => id,
                    None => return,
                },
            };
            let Some(p) = self.pending.remove(&id) else {
                // Should not happen: a running send without paths.
                self.transfers.finish(id, Err(PushError::Protocol));
                continue;
            };
            let Some(s) = self.session.as_ref().filter(|s| !s.is_closed()) else {
                self.transfers.finish(id, Err(PushError::Connection));
                continue;
            };
            let (streams, tx, ctx, viewport) =
                (s.streams(), self.sent_tx.clone(), self.ctx.clone(), self.viewport);
            self.rt.spawn(async move {
                let r = push(p.paths, streams, &p.started, &p.progress, &p.cancel).await;
                _ = tx.send((id, r));
                ctx.request_repaint_of(viewport);
            });
            return;
        }
    }

    /// Opens a picker on its own thread; what it returns is sent next pass.
    fn pick(&mut self, ctx: &egui::Context, kind: PickKind) {
        if self.fullscreen {
            // The dialog would open behind the full-screen window.
            self.set_fullscreen(ctx, false);
        }
        let (tx, ctx, viewport) = (self.picked_tx.clone(), ctx.clone(), self.viewport);
        picker::pick_async(
            kind,
            Box::new(move |paths| {
                if tx.send(paths).is_ok() {
                    ctx.request_repaint_of(viewport);
                }
            }),
        );
    }

    /// Files dragged over / dropped on the window: the overlay, the send, or
    /// the "update needed" notice. Ignored in game mode and after the end.
    fn handle_drops(&mut self, ui: &egui::Ui, full: egui::Rect, live: bool) {
        let (hovering, dropped) = ui.input(|i| {
            (
                !i.raw.hovered_files.is_empty(),
                i.raw
                    .dropped_files
                    .iter()
                    .map(|f| f.path().to_path_buf())
                    .filter(|p| !p.as_os_str().is_empty())
                    .collect::<Vec<_>>(),
            )
        });
        if !live || self.game {
            return;
        }
        let Some(s) = &self.session else {
            return;
        };
        if s.peer_features_pending() {
            // Not known yet whether the host takes files: say nothing.
            if !dropped.is_empty() {
                log!("viewer: files dropped before the host's features are known; ignored");
            }
            return;
        }
        let (enabled, _) = send_enabled(s.peer_features());
        if hovering {
            ui.painter()
                .rect_filled(full, 0.0, egui::Color32::from_black_alpha(150));
            ui.painter().text(
                full.center(),
                egui::Align2::CENTER_CENTER,
                if enabled { DROP_HINT } else { UPDATE_NEEDED },
                egui::FontId::proportional(20.0),
                egui::Color32::WHITE,
            );
        }
        if !dropped.is_empty() {
            if enabled {
                self.start_push(dropped);
            } else {
                log!("viewer: files dropped, but the host takes none");
                self.notice_until = Some(Instant::now() + NOTICE);
            }
        }
    }

    /// The send list, bottom left: text, progress bar, [취소] / [닫기].
    /// Returns its rect (`None` when empty).
    fn transfer_panel(&mut self, ctx: &egui::Context, full: egui::Rect) -> Option<egui::Rect> {
        let rows = self.transfers.rows(Instant::now());
        if rows.is_empty() {
            return None;
        }
        let (mut cancel, mut dismiss) = (Vec::new(), Vec::new());
        let resp = egui::Area::new(egui::Id::unique(("transfers", self.id)))
            .anchor(egui::Align2::LEFT_BOTTOM, egui::vec2(8.0, -8.0))
            .constrain_to(full)
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style())
                    .inner_margin(egui::Margin::symmetric(10, 8))
                    .show(ui, |ui| {
                        ui.set_max_width(380.0);
                        for row in &rows {
                            ui.label(&row.text);
                            if row.fraction.is_some() || row.can_cancel || row.can_dismiss {
                                ui.horizontal(|ui| {
                                    if let Some(f) = row.fraction {
                                        ui.add(
                                            egui::ProgressBar::new(f)
                                                .desired_width(300.0)
                                                .desired_height(8.0),
                                        );
                                    }
                                    if row.can_cancel && ui.small_button("취소").clicked() {
                                        cancel.push(row.id);
                                    }
                                    if row.can_dismiss && ui.small_button("닫기").clicked() {
                                        dismiss.push(row.id);
                                    }
                                });
                            }
                            ui.add_space(4.0);
                        }
                    });
            });
        for id in cancel {
            log!("viewer: send {id} cancelled by the user");
            self.transfers.cancel(id);
        }
        for id in dismiss {
            self.transfers.dismiss(id);
        }
        if self.transfers.busy() {
            ctx.request_repaint_after(PROGRESS_REPAINT);
        } else {
            ctx.request_repaint_after(Duration::from_secs(1)); // finished rows fade
        }
        Some(resp.response.rect)
    }

    fn ui(&mut self, ui: &mut egui::Ui) -> WindowAction {
        let ctx = ui.ctx().clone();
        let mut action = WindowAction::None;
        if ui.input(|i| i.viewport().close_requested()) {
            // Gone at once: the connection closes now and the window hides,
            // whatever the main window is doing (it drops the window next).
            log!("viewer: [X] on the window of {}", self.peer_id);
            super::watchdog::phase("closing a session ([X])");
            self.shutdown();
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            return WindowAction::Close;
        }
        let ended = self.ended();
        if ended.is_some() {
            self.set_game(&ctx, false);
        }
        self.poll_sends();
        // The host starts at 60 fps: the bar's rate goes out once it can be.
        if !self.fps_sent {
            if let Some(s) = &self.session {
                if s.peer_features().is_some() {
                    self.fps_sent = true;
                    if self.fps != 60 {
                        s.set_fps(self.fps);
                    }
                }
            }
        }
        let bits = self.hotkeys.swap(0, Ordering::SeqCst);
        if ended.is_none() {
            for h in [Hotkey::Game, Hotkey::Fullscreen, Hotkey::SecureAttention] {
                if bits & hotkey_bit(h) != 0 {
                    self.on_hotkey(&ctx, h);
                }
            }
        }
        let focused = ui.input(|i| i.viewport().focused.unwrap_or(false));
        let mode = match (focused && ended.is_none(), self.fullscreen || self.game) {
            (false, _) => 0,
            (true, false) => 1,
            (true, true) => 2,
        };
        if let Some(h) = &mut self.hook {
            if focused {
                // This window has the focus now, so the foreground window of
                // this process is this one: its hook takes keys only for it.
                if let Some(hwnd) = own_foreground_window() {
                    h.set_window(hwnd);
                }
            }
            h.set_mode(mode);
        }
        self.check_hook(ui, mode);
        if !focused && self.game {
            // Alt+Tab etc. away from game mode: give the cursor back.
            self.set_game(&ctx, false);
        }

        let full = ui.max_rect();
        // In a window the menu bar sits above the picture; in fullscreen and
        // game mode the picture takes it all (the bar appears over it on hover).
        let docked = !self.fullscreen && !self.game;
        let area = if docked {
            egui::Rect::from_min_max(full.min + egui::vec2(0.0, BAR_HEIGHT), full.max)
        } else {
            full
        };
        ui.painter().rect_filled(full, 0.0, egui::Color32::BLACK);
        let frame = self.session.as_ref().and_then(|s| s.latest_frame());
        if let Some(f) = &frame {
            if !self.first_frame_logged {
                self.first_frame_logged = true;
                log!(
                    "viewer: first frame decoded {}x{} (stride {})",
                    f.width,
                    f.height,
                    f.stride
                );
            }
            if Instant::now() >= self.thumb_at {
                self.thumb_at = Instant::now() + THUMB_EVERY;
                let (f, id) = (f.clone(), self.peer_id);
                std::thread::spawn(move || crate::thumbs::save(&crate::data_dir(), id, &f));
            }
            let rect = render::letterbox(area, f.width, f.height);
            self.video_rect = Some(rect);
            ui.painter().add(render::VideoCallback::paint_callback(
                rect,
                self.id,
                f.clone(),
            ));
        } else if ended.is_none() {
            let waited = self.opened_at.elapsed();
            self.no_picture_yet(waited);
            if waited < NO_PICTURE_AFTER {
                ui.painter().text(
                    area.center(),
                    egui::Align2::CENTER_CENTER,
                    "화면을 받는 중…",
                    egui::FontId::proportional(18.0),
                    egui::Color32::GRAY,
                );
            } else {
                egui::Area::new(egui::Id::unique(("nopic", self.id)))
                    .fixed_pos(area.center() - egui::vec2(190.0, 50.0))
                    .show(&ctx, |ui| {
                        egui::Frame::popup(ui.style()).inner_margin(egui::Margin::same(18)).show(ui, |ui| {
                            ui.set_width(344.0);
                            ui.label(egui::RichText::new("상대 컴퓨터의 화면이 오지 않습니다").size(16.0));
                            ui.label(theme::muted("계속 기다리는 중입니다. 오래 걸리면 다시 연결해 보세요.").small());
                            ui.add_space(8.0);
                            ui.horizontal(|ui| {
                                if ui.add(theme::primary("다시 연결")).clicked() {
                                    action = WindowAction::Reconnect;
                                }
                                if ui.button("닫기").clicked() {
                                    action = WindowAction::Close;
                                }
                            });
                        });
                    });
            }
            ctx.request_repaint_after(Duration::from_millis(500));
        }

        if ended.is_none() && focused {
            self.forward_pointer(ui);
        }
        // Focus lost, session over, or a release we never saw (e.g. off-window):
        // nothing may stay pressed on the remote.
        if !self.held.is_empty()
            && (!focused || ended.is_some() || !ui.input(|i| i.pointer.any_down()))
        {
            self.release_held();
        }

        #[cfg(debug_assertions)]
        if let Some(f) = &frame {
            let (start, passes, fresh, last) = &mut self.paint_stats;
            *passes += 1;
            if !last.as_ref().is_some_and(|l| Arc::ptr_eq(l, f)) {
                *fresh += 1;
                *last = Some(f.clone());
            }
            let el = start.elapsed();
            if el >= Duration::from_secs(5) {
                let secs = el.as_secs_f32();
                let decoded = self.decoded.swap(0, Ordering::Relaxed);
                log!(
                    "viewer: over {:.1} s: decoded {:.1} fps, painted {:.1} new frames/s ({:.1} passes/s)",
                    secs,
                    decoded as f32 / secs,
                    *fresh as f32 / secs,
                    *passes as f32 / secs,
                );
                *start = Instant::now();
                *passes = 0;
                *fresh = 0;
            }
        }

        // Fullscreen: the top centre 40 px reveals the bar; it stays while hovered.
        let hover = ui.input(|i| i.pointer.hover_pos());
        let in_zone = hover.is_some_and(|p| {
            p.y - full.top() <= BAR_ZONE_HEIGHT
                && (p.x - full.center().x).abs() <= BAR_ZONE_HALF_WIDTH
        });
        let on_bar =
            hover.is_some_and(|p| self.bar_rect.is_some_and(|r| r.expand(4.0).contains(p)));
        let preview = cfg!(feature = "ui-preview") && std::env::var_os("REMOTE_UI_SHOT").is_some();
        if docked || (ended.is_none() && !self.game && (in_zone || on_bar || self.menu_open || preview)) {
            self.bar_rect = Some(self.top_bar(&ctx, full));
            if self.action == WindowAction::CheckUpdate {
                action = std::mem::replace(&mut self.action, WindowAction::None);
            }
        } else {
            self.bar_rect = None;
            self.menu_open = false;
        }

        self.handle_drops(ui, full, ended.is_none());
        self.panel_rect = self.transfer_panel(&ctx, full);

        // The bar's stats refresh twice a second.
        if self.session.is_some() && ended.is_none() && self.bar_rect.is_some() {
            ctx.request_repaint_after(Duration::from_millis(500));
        }

        // Files dropped on a host that takes none: 3 s.
        if let Some(until) = self.notice_until {
            if Instant::now() < until && ended.is_none() {
                let r = egui::Rect::from_center_size(full.center(), egui::vec2(560.0, 56.0));
                ui.painter()
                    .rect_filled(r, 8.0, egui::Color32::from_black_alpha(190));
                ui.painter().text(
                    r.center(),
                    egui::Align2::CENTER_CENTER,
                    UPDATE_NEEDED,
                    egui::FontId::proportional(16.0),
                    egui::Color32::WHITE,
                );
                ctx.request_repaint_after(until - Instant::now());
            } else {
                self.notice_until = None;
            }
        }

        // How to leave game mode / fullscreen, a few seconds.
        if let Some((text, until)) = self.hint {
            if Instant::now() < until {
                let r = egui::Rect::from_center_size(full.center(), egui::vec2(420.0, 56.0));
                ui.painter()
                    .rect_filled(r, 8.0, egui::Color32::from_black_alpha(190));
                ui.painter().text(
                    r.center(),
                    egui::Align2::CENTER_CENTER,
                    text,
                    egui::FontId::proportional(18.0),
                    egui::Color32::WHITE,
                );
                ctx.request_repaint_after(until - Instant::now());
            } else {
                self.hint = None;
            }
        }

        if let Some(r) = ended {
            if self.fullscreen {
                self.set_fullscreen(&ctx, false);
            }
            ui.painter()
                .rect_filled(full, 0.0, egui::Color32::from_black_alpha(160));
            egui::Area::new(egui::Id::unique(("end", self.id)))
                .fixed_pos(full.center() - egui::vec2(170.0, 40.0))
                .show(&ctx, |ui| {
                    egui::Frame::popup(ui.style()).show(ui, |ui| {
                        ui.set_width(340.0);
                        ui.vertical_centered(|ui| {
                            ui.label(egui::RichText::new(end_text(r)).size(17.0));
                            ui.add_space(10.0);
                            ui.horizontal(|ui| {
                                ui.add_space(90.0);
                                if ui.button("다시 연결").clicked() {
                                    action = WindowAction::Reconnect;
                                }
                                if ui.button("닫기").clicked() {
                                    action = WindowAction::Close;
                                }
                            });
                        });
                    });
                });
        }
        action
    }

    /// While a monitor button is dragged: moves it to where the pointer is;
    /// on release, keeps the order for this computer.
    fn drag_monitor(&mut self, ui: &egui::Ui, buttons: &[(String, String, bool)], centers: &[f32]) {
        let Some(dragged) = self.monitor_drag.clone() else { return };
        let devices: Vec<String> = buttons.iter().map(|b| b.1.clone()).collect();
        if let (Some(from), Some(x)) = (
            devices.iter().position(|d| *d == dragged),
            ui.input(|i| i.pointer.hover_pos()).map(|p| p.x),
        ) {
            let to = drop_index(centers, from, x);
            if to != from {
                let mut order = devices.clone();
                let d = order.remove(from);
                order.insert(to, d);
                self.monitor_order = order;
            }
        }
        if !ui.input(|i| i.pointer.primary_down()) {
            self.monitor_drag = None;
            save_monitor_order(&crate::data_dir(), self.peer_id, &self.monitor_order);
        }
    }

    /// The menu bar: [파일] [보기] [제어] [소리] [도움말] | [모니터 1] [모니터 2]
    /// (two or more, draggable) ... ms/fps [끊기]. Across the top of the window
    /// (above the picture, or over it in fullscreen). Returns its rect.
    fn top_bar(&mut self, ctx: &egui::Context, full: egui::Rect) -> egui::Rect {
        let mut disconnect = false;
        let mut pick = None;
        let resp = egui::Area::new(egui::Id::unique(("bar", self.id)))
            .fixed_pos(full.min)
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(theme::SURFACE)
                    .inner_margin(egui::Margin::symmetric(6, 0))
                    .show(ui, |ui| {
                        let size = egui::vec2(full.width() - 12.0, BAR_HEIGHT - 1.0);
                        ui.allocate_ui_with_layout(size, egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            ui.set_min_size(size);
                            ui.spacing_mut().item_spacing.x = 2.0;
                            ui.spacing_mut().button_padding = egui::vec2(10.0, 4.0);
                            // Flat menu names, as in other programs' menu bars.
                            let w = &mut ui.visuals_mut().widgets;
                            w.inactive.bg_stroke = egui::Stroke::NONE;
                            w.inactive.weak_bg_fill = egui::Color32::TRANSPARENT;
                            w.hovered.bg_stroke = egui::Stroke::NONE;
                            w.open.bg_stroke = egui::Stroke::NONE;
                            w.open.weak_bg_fill = theme::ACCENT_TINT;
                            let mut open = false;
                            let caps = self.session.as_ref().and_then(|s| s.host_caps());

                            // 파일
                            let (send_ok, send_tip) = match &self.session {
                                Some(s) => send_button(s.peer_features_pending(), s.peer_features()),
                                None => send_enabled(None),
                            };
                            open |= ui
                                .menu_button("파일", |ui| {
                                    ui.set_min_width(180.0);
                                    let files = ui.add_enabled(send_ok, egui::Button::new("파일 보내기…"));
                                    let folders = ui.add_enabled(send_ok, egui::Button::new("폴더 보내기…"));
                                    if let Some(tip) = send_tip {
                                        files.clone().on_disabled_hover_text(tip);
                                        folders.clone().on_disabled_hover_text(tip);
                                    }
                                    if files.clicked() {
                                        pick = Some(PickKind::Files);
                                        ui.close();
                                    }
                                    if folders.clicked() {
                                        pick = Some(PickKind::Folders);
                                        ui.close();
                                    }
                                    ui.separator();
                                    if ui.button(egui::RichText::new("연결 끊기").color(theme::DANGER)).clicked() {
                                        disconnect = true;
                                        ui.close();
                                    }
                                })
                                .inner
                                .is_some();

                            // 보기
                            let before = (self.quality, self.fps);
                            let fps_ok = self
                                .session
                                .as_ref()
                                .and_then(|s| s.peer_features())
                                .is_some_and(|b| b & features::SET_FPS != 0);
                            open |= ui
                                .menu_button("보기", |ui| {
                                    ui.set_min_width(200.0);
                                    let mut fs = self.fullscreen;
                                    if ui.checkbox(&mut fs, "전체화면").clicked() {
                                        self.set_fullscreen(ctx, fs);
                                        ui.close();
                                    }
                                    if ui
                                        .button("게임 모드")
                                        .on_hover_text("마우스를 원격 화면에 가둡니다. 풀려면 Ctrl+Alt+Shift+G")
                                        .clicked()
                                    {
                                        self.set_game(ctx, true);
                                        ui.close();
                                    }
                                    ui.separator();
                                    ui.label(theme::muted("화질").small());
                                    for q in [Quality::Sharp, Quality::Auto, Quality::Fast] {
                                        ui.radio_value(&mut self.quality, q, q.label());
                                    }
                                    ui.separator();
                                    ui.label(theme::muted("초당 프레임").small());
                                    ui.add_enabled_ui(fps_ok, |ui| {
                                        for f in FPS_CHOICES {
                                            ui.radio_value(&mut self.fps, f, format!("{f} fps"));
                                        }
                                    })
                                    .response
                                    .on_disabled_hover_text("원격 PC의 프로그램을 새 버전으로 설치하면 바꿀 수 있습니다.");
                                    if fps_ok {
                                        ui.label(theme::muted("원격 PC 모니터의 주사율보다\n높게는 나오지 않습니다.").small());
                                    }
                                })
                                .inner
                                .is_some();
                            if (self.quality, self.fps) != before {
                                if let Some(s) = &self.session {
                                    if self.quality != before.0 {
                                        s.set_bitrate(self.quality.kbps());
                                    }
                                    if self.fps != before.1 {
                                        LAST_FPS.store(self.fps, Ordering::Relaxed);
                                        s.set_fps(self.fps);
                                    }
                                }
                            }

                            // 제어
                            open |= ui
                                .menu_button("제어", |ui| {
                                    ui.set_min_width(200.0);
                                    let (enabled, tip) = sas_button(caps);
                                    let mut sas = ui.add_enabled(enabled, egui::Button::new("Ctrl+Alt+Del 보내기"));
                                    if let Some(tip) = tip {
                                        sas = sas.on_disabled_hover_text(tip);
                                    }
                                    if sas.clicked() {
                                        if let Some(s) = &self.session {
                                            s.send_secure_attention();
                                        }
                                        ui.close();
                                    }
                                })
                                .inner
                                .is_some();

                            // 소리
                            open |= ui
                                .menu_button("소리", |ui| {
                                    ui.set_min_width(220.0);
                                    let muted = self.sound.muted();
                                    let mut on = !muted;
                                    ui.horizontal(|ui| {
                                        ui.label("원격 PC 소리");
                                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                            if theme::switch(ui, &mut on).changed() {
                                                self.sound.set_muted(!on);
                                                LAST_MUTED.store(!on, Ordering::Relaxed);
                                            }
                                        });
                                    });
                                    let mut vol = self.sound.volume();
                                    let slider = ui.add_enabled(on, egui::Slider::new(&mut vol, 0..=200).suffix("%"));
                                    if slider.changed() {
                                        self.sound.set_volume(vol);
                                        LAST_VOLUME.store(vol, Ordering::Relaxed);
                                    }
                                    if !self.sound.active() {
                                        ui.label(theme::muted("원격 PC에서 소리가 나면 들립니다.").small());
                                    }
                                })
                                .inner
                                .is_some();

                            // 도움말
                            open |= ui
                                .menu_button("도움말", |ui| {
                                    ui.set_min_width(180.0);
                                    if ui.button("업데이트 확인").clicked() {
                                        self.action = WindowAction::CheckUpdate;
                                        ui.close();
                                    }
                                    ui.separator();
                                    ui.label(theme::muted(format!("ONVIA {}", crate::update::CURRENT)).small());
                                })
                                .inner
                                .is_some();

                            // Monitors: click to show, drag to arrange.
                            let monitors = self.session.as_ref().and_then(|s| s.monitors());
                            let buttons = in_order(monitor_buttons(monitors.as_ref()), &self.monitor_order);
                            if !buttons.is_empty() {
                                ui.separator();
                            }
                            let mut centers = Vec::with_capacity(buttons.len());
                            for (label, device, shown) in &buttons {
                                let r = ui
                                    .selectable_label(*shown, label)
                                    .interact(egui::Sense::drag())
                                    .on_hover_text("끌어서 왼쪽, 오른쪽으로 옮길 수 있습니다");
                                if r.drag_started() {
                                    self.monitor_drag = Some(device.clone());
                                }
                                if self.monitor_drag.as_deref() == Some(device.as_str()) {
                                    ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
                                } else if r.clicked() && !*shown {
                                    if let Some(s) = &self.session {
                                        s.select_monitor(device);
                                    }
                                }
                                centers.push(r.rect.center().x);
                            }
                            self.drag_monitor(ui, &buttons, &centers);

                            // State and the way out, on the right.
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui
                                    .add(theme::ghost(egui::RichText::new("끊기").color(theme::DANGER)))
                                    .on_hover_text("연결을 끊고 창을 닫습니다")
                                    .clicked()
                                {
                                    disconnect = true;
                                }
                                if let Some(s) = &self.session {
                                    let st = s.stats();
                                    ui.label(theme::muted(format!("{:.0}ms  {:.0}fps", st.rtt_ms, st.fps)).small())
                                        .on_hover_text("응답 시간과 초당 받은 화면 수");
                                }
                            });
                            self.menu_open = open;
                        });
                    });
                let r = ui.min_rect();
                ui.painter().hline(r.x_range(), r.bottom(), egui::Stroke::new(1.0, theme::LINE));
            });
        if disconnect {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        if let Some(kind) = pick {
            self.menu_open = false;
            self.pick(ctx, kind);
        }
        resp.response.rect
    }

    /// Mouse: absolute moves/buttons/wheel over the picture; relative motion in
    /// game mode (fractions carried over, never dropped).
    fn forward_pointer(&mut self, ui: &egui::Ui) {
        let (Some(s), Some(video)) = (self.session.clone(), self.video_rect) else {
            return;
        };
        let events = ui.input(|i| i.events.clone());
        let menu_open = self.menu_open;
        // The bar, an open menu and the send panel keep their clicks.
        let over_bar = |p: egui::Pos2| {
            menu_open
                || self.bar_rect.is_some_and(|r| r.expand(4.0).contains(p))
                || self.panel_rect.is_some_and(|r| r.expand(4.0).contains(p))
        };
        let to_abs = |p: egui::Pos2| {
            input::view_to_abs(
                p.x,
                p.y,
                (video.min.x, video.min.y, video.width(), video.height()),
            )
        };
        for ev in events {
            match ev {
                egui::Event::PointerMoved(p) if !self.game && !over_bar(p) => {
                    if let Some((x, y)) = to_abs(p) {
                        s.send_input(InputEvent::MouseAbs { x, y });
                    }
                }
                egui::Event::MouseMoved(d) if self.game => {
                    let acc = self.rel_rest + d;
                    let (dx, dy) = (acc.x.round(), acc.y.round());
                    self.rel_rest = acc - egui::vec2(dx, dy);
                    if dx != 0.0 || dy != 0.0 {
                        s.send_input(InputEvent::MouseRel {
                            dx: dx as i32,
                            dy: dy as i32,
                        });
                    }
                }
                egui::Event::PointerButton {
                    pos,
                    button,
                    pressed,
                    ..
                } => {
                    let Some(button) = map_button(button) else {
                        continue;
                    };
                    // Presses only over the picture (any position in game mode);
                    // releases always, so nothing stays held on the remote.
                    let inside = self.game || (to_abs(pos).is_some() && !over_bar(pos));
                    if !pressed || inside {
                        if !self.game && pressed {
                            if let Some((x, y)) = to_abs(pos) {
                                s.send_input(InputEvent::MouseAbs { x, y });
                            }
                        }
                        s.send_input(InputEvent::MouseButton {
                            button,
                            down: pressed,
                        });
                        self.held.retain(|b| *b != button);
                        if pressed {
                            self.held.push(button);
                        }
                    }
                }
                egui::Event::MouseWheel { unit, delta, .. } => {
                    let over = self.game
                        || ui
                            .input(|i| i.pointer.hover_pos())
                            .is_some_and(|p| to_abs(p).is_some());
                    if !over {
                        continue;
                    }
                    let notches = match unit {
                        egui::MouseWheelUnit::Line => delta,
                        egui::MouseWheelUnit::Point => delta / POINTS_PER_NOTCH,
                        egui::MouseWheelUnit::Page => delta * 3.0,
                    };
                    // egui: +y = scroll up (= Windows +WHEEL); +x = scroll left (Windows +HWHEEL = right).
                    let acc = self.wheel_rest + egui::vec2(-notches.x, notches.y) * WHEEL_DELTA;
                    let (dx, dy) = (acc.x.trunc(), acc.y.trunc());
                    self.wheel_rest = acc - egui::vec2(dx, dy);
                    if dx != 0.0 || dy != 0.0 {
                        let c = |v: f32| v.clamp(i16::MIN as f32, i16::MAX as f32) as i16;
                        s.send_input(InputEvent::Wheel {
                            dx: c(dx),
                            dy: c(dy),
                        });
                    }
                }
                _ => {}
            }
        }
    }
}

/// One send: list the paths (blocking pool), open a `Push` stream, send.
async fn push(
    paths: Vec<PathBuf>,
    streams: Streams,
    started: &AtomicBool,
    progress: &Progress,
    cancel: &CancellationToken,
) -> Result<Vec<String>, SendFail> {
    let label = label_of(&paths);
    let planning = tokio::task::spawn_blocking(move || xfer::plan_push(&paths, &xfer::Limits::default()));
    let plan = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(PushError::Cancelled.into()),
        r = planning => r.map_err(|e| {
            log!("viewer: listing '{label}' failed: {e}");
            PushError::Read(label.clone())
        })??,
    };
    let (send, recv) = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(PushError::Cancelled.into()),
        r = streams.open(StreamKind::Push) => r.map_err(|e| {
            log!("viewer: push stream not opened: {e}");
            match e {
                // `open` refuses a kind the host did not announce.
                session::SessionError::Protocol(_) => SendFail::Unsupported,
                _ => SendFail::Push(PushError::Connection),
            }
        })?,
    };
    started.store(true, Ordering::Relaxed);
    log!(
        "viewer: sending '{}' ({} entries, {} bytes)",
        plan.label,
        plan.entries.len(),
        plan.total_bytes
    );
    Ok(xfer::send_push(&plan, xfer::quic::duplex_of(send, recv), progress, cancel).await?)
}

fn map_button(b: egui::PointerButton) -> Option<MouseBtn> {
    Some(match b {
        egui::PointerButton::Primary => MouseBtn::Left,
        egui::PointerButton::Secondary => MouseBtn::Right,
        egui::PointerButton::Middle => MouseBtn::Middle,
        egui::PointerButton::Extra1 => MouseBtn::X1,
        egui::PointerButton::Extra2 => MouseBtn::X2,
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn window_hotkeys_match_the_hook_ones() {
        let cas = egui::Modifiers { ctrl: true, alt: true, shift: true, ..Default::default() };
        let ca = egui::Modifiers { ctrl: true, alt: true, ..Default::default() };
        assert_eq!(egui_hotkey(egui::Key::G, cas), Some(Hotkey::Game));
        assert_eq!(egui_hotkey(egui::Key::F, cas), Some(Hotkey::Fullscreen));
        assert_eq!(egui_hotkey(egui::Key::End, ca), Some(Hotkey::SecureAttention));
        assert_eq!(egui_hotkey(egui::Key::G, ca), None);
        assert_eq!(egui_hotkey(egui::Key::F, egui::Modifiers::default()), None);
    }

    #[test]
    fn keys_kept_local_on_purpose_are_not_misses() {
        assert!(hook_missed(egui::Key::A));
        assert!(hook_missed(egui::Key::Enter));
        assert!(!hook_missed(egui::Key::Tab));
        assert!(!hook_missed(egui::Key::Escape));
        assert!(!hook_missed(egui::Key::Delete));
    }

    use super::*;

    #[test]
    fn quality_presets_match_plan() {
        assert_eq!(Quality::Sharp.kbps(), 30_000);
        assert_eq!(Quality::Auto.kbps(), 20_000);
        assert_eq!(Quality::Fast.kbps(), 8_000);
    }

    #[test]
    fn sas_button_states() {
        assert_eq!(sas_button(Some(true)), (true, None));
        assert!(!sas_button(Some(false)).0);
        assert!(!sas_button(None).0);
        assert_eq!(
            sas_button(None).1,
            Some("상대 컴퓨터에 ONVIA가 설치되어 있어야 보낼 수 있습니다")
        );
    }

    #[test]
    fn monitor_buttons_only_for_two_or_more() {
        let mon = |device: &str, primary: bool| MonitorInfo {
            device: device.into(),
            width: 1920,
            height: 1080,
            primary,
        };
        let one_primary = mon(r"\\.\DISPLAY1", true);
        let left = mon(r"\\.\DISPLAY2", false);
        let primary = one_primary.clone();
        assert!(monitor_buttons(None).is_empty());
        assert!(monitor_buttons(Some(&(
            vec![one_primary.clone()],
            one_primary.device.clone()
        )))
        .is_empty());
        let b = monitor_buttons(Some(&(
            vec![left.clone(), primary.clone()],
            primary.device.clone(),
        )));
        assert_eq!(
            b,
            vec![
                ("모니터 1".into(), left.device.clone(), false),
                ("모니터 2 (주)".into(), primary.device.clone(), true)
            ]
        );
    }

    #[test]
    fn monitor_buttons_follow_the_dragged_order() {
        let b = |d: &str| (d.to_string(), d.to_string(), false);
        let names = |v: Vec<(String, String, bool)>| v.into_iter().map(|x| x.1).collect::<Vec<_>>();
        let all = vec![b("A"), b("B"), b("C")];
        assert_eq!(names(in_order(all.clone(), &[])), ["A", "B", "C"]);
        assert_eq!(names(in_order(all.clone(), &["C".into(), "A".into()])), ["C", "A", "B"]);
        // A monitor no longer there is ignored.
        assert_eq!(names(in_order(all, &["Z".into(), "B".into()])), ["B", "A", "C"]);
    }

    #[test]
    fn a_dragged_button_takes_a_neighbours_place_past_its_middle() {
        let centers = [50.0, 150.0, 250.0];
        assert_eq!(drop_index(&centers, 0, 60.0), 0);
        assert_eq!(drop_index(&centers, 0, 149.0), 0);
        assert_eq!(drop_index(&centers, 0, 151.0), 1);
        assert_eq!(drop_index(&centers, 0, 400.0), 2);
        assert_eq!(drop_index(&centers, 2, 10.0), 0);
        assert_eq!(drop_index(&centers, 2, 140.0), 1);
        assert_eq!(drop_index(&centers, 2, 200.0), 2);
    }

    #[test]
    fn the_order_is_kept_per_computer() {
        let d = tempfile::tempdir().unwrap();
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        assert!(load_monitor_order(d.path(), a).is_empty());
        save_monitor_order(d.path(), a, &["X".into(), "Y".into()]);
        save_monitor_order(d.path(), b, &["Q".into()]);
        assert_eq!(load_monitor_order(d.path(), a), ["X", "Y"]);
        assert_eq!(load_monitor_order(d.path(), b), ["Q"]);
    }

    #[test]
    fn send_button_states() {
        assert_eq!(send_enabled(Some(features::ALL)), (true, None));
        assert_eq!(send_enabled(Some(features::PUSH)), (true, None));
        assert_eq!(
            send_enabled(Some(features::CLIP_TEXT)),
            (false, Some(UPDATE_NEEDED))
        );
        assert_eq!(send_enabled(None), (false, Some(UPDATE_NEEDED)));
        // Features not settled yet: off, but no "update" tooltip.
        assert_eq!(send_button(true, None), (false, None));
        assert_eq!(send_button(false, None), (false, Some(UPDATE_NEEDED)));
        assert_eq!(send_button(false, Some(0)), (false, Some(UPDATE_NEEDED)));
        assert_eq!(send_button(false, Some(features::PUSH)), (true, None));
        assert_eq!(
            UPDATE_NEEDED,
            "상대 컴퓨터의 ONVIA를 새 버전으로 업데이트해야 파일을 보낼 수 있습니다"
        );
        assert_eq!(DROP_HINT, "여기에 놓으면 상대 PC 바탕화면으로 보냅니다");
    }

    #[test]
    fn end_texts() {
        assert_eq!(
            end_text(EndReason::HostClosed),
            "상대 컴퓨터에서 연결을 끊었습니다"
        );
        assert_eq!(
            end_text(EndReason::HostError),
            "상대 컴퓨터에서 오류가 발생했습니다"
        );
        assert_eq!(end_text(EndReason::NetworkLost), "연결이 끊어졌습니다");
        assert_eq!(
            end_text(EndReason::Revoked),
            "이 컴퓨터에서 등록이 해제되었습니다. 코드로 다시 연결하세요"
        );
    }
}
