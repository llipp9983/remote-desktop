//! Main window, two tabs: [연결하기] (saved computers, code entry) and [이 컴퓨터]
//! (this PC's code, the approval switch, the devices allowed to control it);
//! above them the "connected now" band; the one-time approval dialog.
use super::theme;
use crate::state::{AppState, HostView, ServiceState};
use eframe::egui;
use proto::DeviceCode;
use std::time::{Duration, Instant};
use uuid::Uuid;

pub const ASK_NEW_DEVICES: &str = "새 컴퓨터는 승인 받고 연결";
pub const AUTO_ACCEPT_NOTE: &str =
    "코드를 아는 컴퓨터는 승인 없이 바로 연결됩니다. 코드가 새어 나갔다면 [새 코드 만들기]를 누르세요.";

const REGEN_WARNING: &str =
    "새 코드를 만들면 옛 코드로는 새로 연결할 수 없습니다. 이미 등록된 컴퓨터는 그대로 유지됩니다.";

/// The main window's two tabs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Tab {
    /// Saved computers and code entry (used every day).
    #[default]
    Connect,
    /// This PC's code and who may control it.
    ThisPc,
}

#[derive(Default)]
pub struct HomeUi {
    updater: Option<super::updater::Updater>,
    thumbs: std::collections::HashMap<Uuid, Thumb>,
    logo: Option<egui::TextureHandle>,
    wordmark: Option<(egui::TextureHandle, egui::Vec2)>,
    /// Since when service mode waits for the agent (for "not answering").
    waiting_since: Option<Instant>,
    tab: Tab,
    code_input: String,
    confirm_regen: bool,
    rename: Option<(Uuid, String)>,
    delete_peer: Option<(Uuid, String)>,
    delete_trusted: Option<(Uuid, String)>,
    copied_at: Option<Instant>,
}

pub const REMOVE_TRUSTED_WARNING: &str =
    "이 기기는 더 이상 이 컴퓨터에 접속할 수 없습니다. 삭제할까요?";
pub const REPLACES_WARNING: &str = "이미 등록된 기기를 대체합니다.";

/// First-registration request. `name` comes from the other device (link has already
/// stripped control characters and capped it); `replaces` = that device id is
/// already registered here.
pub fn approval_text(name: &str, replaces: bool) -> String {
    let mut t = format!(
        "새 기기 '{name}'이(가) 이 컴퓨터를 원격 조작하려고 합니다. 허용하면 앞으로는 묻지 않고 바로 접속됩니다."
    );
    if replaces {
        t.push('\n');
        t.push_str(REPLACES_WARNING);
    }
    t
}

impl HomeUi {
    /// Debug screenshots: open on [이 컴퓨터].
    #[cfg(debug_assertions)]
    pub fn show_this_pc(&mut self) {
        self.tab = Tab::ThisPc;
    }

