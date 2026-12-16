//! The eframe app: main window plus one deferred viewport per viewer session.
pub mod home;
pub mod picker;
pub mod session;
pub mod theme;
pub mod transfers;
pub mod updater;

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
    /// Started at sign-in: go to the tray once the window exists (a command
    /// sent before the first frame is ignored).
    start_minimized: bool,
    /// Set by the thread of `watch_show_requests`.
    show_requested: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// The notification-area icon ([X] hides the window there).
    tray: Option<crate::tray::Tray>,
    /// The tray's balloon was shown (once per run).
    tray_noted: bool,
    /// [종료] from the tray: the next close really closes.
    quitting: bool,
}

impl RemoteApp {
    pub fn new(
        state: AppState,
        render_state: egui_wgpu::RenderState,
        start_minimized: bool,
    ) -> RemoteApp {
        RemoteApp {
            start_minimized,
            show_requested: Default::default(),
            state,
            home: home::HomeUi::default(),
            windows: Vec::new(),
            render_state,
            reconnecting: None,
            tray: None,
            tray_noted: false,
            quitting: false,
        }
    }
}

/// Notices a main thread that stopped (no pass for a while) and logs what it
/// was doing: a hang leaves a trace even though nothing else gets logged.
pub(crate) mod watchdog {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Mutex, Once};
    use std::time::{Duration, Instant};

    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    static BEAT_MS: AtomicU64 = AtomicU64::new(0);
    static PHASE: Mutex<&'static str> = Mutex::new("starting");
    const STUCK_AFTER: Duration = Duration::from_secs(5);

    fn now_ms() -> u64 {
        START.get_or_init(Instant::now).elapsed().as_millis() as u64
    }

    /// Called at every pass of the main window (which ticks at least every
    /// second, shown or hidden); starts the watching thread once.
    pub fn beat(ctx: &eframe::egui::Context, what: &'static str) {
        BEAT_MS.store(now_ms(), Ordering::Relaxed);
        phase(what);
        ctx.request_repaint_after(Duration::from_secs(1));
        static RUN: Once = Once::new();
        RUN.call_once(|| {
            let _ = std::thread::Builder::new().name("ui-watchdog".into()).spawn(|| {
                let mut reported = false;
                loop {
                    std::thread::sleep(Duration::from_secs(1));
                    let quiet = now_ms().saturating_sub(BEAT_MS.load(Ordering::Relaxed));
                    if quiet >= STUCK_AFTER.as_millis() as u64 {
                        if !reported {
                            reported = true;
                            let p = *PHASE.lock().unwrap_or_else(|e| e.into_inner());
                            crate::log!("ui: the window has not updated for {:.0} s (last: {p})", quiet as f64 / 1000.0);
                        }
                    } else if reported {
                        reported = false;
                        crate::log!("ui: the window updates again");
                    }
                }
            });
        });
    }

    pub fn phase(what: &'static str) {
        *PHASE.lock().unwrap_or_else(|e| e.into_inner()) = what;
    }
}

impl RemoteApp {
    /// The tray icon's clicks, and [X] on the main window: hide it in the tray
    /// (sessions and the host keep running). Without a tray icon [X] closes.
    /// A second copy started for the same data asks this one to show its
    /// window (see `single_instance`).
    fn watch_show_requests(&self, ctx: &egui::Context) {
        use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
        use windows::Win32::System::Threading::{WaitForSingleObject, INFINITE};
        let Some(&raw) = crate::SHOW_EVENT.get() else { return };
        let (flag, c) = (self.show_requested.clone(), ctx.clone());
        let _ = std::thread::Builder::new().name("show-requests".into()).spawn(move || loop {
            // SAFETY: the event handle lives as long as the process.
            if unsafe { WaitForSingleObject(HANDLE(raw as *mut _), INFINITE) } != WAIT_OBJECT_0 {
                break;
            }
            flag.store(true, std::sync::atomic::Ordering::Relaxed);
            c.request_repaint();
        });
    }

