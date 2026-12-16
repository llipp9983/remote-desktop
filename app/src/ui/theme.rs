//! The program's look: colours, Malgun Gothic in three weights, spacing.
//! Light only: one plain ground, white surfaces, one navy accent.
use eframe::egui::{
    self, Color32, CornerRadius, FontData, FontFamily, FontId, Margin, RichText,
    Shadow, Stroke, TextStyle,
};
use std::sync::Arc;

/// Window ground.
pub const GROUND: Color32 = Color32::from_rgb(0xF4, 0xF5, 0xF7);
/// Lists, fields, the bar.
pub const SURFACE: Color32 = Color32::WHITE;
pub const INK: Color32 = Color32::from_rgb(0x1B, 0x22, 0x2E);
pub const MUTED: Color32 = Color32::from_rgb(0x67, 0x6F, 0x7C);
pub const LINE: Color32 = Color32::from_rgb(0xE1, 0xE4, 0xE9);
/// The one accent: primary buttons, switches, selection.
/// The ONVIA mark's blue, a step darker so white text on it reads well.
pub const ACCENT: Color32 = Color32::from_rgb(0x00, 0x52, 0xD9);
pub const ACCENT_TINT: Color32 = Color32::from_rgb(0xE3, 0xEC, 0xFC);
/// A computer that is on.
pub const LIVE: Color32 = Color32::from_rgb(0x1F, 0x9D, 0x61);
pub const OFF: Color32 = Color32::from_rgb(0xB4, 0xB9, 0xC2);
pub const DANGER: Color32 = Color32::from_rgb(0xC2, 0x3A, 0x32);
/// "Someone is connected to this PC" band.
pub const NOTICE_BG: Color32 = Color32::from_rgb(0xFF, 0xF3, 0xD6);
pub const NOTICE_INK: Color32 = Color32::from_rgb(0x6A, 0x48, 0x00);

const FONTS: &str = r"C:\Windows\Fonts";

/// The ONVIA mark (square, transparent) as raw RGBA, made by `assets/logo.py`.
const ICON64: &[u8] = include_bytes!("../../assets/icon64.rgba");
const LOGO128: &[u8] = include_bytes!("../../assets/logo128.rgba");

/// The windows' title-bar and taskbar icon.
pub fn window_icon() -> Arc<egui::IconData> {
    Arc::new(egui::IconData { rgba: ICON64.to_vec(), width: 64, height: 64 })
}

/// The ONVIA mark as a texture (empty states).
pub fn logo(ctx: &egui::Context) -> egui::TextureHandle {
    let img = egui::ColorImage::from_rgba_unmultiplied([128, 128], LOGO128);
    ctx.load_texture("logo", img, egui::TextureOptions::LINEAR)
}

/// Mark + "ONVIA" on one line, drawn at 2x (`assets/wordmark.txt` has its size).
const WORDMARK: &[u8] = include_bytes!("../../assets/wordmark.rgba");
const WORDMARK_SIZE: &str = include_str!("../../assets/wordmark.txt");

/// The header logo as a texture, and its size in points (half its pixels).
pub fn wordmark(ctx: &egui::Context) -> (egui::TextureHandle, egui::Vec2) {
    let mut it = WORDMARK_SIZE.split_whitespace().map(|n| n.parse::<usize>().unwrap_or(1));
    let (w, h) = (it.next().unwrap_or(1), it.next().unwrap_or(1));
    let img = egui::ColorImage::from_rgba_unmultiplied([w, h], WORDMARK);
    let tex = ctx.load_texture("wordmark", img, egui::TextureOptions::LINEAR);
    (tex, egui::vec2(w as f32, h as f32) / 2.0)
}

/// Extra font families (Malgun Gothic Bold / Semilight).
pub fn bold() -> FontFamily {
    FontFamily::Name("bold".into())
}

pub fn light() -> FontFamily {
    FontFamily::Name("light".into())
}

/// Malgun Gothic first (Hangul and Latin alike, so lines look even); symbols
/// it lacks (▾, 🔊) come from Windows' own fonts through egui's system
/// fallback, which `add_font` keeps (this build draws them itself: see
/// [`dropdown`]). Missing files are skipped.
pub fn install_fonts(ctx: &egui::Context) {
    use egui::epaint::text::{FontInsert, FontPriority, InsertFontFamily};
    let add = |file: &str, families: &[FontFamily], priority: FontPriority| match std::fs::read(format!(r"{FONTS}\{file}")) {
        Ok(bytes) => ctx.add_font(FontInsert {
            name: file.into(),
            data: FontData::from_owned(bytes),
            families: families
                .iter()
                .map(|f| InsertFontFamily { family: f.clone(), priority })
                .collect(),
        }),
        Err(e) => crate::log!("font: {file}: {e}"),
    };
    add("malgun.ttf", &[FontFamily::Proportional, FontFamily::Monospace], FontPriority::Highest);
    add("malgunbd.ttf", &[bold()], FontPriority::Highest);
    add("malgunsl.ttf", &[light()], FontPriority::Highest);
}

