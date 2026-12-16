//! `RemoteSetup.exe`: installs 원격 for the whole computer (asks for administrator
//! rights: the manifest says `requireAdministrator`).
//!
//! - asks where to install (default `%ProgramFiles%\Remote`; another folder
//!   becomes `<folder>\Remote`, see `installdir`), secures that folder (Users may
//!   only read), and copies `remote.exe` there (and itself as `uninstall.exe`),
//!   stopping the service and closing running copies first when updating (an
//!   update keeps the location it finds in the apps entry or the service);
//! - makes the machine data folder `%ProgramData%\Remote\` (SYSTEM and
//!   Administrators only) and moves the phase-1 per-user code and registered
//!   devices into it (never over an existing machine store);
//! - allows services to send Ctrl+Alt+Del (`SoftwareSASGeneration` = 3);
//! - registers and starts the `RemoteDesktopHost` service (`remote.exe --service`);
//! - starts the UI at every sign-in (`HKLM\...\Run`, with `--autostart`);
//! - adds Start menu and desktop shortcuts for all users;
//! - registers in Settings → Apps so it can be uninstalled there;
//! - removes the phase-1 per-user install of this account, once all of the above
//!   worked.
//!
//! `--uninstall` removes all of that (and, if the user says so, the data folders).
//! `--silent` (`/S`) skips every question (install: starts the UI only if it was
//! running; uninstall: keeps data). `/D=<folder>` (last argument, NSIS style)
//! sets the install folder of a fresh install (silent or as the suggestion).
#![windows_subsystem = "windows"]

use remote_pkg::paths::{self, MachineLayout, UserLayout};
use remote_pkg::sys::{Answer, RealInstallFs};
use remote_pkg::{installdir, migrate, rollback, service, shell, sys};
use std::path::Path;
use std::time::Duration;

/// The release `remote.exe` this installer carries.
static REMOTE_EXE: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../target/release/remote.exe"
));

const VERSION: &str = env!("CARGO_PKG_VERSION");
const STOP_TIMEOUT: Duration = Duration::from_secs(15);

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let silent = args.iter().any(|a| a == "--silent" || a == "/S");
    let layouts = MachineLayout::current().and_then(|m| UserLayout::current_user().map(|u| (m, u)));
    let (mut machine, user) = match layouts {
        Ok(l) => l,
        Err(e) => {
            sys::error(&format!("설치 위치를 찾을 수 없습니다.\n\n{e}"), silent);
            std::process::exit(1);
        }
    };
    // Where the existing install is (else the default, %ProgramFiles%\Remote).
    let default_dir = machine.dir.clone();
    let (dir, found) = installdir::existing_location(sys::install_location(), service::command(), &default_dir);
    machine.dir = dir;
    let installed = found || machine.app_exe().exists();
    let result = if args.iter().any(|a| a == "--uninstall") {
        uninstall(&machine, &user, silent)
    } else {
        let browse_from = default_dir.parent().unwrap_or(&default_dir).to_path_buf();
        install(&mut machine, &user, silent, installed, installdir::dir_argument(&args), &browse_from)
    };
    if let Err(e) = result {
        sys::error(&e, silent);
        std::process::exit(1);
    }
}

