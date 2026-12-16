//! The installer's window: install (or update), its progress as a checklist,
//! the end; and the same for uninstalling. The work itself is behind
//! [`Actions`] (the real one in `main.rs`, a fake one in `examples/preview.rs`).
use eframe::egui::{self, Color32, CornerRadius, FontId, Margin, RichText, Stroke};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

const GROUND: Color32 = Color32::from_rgb(0xF4, 0xF5, 0xF7);
const SURFACE: Color32 = Color32::WHITE;
const INK: Color32 = Color32::from_rgb(0x1B, 0x22, 0x2E);
const MUTED: Color32 = Color32::from_rgb(0x67, 0x6F, 0x7C);
const LINE: Color32 = Color32::from_rgb(0xE1, 0xE4, 0xE9);
const ACCENT: Color32 = Color32::from_rgb(0x00, 0x52, 0xD9);
const DONE: Color32 = Color32::from_rgb(0x1F, 0x9D, 0x61);
const PENDING: Color32 = Color32::from_rgb(0xC5, 0xCA, 0xD2);
const DANGER: Color32 = Color32::from_rgb(0xC2, 0x3A, 0x32);

const LOGO128: &[u8] = include_bytes!("../../app/assets/logo128.rgba");
/// The ONVIA navy of the wordmark, and the left column's tint.
const NAVY: Color32 = Color32::from_rgb(0x00, 0x1C, 0x5B);
const BRAND_BG: Color32 = Color32::from_rgb(0xE8, 0xEF, 0xFC);
const BRAND_WIDTH: f32 = 176.0;
const ICON64: &[u8] = include_bytes!("../../app/assets/icon64.rgba");

pub const INSTALL_STEPS: [&str; 4] = [
    "실행 중인 ONVIA 닫기",
    "프로그램 파일 복사",
    "ONVIA 서비스 등록과 시작",
    "자동 실행과 바로 가기 만들기",
];
pub const UNINSTALL_STEPS: [&str; 3] = [
    "ONVIA 서비스 멈추고 지우기",
    "자동 실행, 바로 가기, 앱 목록에서 지우기",
    "프로그램 파일 지우기",
];

/// What the window is for.
#[derive(Debug, Clone)]
pub enum Mode {
    /// A fresh install into `dir` (the person may pick another folder).
    Install { dir: PathBuf, browse_from: PathBuf },
    /// Replacing an installed version. `from_app`: started by ONVIA's update
    /// window: no question, start right away, start ONVIA after.
    Update { from_app: bool },
    /// `has_data`: there is a computer list and code that could be deleted.
    Uninstall { has_data: bool },
}

/// The installer's work, run off the UI thread; `step(i)` marks step `i` started.
pub trait Actions: Send + Sync + 'static {
    /// The folder picker; `Ok(None)` when cancelled.
    fn pick_folder(&self, from: &Path) -> Result<Option<PathBuf>, String>;
    /// The folder ONVIA would really go into, or why it cannot.
    fn check_dir(&self, dir: &Path) -> Result<PathBuf, String>;
    fn install(&self, dir: Option<PathBuf>, step: &dyn Fn(usize)) -> Result<(), String>;
    /// Returns what could not be removed.
    fn uninstall(&self, delete_data: bool, step: &dyn Fn(usize)) -> Result<Vec<String>, String>;
    fn launch_app(&self) -> Result<(), String>;
}

enum Msg {
    Step(usize),
    Finished(Result<Vec<String>, String>),
}

enum Screen {
    Start,
    Working { step: usize },
    Done { problems: Vec<String> },
    Failed(String),
}

struct App {
    mode: Mode,
    version: String,
    actions: Arc<dyn Actions>,
    screen: Screen,
    rx: Option<mpsc::Receiver<Msg>>,
    dir: Option<PathBuf>,
    dir_error: Option<String>,
    delete_data: bool,
    launch_after: bool,
    logo: Option<egui::TextureHandle>,
    started: Instant,
    close_at: Option<Instant>,
}

