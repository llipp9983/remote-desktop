//! Main window: this PC's code, code entry, "내 컴퓨터" cards, the devices allowed
//! to control this PC, the "connected now" banner and the one-time approval dialog.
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

#[derive(Default)]
pub struct HomeUi {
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
    pub fn show(&mut self, ui: &mut egui::Ui, st: &mut AppState) {
        let ctx = ui.ctx().clone();
        egui::Frame::central_panel(ui.style()).show(ui, |ui| {
            ui.set_min_size(ui.available_size());
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let view = st.host_view();
                    self.banner(ui, st, &view);
                    self.my_code(ui, &view);
                    self.approval_setting(ui, st, &view);
                    ui.add_space(14.0);
                    self.connect_box(ui, st);
                    ui.add_space(18.0);
                    self.peer_cards(ui, st);
                    ui.add_space(18.0);
                    self.trusted_list(ui, &view);
                });
        });
        self.dialogs(&ctx, st);
    }

    fn banner(&mut self, ui: &mut egui::Ui, st: &mut AppState, view: &HostView) {
        if let Some(e) = &st.service_error {
            ui.label(egui::RichText::new(e).color(egui::Color32::from_rgb(200, 40, 40)));
            ui.add_space(4.0);
        } else if view.service == Some(ServiceState::Connecting) {
            ui.label(egui::RichText::new("원격 서비스에 연결하는 중…").color(egui::Color32::GRAY));
            ui.add_space(4.0);
        }
        let mut stop = None;
        for (id, name) in &view.sessions {
            let id = *id;
            egui::Frame::group(ui.style())
                .fill(egui::Color32::from_rgb(255, 244, 214))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new(format!("지금 '{name}'이(가) 이 컴퓨터에 접속 중"))
                                .color(egui::Color32::from_rgb(90, 60, 0)),
                        );
                        if ui.button("끊기").clicked() {
                            stop = Some(id);
                        }
                    });
                });
            ui.add_space(6.0);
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
            ui.label(egui::RichText::new(text).color(egui::Color32::GRAY));
            ui.add_space(4.0);
        }
    }

    fn my_code(&mut self, ui: &mut egui::Ui, view: &HostView) {
        let code = view.code.clone();
        let known = code.is_some();
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("이 컴퓨터 코드:").size(16.0));
            let shown = code.as_deref().unwrap_or("—");
            ui.label(egui::RichText::new(shown).size(22.0).monospace().strong());
            let copied = self
                .copied_at
                .is_some_and(|t| t.elapsed() < Duration::from_secs(2));
            let copy = ui.add_enabled(
                known,
                egui::Button::new(if copied { "복사됨" } else { "복사" }),
            );
            if let (true, Some(code)) = (copy.clicked(), &code) {
                ui.ctx().copy_text(code.clone());
                self.copied_at = Some(Instant::now());
                ui.ctx().request_repaint_after(Duration::from_secs(2));
            }
            if ui
                .add_enabled(known, egui::Button::new("새로 만들기"))
                .clicked()
            {
                self.confirm_regen = true;
            }
        });
    }

    /// Checked = each new device needs the user's approval (`auto_accept_code` off).
    fn approval_setting(&mut self, ui: &mut egui::Ui, st: &mut AppState, view: &HostView) {
        // Service mode before the agent reports: the setting is not known yet.
        if view.code.is_none() {
            return;
        }
        let mut ask = !view.auto_accept_code;
        if ui.checkbox(&mut ask, ASK_NEW_DEVICES).changed() {
            st.set_auto_accept_code(!ask);
        }
        if !ask {
            ui.label(
                egui::RichText::new(AUTO_ACCEPT_NOTE)
                    .small()
                    .color(egui::Color32::GRAY),
            );
        }
    }

    fn connect_box(&mut self, ui: &mut egui::Ui, st: &mut AppState) {
        ui.label("다른 컴퓨터에 연결");
        let busy = st.connecting.is_some();
        ui.horizontal(|ui| {
            // Read Enter before the text box runs: it may consume the key event.
            let enter_pressed = ui.input(|i| i.key_pressed(egui::Key::Enter));
            let edit = ui.add_enabled(
                !busy,
                egui::TextEdit::singleline(&mut self.code_input)
                    .hint_text("XXXX-XXXX-XXXX")
                    .desired_width(220.0)
                    .font(egui::TextStyle::Monospace),
            );
            let enter = enter_pressed && (edit.lost_focus() || edit.has_focus());
            if busy {
                let _ = ui.add_enabled(false, egui::Button::new("연결 중…"));
                if ui.button("취소").clicked() {
                    st.cancel_connect();
                }
            } else if ui.button("연결").clicked() || enter {
                match DeviceCode::parse(&self.code_input) {
                    Ok(code) => st.connect_code(code),
                    Err(e) => st.connect_error = Some(e.to_string()),
                }
            }
        });
        if let Some(c) = &st.connecting {
            let text = match (&c.peer_name, c.waiting_approval) {
                (_, true) => "상대 컴퓨터에서 승인을 기다리는 중…".to_string(),
                (Some(name), false) => format!("'{name}'에 연결 중…"),
                (None, false) => "연결 중…".to_string(),
            };
            ui.label(egui::RichText::new(text).color(egui::Color32::GRAY));
            ui.ctx().request_repaint_after(Duration::from_millis(250));
        } else if let Some(e) = &st.connect_error {
            ui.label(egui::RichText::new(e).color(egui::Color32::from_rgb(200, 40, 40)));
        }
    }

    fn peer_cards(&mut self, ui: &mut egui::Ui, st: &mut AppState) {
        ui.heading("내 컴퓨터");
        let peers = st.store.lock().unwrap().peers().to_vec();
        if peers.is_empty() {
            ui.label(
                egui::RichText::new("코드로 한 번 연결한 컴퓨터가 여기에 표시됩니다.")
                    .color(egui::Color32::GRAY),
            );
            return;
        }
        let mut connect = None;
        ui.horizontal_wrapped(|ui| {
            for p in &peers {
                let online = st.online.get(&p.device_id).copied().unwrap_or(false);
                let (rect, resp) =
                    ui.allocate_exact_size(egui::vec2(200.0, 56.0), egui::Sense::click());
                // Pencil button on the right edge of the card: rename (this PC only).
                let pencil_rect = egui::Rect::from_center_size(
                    rect.right_center() - egui::vec2(20.0, 0.0),
                    egui::vec2(26.0, 26.0),
                );
                let visuals = *ui.style().interact(&resp);
                ui.painter().rect(
                    rect,
                    6.0,
                    visuals.bg_fill,
                    visuals.bg_stroke,
                    egui::StrokeKind::Inside,
                );
                let dot = rect.left_center() + egui::vec2(18.0, 0.0);
                let colour = if online {
                    egui::Color32::from_rgb(40, 180, 70)
                } else {
                    egui::Color32::from_gray(60)
                };
                ui.painter().circle_filled(dot, 6.0, colour);
                let text_rect = egui::Rect::from_min_max(
                    egui::pos2(dot.x + 16.0, rect.top()),
                    egui::pos2(pencil_rect.left() - 4.0, rect.bottom()),
                );
                let galley = ui.painter().layout(
                    p.display_name().to_string(),
                    egui::FontId::proportional(15.0),
                    visuals.text_color(),
                    text_rect.width(),
                );
                let galley_pos = egui::pos2(
                    text_rect.left(),
                    text_rect.center().y - galley.size().y / 2.0,
                );
                ui.painter().with_clip_rect(text_rect).galley(
                    galley_pos,
                    galley,
                    visuals.text_color(),
                );
                // Interact without adding a widget to the layout, so cards stay aligned.
                let pencil = ui
                    .interact(
                        pencil_rect,
                        ui.scope_id().with(("rename", p.device_id)),
                        egui::Sense::click(),
                    )
                    .on_hover_text("이름 바꾸기 (이 컴퓨터에서만)");
                draw_pencil(ui.painter(), pencil_rect, &pencil, visuals.text_color());
                if pencil.clicked() {
                    self.rename = Some((p.device_id, p.display_name().to_string()));
                }
                let resp = resp.on_hover_text(if online {
                    "켜져 있음 · 클릭하면 연결"
                } else {
                    "꺼져 있음 · 클릭하면 연결을 시도합니다"
                });
                if resp.clicked() && !pencil.hovered() {
                    connect = Some(p.clone());
                }
                resp.context_menu(|ui| {
                    if ui.button("연결").clicked() {
                        connect = Some(p.clone());
                        ui.close();
                    }
                    if ui.button("이름 바꾸기").clicked() {
                        self.rename = Some((p.device_id, p.display_name().to_string()));
                        ui.close();
                    }
                    if ui.button("삭제").clicked() {
                        self.delete_peer = Some((p.device_id, p.display_name().to_string()));
                        ui.close();
                    }
                });
            }
        });
        if let Some(p) = connect {
            st.connect_saved(p);
        }
    }

    fn trusted_list(&mut self, ui: &mut egui::Ui, view: &HostView) {
        let trusted = &view.trusted;
        egui::CollapsingHeader::new(format!(
            "이 컴퓨터를 조작할 수 있는 기기 ({})",
            trusted.len()
        ))
        .default_open(false)
        .show(ui, |ui| {
            if trusted.is_empty() {
                ui.label(egui::RichText::new("없음").color(egui::Color32::GRAY));
            }
            for (device_id, name) in trusted {
                ui.horizontal(|ui| {
                    ui.label(name);
                    if ui.small_button("삭제").clicked() {
                        self.delete_trusted = Some((*device_id, name.clone()));
                    }
                });
            }
        });
    }

    fn dialogs(&mut self, ctx: &egui::Context, st: &mut AppState) {
        if self.confirm_regen {
            let mut close = false;
            egui::Modal::new(egui::Id::unique("regen")).show(ctx, |ui| {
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
            egui::Modal::new(egui::Id::unique("rename")).show(ctx, |ui| {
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
            egui::Modal::new(egui::Id::unique("delete-peer")).show(ctx, |ui| {
                ui.set_max_width(360.0);
                ui.label(format!(
                    "'{name}'을(를) 목록에서 삭제할까요? 다시 연결하려면 코드가 필요합니다."
                ));
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if ui.button("삭제").clicked() {
                        st.remove_peer(&id);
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
            egui::Modal::new(egui::Id::unique("delete-trusted")).show(ctx, |ui| {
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
            egui::Modal::new(egui::Id::unique("approve")).show(ctx, |ui| {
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

/// A small pencil icon (the malgun font has no ✏ glyph).
fn draw_pencil(
    painter: &egui::Painter,
    rect: egui::Rect,
    resp: &egui::Response,
    colour: egui::Color32,
) {
    if resp.hovered() {
        painter.rect_filled(rect, 4.0, egui::Color32::from_black_alpha(25));
    }
    let c = rect.center();
    let (a, b) = (c + egui::vec2(5.0, -5.0), c + egui::vec2(-3.0, 3.0));
    painter.line_segment([a, b], egui::Stroke::new(3.0, colour));
    painter.add(egui::Shape::convex_polygon(
        vec![
            b + egui::vec2(-1.5, -1.5),
            b + egui::vec2(1.5, 1.5),
            c + egui::vec2(-6.0, 6.0),
        ],
        colour,
        egui::Stroke::NONE,
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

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