    pub fn show(&mut self, ui: &mut egui::Ui, st: &mut AppState) {
        let ctx = ui.ctx().clone();
        let view = st.host_view();
        egui::Frame::new()
            .fill(theme::GROUND)
            .inner_margin(egui::Margin::symmetric(24, 18))
            .show(ui, |ui| {
                ui.set_min_size(ui.available_size());
                self.header(ui);
                ui.add_space(14.0);
                self.banner(ui, st, &view);
                self.tabs(ui);
                ui.add_space(14.0);
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| match self.tab {
                        Tab::Connect => {
                            self.peer_list(ui, st);
                            ui.add_space(22.0);
                            self.connect_box(ui, st);
                        }
                        Tab::ThisPc => {
                            self.status(ui, st, &view);
                            ui.add_space(18.0);
                            self.my_code(ui, &view);
                            ui.add_space(22.0);
                            self.access(ui, st, &view);
                            ui.add_space(14.0);
                            self.updater().status_row(ui);
                        }
                    });
            });
        self.dialogs(&ctx, st);
        self.updater().show(&ctx);
    }

    /// The last picture of `id`'s screen (re-read when its file changes).
    fn thumb(&mut self, ctx: &egui::Context, id: Uuid) -> Option<egui::TextureHandle> {
        let t = self.thumbs.entry(id).or_insert_with(|| Thumb { tex: None, modified: None, checked: None });
        if t.checked.is_none_or(|c| c.elapsed() >= Duration::from_secs(2)) {
            t.checked = Some(Instant::now());
            let dir = crate::data_dir();
            let modified = std::fs::metadata(crate::thumbs::path(&dir, id)).and_then(|m| m.modified()).ok();
            if modified != t.modified {
                t.modified = modified;
                t.tex = crate::thumbs::load(&dir, id).map(|(w, h, px)| {
                    let img = egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &px);
                    ctx.load_texture(format!("thumb-{id}"), img, egui::TextureOptions::LINEAR)
                });
            }
        }
        t.tex.clone()
    }

    /// 도움말 → 업데이트 확인 in a session window: check now (the result shows here).
    pub fn check_updates(&mut self, ctx: &egui::Context) {
        let u = self.updater();
        u.forget_later();
        u.check_now(ctx, true);
    }

    fn updater(&mut self) -> &mut super::updater::Updater {
        self.updater.get_or_insert_with(|| super::updater::Updater::new(crate::data_dir()))
    }

    /// Who is connected to this PC right now, and the service / network state.
    fn banner(&mut self, ui: &mut egui::Ui, st: &mut AppState, view: &HostView) {
        if let Some(e) = &st.service_error {
            ui.label(egui::RichText::new(e).color(theme::DANGER));
            ui.add_space(6.0);
        } else if view.service == Some(ServiceState::Connecting) && self.tab != Tab::ThisPc {
            ui.label(theme::muted("ONVIA 서비스에 연결하는 중…"));
            ui.add_space(6.0);
        }
        let mut stop = None;
        for (id, name) in &view.sessions {
            egui::Frame::new()
                .fill(theme::NOTICE_BG)
                .corner_radius(egui::CornerRadius::same(10))
                .inner_margin(egui::Margin::symmetric(14, 8))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new(format!("'{name}'이(가) 이 컴퓨터에 접속해 있습니다"))
                                .color(theme::NOTICE_INK),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.button(egui::RichText::new("끊기").color(theme::DANGER)).clicked() {
                                stop = Some(*id);
                            }
                        });
                    });
                });
            ui.add_space(8.0);
        }
        if let Some(id) = stop {
            st.disconnect_host(id);
        }
        if !st.is_ready() {
            let text = if st.net_error.is_some() {
                "인터넷 연결을 기다리는 중…"
            } else {
                "연결 준비 중…"
            };
            ui.label(theme::muted(text));
            ui.add_space(6.0);
        }
    }

    /// The ONVIA logo.
    fn header(&mut self, ui: &mut egui::Ui) {
        let (tex, size) = self.wordmark.get_or_insert_with(|| theme::wordmark(ui.ctx())).clone();
        ui.add(egui::Image::new(&tex).fit_to_exact_size(size));
    }

    /// [연결하기] [이 컴퓨터]: a segmented control on a grey strip.
    fn tabs(&mut self, ui: &mut egui::Ui) {
        egui::Frame::new()
            .fill(egui::Color32::from_rgb(0xE6, 0xE8, 0xEC))
            .corner_radius(egui::CornerRadius::same(9))
            .inner_margin(egui::Margin::same(3))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 2.0;
                    for (t, label) in [(Tab::Connect, "연결하기"), (Tab::ThisPc, "이 컴퓨터")] {
                        let on = self.tab == t;
                        let text = if on {
                            egui::RichText::new(label).family(theme::bold()).color(theme::INK)
                        } else {
                            theme::muted(label)
                        };
                        let b = egui::Button::new(text)
                            .min_size(egui::vec2(96.0, 28.0))
                            .fill(if on { theme::SURFACE } else { egui::Color32::TRANSPARENT })
                            .stroke(egui::Stroke::NONE)
                            .corner_radius(egui::CornerRadius::same(7));
                        if ui.add(b).clicked() {
                            self.tab = t;
                        }
                    }
                });
            });
    }

    /// Whether this PC takes connections at the sign-in and lock screens.
    fn status(&mut self, ui: &mut egui::Ui, st: &AppState, view: &HostView) {
        let waiting = view.service == Some(ServiceState::Connecting);
        match (waiting, self.waiting_since) {
            (true, None) => self.waiting_since = Some(Instant::now()),
            (false, Some(_)) => self.waiting_since = None,
            _ => {}
        }
        let waited = self.waiting_since.map_or(Duration::ZERO, |t| t.elapsed());
        if waiting && waited < SERVICE_SILENT_AFTER {
            ui.ctx().request_repaint_after(Duration::from_secs(1));
        }
        let (level, title, note) = service_status(view.service, st.service_error.as_deref(), waited);
        let dot = match level {
            Level::Good => theme::LIVE,
            Level::Partial => egui::Color32::from_rgb(0xD9, 0x8E, 0x04),
            Level::Bad => theme::DANGER,
        };
        theme::list_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            egui::Frame::new()
                .inner_margin(egui::Margin::symmetric(16, 10))
                .show(ui, |ui| {
                    ui.horizontal_top(|ui| {
                        let (r, _) = ui.allocate_exact_size(egui::vec2(10.0, 20.0), egui::Sense::hover());
                        ui.painter().circle_filled(r.center(), 4.5, dot);
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 2.0;
                            ui.label(egui::RichText::new(title).family(theme::bold()));
                            ui.add(egui::Label::new(theme::muted(note).small()).wrap());
                        });
                    });
                });
        });
    }

    fn my_code(&mut self, ui: &mut egui::Ui, view: &HostView) {
        let code = view.code.clone();
        let known = code.is_some();
        ui.label(theme::muted("다른 컴퓨터에서 이 코드를 입력하면 이 컴퓨터에 연결됩니다"));
        ui.add_space(2.0);
        let shown = code.as_deref().unwrap_or("확인하는 중…");
        ui.label(
            egui::RichText::new(shown)
                .size(if known { 32.0 } else { 20.0 })
                .family(theme::bold())
                .extra_letter_spacing(if known { 2.5 } else { 0.0 })
                .color(if known { theme::INK } else { theme::MUTED }),
        );
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let copied = self
                .copied_at
                .is_some_and(|t| t.elapsed() < Duration::from_secs(2));
            let copy = ui.add_enabled(known, egui::Button::new(if copied { "복사됨" } else { "코드 복사" }));
            if let (true, Some(code)) = (copy.clicked(), &code) {
                ui.ctx().copy_text(code.clone());
                self.copied_at = Some(Instant::now());
                ui.ctx().request_repaint_after(Duration::from_secs(2));
            }
            if ui.add_enabled(known, theme::ghost(theme::muted("새 코드 만들기"))).clicked() {
                self.confirm_regen = true;
            }
        });
    }

    /// Who may control this PC: the approval switch and the allowed devices.
    fn access(&mut self, ui: &mut egui::Ui, st: &mut AppState, view: &HostView) {
        ui.label(egui::RichText::new("접근 관리").text_style(egui::TextStyle::Heading));
        ui.add_space(4.0);
        theme::list_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            // Service mode before the agent reports: the setting is not known yet.
            if view.code.is_some() {
                row(ui, |ui| {
                    let mut ask = !view.auto_accept_code;
                    ui.vertical(|ui| {
                        ui.set_max_width(ui.available_width() - 60.0);
                        ui.label(ASK_NEW_DEVICES);
                        let note = if ask {
                            "처음 연결하는 컴퓨터는 이 화면에서 허용해야 들어옵니다."
                        } else {
                            AUTO_ACCEPT_NOTE
                        };
                        ui.add(egui::Label::new(theme::muted(note).small()).wrap());
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if theme::switch(ui, &mut ask).changed() {
                            st.set_auto_accept_code(!ask);
                        }
                    });
                });
                theme::row_line(ui);
            }
            let trusted = &view.trusted;
            let id = ui.make_persistent_id("trusted-open");
            let open = ui.data(|d| d.get_temp::<bool>(id)).unwrap_or(false);
            let header = row(ui, |ui| {
                ui.label("이 컴퓨터를 조작할 수 있는 기기");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(theme::muted(if open { "접기" } else { "보기" }));
                    ui.label(theme::muted(format!("{}대", trusted.len())));
                });
            });
            if ui.interact(header.response.rect, id, egui::Sense::click()).clicked() {
                ui.data_mut(|d| d.insert_temp(id, !open));
            }
            if open {
                for (device_id, name) in trusted {
                    theme::row_line(ui);
                    row(ui, |ui| {
                        ui.label(name);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.add(theme::ghost(egui::RichText::new("삭제").color(theme::DANGER))).clicked() {
                                self.delete_trusted = Some((*device_id, name.clone()));
                            }
                        });
                    });
                }
                if trusted.is_empty() {
                    theme::row_line(ui);
                    row(ui, |ui| {
                        ui.label(theme::muted("아직 없습니다. 다른 컴퓨터가 코드로 연결하면 여기에 추가됩니다."));
                    });
                }
            }
        });
    }

    fn connect_box(&mut self, ui: &mut egui::Ui, st: &mut AppState) {
        ui.label(egui::RichText::new("코드로 연결").text_style(egui::TextStyle::Heading));
        ui.label(theme::muted("처음 연결하는 컴퓨터는 그 컴퓨터의 [이 컴퓨터] 탭에 나오는 코드를 입력하세요."));
        ui.add_space(4.0);
        let busy = st.connecting.is_some();
        ui.horizontal(|ui| {
            // Read Enter before the text box runs: it may consume the key event.
            let enter_pressed = ui.input(|i| i.key_pressed(egui::Key::Enter));
            let edit = ui.add_enabled(
                !busy,
                egui::TextEdit::singleline(&mut self.code_input)
                    .hint_text("XXXX-XXXX-XXXX")
                    .desired_width(240.0)
                    .margin(egui::Margin::symmetric(10, 7))
                    .font(egui::FontId::proportional(16.0)),
            );
            let enter = enter_pressed && (edit.lost_focus() || edit.has_focus());
            if busy {
                if ui.button("취소").clicked() {
                    st.cancel_connect();
                }
            } else if ui.add(egui::Button::new("연결")).clicked() || enter {
                match DeviceCode::parse(&self.code_input) {
                    Ok(code) => st.connect_code(code),
                    Err(e) => st.connect_error = Some(e.to_string()),
                }
            }
        });
        if let Some(c) = &st.connecting {
            let text = match (&c.peer_name, c.waiting_approval) {
                (_, true) => "상대 컴퓨터에서 승인을 기다리는 중…".to_string(),
                (Some(name), false) => format!("'{name}'에 연결하는 중…"),
                (None, false) => "연결하는 중…".to_string(),
            };
            ui.label(theme::muted(text));
            ui.ctx().request_repaint_after(Duration::from_millis(250));
        } else if let Some(e) = &st.connect_error {
            ui.label(egui::RichText::new(e).color(theme::DANGER));
        }
    }

    /// "내 컴퓨터": one row per saved computer, on/off, [연결], [⋯].
    fn peer_list(&mut self, ui: &mut egui::Ui, st: &mut AppState) {
        ui.label(egui::RichText::new("내 컴퓨터").text_style(egui::TextStyle::Heading));
        ui.add_space(4.0);
        let peers = st.store.lock().unwrap().peers().to_vec();
        let mut connect = None;
        theme::list_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            if peers.is_empty() {
                let logo = self.logo.get_or_insert_with(|| theme::logo(ui.ctx())).clone();
                row(ui, |ui| {
                    ui.add(
                        egui::Image::new(&logo)
                            .fit_to_exact_size(egui::vec2(36.0, 36.0))
                            .tint(egui::Color32::from_white_alpha(110)),
                    );
                    ui.add_space(4.0);
                    ui.vertical(|ui| {
                        ui.label("아직 연결한 컴퓨터가 없습니다");
                        ui.label(theme::muted("아래에 코드를 입력해 한 번 연결하면 여기에 저장되고, 다음부터는 클릭 한 번으로 연결됩니다.").small());
                    });
                });
            }
            for (i, p) in peers.iter().enumerate() {
                if i > 0 {
                    theme::row_line(ui);
                }
                let online = st.online.get(&p.device_id).copied().unwrap_or(false);
                let tex = self.thumb(ui.ctx(), p.device_id);
                let r = row_h(ui, THUMB.y, |ui| {
                    screen_thumb(ui, tex.as_ref(), online);
                    ui.add_space(4.0);
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 0.0;
                        ui.label(egui::RichText::new(p.display_name()).size(15.0));
                        ui.label(theme::muted(if online { "켜져 있음" } else { "꺼져 있음" }).small());
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.menu_button(theme::muted("•••").size(10.0), |ui| {
                            if ui.button("이름 바꾸기").clicked() {
                                self.rename = Some((p.device_id, p.display_name().to_string()));
                                ui.close();
                            }
                            if ui.button(egui::RichText::new("목록에서 삭제").color(theme::DANGER)).clicked() {
                                self.delete_peer = Some((p.device_id, p.display_name().to_string()));
                                ui.close();
                            }
                        });
                        let b = if online { theme::primary("연결") } else { egui::Button::new("연결") };
                        let b = ui.add(b).on_hover_text(if online {
                            "지금 연결합니다"
                        } else {
                            "꺼져 있는 것 같지만 연결을 시도합니다"
                        });
                        if b.clicked() {
                            connect = Some(p.clone());
                        }
                    });
                });
                if r.response.double_clicked() {
                    connect = Some(p.clone());
                }
            }
        });
        if let Some(p) = connect {
            st.connect_saved(p);
        }
    }

    fn dialogs(&mut self, ctx: &egui::Context, st: &mut AppState) {
        if self.confirm_regen {
            let mut close = false;
            egui::Modal::new(egui::Id::unique("regen")).frame(theme::dialog_frame(ctx)).show(ctx, |ui| {
                ui.set_max_width(360.0);
                ui.label(REGEN_WARNING);
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if ui.button("새로 만들기").clicked() {
                        st.regenerate_code();
                        close = true;
                    }
                    if ui.button("취소").clicked() {
                        close = true;
                    }
                });
            });
            if close {
                self.confirm_regen = false;
            }
        }

        if let Some((id, name)) = &mut self.rename {
            let (mut done, mut cancel) = (false, false);
            egui::Modal::new(egui::Id::unique("rename")).frame(theme::dialog_frame(ctx)).show(ctx, |ui| {
                ui.label("이 컴퓨터에서 보일 이름");
                ui.label(
                    egui::RichText::new("상대 컴퓨터의 실제 이름은 바뀌지 않습니다. 비워 두면 원래 이름으로 돌아갑니다.")
                        .small()
                        .color(egui::Color32::GRAY),
                );
                let enter_pressed = ui.input(|i| i.key_pressed(egui::Key::Enter));
                let r = ui.text_edit_singleline(name);
                r.request_focus();
                let enter = enter_pressed && (r.lost_focus() || r.has_focus());
                ui.horizontal(|ui| {
                    if ui.button("저장").clicked() || enter {
                        done = true;
                    }
                    if ui.button("취소").clicked() {
                        cancel = true;
                    }
                });
            });
            if done {
                let (id, name) = (*id, name.trim().to_string());
                st.rename_peer(&id, &name);
                self.rename = None;
            } else if cancel {
                self.rename = None;
            }
        }

        if let Some((id, name)) = self.delete_peer.clone() {
            let mut close = false;
            egui::Modal::new(egui::Id::unique("delete-peer")).frame(theme::dialog_frame(ctx)).show(ctx, |ui| {
                ui.set_max_width(360.0);
                ui.label(format!(
                    "'{name}'을(를) 목록에서 삭제할까요? 다시 연결하려면 코드가 필요합니다."
                ));
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if ui.button("삭제").clicked() {
                        st.remove_peer(&id);
                        crate::thumbs::remove(&crate::data_dir(), id);
                        self.thumbs.remove(&id);
                        close = true;
                    }
                    if ui.button("취소").clicked() {
                        close = true;
                    }
                });
            });
            if close {
                self.delete_peer = None;
            }
        }

        if let Some((id, name)) = self.delete_trusted.clone() {
            let mut close = false;
            egui::Modal::new(egui::Id::unique("delete-trusted")).frame(theme::dialog_frame(ctx)).show(ctx, |ui| {
                ui.set_max_width(360.0);
                ui.label(egui::RichText::new(&name).strong());
                ui.label(REMOVE_TRUSTED_WARNING);
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if ui.button("삭제").clicked() {
                        st.remove_trusted(&id);
                        close = true;
                    }
                    if ui.button("취소").clicked() {
                        close = true;
                    }
                });
            });
            if close {
                self.delete_trusted = None;
            }
        }

        // One-time approval (first registration), 60 s countdown.
        if let Some(req) = st.approvals.front() {
            let left = req
                .deadline
                .saturating_duration_since(Instant::now())
                .as_secs_f32()
                .ceil() as u32;
            let text = approval_text(&req.name, req.replaces);
            let mut answer = None;
            egui::Modal::new(egui::Id::unique("approve")).frame(theme::dialog_frame(ctx)).show(ctx, |ui| {
                ui.set_max_width(380.0);
                ui.label(egui::RichText::new(text).size(15.0));
                ui.add_space(8.0);
                ui.label(
                    egui::RichText::new(format!("남은 시간 {left}초")).color(egui::Color32::GRAY),
                );
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("허용").clicked() {
                        answer = Some(true);
                    }
                    if ui.button("거부").clicked() {
                        answer = Some(false);
                    }
                });
            });
            if let Some(a) = answer {
                st.answer_approval(a);
            }
            ctx.request_repaint_after(Duration::from_millis(250));
        }
    }
}