/// Opens the window and runs until it closes.
pub fn run(mode: Mode, version: &str, actions: Arc<dyn Actions>) -> Result<(), String> {
    let title = match mode {
        Mode::Uninstall { .. } => "ONVIA 제거",
        _ => "ONVIA 설치",
    };
    let icon = egui::IconData { rgba: ICON64.to_vec(), width: 64, height: 64 };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(title)
            .with_icon(Arc::new(icon))
            .with_inner_size([660.0, 440.0])
            .with_resizable(false)
            .with_maximize_button(false),
        ..Default::default()
    };
    let dir = match &mode {
        Mode::Install { dir, .. } => Some(dir.clone()),
        _ => None,
    };
    let start_now = matches!(mode, Mode::Update { from_app: true })
        || (cfg!(debug_assertions) && std::env::var_os("PREVIEW_START").is_some());
    let version = version.to_string();
    eframe::run_native(
        title,
        options,
        Box::new(move |cc| {
            install_fonts(&cc.egui_ctx);
            style(&cc.egui_ctx);
            let mut app = App {
                mode,
                version,
                actions,
                screen: Screen::Start,
                rx: None,
                dir,
                dir_error: None,
                delete_data: false,
                launch_after: true,
                logo: None,
                started: Instant::now(),
                close_at: None,
            };
            if start_now {
                app.start(&cc.egui_ctx);
            }
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| format!("설치 화면을 열 수 없습니다: {e}"))
}

fn install_fonts(ctx: &egui::Context) {
    use egui::epaint::text::{FontInsert, FontPriority, InsertFontFamily};
    for (file, family) in [
        ("malgun.ttf", egui::FontFamily::Proportional),
        ("malgunbd.ttf", egui::FontFamily::Name("bold".into())),
        ("malgun.ttf", egui::FontFamily::Name("bold".into())),
    ] {
        if let Ok(bytes) = std::fs::read(format!(r"C:\Windows\Fonts\{file}")) {
            ctx.add_font(FontInsert {
                name: format!("{file}-{family:?}"),
                data: egui::FontData::from_owned(bytes),
                families: vec![InsertFontFamily { family, priority: FontPriority::Lowest }],
            });
        }
    }
}

fn bold() -> egui::FontFamily {
    egui::FontFamily::Name("bold".into())
}

fn style(ctx: &egui::Context) {
    ctx.set_theme(egui::Theme::Light);
    ctx.style_mut_of(egui::Theme::Light, |s| {
        s.text_styles.insert(egui::TextStyle::Body, FontId::proportional(14.0));
        s.text_styles.insert(egui::TextStyle::Button, FontId::proportional(14.0));
        s.text_styles.insert(egui::TextStyle::Small, FontId::proportional(12.0));
        s.spacing.item_spacing = egui::vec2(8.0, 8.0);
        s.spacing.button_padding = egui::vec2(16.0, 7.0);
        s.spacing.interact_size.y = 32.0;
        let v = &mut s.visuals;
        v.panel_fill = GROUND;
        v.window_fill = SURFACE;
        v.selection.bg_fill = Color32::from_rgb(0xE3, 0xEC, 0xFC);
        v.selection.stroke = Stroke::new(1.0, ACCENT);
        let r = CornerRadius::same(7);
        for w in [&mut v.widgets.inactive, &mut v.widgets.hovered, &mut v.widgets.active] {
            w.corner_radius = r;
            w.fg_stroke.color = INK;
            w.expansion = 0.0;
        }
        v.widgets.inactive.weak_bg_fill = SURFACE;
        v.widgets.inactive.bg_stroke = Stroke::new(1.0, Color32::from_rgb(0xD3, 0xD7, 0xDE));
        v.widgets.hovered.weak_bg_fill = Color32::from_rgb(0xF0, 0xF2, 0xF5);
        v.widgets.hovered.bg_stroke = Stroke::new(1.0, Color32::from_rgb(0xBF, 0xC5, 0xCF));
    });
}

fn muted(t: impl Into<String>) -> RichText {
    RichText::new(t).color(MUTED)
}

fn primary(text: &str, colour: Color32) -> egui::Button<'static> {
    egui::Button::new(RichText::new(text.to_string()).color(Color32::WHITE).family(bold()))
        .fill(colour)
        .stroke(Stroke::NONE)
        .min_size(egui::vec2(96.0, 34.0))
}