/// Colours, type sizes and spacing for every window.
pub fn apply(ctx: &egui::Context) {
    ctx.set_theme(egui::Theme::Light);
    ctx.style_mut_of(egui::Theme::Light, |s| {
        s.text_styles = [
            (TextStyle::Small, FontId::proportional(12.0)),
            (TextStyle::Body, FontId::proportional(14.0)),
            (TextStyle::Button, FontId::proportional(14.0)),
            (TextStyle::Heading, FontId::new(18.0, bold())),
            (TextStyle::Monospace, FontId::monospace(14.0)),
        ]
        .into();
        let sp = &mut s.spacing;
        sp.item_spacing = egui::vec2(8.0, 8.0);
        sp.button_padding = egui::vec2(12.0, 6.0);
        sp.interact_size.y = 30.0;
        sp.window_margin = Margin::same(20);
        sp.menu_margin = Margin::same(6);
        sp.slider_width = 140.0;

        let v = &mut s.visuals;
        v.override_text_color = None;
        v.panel_fill = GROUND;
        v.window_fill = SURFACE;
        v.extreme_bg_color = SURFACE;
        v.text_edit_bg_color = Some(SURFACE);
        v.faint_bg_color = GROUND;
        v.weak_text_color = Some(MUTED);
        v.hyperlink_color = ACCENT;
        v.selection.bg_fill = ACCENT_TINT;
        v.selection.stroke = Stroke::new(1.0, ACCENT);
        v.window_stroke = Stroke::new(1.0, LINE);
        v.window_corner_radius = CornerRadius::same(12);
        v.menu_corner_radius = CornerRadius::same(10);
        v.window_shadow = Shadow { offset: [0, 8], blur: 28, spread: 0, color: Color32::from_black_alpha(40) };
        v.popup_shadow = Shadow { offset: [0, 4], blur: 16, spread: 0, color: Color32::from_black_alpha(30) };

        let r = CornerRadius::same(7);
        let w = &mut v.widgets;
        w.noninteractive.bg_fill = SURFACE;
        w.noninteractive.weak_bg_fill = SURFACE;
        w.noninteractive.bg_stroke = Stroke::new(1.0, LINE);
        w.noninteractive.fg_stroke = Stroke::new(1.0, INK);
        w.noninteractive.corner_radius = r;
        w.inactive.bg_fill = Color32::from_rgb(0xE9, 0xEB, 0xEF);
        w.inactive.weak_bg_fill = SURFACE;
        w.inactive.bg_stroke = Stroke::new(1.0, Color32::from_rgb(0xD3, 0xD7, 0xDE));
        w.inactive.fg_stroke = Stroke::new(1.0, INK);
        w.inactive.corner_radius = r;
        w.hovered.bg_fill = Color32::from_rgb(0xDF, 0xE2, 0xE8);
        w.hovered.weak_bg_fill = Color32::from_rgb(0xF0, 0xF2, 0xF5);
        w.hovered.bg_stroke = Stroke::new(1.0, Color32::from_rgb(0xBF, 0xC5, 0xCF));
        w.hovered.fg_stroke = Stroke::new(1.5, INK);
        w.hovered.corner_radius = r;
        w.hovered.expansion = 0.0;
        w.active.bg_fill = ACCENT_TINT;
        w.active.weak_bg_fill = Color32::from_rgb(0xE6, 0xE9, 0xEE);
        w.active.bg_stroke = Stroke::new(1.0, ACCENT);
        w.active.fg_stroke = Stroke::new(1.5, INK);
        w.active.corner_radius = r;
        w.active.expansion = 0.0;
        w.open = w.active;
    });
}

/// Secondary text (status lines, notes).
pub fn muted(text: impl Into<String>) -> RichText {
    RichText::new(text).color(MUTED)
}

/// A primary button (one per view): navy, white text.
pub fn primary(text: &str) -> egui::Button<'static> {
    egui::Button::new(RichText::new(text.to_string()).color(Color32::WHITE).family(bold()))
        .fill(ACCENT)
        .stroke(Stroke::NONE)
}

/// A quiet button: text only until hovered.
pub fn ghost(text: impl Into<RichText>) -> egui::Button<'static> {
    egui::Button::new(text.into()).frame_when_inactive(false)
}

/// A white list block with a hairline border; rows inside are separated by
/// [`row_line`].
pub fn list_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(1.0, LINE))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(0, 4))
}

/// The hairline between two rows of a [`list_frame`].
pub fn row_line(ui: &mut egui::Ui) {
    let r = ui.available_rect_before_wrap();
    let y = r.top();
    ui.painter().hline(r.left() + 16.0..=r.right() - 16.0, y, Stroke::new(1.0, LINE));
}