/// After this long waiting for the agent, service mode reads as "not answering".
const SERVICE_SILENT_AFTER: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Level {
    /// Takes connections at the sign-in and lock screens too.
    Good,
    /// Takes connections only while someone is signed in (or not yet known).
    Partial,
    /// Takes no connections now.
    Bad,
}

/// The [이 컴퓨터] status: (level, title, note). `service`: `None` = portable;
/// `error`: the UI's service error, if any; `waited`: how long service mode
/// has waited for the agent.
fn service_status(service: Option<ServiceState>, error: Option<&str>, waited: Duration) -> (Level, &str, &str) {
    const REINSTALL: &str = "계속 이러면 RemoteSetup.exe로 다시 설치하거나 PC를 다시 시작하세요.";
    match (service, error) {
        (_, Some(e)) => (Level::Bad, "ONVIA 서비스에 문제가 있습니다", e),
        (None, None) => (
            Level::Partial,
            "로그인한 동안에만 연결됩니다",
            "로그인 화면·잠금 화면에서도 연결을 받으려면 RemoteSetup.exe로 설치하세요.",
        ),
        (Some(ServiceState::Connected), None) => (
            Level::Good,
            "로그인 화면에서도 연결됩니다",
            "ONVIA 서비스가 켜져 있습니다. PC가 켜지면 자동으로 시작되고, 잠금·로그인 화면에서도 연결을 받습니다.",
        ),
        (Some(ServiceState::Connecting), None) if waited < SERVICE_SILENT_AFTER => {
            (Level::Partial, "ONVIA 서비스를 확인하는 중…", "잠시만 기다리세요.")
        }
        (Some(ServiceState::Connecting), None) => (Level::Bad, "ONVIA 서비스가 응답하지 않습니다", REINSTALL),
    }
}

