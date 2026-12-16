//! The installer window with pretend work (no administrator rights, nothing
//! changed): `cargo run --example preview -- install|update|uninstall|fail`.
//! With `REMOTE_UI_SHOT=<file.bmp>` (and `PREVIEW_AT=<step>`) it saves a
//! picture of the window and exits.
use remote_pkg::ui::{self, Actions, Mode};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

struct Pretend {
    fail: bool,
    /// Stop at this step (for pictures of the progress screen).
    hold: Option<usize>,
}

impl Actions for Pretend {
    fn pick_folder(&self, _from: &Path) -> Result<Option<PathBuf>, String> {
        Ok(Some(PathBuf::from(r"D:\Apps")))
    }
    fn check_dir(&self, dir: &Path) -> Result<PathBuf, String> {
        Ok(dir.join("Remote"))
    }
    fn install(&self, _dir: Option<PathBuf>, step: &dyn Fn(usize)) -> Result<(), String> {
        for i in 0..ui::INSTALL_STEPS.len() {
            step(i);
            if self.hold == Some(i) {
                std::thread::sleep(Duration::from_secs(3600));
            }
            std::thread::sleep(Duration::from_millis(700));
            if self.fail && i == 2 {
                return Err("ONVIA 서비스를 시작할 수 없습니다.\n\n액세스가 거부되었습니다. (0x80070005)".into());
            }
        }
        Ok(())
    }
    fn uninstall(&self, _delete: bool, step: &dyn Fn(usize)) -> Result<Vec<String>, String> {
        for i in 0..ui::UNINSTALL_STEPS.len() {
            step(i);
            std::thread::sleep(Duration::from_millis(700));
        }
        Ok(Vec::new())
    }
    fn launch_app(&self) -> Result<(), String> {
        Ok(())
    }
}

fn main() {
    let what = std::env::args().nth(1).unwrap_or_else(|| "install".into());
    let mode = match what.as_str() {
        "update" => Mode::Update { from_app: false },
        "uninstall" => Mode::Uninstall { has_data: true },
        _ => Mode::Install { dir: PathBuf::from(r"C:\Program Files\Remote"), browse_from: PathBuf::from(r"C:\Program Files") },
    };
    let hold = std::env::var("PREVIEW_AT").ok().and_then(|s| s.parse().ok());
    let actions = Arc::new(Pretend { fail: what == "fail", hold });
    ui::run(mode, "0.2.0", actions).unwrap();
}
