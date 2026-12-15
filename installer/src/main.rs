//! `RemoteSetup.exe`: installs 원격 for the current user (no admin rights).
//!
//! - copies `remote.exe` to `%LOCALAPPDATA%\Programs\Remote\` (and itself as
//!   `uninstall.exe`), closing a running copy first when updating;
//! - starts it at sign-in (`HKCU\...\Run`, with `--autostart`: window minimized);
//! - adds Start menu and desktop shortcuts;
//! - registers in Settings → Apps so it can be uninstalled there.
//!
//! `--uninstall` removes all of that (and, if the user says so, the data folder).
//! `--silent` skips every question (install: does not launch; uninstall: keeps data).
#![windows_subsystem = "windows"]

mod paths;
mod sys;

use paths::Layout;
use std::path::Path;

/// The release `remote.exe` this installer carries.
static REMOTE_EXE: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../target/release/remote.exe"
));

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let silent = args.iter().any(|a| a == "--silent" || a == "/S");
    let layout = match Layout::current_user() {
        Ok(l) => l,
        Err(e) => {
            sys::error(&format!("설치 위치를 찾을 수 없습니다.\n\n{e}"), silent);
            std::process::exit(1);
        }
    };
    let result = if args.iter().any(|a| a == "--uninstall") {
        uninstall(&layout, silent)
    } else {
        install(&layout, silent)
    };
    if let Err(e) = result {
        sys::error(&e, silent);
        std::process::exit(1);
    }
}

fn install(l: &Layout, silent: bool) -> Result<(), String> {
    let updating = l.app_exe().exists();
    if !silent {
        let question = if updating {
            format!(
                "원격을 새 버전({VERSION})으로 업데이트할까요?\n\n\
                 실행 중인 원격은 닫혔다가 다시 켜집니다. 등록된 컴퓨터와 코드는 그대로 유지됩니다."
            )
        } else {
            format!(
                "원격을 이 컴퓨터에 설치할까요?\n\n\
                 · 설치 위치: {}\n\
                 · 로그인하면 자동으로 실행됩니다 (창은 최소화된 채로).\n\
                 · 시작 메뉴와 바탕 화면에 바로 가기를 만듭니다.",
                l.dir.display()
            )
        };
        if !sys::ask(&question) {
            return Ok(());
        }
    }

    let closed = sys::close_running(&l.app_exe());
    std::fs::create_dir_all(&l.dir).map_err(|e| fail("폴더를 만들 수 없습니다", &l.dir, e))?;
    write_exe(&l.app_exe(), REMOTE_EXE)?;
    let me = std::env::current_exe().map_err(|e| e.to_string())?;
    if !same_file(&me, &l.uninstaller()) {
        std::fs::copy(&me, l.uninstaller())
            .map_err(|e| fail("제거 프로그램을 복사할 수 없습니다", &l.uninstaller(), e))?;
    }

    sys::set_autostart(&paths::autostart_command(&l.app_exe()))
        .map_err(|e| format!("자동 실행을 등록할 수 없습니다.\n\n{e}"))?;
    for lnk in [&l.start_menu_lnk, &l.desktop_lnk] {
        sys::shortcut(lnk, &l.app_exe(), &l.dir)
            .map_err(|e| fail("바로 가기를 만들 수 없습니다", lnk, e))?;
    }
    sys::register_uninstall(&paths::uninstall_entry(l, VERSION, REMOTE_EXE.len() as u64))
        .map_err(|e| format!("제거 정보를 등록할 수 없습니다.\n\n{e}"))?;

    let launch = if silent {
        closed > 0
    } else if closed > 0 {
        true // it was running before the update: bring it back
    } else {
        sys::ask("설치가 끝났습니다. 지금 원격을 실행할까요?")
    };
    if launch {
        sys::launch(&l.app_exe(), &l.dir);
    }
    Ok(())
}

fn uninstall(l: &Layout, silent: bool) -> Result<(), String> {
    if !silent && !sys::ask("원격을 이 컴퓨터에서 제거할까요?") {
        return Ok(());
    }
    let delete_data = !silent
        && l.data_dir.exists()
        && sys::ask_no_default(&format!(
            "등록된 컴퓨터 목록과 이 컴퓨터의 코드도 지울까요?\n\n\
             [아니요]를 누르면 다시 설치했을 때 그대로 쓸 수 있습니다.\n({})",
            l.data_dir.display()
        ));

    sys::close_running(&l.app_exe());
    sys::remove_autostart();
    let _ = std::fs::remove_file(&l.start_menu_lnk);
    let _ = std::fs::remove_file(&l.desktop_lnk);
    sys::unregister_uninstall();
    if delete_data {
        let _ = std::fs::remove_dir_all(&l.data_dir);
    }
    let _ = std::fs::remove_file(l.app_exe());

    // This exe may be the installed uninstall.exe, which cannot delete itself while
    // it runs: a hidden helper removes the folder a moment after we exit.
    let me = std::env::current_exe().map_err(|e| e.to_string())?;
    if me.starts_with(&l.dir) {
        sys::delete_dir_after_exit(&l.dir);
    } else {
        let _ = std::fs::remove_dir_all(&l.dir);
    }
    if !silent {
        sys::info("원격을 제거했습니다.");
    }
    Ok(())
}

/// Writes `bytes` to `path` via a temporary file, so a failed write never leaves a
/// half-written exe behind.
fn write_exe(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let tmp = path.with_extension("exe.new");
    std::fs::write(&tmp, bytes).map_err(|e| fail("파일을 쓸 수 없습니다", &tmp, e))?;
    // The old exe may stay locked for a moment after its process ended.
    let mut last = None;
    for _ in 0..20 {
        match std::fs::rename(&tmp, path) {
            Ok(()) => return Ok(()),
            Err(e) => last = Some(e),
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    let _ = std::fs::remove_file(&tmp);
    Err(fail(
        "파일을 바꿀 수 없습니다. 원격이 실행 중이면 닫고 다시 시도하세요",
        path,
        last.unwrap(),
    ))
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

fn fail(what: &str, path: &Path, e: std::io::Error) -> String {
    format!("{what}.\n\n{}\n{e}", path.display())
}
