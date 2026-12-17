//! The update window: a check at start and every 6 hours, the release notes,
//! [지금 업데이트] [나중에] [이 버전 건너뛰기], then download, check, install.
use super::theme;
use crate::update::{self, Release};
use eframe::egui;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const FIRST_CHECK: Duration = Duration::from_secs(8);
const EVERY: Duration = Duration::from_secs(6 * 60 * 60);

#[derive(Debug, Clone, PartialEq, Eq)]
enum Phase {
    Idle,
    Checking { by_hand: bool },
    UpToDate,
    Failed(String),
    Available(Release),
    Downloading(Release),
    Installing,
}

pub struct Updater {
    dir: PathBuf,
    phase: Arc<Mutex<Phase>>,
    percent: Arc<AtomicU32>,
    next: Instant,
    /// The release shown in the window (closed with [나중에] for this run).
    window: Option<Release>,
    later: Option<String>,
    /// The portable zip: no installer, the new zip comes from the release page.
    portable: bool,
}

impl Updater {
    pub fn new(dir: PathBuf) -> Updater {
        // Debug screenshots: `REMOTE_UI_FAKE_UPDATE=1` shows a made-up release.
        #[cfg(debug_assertions)]
        let start = if std::env::var_os("REMOTE_UI_FAKE_UPDATE").is_some() {
            Phase::Available(Release {
                version: "0.2.1".into(),
                notes: "- 고침: 로그아웃 뒤 로그인 화면에서 연결이 안 되던 문제\n- 추가: 원격 화면 썸네일\n- 추가: 설치 프로그램 화면".into(),
                url: String::new(),
                sha256: String::new(),
            })
        } else {
            Phase::Idle
        };
        #[cfg(not(debug_assertions))]
        let start = Phase::Idle;
        Updater {
            dir,
            phase: Arc::new(Mutex::new(start)),
            percent: Arc::new(AtomicU32::new(0)),
            next: Instant::now() + FIRST_CHECK,
            window: None,
            later: None,
            portable: crate::portable_data_dir().is_some(),
        }
    }

    fn phase(&self) -> Phase {
        self.phase.lock().unwrap().clone()
    }

    fn set(&self, p: Phase) {
        *self.phase.lock().unwrap() = p;
    }

    /// A check asked for by hand shows the window again after [나중에].
    pub fn forget_later(&mut self) {
        self.later = None;
    }

    pub fn check_now(&mut self, ctx: &egui::Context, by_hand: bool) {
        if matches!(self.phase(), Phase::Checking { .. } | Phase::Downloading(_) | Phase::Installing) {
            return;
        }
        self.set(Phase::Checking { by_hand });
        self.next = Instant::now() + EVERY;
        let (phase, ctx) = (self.phase.clone(), ctx.clone());
        std::thread::spawn(move || {
            let p = match update::check() {
                Ok(Some(r)) => Phase::Available(r),
                Ok(None) => Phase::UpToDate,
                Err(e) => {
                    crate::log!("update: check failed: {e}");
                    Phase::Failed(e)
                }
            };
            *phase.lock().unwrap() = p;
            ctx.request_repaint();
        });
    }

    /// Runs the timer and shows the window when a release is new to the person.
    pub fn show(&mut self, ctx: &egui::Context) {
        if Instant::now() >= self.next {
            self.check_now(ctx, false);
        }
        ctx.request_repaint_after(self.next.saturating_duration_since(Instant::now()).min(Duration::from_secs(60)));
        let phase = self.phase();
        if let Phase::Available(r) = &phase {
            let skipped = update::skipped(&self.dir).as_deref() == Some(r.version.as_str());
            let later = self.later.as_deref() == Some(r.version.as_str());
            if self.window.is_none() && !skipped && !later {
                self.window = Some(r.clone());
            }
        }
        if let Some(r) = self.window.clone() {
            self.dialog(ctx, &r, &phase);
        }
    }

