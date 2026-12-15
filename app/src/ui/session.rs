//! One viewer session = one OS window (deferred viewport, title = peer name):
//! the letterboxed picture, the hover bar at the top centre, stats, mouse input
//! from egui events, keyboard input from the low-level hook, and game mode.
//!
//! The window is a *deferred* viewport: it paints on its own (driven by the
//! session's `on_frame` -> `request_repaint_of(viewport)`), independent of the
//! main window's frame pacing (which eframe throttles while it is minimized).
//! Its state lives in `Arc<Mutex<Inner>>`, shared with the viewport callback.
use crate::log;
use crate::render;
use eframe::egui;
use input::KeyboardHook;
use proto::{InputEvent, MonitorInfo, MouseBtn};
use session::{EndReason, ViewerSession};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use uuid::Uuid;

/// Hover zone at the top centre of the window that reveals the bar.
const BAR_ZONE_HEIGHT: f32 = 40.0;
const BAR_ZONE_HALF_WIDTH: f32 = 220.0;
const GAME_HINT: Duration = Duration::from_secs(2);
/// egui scrolls ~50 points per wheel notch for pixel deltas.
const POINTS_PER_NOTCH: f32 = 50.0;
const WHEEL_DELTA: f32 = 120.0;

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
const SAS_UNAVAILABLE: &str = "상대 컴퓨터에 원격이 설치되어 있어야 보낼 수 있습니다";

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
}

pub struct SessionWindow {
    pub id: u64,
    pub viewport: egui::ViewportId,
    pub peer_id: Uuid,
    pub name: String,
    inner: Arc<Mutex<Inner>>,
}

/// Per-window state, shared with the deferred viewport callback.
struct Inner {
    id: u64,
    session: Option<Arc<ViewerSession>>,
    hook: Option<KeyboardHook>,
    mode: Arc<AtomicU8>,
    hotkey: Arc<AtomicBool>,
    fullscreen: bool,
    game: bool,
    game_hint_until: Option<Instant>,
    /// The bar's 화질 list is open: keep the bar up (the list hangs below it) and
    /// send no mouse input to the remote until it closes.
    menu_open: bool,
    quality: Quality,
    /// Unsent fractions of relative mouse motion / wheel notches.
    rel_rest: egui::Vec2,
    wheel_rest: egui::Vec2,
    /// Picture rect of the last pass (pointer events are mapped against it).
    video_rect: Option<egui::Rect>,
    bar_rect: Option<egui::Rect>,
    first_frame_logged: bool,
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
    pub fn new(
        id: u64,
        viewport: Option<egui::ViewportId>,
        session: ViewerSession,
        peer_id: Uuid,
        name: String,
        ctx: &egui::Context,
    ) -> SessionWindow {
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
        let mode = Arc::new(AtomicU8::new(0));
        let hotkey = Arc::new(AtomicBool::new(false));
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
        let (hk, hk_ctx) = (hotkey.clone(), ctx.clone());
        let hook = match KeyboardHook::install(
            tx,
            mode.clone(),
            Box::new(move || {
                hk.store(true, Ordering::SeqCst);
                hk_ctx.request_repaint_of(viewport);
            }),
        ) {
            Ok(h) => Some(h),
            Err(e) => {
                log!("viewer: keyboard hook unavailable: {e}");
                None
            }
        };
        let inner = Inner {
            id,
            session: Some(session),
            hook,
            mode,
            hotkey,
            fullscreen: false,
            game: false,
            game_hint_until: None,
            menu_open: false,
            quality: Quality::Auto,
            rel_rest: egui::Vec2::ZERO,
            wheel_rest: egui::Vec2::ZERO,
            video_rect: None,
            bar_rect: None,
            first_frame_logged: false,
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
        self.release_held();
        self.mode.store(0, Ordering::SeqCst);
        drop(self.hook.take()); // joins the hook thread; the forwarder then ends
        if let Some(s) = self.session.take() {
            if let Ok(s) = Arc::try_unwrap(s) {
                s.close();
            } // else: the forwarder still holds it for a moment; its drop closes it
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
            self.game_hint_until = Some(Instant::now() + GAME_HINT);
        } else {
            ctx.send_viewport_cmd(egui::ViewportCommand::CursorGrab(egui::CursorGrab::None));
            ctx.send_viewport_cmd(egui::ViewportCommand::CursorVisible(true));
            self.game_hint_until = None;
        }
    }

    fn set_fullscreen(&mut self, ctx: &egui::Context, on: bool) {
        self.fullscreen = on;
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(on));
    }