fn install(
    m: &mut MachineLayout,
    u: &UserLayout,
    silent: bool,
    installed: bool,
    dir_arg: Option<std::path::PathBuf>,
    browse_from: &Path,
) -> Result<(), String> {
    let updating = installed || service::exists();
    let old_user = migrate::per_user_install_present(u);
    if !silent {
        let question = paths::install_question(VERSION, updating, old_user);
        if !sys::ask(&question) {
            return Ok(());
        }
    }
    if !updating {
        let suggested = dir_arg.map(|d| installdir::final_dir(&d)).unwrap_or_else(|| m.dir.clone());
        let chosen = if silent {
            suggested
        } else {
            match choose_dir(suggested, browse_from)? {
                Some(d) => d,
                None => return Ok(()), // cancelled: nothing changed
            }
        };
        m.dir = installdir::normalize(&chosen)?.1;
        // A location that cannot be made safe is refused before anything changes.
        installdir::check(&mut RealInstallFs, &m.dir)?;
    }
    let m: &MachineLayout = m;

    // Stop everything running from the files about to be replaced: the service
    // (it ends its agent), then the UI in every session.
    if updating {
        service::stop(STOP_TIMEOUT).map_err(|e| format!("ONVIA 서비스를 멈출 수 없습니다.\n\n{e}"))?;
    }
    let machine_ui_was_running = sys::close_running(&m.app_exe()) > 0;
    // The phase-1 app (and the host it runs) ends now; its registration and files
    // go only after the machine install worked, so a failure leaves it usable.
    let old_ui_was_running = old_user && sys::close_running(&u.app_exe()) > 0;
    let was_running = machine_ui_was_running || old_ui_was_running;

    let mut prepared = false;
    if let Err(e) = install_machine(m, u, !updating, &mut prepared) {
        if updating {
            // Bring the previous version back (or whichever exe is in place now).
            let _ = service::start();
            if machine_ui_was_running {
                let _ = shell::launch_unelevated(&m.app_exe(), "--autostart", &m.dir);
            }
            // The phase-1 app is removed only after success: still there, so
            // bring it back too if it was running.
            if old_ui_was_running {
                let _ = shell::launch_unelevated(&u.app_exe(), "--autostart", &u.dir);
            }
            return Err(e);
        }
        let problems = rollback::roll_back(&mut RealUndo { m, prepared });
        if old_ui_was_running {
            let _ = shell::launch_unelevated(&u.app_exe(), "--autostart", &u.dir);
        }
        if problems.is_empty() {
            return Err(format!("{e}\n\n설치를 취소하고 원래대로 되돌렸습니다."));
        }
        return Err(format!(
            "{e}\n\n설치를 다 되돌리지 못했습니다. 설정 → 앱에서 ONVIA를 제거하세요.\n\n{}",
            problems.join("\n")
        ));
    }
    if old_user {
        migrate::remove_per_user_install(u);
    }

    let launch = if was_running {
        Some("--autostart") // it was running before: bring it back, as at sign-in
    } else if !silent && !updating && sys::ask("설치가 끝났습니다. 지금 ONVIA를 실행할까요?") {
        Some("")
    } else {
        None
    };
    if let Some(args) = launch {
        if let Err(e) = shell::launch_unelevated(&m.app_exe(), args, &m.dir) {
            sys::error(&format!("{e}\n\n시작 메뉴의 [원격]으로 실행하세요."), silent);
        }
    }
    Ok(())
}

/// Fresh install: the location question, until a usable folder is chosen. A
/// refused folder (the suggested one or a picked one) opens the folder picker
/// again. `Ok(None)`: the user cancelled (here or in the folder picker).
fn choose_dir(mut dir: std::path::PathBuf, browse_from: &Path) -> Result<Option<std::path::PathBuf>, String> {
    loop {
        match sys::ask3(&paths::location_question(&dir)) {
            Answer::Cancel => return Ok(None),
            Answer::Yes => match installdir::check(&mut RealInstallFs, &dir) {
                Ok(_) => return Ok(Some(dir)),
                Err(e) => sys::error(&e, false),
            },
            Answer::No => {}
        }
        // The picker, again after every refusal, until a usable folder or cancel.
        loop {
            let Some(picked) = sys::pick_folder(browse_from)? else {
                return Ok(None);
            };
            let candidate = installdir::final_dir(&picked);
            match installdir::check(&mut RealInstallFs, &candidate) {
                Ok(_) => {
                    dir = candidate; // asked again, showing the final folder
                    break;
                }
                Err(e) => sys::error(&e, false),
            }
        }
    }
}

/// Install folder (secured before any exe lands in it), files, apps entry (right
/// away, so whatever happens next can be uninstalled), data folder, policy,
/// service, sign-in entry, shortcuts. `prepared`: the folder step worked (only
/// then may a rollback delete files there).
fn install_machine(m: &MachineLayout, u: &UserLayout, fresh: bool, prepared: &mut bool) -> Result<(), String> {
    installdir::prepare(&mut RealInstallFs, &m.dir, fresh)?;
    *prepared = true;
    write_exe(&m.app_exe(), REMOTE_EXE)?;
    let me = std::env::current_exe().map_err(|e| e.to_string())?;
    if !same_file(&me, &m.uninstaller()) {
        std::fs::copy(&me, m.uninstaller())
            .map_err(|e| fail("제거 프로그램을 복사할 수 없습니다", &m.uninstaller(), e))?;
    }
    sys::register_uninstall(&paths::uninstall_entry(m, VERSION, REMOTE_EXE.len() as u64))
        .map_err(|e| format!("제거 정보를 등록할 수 없습니다.\n\n{e}"))?;

    let moved = sys::secure_dir(&m.data_dir)?;
    let migrated = migrate::copy_host_data(&u.data_dir, &m.data_dir, &mut |p: &Path| sys::own_by_admins(p))
        .map_err(|e| fail("코드와 등록된 기기를 옮길 수 없습니다", &u.data_dir, e))?;
    setup_log(&m.data_dir, &moved, &migrated, u);

    sys::set_sas_policy().map_err(|e| format!("Ctrl+Alt+Del 허용 정책을 설정할 수 없습니다.\n\n{e}"))?;
    service::install_or_update(&m.app_exe()).map_err(|e| format!("ONVIA 서비스를 등록할 수 없습니다.\n\n{e}"))?;
    service::start().map_err(|e| format!("ONVIA 서비스를 시작할 수 없습니다.\n\n{e}"))?;

    sys::set_autostart(&paths::autostart_command(&m.app_exe()))
        .map_err(|e| format!("자동 실행을 등록할 수 없습니다.\n\n{e}"))?;
    for lnk in [&m.start_menu_lnk, &m.desktop_lnk] {
        sys::shortcut(lnk, &m.app_exe(), &m.dir).map_err(|e| fail("바로 가기를 만들 수 없습니다", lnk, e))?;
    }
    for old in m.old_lnks() {
        let _ = std::fs::remove_file(old); // the name before ONVIA
    }
    Ok(())
}

