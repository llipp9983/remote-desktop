//! `remote.exe`: home screen, one-time approval dialog and session windows.
#![windows_subsystem = "windows"]

mod approve;
mod render;
mod state;
mod ui;

use eframe::egui;
use std::path::PathBuf;

/// Timestamped line on stderr (visible when stderr is redirected; the exe has no console).
#[macro_export]
macro_rules! log {
    ($($t:tt)*) => {{
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() % 100_000_000)
            .unwrap_or(0);
        eprintln!("[{:>5}.{:03}] {}", t / 1000 % 100_000, t % 1000, format_args!($($t)*));
    }};
}

const FONT_PATH: &str = r"C:\Windows\Fonts\malgun.ttf";

/// `%APPDATA%\Remote\`, or `REMOTE_DATA_DIR` if set.
fn data_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("REMOTE_DATA_DIR") {
        return PathBuf::from(d);
    }
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("Remote")
}

/// Hidden smoke-test options: `--connect <CODE>` / `--connect-saved` (first saved
/// peer) connect as soon as signaling is up. Debug builds only.
#[cfg(debug_assertions)]
fn connect_arg() -> Option<state::AutoConnect> {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--connect-saved") {
        return Some(state::AutoConnect::Saved);
    }
    let i = args.iter().position(|a| a == "--connect")?;
    match proto::DeviceCode::parse(args.get(i + 1)?) {
        Ok(c) => Some(state::AutoConnect::Code(c)),
        Err(e) => {
            log!("--connect: {e}");
            None
        }
    }
}

#[cfg(not(debug_assertions))]
fn connect_arg() -> Option<state::AutoConnect> {
    None
}

fn set_dpi_awareness() {
    // The embedded manifest already declares PerMonitorV2; this is a fallback
    // (fails harmlessly with ACCESS_DENIED when the manifest applied).
    use windows::Win32::UI::HiDpi::{
        SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    };
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

fn install_fonts(ctx: &egui::Context) {
    match std::fs::read(FONT_PATH) {
        Ok(bytes) => {
            for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
                ctx.add_font(egui::epaint::text::FontInsert {
                    name: format!("malgun-{family:?}"),
                    data: egui::FontData::from_owned(bytes.clone()),
                    families: vec![egui::epaint::text::InsertFontFamily {
                        family,
                        priority: egui::epaint::text::FontPriority::Lowest,
                    }],
                });
            }
        }
        Err(e) => log!("font: {FONT_PATH}: {e}"),
    }
}

fn main() -> eframe::Result {
    set_dpi_awareness();
    let dir = data_dir();
    let store = match pairing::Store::open(&dir) {
        Ok(s) => s,
        Err(e) => {
            log!("store: cannot open {}: {e}", dir.display());
            std::process::exit(1);
        }
    };
    log!(
        "remote: data dir {}, code {}",
        dir.display(),
        store.identity().code.display()
    );
    let auto_connect = connect_arg();

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("원격")
            .with_inner_size([560.0, 640.0])
            .with_min_inner_size([420.0, 400.0]),
        renderer: eframe::Renderer::Wgpu,
        ..Default::default()
    };
    eframe::run_native(
        "remote",
        options,
        Box::new(move |cc| {
            install_fonts(&cc.egui_ctx);
            cc.egui_ctx.options_mut(|o| o.zoom_with_keyboard = false);
            let Some(rs) = cc.wgpu_render_state.clone() else {
                return Err("wgpu 렌더러를 시작할 수 없습니다".into());
            };
            log!(
                "render: wgpu {:?}, target {:?}",
                rs.adapter.get_info().backend,
                rs.target_format
            );
            render::init(&rs);
            let state = state::AppState::new(store, cc.egui_ctx.clone(), auto_connect);
            Ok(Box::new(ui::RemoteApp::new(state, rs)) as Box<dyn eframe::App>)
        }),
    )
}