impl App {
    fn steps(&self) -> &'static [&'static str] {
        match self.mode {
            Mode::Uninstall { .. } => &UNINSTALL_STEPS,
            _ => &INSTALL_STEPS,
        }
    }

    fn start(&mut self, ctx: &egui::Context) {
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        self.screen = Screen::Working { step: 0 };
        let actions = self.actions.clone();
        let ctx = ctx.clone();
        let mode = self.mode.clone();
        let (dir, delete) = (self.dir.clone(), self.delete_data);
        std::thread::spawn(move || {
            let step = |i: usize| {
                let _ = tx.send(Msg::Step(i));
                ctx.request_repaint();
            };
            let r = match mode {
                Mode::Uninstall { .. } => actions.uninstall(delete, &step),
                Mode::Install { .. } => actions.install(dir, &step).map(|_| Vec::new()),
                Mode::Update { .. } => actions.install(None, &step).map(|_| Vec::new()),
            };
            let _ = tx.send(Msg::Finished(r));
            ctx.request_repaint();
        });
    }

    fn poll(&mut self, ctx: &egui::Context) {
        let Some(rx) = &self.rx else { return };
        while let Ok(m) = rx.try_recv() {
            match m {
                Msg::Step(i) => self.screen = Screen::Working { step: i },
                Msg::Finished(Ok(problems)) => {
                    self.screen = Screen::Done { problems };
                    // ONVIA is started again by the update itself (it was running).
                    if let Mode::Update { from_app: true } = self.mode {
                        self.close_at = Some(Instant::now() + Duration::from_secs(2));
                    }
                }
                Msg::Finished(Err(e)) => self.screen = Screen::Failed(e),
            }
        }
        if let Some(t) = self.close_at {
            if Instant::now() >= t {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            } else {
                ctx.request_repaint_after(t - Instant::now());
            }
        }
    }

    /// The left column: the ONVIA mark, name and version.
    fn brand(&mut self, ui: &egui::Ui, rect: egui::Rect) {
        let tex = self
            .logo
            .get_or_insert_with(|| {
                let img = egui::ColorImage::from_rgba_unmultiplied([128, 128], LOGO128);
                ui.ctx().load_texture("logo", img, egui::TextureOptions::LINEAR)
            })
            .clone();
        let p = ui.painter();
        p.rect_filled(rect, 0.0, BRAND_BG);
        let mark = egui::Rect::from_center_size(egui::pos2(rect.center().x, rect.top() + 92.0), egui::vec2(88.0, 88.0));
        p.image(tex.id(), mark, egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)), Color32::WHITE);
        p.text(
            egui::pos2(rect.center().x, mark.bottom() + 14.0),
            egui::Align2::CENTER_TOP,
            "ONVIA",
            FontId::new(24.0, bold()),
            NAVY,
        );
        p.text(
            egui::pos2(rect.center().x, rect.bottom() - 22.0),
            egui::Align2::CENTER_BOTTOM,
            format!("버전 {}", self.version),
            FontId::proportional(12.0),
            MUTED,
        );
    }

    fn title(ui: &mut egui::Ui, text: &str) {
        ui.label(RichText::new(text).size(22.0).family(bold()).color(INK));
    }

    fn start_screen(&mut self, ui: &mut egui::Ui) -> Option<Action> {
        match self.mode.clone() {
            Mode::Install { browse_from, .. } => {
                Self::title(ui, "ONVIA 설치");
                ui.label(muted("내 컴퓨터끼리 화면을 보고 조작하는 원격 프로그램입니다."));
                ui.add_space(10.0);
                for line in [
                    "컴퓨터가 켜지면 자동으로 실행되어, 로그인 화면에서도 연결을 받습니다.",
                    "로그인하면 알림 영역에 ONVIA 아이콘이 생깁니다.",
                    "시작 메뉴와 바탕 화면에 바로 가기를 만듭니다.",
                ] {
                    bullet(ui, line);
                }
                ui.add_space(14.0);
                card(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 2.0;
                            ui.label(muted("설치 위치").small());
                            let d = self.dir.as_ref().map(|d| d.display().to_string()).unwrap_or_default();
                            ui.label(RichText::new(d).color(INK));
                        });
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.button("바꾸기").clicked() {
                                match self.actions.pick_folder(&browse_from) {
                                    Ok(Some(p)) => match self.actions.check_dir(&p) {
                                        Ok(d) => {
                                            self.dir = Some(d);
                                            self.dir_error = None;
                                        }
                                        Err(e) => self.dir_error = Some(e),
                                    },
                                    Ok(None) => {}
                                    Err(e) => self.dir_error = Some(e),
                                }
                            }
                        });
                    });
                });
                if let Some(e) = &self.dir_error {
                    ui.add(egui::Label::new(RichText::new(e).color(DANGER).small()).wrap());
                }
                footer(ui, "설치", ACCENT)
            }
            Mode::Update { .. } => {
                Self::title(ui, "ONVIA 업데이트");
                ui.label(muted(format!("새 버전 {}으로 바꿉니다.", self.version)));
                ui.add_space(10.0);
                bullet(ui, "실행 중인 ONVIA는 닫혔다가 다시 켜집니다.");
                bullet(ui, "등록된 컴퓨터와 이 컴퓨터의 코드는 그대로 남습니다.");
                bullet(ui, "다른 컴퓨터에서 연결해 있으면 잠깐 끊깁니다.");
                footer(ui, "업데이트", ACCENT)
            }
            Mode::Uninstall { has_data } => {
                Self::title(ui, "ONVIA 제거");
                ui.label(muted("이 컴퓨터에서 ONVIA와 ONVIA 서비스를 지웁니다."));
                ui.add_space(10.0);
                if has_data {
                    card(ui, |ui| {
                        ui.checkbox(&mut self.delete_data, "등록된 컴퓨터 목록과 이 컴퓨터의 코드도 지우기");
                        ui.label(
                            muted("지우지 않으면 다시 설치했을 때 그대로 쓸 수 있습니다.").small(),
                        );
                    });
                }
                footer(ui, "제거", DANGER)
            }
        }
    }

    fn working_screen(&self, ui: &mut egui::Ui, current: usize, failed: bool) {
        let all_done = matches!(self.screen, Screen::Done { .. });
        card(ui, |ui| {
            for (i, name) in self.steps().iter().enumerate() {
                let state = if all_done || i < current {
                    Mark::Done
                } else if i == current && failed {
                    Mark::Failed
                } else if i == current {
                    Mark::Running
                } else {
                    Mark::Pending
                };
                ui.horizontal(|ui| {
                    let (r, _) = ui.allocate_exact_size(egui::vec2(20.0, 22.0), egui::Sense::hover());
                    draw_mark(ui, r.center(), state, self.started.elapsed().as_secs_f32());
                    let colour = match state {
                        Mark::Pending => MUTED,
                        Mark::Failed => DANGER,
                        _ => INK,
                    };
                    ui.label(RichText::new(*name).color(colour));
                });
            }
        });
        if matches!(self.screen, Screen::Working { .. }) {
            ui.ctx().request_repaint_after(Duration::from_millis(30));
        }
    }
}