/// One list row: 16 px side margins, at least 48 px tall, content centred.
fn row<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> egui::InnerResponse<R> {
    row_h(ui, 36.0, add)
}

fn row_h<R>(ui: &mut egui::Ui, height: f32, add: impl FnOnce(&mut egui::Ui) -> R) -> egui::InnerResponse<R> {
    egui::Frame::new()
        .inner_margin(egui::Margin::symmetric(16, 9))
        .show(ui, |ui| {
            let size = egui::vec2(ui.available_width(), height);
            ui.allocate_ui_with_layout(size, egui::Layout::left_to_right(egui::Align::Center), |ui| {
                ui.set_min_size(size);
                add(ui)
            })
            .inner
        })
}

struct Thumb {
    tex: Option<egui::TextureHandle>,
    modified: Option<std::time::SystemTime>,
    checked: Option<Instant>,
}

/// Size of a screen picture in the list (16:9).
const THUMB: egui::Vec2 = egui::vec2(80.0, 45.0);

/// The last seen screen of a computer (or a plain screen shape before the first
/// connection), with the on/off dot in its corner.
fn screen_thumb(ui: &mut egui::Ui, tex: Option<&egui::TextureHandle>, online: bool) {
    let (rect, _) = ui.allocate_exact_size(THUMB, egui::Sense::hover());
    let p = ui.painter();
    let round = egui::CornerRadius::same(5);
    match tex {
        Some(t) => {
            // Fill the box, cropping a screen of another shape.
            let [w, h] = t.resolution();
            let (iw, ih) = (w as f32, h as f32);
            let scale = (THUMB.x / iw).max(THUMB.y / ih);
            let (cw, ch) = (THUMB.x / (iw * scale), THUMB.y / (ih * scale));
            let uv = egui::Rect::from_center_size(egui::pos2(0.5, 0.5), egui::vec2(cw, ch));
            egui::Image::new(t).uv(uv).corner_radius(round).paint_at(ui, rect);
            if !online {
                p.rect_filled(rect, round, egui::Color32::from_white_alpha(90));
            }
        }
        None => {
            p.rect_filled(rect, round, egui::Color32::from_rgb(0xEC, 0xEE, 0xF2));
            let screen = egui::Rect::from_center_size(rect.center() - egui::vec2(0.0, 3.0), egui::vec2(26.0, 16.0));
            let s = egui::Stroke::new(1.4, theme::OFF);
            p.rect_stroke(screen, 2.0, s, egui::StrokeKind::Middle);
            let base = screen.center_bottom() + egui::vec2(0.0, 5.0);
            p.line_segment([base - egui::vec2(6.0, 0.0), base + egui::vec2(6.0, 0.0)], s);
        }
    }
    p.rect_stroke(rect, round, egui::Stroke::new(1.0, egui::Color32::from_black_alpha(18)), egui::StrokeKind::Inside);
    let dot = rect.right_bottom() - egui::vec2(6.0, 6.0);
    p.circle_filled(dot, 5.5, egui::Color32::WHITE);
    p.circle_filled(dot, 4.0, if online { theme::LIVE } else { theme::OFF });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_says_whether_the_sign_in_screen_takes_connections() {
        let s = |svc, err, secs| service_status(svc, err, Duration::from_secs(secs)).0;
        assert_eq!(s(Some(ServiceState::Connected), None, 0), Level::Good);
        assert_eq!(s(None, None, 0), Level::Partial);
        assert_eq!(s(Some(ServiceState::Connecting), None, 3), Level::Partial);
        assert_eq!(s(Some(ServiceState::Connecting), None, 20), Level::Bad);
        assert_eq!(s(Some(ServiceState::Connected), Some("버전이 다릅니다"), 0), Level::Bad);
        assert_eq!(
            service_status(Some(ServiceState::Connected), Some("버전이 다릅니다"), Duration::ZERO).2,
            "버전이 다릅니다"
        );
    }

    #[test]
    fn approval_text_is_verbatim() {
        assert_eq!(
            approval_text("거실 PC", false),
            "새 기기 '거실 PC'이(가) 이 컴퓨터를 원격 조작하려고 합니다. 허용하면 앞으로는 묻지 않고 바로 접속됩니다."
        );
        assert_eq!(
            approval_text("거실 PC", true),
            "새 기기 '거실 PC'이(가) 이 컴퓨터를 원격 조작하려고 합니다. 허용하면 앞으로는 묻지 않고 바로 접속됩니다.\n이미 등록된 기기를 대체합니다."
        );
    }
}