    fn tray(&mut self, ctx: &egui::Context) {
        if self.tray.is_none() && ctx.cumulative_frame_nr() == 0 {
            let c = ctx.clone();
            self.tray = crate::tray::Tray::start(move || c.request_repaint());
        }
        if ctx.cumulative_frame_nr() == 0 {
            self.watch_show_requests(ctx);
        }
        if self.show_requested.swap(false, std::sync::atomic::Ordering::Relaxed) {
            log!("ui: opened again (the program was started a second time)");
            for cmd in [
                egui::ViewportCommand::Visible(true),
                egui::ViewportCommand::Minimized(false),
                egui::ViewportCommand::Focus,
            ] {
                ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, cmd);
            }
        }
        let Some(tray) = &self.tray else { return };
        while let Ok(e) = tray.events.try_recv() {
            match e {
                crate::tray::Event::Show => {
                    for cmd in [
                        egui::ViewportCommand::Visible(true),
                        egui::ViewportCommand::Minimized(false),
                        egui::ViewportCommand::Focus,
                    ] {
                        ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, cmd);
                    }
                }
                crate::tray::Event::Quit => {
                    log!("ui: quit from the tray");
                    self.quitting = true;
                    tray.remove();
                    ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, egui::ViewportCommand::Close);
                }
            }
        }
        let close = ctx.input_for(egui::ViewportId::ROOT, |i| i.viewport().close_requested());
        if close && !self.quitting {
            ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, egui::ViewportCommand::CancelClose);
            ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, egui::ViewportCommand::Visible(false));
            // Where the window went: once a run, and every time while Windows
            // keeps the icon behind ^ (where it is easy to miss).
            let hidden = tray.icon_hidden();
            log!("ui: [X]: hidden in the tray (icon {})", if hidden { "behind ^" } else { "shown" });
            if hidden || !self.tray_noted {
                self.tray_noted = true;
                tray.note_still_running(hidden);
            }
        }
    }
}

