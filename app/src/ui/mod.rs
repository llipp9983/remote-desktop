//! The eframe app: main window plus one deferred viewport per viewer session.
pub mod home;
pub mod picker;
pub mod session;
pub mod transfers;

use crate::log;
use crate::render;
use crate::state::AppState;
use eframe::egui;
use session::{SessionWindow, WindowAction};

pub struct RemoteApp {
    state: AppState,
    home: home::HomeUi,
    windows: Vec<SessionWindow>,
    render_state: egui_wgpu::RenderState,
    /// A window waiting for its [다시 연결]: (window id, connect attempt).
    reconnecting: Option<(u64, u64)>,
    /// Started at sign-in: minimize once the window exists (a command sent before
    /// the first frame is ignored).
    start_minimized: bool,
}

impl RemoteApp {
    pub fn new(
        state: AppState,
        render_state: egui_wgpu::RenderState,
        start_minimized: bool,
    ) -> RemoteApp {
        RemoteApp {
            start_minimized,
            state,
            home: home::HomeUi::default(),
            windows: Vec::new(),
            render_state,
            reconnecting: None,
        }
    }
}

impl eframe::App for RemoteApp {
    /// Runs even while the main window is minimized: an approval request brings it
    /// to the front.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.start_minimized {
            // eframe shows the window after its first paint, which would undo an
            // earlier minimize: wait a few frames (repainting until then).
            if ctx.cumulative_frame_nr() >= 3 {
                self.start_minimized = false;
                crate::log!("ui: started at sign-in; minimizing");
                ctx.send_viewport_cmd_to(
                    egui::ViewportId::ROOT,
                    egui::ViewportCommand::Minimized(true),
                );
            } else {
                ctx.request_repaint();
            }
        }
        if self.state.poll() {
            ctx.send_viewport_cmd_to(
                egui::ViewportId::ROOT,
                egui::ViewportCommand::Minimized(false),
            );
            ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, egui::ViewportCommand::Visible(true));
            ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, egui::ViewportCommand::Focus);
            ctx.send_viewport_cmd_to(
                egui::ViewportId::ROOT,
                egui::ViewportCommand::RequestUserAttention(egui::UserAttentionType::Critical),
            );
        }
        for new in std::mem::take(&mut self.state.new_sessions) {
            let id = self.state.next_id();
            // A reconnect reuses the old window (same OS window, same list slot).
            let target = match self.reconnecting {
                Some((wid, attempt)) if attempt == new.attempt => {
                    self.reconnecting = None;
                    self.windows.iter().position(|x| x.id == wid)
                }
                _ => None,
            };
            let viewport = target.map(|i| self.windows[i].viewport);
            let w = SessionWindow::new(
                id,
                viewport,
                new.session,
                new.peer_id,
                new.name,
                new.clip,
                new.sound,
                ctx,
                self.state.rt_handle(),
            );
            match target {
                Some(i) => {
                    render::forget(&self.render_state, self.windows[i].id);
                    self.windows[i].replace(w);
                }
                None => self.windows.push(w),
            }
        }
        if self
            .reconnecting
            .is_some_and(|(_, a)| self.state.connect_attempt() != Some(a))
        {
            self.reconnecting = None; // failed or superseded; any error shows on the main window
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.home.show(ui, &mut self.state);
        let ctx = ui.ctx().clone();
        let mut i = 0;
        while i < self.windows.len() {
            match self.windows[i].show(&ctx) {
                WindowAction::None => i += 1,
                WindowAction::Close => {
                    let w = self.windows.remove(i);
                    log!("viewer: window for '{}' closed", w.name);
                    render::forget(&self.render_state, w.id);
                    w.shutdown();
                }
                WindowAction::Reconnect => {
                    let w = &self.windows[i];
                    match self.state.peer(&w.peer_id) {
                        Some(p) => {
                            let wid = w.id;
                            self.state.connect_saved(p);
                            self.reconnecting = self.state.connect_attempt().map(|a| (wid, a));
                        }
                        None => {
                            self.state.connect_error =
                                Some("목록에 없는 컴퓨터입니다. 코드로 다시 연결하세요".into())
                        }
                    }
                    i += 1;
                }
            }
        }
    }

    fn on_exit(&mut self) {
        let viewers = !self.windows.is_empty();
        for w in self.windows.drain(..) {
            w.shutdown();
        }
        self.state.shutdown(viewers);
    }
}