enum Action {
    Go,
    Cancel,
}

#[derive(Clone, Copy, PartialEq)]
enum Mark {
    Done,
    Running,
    Pending,
    Failed,
}

fn draw_mark(ui: &egui::Ui, c: egui::Pos2, m: Mark, t: f32) {
    let p = ui.painter();
    match m {
        Mark::Done => {
            p.circle_filled(c, 8.0, DONE);
            let s = Stroke::new(1.8, Color32::WHITE);
            p.line(vec![c + egui::vec2(-3.5, 0.2), c + egui::vec2(-1.0, 2.8), c + egui::vec2(3.8, -2.6)], s);
        }
        Mark::Running => {
            p.circle_stroke(c, 7.0, Stroke::new(2.0, Color32::from_rgb(0xDC, 0xE6, 0xFA)));
            let a0 = t * 5.0;
            let pts = (0..=12)
                .map(|i| {
                    let a = a0 + i as f32 * 0.14;
                    c + 7.0 * egui::vec2(a.cos(), a.sin())
                })
                .collect();
            p.line(pts, Stroke::new(2.0, ACCENT));
        }
        Mark::Pending => {
            p.circle_stroke(c, 7.0, Stroke::new(1.5, PENDING));
        }
        Mark::Failed => {
            p.circle_filled(c, 8.0, DANGER);
            let s = Stroke::new(1.8, Color32::WHITE);
            p.line_segment([c + egui::vec2(-3.0, -3.0), c + egui::vec2(3.0, 3.0)], s);
            p.line_segment([c + egui::vec2(-3.0, 3.0), c + egui::vec2(3.0, -3.0)], s);
        }
    }
}

fn bullet(ui: &mut egui::Ui, text: &str) {
    ui.horizontal_top(|ui| {
        let (r, _) = ui.allocate_exact_size(egui::vec2(12.0, 18.0), egui::Sense::hover());
        ui.painter().circle_filled(r.center(), 2.2, ACCENT);
        ui.add(egui::Label::new(RichText::new(text).color(INK)).wrap());
    });
}

fn card(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(1.0, LINE))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(16, 12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui);
        });
}