    fn ui(&mut self, ui: &mut egui::Ui) -> WindowAction {
        let ctx = ui.ctx().clone();
        let mut action = WindowAction::None;
        if ui.input(|i| i.viewport().close_requested()) {
            return WindowAction::Close;
        }
        let ended = self.ended();
        if ended.is_some() {
            self.set_game(&ctx, false);
        }
        if self.hotkey.swap(false, Ordering::SeqCst) && ended.is_none() {
            self.set_game(&ctx, !self.game);
        }
        let focused = ui.input(|i| i.viewport().focused.unwrap_or(false));
        let mode = match (focused && ended.is_none(), self.fullscreen || self.game) {
            (false, _) => 0,
            (true, false) => 1,
            (true, true) => 2,
        };
        self.mode.store(mode, Ordering::SeqCst);
        if !focused && self.game {
            // Alt+Tab etc. away from game mode: give the cursor back.
            self.set_game(&ctx, false);
        }

        let full = ui.max_rect();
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
            let rect = render::letterbox(full, f.width, f.height);
            self.video_rect = Some(rect);
            ui.painter().add(render::VideoCallback::paint_callback(
                rect,
                self.id,
                f.clone(),
            ));
        } else if ended.is_none() {
            ui.painter().text(
                full.center(),
                egui::Align2::CENTER_CENTER,
                "화면을 받는 중…",
                egui::FontId::proportional(18.0),
                egui::Color32::GRAY,
            );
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

        // Hover bar: top centre 40 px reveals it; it stays while hovered.
        let hover = ui.input(|i| i.pointer.hover_pos());
        let in_zone = hover.is_some_and(|p| {
            p.y - full.top() <= BAR_ZONE_HEIGHT
                && (p.x - full.center().x).abs() <= BAR_ZONE_HALF_WIDTH
        });
        let on_bar =
            hover.is_some_and(|p| self.bar_rect.is_some_and(|r| r.expand(4.0).contains(p)));
        if ended.is_none() && !self.game && (in_zone || on_bar || self.menu_open) {
            self.bar_rect = Some(self.top_bar(&ctx, full));
        } else {
            self.bar_rect = None;
            self.menu_open = false;
        }

        // Stats, bottom right.
        if let (Some(s), None) = (&self.session, ended) {
            let st = s.stats();
            ui.painter().text(
                full.right_bottom() + egui::vec2(-8.0, -6.0),
                egui::Align2::RIGHT_BOTTOM,
                format!("{:.0} ms · {:.0} fps", st.rtt_ms, st.fps),
                egui::FontId::proportional(12.0),
                egui::Color32::from_rgba_unmultiplied(220, 220, 220, 180),
            );
            ctx.request_repaint_after(Duration::from_millis(500));
        }

        // Game-mode hint, 2 s.
        if let Some(until) = self.game_hint_until {
            if Instant::now() < until {
                let r = egui::Rect::from_center_size(full.center(), egui::vec2(420.0, 56.0));
                ui.painter()
                    .rect_filled(r, 8.0, egui::Color32::from_black_alpha(190));
                ui.painter().text(
                    r.center(),
                    egui::Align2::CENTER_CENTER,
                    "게임 모드 — Ctrl+Alt+Shift+G로 해제",
                    egui::FontId::proportional(18.0),
                    egui::Color32::WHITE,
                );
                ctx.request_repaint_after(until - Instant::now());
            } else {
                self.game_hint_until = None;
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

    /// The thin bar: [전체화면] [모니터 1] [모니터 2]… [Ctrl+Alt+Del] [게임 모드]
    /// [화질 ▾] [끊기] (monitor buttons only for two or more). Returns its rect.
    fn top_bar(&mut self, ctx: &egui::Context, full: egui::Rect) -> egui::Rect {
        let mut disconnect = false;
        let resp = egui::Area::new(egui::Id::unique(("bar", self.id)))
            .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, 2.0))
            .constrain_to(full)
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style())
                    .inner_margin(egui::Margin::symmetric(8, 4))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let fs = if self.fullscreen {
                                "전체화면 끝내기"
                            } else {
                                "전체화면"
                            };
                            if ui.button(fs).clicked() {
                                let on = !self.fullscreen;
                                self.set_fullscreen(ctx, on);
                            }
                            let monitors = self.session.as_ref().and_then(|s| s.monitors());
                            for (label, device, shown) in monitor_buttons(monitors.as_ref()) {
                                if ui.selectable_label(shown, label).clicked() && !shown {
                                    if let Some(s) = &self.session {
                                        s.select_monitor(&device);
                                    }
                                }
                            }
                            let caps = self.session.as_ref().and_then(|s| s.host_caps());
                            let (enabled, tip) = sas_button(caps);
                            let mut sas =
                                ui.add_enabled(enabled, egui::Button::new("Ctrl+Alt+Del"));
                            if let Some(tip) = tip {
                                sas = sas.on_disabled_hover_text(tip);
                            }
                            if sas.clicked() {
                                if let Some(s) = &self.session {
                                    s.send_secure_attention();
                                }
                            }
                            if ui.button("게임 모드").clicked() {
                                self.set_game(ctx, true);
                            }
                            let before = self.quality;
                            let menu = egui::ComboBox::from_id_salt(("quality", self.id))
                                .selected_text(format!("화질: {}", self.quality.label()))
                                .show_ui(ui, |ui| {
                                    for q in [Quality::Sharp, Quality::Auto, Quality::Fast] {
                                        ui.selectable_value(&mut self.quality, q, q.label());
                                    }
                                });
                            self.menu_open = menu.inner.is_some();
                            if self.quality != before {
                                if let Some(s) = &self.session {
                                    s.set_bitrate(self.quality.kbps());
                                }
                            }
                            if ui.button("끊기").clicked() {
                                disconnect = true;
                            }
                        });
                    });
            });
        if disconnect {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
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
        let over_bar = |p: egui::Pos2| {
            menu_open || self.bar_rect.is_some_and(|r| r.expand(4.0).contains(p))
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
            Some("상대 컴퓨터에 원격이 설치되어 있어야 보낼 수 있습니다")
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
