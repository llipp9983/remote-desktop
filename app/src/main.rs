//! `remote.exe`: home screen, one-time approval dialog and session windows.
//! `remote.exe --agent [--stop-handle <n>]`: the windowless host role.
//! `remote.exe --service`: the `RemoteDesktopHost` service (started by the SCM).
//! `remote.exe --user-helper <pipe>`: the agent's per-session helper (signed-in user).
#![windows_subsystem = "windows"]

mod agent;
mod approve;
mod clipsync;
mod helper;
mod hosts;
mod hostside;
mod kbdhook;
mod sound;
mod logfile;
mod mode;
mod render;
mod sas;
mod service;
mod state;
mod ui;
mod userside;

use eframe::egui;
use std::path::PathBuf;

/// Timestamped line to `<data dir>\remote.log` (agent: `agent.log`) and stderr (visible when stderr is
/// redirected; the exe has no console).
#[macro_export]
macro_rules! log {
    ($($t:tt)*) => {{
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() % 100_000_000)
            .unwrap_or(0);
        $crate::logfile::write(&format!(
            "[{:>5}.{:03}] {}",
            t / 1000 % 100_000,
            t % 1000,
            format_args!($($t)*)
        ));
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

/// A blocking error box (the exe has no console, so this is the only way a startup
/// failure reaches the user).
fn error_box(text: &str) {
    use windows::core::PCWSTR;
    use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
    let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
    let (text, caption) = (wide(text), wide("원격"));
    unsafe {
        MessageBoxW(
            None,
            PCWSTR(text.as_ptr()),
            PCWSTR(caption.as_ptr()),
            MB_OK | MB_ICONERROR,
        );
    }
}

/// Name of the per-data-folder single-instance mutex (two test copies with different
/// `REMOTE_DATA_DIR`s may still run side by side).
fn instance_mutex_name(dir: &std::path::Path) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new(); // fixed keys: same in every process
    dir.to_string_lossy().to_lowercase().hash(&mut h);
    format!("Local\\RemoteDesktop-{:016x}", h.finish())
}

/// `true` if this is the only copy for `dir`. Otherwise brings the running copy's
/// window to the front (e.g. the shortcut was opened while sign-in already started
/// it minimized) and returns `false`. The mutex lives until the process exits.
fn single_instance(dir: &std::path::Path) -> bool {
    use windows::core::HSTRING;
    use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
    use windows::Win32::System::Threading::CreateMutexW;
    use windows::Win32::UI::WindowsAndMessaging::{
        FindWindowW, SetForegroundWindow, ShowWindow, SW_RESTORE,
    };
    let name = HSTRING::from(instance_mutex_name(dir));
    unsafe {
        // The handle is never closed: the mutex lives as long as this process.
        if CreateMutexW(None, false, &name).is_err() {
            return true; // cannot tell; run
        }
        if GetLastError() != ERROR_ALREADY_EXISTS {
            return true;
        }
        if let Ok(w) = FindWindowW(None, &HSTRING::from("원격")) {
            let _ = ShowWindow(w, SW_RESTORE);
            let _ = SetForegroundWindow(w);
        }
    }
    false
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

/// Presents without waiting for vsync, with at most one queued frame: a decoded
/// remote frame reaches the screen on the next paint instead of 1–3 refreshes
/// later. Windowed, the compositor still keeps it tear-free. Every viewport
/// repaints only on demand (new frame, input, timers), so this does not spin.
fn low_latency_wgpu() -> egui_wgpu::WgpuConfiguration {
    egui_wgpu::WgpuConfiguration {
        surface: egui_wgpu::SurfaceConfig {
            present_mode: egui_wgpu::wgpu::PresentMode::AutoNoVsync,
            desired_maximum_frame_latency: Some(1),
        },
        ..Default::default()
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

/// `--user-helper <pipe>`: the agent's pipe name.
fn user_helper_arg(args: &[String]) -> Option<&str> {
    let i = args.iter().position(|a| a == "--user-helper")?;
    args.get(i + 1).map(String::as_str)
}

/// `--stop-handle <n>`: decimal event handle inherited from the service.
fn stop_handle_arg(args: &[String]) -> Option<isize> {
    let i = args.iter().position(|a| a == "--stop-handle")?;
    args.get(i + 1)?.parse().ok()
}

/// `--sas-handle <n>`: the service's Ctrl+Alt+Del request event (inherited).
fn sas_handle_arg(args: &[String]) -> Option<isize> {
    let i = args.iter().position(|a| a == "--sas-handle")?;
    args.get(i + 1)?.parse().ok()
}

/// Portable host (the only one, by the single-instance mutex): removes
/// staging folders a killed receive left on the Desktop, off the UI thread.
/// (Service mode: the user helper does it.)
fn sweep_staging() {
    let spawned = std::thread::Builder::new().name("sweep".into()).spawn(|| match userside::desktop_dir() {
        Ok(dest) => {
            for gone in xfer::sweep_stale(&dest) {
                log!("host: removed stale {}", gone.display());
            }
        }
        Err(e) => log!("host: no Desktop folder to sweep ({e})"),
    });
    if let Err(e) = spawned {
        log!("host: cannot start the staging sweep: {e}");
    }
}

fn main() -> eframe::Result {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--service") {
        std::process::exit(service::run());
    }
    if args.iter().any(|a| a == kbdhook::ARG) {
        // The viewer's keyboard hook, in a window-less process of its own.
        std::process::exit(kbdhook::run_child());
    }
    if args.iter().any(|a| a == "--user-helper") {
        // No window, no single-instance mutex: one helper per host session.
        let code = match user_helper_arg(&args) {
            Some(pipe) => helper::run(pipe, args.iter().any(|a| a == "--sweep")),
            None => 2,
        };
        std::process::exit(code);
    }
    if args.iter().any(|a| a == "--agent") {
        // No window, no UI single-instance mutex (the pipe name is the agent's guard).
        if let Some(h) = sas_handle_arg(&args) {
            sas::set_request_event(h);
        }
        std::process::exit(agent::run(stop_handle_arg(&args)));
    }
    set_dpi_awareness();
    let dir = data_dir();
    if !single_instance(&dir) {
        return Ok(());
    }
    logfile::init(&dir, "remote.log");
    let mut store = match pairing::Store::open(&dir) {
        Ok(s) => s,
        Err(e) => {
            log!("store: cannot open {}: {e}", dir.display());
            error_box(&format!(
                "데이터 폴더를 열 수 없어 프로그램을 시작할 수 없습니다.\n\n{}\n{e}",
                dir.display()
            ));
            std::process::exit(1);
        }
    };
    log!("remote: started, data dir {}", dir.display());
    let auto_connect = connect_arg();
    // Started at sign-in: stay out of the way until needed (an approval request
    // still brings the window up).
    let autostart = std::env::args().any(|a| a == "--autostart");
    // The agent hosts when the service is installed (or a dev pipe is named);
    // otherwise this process hosts itself.
    let pipe = control::pipe_name();
    let host_mode = mode::choose_mode(control::probe(&pipe.0), mode::service_installed(), pipe.1);
    log!("ui: host mode {host_mode:?}");
    if host_mode == mode::HostMode::Portable {
        hostside::log_settings(&mut store);
        sweep_staging();
    }

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("원격")
            .with_inner_size([560.0, 640.0])
            .with_min_inner_size([420.0, 400.0]),
        renderer: eframe::Renderer::Wgpu,
        wgpu_options: low_latency_wgpu(),
        ..Default::default()
    };
    let r = eframe::run_native(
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
            let state =
                state::AppState::new(store, cc.egui_ctx.clone(), auto_connect, host_mode, pipe);
            Ok(Box::new(ui::RemoteApp::new(state, rs, autostart)) as Box<dyn eframe::App>)
        }),
    );
    if let Err(e) = &r {
        log!("remote: window failed: {e}");
        error_box(&format!("화면을 시작할 수 없습니다.\n\n{e}"));
    }
    r
}