/// [취소] [go] at the bottom right.
fn footer(ui: &mut egui::Ui, go: &str, colour: Color32) -> Option<Action> {
    let mut act = None;
    let h = ui.available_height();
    ui.add_space((h - 40.0).max(0.0));
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
        if ui.add(primary(go, colour)).clicked() {
            act = Some(Action::Go);
        }
        if ui.add(egui::Button::new("취소").min_size(egui::vec2(80.0, 34.0))).clicked() {
            act = Some(Action::Cancel);
        }
    });
    act
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll(&ctx);
        #[cfg(debug_assertions)]
        shot(&ctx);
        let full = ui.max_rect();
        let (left, right) = full.split_left_right_at_x(full.left() + BRAND_WIDTH);
        self.brand(ui, left);
        let mut ui = ui.new_child(egui::UiBuilder::new().max_rect(right));
        let ui = &mut ui;
        egui::Frame::new().fill(GROUND).inner_margin(Margin::symmetric(32, 30)).show(ui, |ui| {
            ui.set_min_size(ui.available_size());
            let verb = match self.mode {
                Mode::Install { .. } => "설치",
                Mode::Update { .. } => "업데이트",
                Mode::Uninstall { .. } => "제거",
            };
            match &self.screen {
                Screen::Start => match self.start_screen(ui) {
                    Some(Action::Go) => self.start(&ctx),
                    Some(Action::Cancel) => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
                    None => {}
                },
                Screen::Working { step } => {
                    let step = *step;
                    Self::title(ui, &format!("{verb}하는 중"));
                    ui.label(muted("잠시만 기다리세요. 창을 닫지 마세요."));
                    ui.add_space(14.0);
                    self.working_screen(ui, step, false);
                }
                Screen::Done { problems } => {
                    let problems = problems.clone();
                    let title = match self.mode {
                        Mode::Uninstall { .. } => "ONVIA를 제거했습니다".to_string(),
                        _ => format!("{verb}가 끝났습니다"),
                    };
                    Self::title(ui, &title);
                    let note = match self.mode {
                        Mode::Update { from_app: true } => "ONVIA를 다시 켭니다.",
                        Mode::Update { from_app: false } => "ONVIA가 다시 켜집니다.",
                        Mode::Install { .. } => "이제 다른 컴퓨터에서 이 컴퓨터로 연결할 수 있습니다.",
                        Mode::Uninstall { .. } if problems.is_empty() => "모두 지웠습니다.",
                        Mode::Uninstall { .. } => "일부는 지우지 못했습니다.",
                    };
                    ui.label(muted(note));
                    ui.add_space(14.0);
                    self.working_screen(ui, usize::MAX, false);
                    for p in &problems {
                        ui.add(egui::Label::new(RichText::new(p).color(DANGER).small()).wrap());
                    }
                    let fresh = matches!(self.mode, Mode::Install { .. });
                    let h = ui.available_height();
                    ui.add_space((h - 40.0).max(0.0));
                    ui.horizontal(|ui| {
                        if fresh {
                            ui.checkbox(&mut self.launch_after, "지금 ONVIA 실행");
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if self.close_at.is_none() && ui.add(primary("완료", ACCENT)).clicked() {
                                if fresh && self.launch_after {
                                    let _ = self.actions.launch_app();
                                }
                                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                            }
                        });
                    });
                }
                Screen::Failed(e) => {
                    let e = e.clone();
                    Self::title(ui, &format!("{verb}하지 못했습니다"));
                    ui.add_space(6.0);
                    card(ui, |ui| {
                        egui::ScrollArea::vertical().max_height(150.0).show(ui, |ui| {
                            ui.add(egui::Label::new(RichText::new(&e).color(INK)).wrap());
                        });
                    });
                    let h = ui.available_height();
                    ui.add_space((h - 40.0).max(0.0));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.add(primary("닫기", ACCENT)).clicked() {
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                    });
                }
            }
        });
    }
}

/// Debug builds: `REMOTE_UI_SHOT=<file.bmp>` saves the window after
/// `SHOT_AFTER_MS` (default 600) and exits.
#[cfg(debug_assertions)]
fn shot(ctx: &egui::Context) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static ASKED: AtomicBool = AtomicBool::new(false);
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    let Some(path) = std::env::var_os("REMOTE_UI_SHOT") else { return };
    let after = std::env::var("SHOT_AFTER_MS").ok().and_then(|s| s.parse().ok()).unwrap_or(600);
    let start = *START.get_or_init(Instant::now);
    ctx.request_repaint();
    if start.elapsed() < Duration::from_millis(after) || ASKED.swap(true, Ordering::Relaxed) {
        return;
    }
    let path = PathBuf::from(path);
    let cb = egui::ScreenshotCallback::new(move |img| {
        let [w, h] = img.resolution();
        let mut b = Vec::with_capacity(54 + w * h * 4);
        b.extend_from_slice(b"BM");
        b.extend_from_slice(&((54 + w * h * 4) as u32).to_le_bytes());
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
        let _ = std::fs::write(&path, b);
        std::process::exit(0);
    });
    ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(cb));
}