    /// The [이 컴퓨터] tab's line: version, state, [업데이트 확인].
    pub fn status_row(&mut self, ui: &mut egui::Ui) {
        let phase = self.phase();
        ui.horizontal(|ui| {
            ui.label(theme::muted(format!("ONVIA {}", update::CURRENT)).small());
            let state = match &phase {
                Phase::Checking { .. } => "새 버전을 확인하는 중…".to_string(),
                Phase::UpToDate => "최신 버전입니다".to_string(),
                Phase::Failed(_) => "업데이트를 확인하지 못했습니다".to_string(),
                Phase::Available(r) | Phase::Downloading(r) => format!("새 버전 {} 있음", r.version),
                Phase::Installing => "설치하는 중…".to_string(),
                Phase::Idle => String::new(),
            };
            let resp = ui.label(theme::muted(state).small());
            if let Phase::Failed(e) = &phase {
                resp.on_hover_text(e);
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let busy = matches!(phase, Phase::Checking { .. } | Phase::Downloading(_) | Phase::Installing);
                if let Phase::Available(r) = &phase {
                    if ui.add(theme::ghost(egui::RichText::new("업데이트 보기").color(theme::ACCENT))).clicked() {
                        self.window = Some(r.clone());
                    }
                } else if ui.add_enabled(!busy, theme::ghost(theme::muted("업데이트 확인"))).clicked() {
                    self.later = None;
                    self.check_now(ui.ctx(), true);
                }
            });
        });
    }

    fn dialog(&mut self, ctx: &egui::Context, r: &Release, phase: &Phase) {
        let mut close = false;
        egui::Modal::new(egui::Id::unique("update")).frame(theme::dialog_frame(ctx)).show(ctx, |ui| {
            ui.set_width(420.0);
            ui.label(egui::RichText::new("새 버전이 있습니다").text_style(egui::TextStyle::Heading));
            ui.label(theme::muted(format!("지금 {}  →  새 버전 {}", update::CURRENT, r.version)));
            ui.add_space(8.0);
            theme::list_frame().show(ui, |ui| {
                ui.set_width(ui.available_width());
                egui::ScrollArea::vertical().max_height(220.0).show(ui, |ui| {
                    egui::Frame::new().inner_margin(egui::Margin::symmetric(14, 8)).show(ui, |ui| {
                        let notes = if r.notes.is_empty() { "바뀐 점 설명이 없습니다." } else { r.notes.as_str() };
                        ui.add(egui::Label::new(notes).wrap());
                    });
                });
            });
            ui.add_space(10.0);
            match phase {
                Phase::Downloading(_) => {
                    let p = self.percent.load(Ordering::Relaxed);
                    ui.add(egui::ProgressBar::new(p as f32 / 100.0).text(format!("받는 중… {p}%")));
                    ctx.request_repaint_after(Duration::from_millis(100));
                }
                Phase::Installing => {
                    ui.label("설치 프로그램이 열렸습니다. Windows가 묻는 관리자 확인에서 [예]를 누르세요. 설치가 끝나면 ONVIA가 다시 켜집니다.");
                }
                _ => {
                    if let Phase::Failed(e) = phase {
                        ui.label(egui::RichText::new(e).color(theme::DANGER));
                        ui.add_space(4.0);
                    }
                    ui.horizontal(|ui| {
                        if self.portable {
                            if ui.add(theme::primary("다운로드 페이지 열기")).clicked() {
                                if let Err(e) = update::open_releases_page() {
                                    crate::log!("update: {e}");
                                    self.set(Phase::Failed(e));
                                }
                            }
                        } else if ui.add(theme::primary("지금 업데이트")).clicked() {
                            self.start_download(ctx, r.clone());
                        }
                        if ui.button("나중에").clicked() {
                            self.later = Some(r.version.clone());
                            close = true;
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.add(theme::ghost(theme::muted("이 버전 건너뛰기"))).clicked() {
                                update::skip(&self.dir, &r.version);
                                close = true;
                            }
                        });
                    });
                    let note = if self.portable {
                        "포터블 버전입니다. 새 zip을 받아 ONVIA를 종료한 뒤 remote.exe만 바꿔 넣으세요. data 폴더를 그대로 두면 등록된 컴퓨터와 코드가 남습니다."
                    } else {
                        "업데이트하면 연결이 잠깐 끊깁니다. 등록된 컴퓨터와 코드는 그대로 남습니다."
                    };
                    ui.label(theme::muted(note).small());
                }
            }
        });
        if close {
            self.window = None;
        }
    }

    fn start_download(&mut self, ctx: &egui::Context, r: Release) {
        self.percent.store(0, Ordering::Relaxed);
        self.set(Phase::Downloading(r.clone()));
        let (phase, percent, ctx) = (self.phase.clone(), self.percent.clone(), ctx.clone());
        std::thread::spawn(move || {
            let result = update::download(&r, &percent).and_then(|path| {
                crate::log!("update: {} downloaded and checked: {}", r.version, path.display());
                update::launch(&path)
            });
            let p = match result {
                Ok(true) => {
                    crate::log!("update: installer started for {}", r.version);
                    Phase::Installing
                }
                Ok(false) => Phase::Failed("관리자 확인을 거절해서 설치하지 않았습니다.".into()),
                Err(e) => {
                    crate::log!("update: {e}");
                    Phase::Failed(e)
                }
            };
            // A failure goes back to the choice, with the reason shown.
            *phase.lock().unwrap() = p;
            ctx.request_repaint();
        });
    }
}