#[cfg(test)]
mod tests {
    use super::{instance_mutex_name, stop_handle_arg, user_helper_arg};
    use std::path::Path;

    #[test]
    fn stop_handle_is_decimal() {
        let args = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            stop_handle_arg(&args(&["remote", "--agent", "--stop-handle", "716"])),
            Some(716)
        );
        assert_eq!(stop_handle_arg(&args(&["remote", "--agent"])), None);
        assert_eq!(
            stop_handle_arg(&args(&["remote", "--agent", "--stop-handle", "x"])),
            None
        );
    }

    #[test]
    fn user_helper_takes_the_pipe_name() {
        let args = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            user_helper_arg(&args(&[
                "remote",
                "--user-helper",
                r"\\.\pipe\remote-helper-1"
            ])),
            Some(r"\\.\pipe\remote-helper-1")
        );
        assert_eq!(user_helper_arg(&args(&["remote", "--user-helper"])), None);
    }

    #[test]
    fn one_instance_per_data_folder() {
        let a = instance_mutex_name(Path::new(r"C:\Users\Kim\AppData\Roaming\Remote"));
        assert_eq!(
            a,
            instance_mutex_name(Path::new(r"c:\users\kim\appdata\roaming\remote"))
        );
        assert_ne!(a, instance_mutex_name(Path::new(r"D:\test\viewer")));
        assert!(a.starts_with(r"Local\RemoteDesktop-"));
    }
}