/// An on/off switch; returns true when flipped.
pub fn switch(ui: &mut egui::Ui, on: &mut bool) -> egui::Response {
    let size = egui::vec2(36.0, 20.0);
    let (rect, mut resp) = ui.allocate_exact_size(size, egui::Sense::click());
    if resp.clicked() {
        *on = !*on;
        resp.mark_changed();
    }
    let t = ui.ctx().animate_bool_responsive(resp.id, *on);
    let fill = egui::lerp(egui::Rgba::from(OFF)..=egui::Rgba::from(ACCENT), t);
    ui.painter().rect_filled(rect, CornerRadius::same(10), Color32::from(fill));
    let x = egui::lerp(rect.left() + 10.0..=rect.right() - 10.0, t);
    ui.painter().circle_filled(egui::pos2(x, rect.center().y), 7.5, Color32::WHITE);
    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::CheckBox, ui.is_enabled(), *on, ""));
    resp
}

/// Small drawn icons (the fonts lack ▾ and 🔊).
#[derive(Clone, Copy)]
pub enum Icon {
    Speaker { muted: bool },
}

/// A button that opens a menu below it: optional leading icon, label, a drawn
/// chevron. The menu stays open while it is clicked inside. Returns the
/// button and, while open, what `add` returned.
pub fn dropdown<R>(
    ui: &mut egui::Ui,
    lead: Option<Icon>,
    text: &str,
    add: impl FnOnce(&mut egui::Ui) -> R,
) -> (egui::Response, Option<R>) {
    // Spaces keep room for the drawn icons (a space is about 4 px).
    let label = format!("{}{text}    ", if lead.is_some() { "     " } else { "" });
    let resp = ui.add(egui::Button::new(label));
    let colour = ui.style().interact(&resp).fg_stroke.color;
    let pad = ui.spacing().button_padding.x;
    let p = ui.painter();
    let c = egui::pos2(resp.rect.right() - pad - 4.0, resp.rect.center().y + 1.0);
    p.line(
        vec![c + egui::vec2(-4.0, -2.5), c + egui::vec2(0.0, 1.5), c + egui::vec2(4.0, -2.5)],
        Stroke::new(1.5, colour),
    );
    if let Some(Icon::Speaker { muted }) = lead {
        let c = egui::pos2(resp.rect.left() + pad + 7.0, resp.rect.center().y);
        speaker(p, c, muted, colour);
    }
    let menu = egui::Popup::menu(&resp)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .show(add);
    (resp, menu.map(|m| m.inner))
}

fn speaker(p: &egui::Painter, c: egui::Pos2, muted: bool, colour: Color32) {
    let at = |x: f32, y: f32| c + egui::vec2(x, y);
    p.add(egui::Shape::convex_polygon(
        vec![at(-7.0, -2.5), at(-4.0, -2.5), at(0.0, -6.0), at(0.0, 6.0), at(-4.0, 2.5), at(-7.0, 2.5)],
        colour,
        Stroke::NONE,
    ));
    let s = Stroke::new(1.4, colour);
    if muted {
        p.line_segment([at(3.0, -3.0), at(8.0, 2.0)], s);
        p.line_segment([at(3.0, 2.0), at(8.0, -3.0)], s);
    } else {
        for r in [3.5_f32, 6.5] {
            let pts = (0..=8)
                .map(|i| {
                    let a = (-50.0 + 12.5 * i as f32).to_radians();
                    at(r * a.cos(), r * a.sin())
                })
                .collect();
            p.line(pts, s);
        }
    }
}

/// The frame of every dialog: white, rounded, 22 px inside.
pub fn dialog_frame(ctx: &egui::Context) -> egui::Frame {
    egui::Frame::window(&ctx.global_style()).inner_margin(Margin::same(22))
}

/// A pushpin toggle: upright and blue when on, tilted and grey when off.
pub fn pin_toggle(ui: &mut egui::Ui, on: bool) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(28.0, 26.0), egui::Sense::click());
    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    let p = ui.painter();
    if on {
        p.rect_filled(rect, 6.0, ACCENT_TINT);
    } else if resp.hovered() {
        p.rect_filled(rect, 6.0, egui::Color32::from_black_alpha(14));
    }
    let colour = if on { ACCENT } else { MUTED };
    let c = rect.center();
    // Drawn upright around the centre, then turned 45 degrees when off.
    let (sin, cos) = if on { (0.0f32, 1.0f32) } else { (std::f32::consts::FRAC_1_SQRT_2, std::f32::consts::FRAC_1_SQRT_2) };
    let at = |x: f32, y: f32| c + egui::vec2(x * cos - y * sin, x * sin + y * cos);
    let head = vec![at(-3.5, -7.0), at(3.5, -7.0), at(3.0, -1.5), at(5.5, 1.5), at(-5.5, 1.5), at(-3.0, -1.5)];
    p.add(egui::Shape::convex_polygon(head, colour, egui::Stroke::NONE));
    p.line_segment([at(0.0, 1.5), at(0.0, 7.5)], egui::Stroke::new(1.6, colour));
    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::CheckBox, true, on, "상단 메뉴 고정"));
    resp
}