impl eframe::App for RemoteApp {
    /// Runs even while the main window is minimized: an approval request brings it
    /// to the front.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        watchdog::beat(ctx, "main window");
        #[cfg(debug_assertions)]
        if std::env::var_os("REMOTE_STALL_TEST").is_some() && ctx.input(|i| i.time) > 6.0 {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| std::thread::sleep(std::time::Duration::from_secs(8))); // the watchdog must notice
        }
        self.tray(ctx);
        if self.start_minimized {
            // eframe shows the window after its first paint, which would undo an
            // earlier minimize: wait a few frames (repainting until then).
            if ctx.cumulative_frame_nr() >= 3 {
                self.start_minimized = false;
                if self.tray.is_some() {
                    crate::log!("ui: started at sign-in; in the tray");
                    ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, egui::ViewportCommand::Visible(false));
                } else {
                    crate::log!("ui: started at sign-in; minimizing");
                    ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, egui::ViewportCommand::Minimized(true));
                }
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
        #[cfg(feature = "ui-preview")]
        if std::env::var("REMOTE_UI_TAB").as_deref() == Ok("bar") {
            shot::preview_bar(ui.ctx(), &mut self.state, &self.windows);
        } else {
            shot::step(ui.ctx(), &mut self.home);
        }
        #[cfg(all(debug_assertions, not(feature = "ui-preview")))]
        shot::step(ui.ctx(), &mut self.home);
        watchdog::phase("main window");
        self.home.show(ui, &mut self.state);
        let ctx = ui.ctx().clone();
        let mut i = 0;
        while i < self.windows.len() {
            watchdog::phase("session window pass");
            match self.windows[i].show(&ctx) {
                WindowAction::None => i += 1,
                WindowAction::Close => {
                    let w = self.windows.remove(i);
                    log!("viewer: window for '{}' closed", w.name);
                    watchdog::phase("closing a session");
                    render::forget(&self.render_state, w.id);
                    w.shutdown();
                }
                WindowAction::CheckUpdate => {
                    self.home.check_updates(&ctx);
                    for cmd in [
                        egui::ViewportCommand::Visible(true),
                        egui::ViewportCommand::Minimized(false),
                        egui::ViewportCommand::Focus,
                    ] {
                        ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, cmd);
                    }
                    i += 1;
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

/// Debug builds: `REMOTE_UI_SHOT=<file.bmp>` saves the main window as a picture
/// after a few frames and exits (`REMOTE_UI_TAB=this` shows the second tab).
#[cfg(debug_assertions)]
mod shot {
    use eframe::egui;

    pub fn step(ctx: &egui::Context, home: &mut super::home::HomeUi) {
        let Some(path) = std::env::var_os("REMOTE_UI_SHOT") else { return };
        if std::env::var("REMOTE_UI_TAB").as_deref() == Ok("this") {
            home.show_this_pc();
        }
        static ASKED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if ctx.cumulative_frame_nr() >= 20 && !ASKED.swap(true, std::sync::atomic::Ordering::Relaxed) {
            let path = std::path::PathBuf::from(path);
            let cb = egui::ScreenshotCallback::new(move |img| {
                if let Err(e) = write_bmp(&path, &img) {
                    crate::log!("ui shot: {e}");
                }
                std::process::exit(0);
            });
            ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, egui::ViewportCommand::Screenshot(cb));
        }
        ctx.request_repaint();
    }

    /// A remote window over an in-memory connection (a blank host, no input
    /// applied anywhere); its bar is saved after a few frames.
    #[cfg(feature = "ui-preview")]
    pub fn preview_bar(
        ctx: &egui::Context,
        st: &mut crate::state::AppState,
        windows: &[super::SessionWindow],
    ) {
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
        static STARTED: AtomicBool = AtomicBool::new(false);
        static SHOT_AT: AtomicU64 = AtomicU64::new(0);
        let Some(path) = std::env::var_os("REMOTE_UI_SHOT") else { return };
        ctx.request_repaint();
        if !STARTED.swap(true, Ordering::Relaxed) {
            let (tx, rx) = std::sync::mpsc::channel();
            st.rt_handle().spawn(async move {
                let (host, viewer) = link::testutil::linked_pair().await;
                tokio::spawn(session::run_host_with(
                    host,
                    Box::new(Blank),
                    Box::new(Nothing),
                    xfer::CancellationToken::new(),
                    session::HostOptions { features: proto::features::ALL, ..Default::default() },
                ));
                let v = session::ViewerSession::start_with(viewer, proto::features::ALL, None).await;
                let _ = tx.send(v);
            });
            let session = rx.recv().expect("preview").expect("preview session");
            st.new_sessions.push(crate::state::NewSession {
                attempt: 0,
                session,
                peer_id: uuid::Uuid::nil(),
                name: "서버컴".into(),
                clip: None,
                sound: std::sync::Arc::new(crate::sound::Sound::new()),
            });
            return;
        }
        // `PREVIEW_KEEP`: leave the window open (to try it by hand).
        if std::env::var_os("PREVIEW_KEEP").is_some() {
            return;
        }
        let Some(w) = windows.first() else { return };
        let n = ctx.cumulative_frame_nr();
        if SHOT_AT.load(Ordering::Relaxed) == 0 {
            SHOT_AT.store(n + 40, Ordering::Relaxed);
        } else if n == SHOT_AT.load(Ordering::Relaxed) {
            let path = std::path::PathBuf::from(path);
            let cb = egui::ScreenshotCallback::new(move |img| {
                if let Err(e) = write_bmp(&path, &img) {
                    crate::log!("ui shot: {e}");
                }
                std::process::exit(0);
            });
            ctx.send_viewport_cmd_to(w.viewport, egui::ViewportCommand::Screenshot(cb));
        }
    }

    #[cfg(feature = "ui-preview")]
    struct Blank;
    #[cfg(feature = "ui-preview")]
    impl session::FrameSource for Blank {
        fn size(&self) -> (u32, u32) {
            (1, 1)
        }
        fn next(&mut self, _force_key: bool) -> session::Result<session::SourceEvent> {
            std::thread::sleep(std::time::Duration::from_millis(10));
            Ok(session::SourceEvent::Idle)
        }
        fn set_bitrate(&mut self, _kbps: u32) {}
    }
    #[cfg(feature = "ui-preview")]
    struct Nothing;
    #[cfg(feature = "ui-preview")]
    impl session::InputSink for Nothing {
        fn inject(&mut self, _ev: &proto::InputEvent) {}
        fn release_all(&mut self) {}
    }

    fn write_bmp(path: &std::path::Path, img: &egui::ColorImage) -> std::io::Result<()> {
        let [w, h] = img.resolution();
        let row = w * 4;
        let mut b = Vec::with_capacity(54 + row * h);
        let size = (54 + row * h) as u32;
        b.extend_from_slice(b"BM");
        b.extend_from_slice(&size.to_le_bytes());
        b.extend_from_slice(&[0; 4]);
        b.extend_from_slice(&54u32.to_le_bytes());
        b.extend_from_slice(&40u32.to_le_bytes());
        b.extend_from_slice(&(w as i32).to_le_bytes());
        b.extend_from_slice(&(-(h as i32)).to_le_bytes());
        b.extend_from_slice(&1u16.to_le_bytes());
        b.extend_from_slice(&32u16.to_le_bytes());
        b.extend_from_slice(&[0; 24]);
        for p in img.pixels() {
            let [r, g, bl, a] = p.to_srgba_unmultiplied();
            b.extend_from_slice(&[bl, g, r, a]);
        }
        std::fs::write(path, b)
    }
}