/// The real undo steps for a failed fresh install.
struct RealUndo<'a> {
    m: &'a MachineLayout,
    prepared: bool,
}

impl rollback::Undo for RealUndo<'_> {
    fn stop_service(&mut self) -> Result<(), String> {
        service::stop(STOP_TIMEOUT)
    }
    fn delete_service(&mut self) -> Result<(), String> {
        service::delete()
    }
    fn remove_sas_policy(&mut self) {
        sys::remove_sas_policy();
    }
    fn remove_autostart(&mut self) {
        sys::remove_autostart();
    }
    fn remove_shortcuts(&mut self) {
        let _ = std::fs::remove_file(&self.m.start_menu_lnk);
        let _ = std::fs::remove_file(&self.m.desktop_lnk);
    }
    fn unregister_uninstall(&mut self) {
        sys::unregister_uninstall();
    }
    /// Only what this installer wrote; the folder goes only if that left it empty.
    /// Nothing if the folder step failed (the folder may be someone else's).
    /// The machine data folder stays (a copy of the user's data, or untouched).
    fn remove_files(&mut self) {
        if self.prepared {
            let me = std::env::current_exe().ok();
            installdir::remove_our_files(&self.m.dir, me.as_deref());
        }
    }
}

/// Appends what happened to the machine data to `setup.log` there (best effort,
/// re-owned to Administrators like every file the installer writes there).
fn setup_log(data_dir: &Path, moved: &[std::path::PathBuf], migrated: &migrate::Migrated, u: &UserLayout) {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut lines = format!("[{secs}] setup {VERSION}\n");
    for to in moved {
        lines.push_str(&format!("  untrusted data folder moved aside to {}\n", to.display()));
    }
    match migrated {
        migrate::Migrated::Nothing => lines.push_str("  nothing migrated\n"),
        migrate::Migrated::Copied(files) => {
            lines.push_str(&format!("  copied {} from {}\n", files.join(", "), u.data_dir.display()))
        }
    }
    migrate::append_setup_log(data_dir, &lines, &mut |p: &Path| sys::own_by_admins(p));
}

fn uninstall(m: &MachineLayout, u: &UserLayout, silent: bool) -> Result<(), String> {
    if !silent && !sys::ask("ONVIA를 이 컴퓨터에서 제거할까요?") {
        return Ok(());
    }
    let delete_data = !silent
        && (m.data_dir.exists() || u.data_dir.exists())
        && sys::ask_no_default(&format!(
            "등록된 컴퓨터 목록과 이 컴퓨터의 코드도 지울까요?\n\n\
             [아니요]를 누르면 다시 설치했을 때 그대로 쓸 수 있습니다.\n({})\n({})",
            m.data_dir.display(),
            u.data_dir.display()
        ));

    let mut problems = Vec::new();
    if let Err(e) = service::stop(STOP_TIMEOUT) {
        problems.push(e);
    }
    if let Err(e) = service::delete() {
        problems.push(e);
    }
    sys::close_running(&m.app_exe());
    sys::remove_autostart();
    let _ = std::fs::remove_file(&m.start_menu_lnk);
    let _ = std::fs::remove_file(&m.desktop_lnk);
    for old in m.old_lnks() {
        let _ = std::fs::remove_file(old);
    }
    sys::remove_sas_policy(); // reads its marker from the apps entry: before unregistering
    sys::unregister_uninstall();
    if delete_data {
        let _ = std::fs::remove_dir_all(&m.data_dir);
        let _ = std::fs::remove_dir_all(&u.data_dir);
    }

    // Only our files, and the folder if that left it empty (never the folder
    // above, never anyone else's files). This exe may be the installed
    // uninstall.exe, which cannot delete itself while it runs: a hidden helper
    // removes it and the (then empty) folder a moment after we exit.
    let me = std::env::current_exe().map_err(|e| e.to_string())?;
    installdir::remove_our_files(&m.dir, Some(&me));
    if same_file(&me, &m.uninstaller()) {
        sys::delete_after_exit(&me, &m.dir);
    }
    if !silent {
        if problems.is_empty() {
            sys::info("ONVIA를 제거했습니다.");
        } else {
            sys::info(&format!("ONVIA를 제거했지만 일부는 지우지 못했습니다.\n\n{}", problems.join("\n")));
        }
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
        "파일을 바꿀 수 없습니다. ONVIA가 실행 중이면 닫고 다시 시도하세요",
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
