//! Where things go, and the exact strings written to the registry (pure, tested).
use std::path::{Path, PathBuf};

pub const APP_NAME: &str = "ONVIA";
/// The name before ONVIA: its shortcuts are removed when installing or uninstalling.
pub const OLD_APP_NAME: &str = "원격";
/// Value name under `...\CurrentVersion\Run`, key name under `...\Uninstall`,
/// and the folder name under Program Files / ProgramData / AppData.
pub const REG_NAME: &str = "Remote";

/// Same value as `control::SERVICE_NAME` in the app (separate workspace).
pub const SERVICE_NAME: &str = "RemoteDesktopHost";
pub const SERVICE_DISPLAY: &str = "ONVIA 호스트";
pub const SERVICE_DESCRIPTION: &str =
    "로그인 화면과 관리자 권한 창에서도 이 컴퓨터를 원격으로 조작할 수 있게 합니다.";
/// Machine data folder ACL; same string as `DATA_SDDL` in the app's agent.
pub const DATA_SDDL: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";

/// The machine-wide install (phase 3).
#[derive(Clone)]
pub struct MachineLayout {
    /// `%ProgramFiles%\Remote` by default; the folder the user chose (`main.rs`).
    pub dir: PathBuf,
    /// `%ProgramData%\Remote` (the agent's identity.json, trusted.json, logs)
    pub data_dir: PathBuf,
    /// `%ProgramData%\Microsoft\Windows\Start Menu\Programs\원격.lnk`
    pub start_menu_lnk: PathBuf,
    /// `%PUBLIC%\Desktop\ONVIA.lnk`
    pub desktop_lnk: PathBuf,
}

impl MachineLayout {
    pub fn current() -> Result<MachineLayout, String> {
        use windows::Win32::UI::Shell::{FOLDERID_ProgramData, FOLDERID_ProgramFiles, FOLDERID_PublicDesktop};
        let pf = crate::sys::known_folder(&FOLDERID_ProgramFiles)?;
        let pd = crate::sys::known_folder(&FOLDERID_ProgramData)?;
        let desk = crate::sys::known_folder(&FOLDERID_PublicDesktop)?;
        Ok(MachineLayout::new(&pf, &pd, &desk))
    }

    pub fn new(program_files: &Path, program_data: &Path, public_desktop: &Path) -> MachineLayout {
        let lnk = format!("{APP_NAME}.lnk");
        MachineLayout {
            dir: program_files.join(REG_NAME),
            data_dir: program_data.join(REG_NAME),
            start_menu_lnk: program_data
                .join(r"Microsoft\Windows\Start Menu\Programs")
                .join(&lnk),
            desktop_lnk: public_desktop.join(&lnk),
        }
    }

    pub fn app_exe(&self) -> PathBuf {
        self.dir.join("remote.exe")
    }

    /// The shortcuts under the old name ("원격.lnk"), beside the current ones.
    pub fn old_lnks(&self) -> [PathBuf; 2] {
        old_lnks(&self.start_menu_lnk, &self.desktop_lnk)
    }

    pub fn uninstaller(&self) -> PathBuf {
        self.dir.join("uninstall.exe")
    }
}

/// Where the phase-1 per-user install lived (removed when moving to the
/// machine-wide install), and the user's data folder (the viewer side keeps it).
#[derive(Clone)]
pub struct UserLayout {
    /// `%LOCALAPPDATA%\Programs\Remote`
    pub dir: PathBuf,
    /// `%APPDATA%\Remote` (identity, peers, trusted, log)
    pub data_dir: PathBuf,
    pub start_menu_lnk: PathBuf,
    pub desktop_lnk: PathBuf,
}

impl UserLayout {
    pub fn current_user() -> Result<UserLayout, String> {
        let env = |k: &str| {
            std::env::var_os(k)
                .map(PathBuf::from)
                .ok_or_else(|| format!("환경 변수 {k}가 없습니다"))
        };
        let desktop = crate::sys::desktop_dir().or_else(|_| env("USERPROFILE").map(|p| p.join("Desktop")))?;
        Ok(UserLayout::new(&env("LOCALAPPDATA")?, &env("APPDATA")?, &desktop))
    }

    pub fn new(local_app_data: &Path, app_data: &Path, desktop: &Path) -> UserLayout {
        let lnk = format!("{APP_NAME}.lnk");
        UserLayout {
            dir: local_app_data.join("Programs").join(REG_NAME),
            data_dir: app_data.join(REG_NAME),
            start_menu_lnk: app_data
                .join(r"Microsoft\Windows\Start Menu\Programs")
                .join(&lnk),
            desktop_lnk: desktop.join(&lnk),
        }
    }

    pub fn app_exe(&self) -> PathBuf {
        self.dir.join("remote.exe")
    }

    /// The shortcuts under the old name ("원격.lnk"), beside the current ones.
    pub fn old_lnks(&self) -> [PathBuf; 2] {
        old_lnks(&self.start_menu_lnk, &self.desktop_lnk)
    }
}

fn old_lnks(start_menu: &Path, desktop: &Path) -> [PathBuf; 2] {
    let old = format!("{OLD_APP_NAME}.lnk");
    [start_menu.with_file_name(&old), desktop.with_file_name(&old)]
}

/// The service's command line: quoted path plus `--service` (as the SCM stores it).
pub fn service_command(exe: &Path) -> String {
    format!("\"{}\" --service", exe.display())
}

/// The sign-in command: quoted path (it may contain spaces) plus `--autostart`.
pub fn autostart_command(exe: &Path) -> String {
    format!("\"{}\" --autostart", exe.display())
}

/// The question asked before installing or updating (a fresh install asks for
/// the location next: [`location_question`]).
pub fn install_question(version: &str, updating: bool, per_user_before: bool) -> String {
    let mut q = if updating {
        format!(
            "ONVIA를 새 버전({version})으로 업데이트할까요?\n\n\
             실행 중인 ONVIA는 닫혔다가 다시 켜집니다. 등록된 컴퓨터와 코드는 그대로 유지됩니다.\n\
             다른 사용자 계정에서 실행 중이던 원격 창은 그 사용자가 다음에 로그인할 때 다시 열립니다."
        )
    } else {
        "ONVIA를 이 컴퓨터에 설치할까요?\n\n\
         · 컴퓨터가 켜지면 서비스로 자동 실행되어, 로그인 전 화면과 관리자 권한 창도 원격으로 조작할 수 있습니다.\n\
         · 로그인하면 ONVIA 창이 최소화된 채로 열립니다.\n\
         · 시작 메뉴와 바탕 화면에 바로 가기를 만듭니다."
            .to_string()
    };
    if per_user_before {
        q.push_str("\n\n이전에 설치한 원격(사용자별 설치)은 지우고, 코드와 등록된 기기는 그대로 옮깁니다.");
    }
    q
}

/// Fresh install: where to (Yes / No: pick another folder / Cancel).
pub fn location_question(dir: &Path) -> String {
    format!(
        "설치 위치: {}\n\n이 위치에 설치할까요?\n\n[예] 이 위치에 설치\n[아니요] 다른 폴더 선택\n[취소] 설치 취소",
        dir.display()
    )
}

/// `SoftwareSASGeneration` value that lets services send Ctrl+Alt+Del (SendSAS).
pub const SAS_WANT: u32 = 3;
/// Value name in our Uninstall key remembering `SoftwareSASGeneration` from before
/// the installer set it ([`SAS_ABSENT`]: there was none), so uninstall undoes
/// only what the installer did.
pub const SAS_BEFORE: &str = "SasPolicyBefore";
pub const SAS_ABSENT: u32 = u32::MAX;

/// What to remember before setting the policy (`None`: nothing to write — the
/// value is already ours, or already 3 because an administrator set it).
pub fn sas_marker(current: Option<u32>, marker: Option<u32>) -> Option<u32> {
    if marker.is_some() || current == Some(SAS_WANT) {
        None
    } else {
        Some(current.unwrap_or(SAS_ABSENT))
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum SasUndo {
    /// The installer did not change the policy.
    Leave,
    Delete,
    Restore(u32),
}

pub fn sas_undo(marker: Option<u32>) -> SasUndo {
    match marker {
        None => SasUndo::Leave,
        Some(SAS_ABSENT) => SasUndo::Delete,
        Some(v) => SasUndo::Restore(v),
    }
}

/// Values of the Settings → Apps entry.
pub struct UninstallEntry {
    pub strings: Vec<(&'static str, String)>,
    pub dwords: Vec<(&'static str, u32)>,
}

pub fn uninstall_entry(l: &MachineLayout, version: &str, exe_bytes: u64) -> UninstallEntry {
    let un = format!("\"{}\" --uninstall", l.uninstaller().display());
    UninstallEntry {
        strings: vec![
            ("DisplayName", APP_NAME.to_string()),
            ("DisplayVersion", version.to_string()),
            ("DisplayIcon", l.app_exe().display().to_string()),
            ("InstallLocation", l.dir.display().to_string()),
            ("QuietUninstallString", format!("{un} --silent")),
            ("UninstallString", un),
        ],
        dwords: vec![
            ("NoModify", 1),
            ("NoRepair", 1),
            ("EstimatedSize", (exe_bytes / 1024) as u32), // KiB
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout() -> UserLayout {
        UserLayout::new(
            Path::new(r"C:\Users\Kim Lee\AppData\Local"),
            Path::new(r"C:\Users\Kim Lee\AppData\Roaming"),
            Path::new(r"C:\Users\Kim Lee\OneDrive\바탕 화면"),
        )
    }

    #[test]
    fn machine_locations() {
        let l = MachineLayout::new(Path::new(r"C:\Program Files"), Path::new(r"C:\ProgramData"), Path::new(r"C:\Users\Public\Desktop"));
        assert_eq!(l.app_exe(), Path::new(r"C:\Program Files\Remote\remote.exe"));
        assert_eq!(l.uninstaller(), Path::new(r"C:\Program Files\Remote\uninstall.exe"));
        assert_eq!(l.data_dir, Path::new(r"C:\ProgramData\Remote"));
        assert_eq!(l.start_menu_lnk, Path::new(r"C:\ProgramData\Microsoft\Windows\Start Menu\Programs\ONVIA.lnk"));
        assert_eq!(l.desktop_lnk, Path::new(r"C:\Users\Public\Desktop\ONVIA.lnk"));
        assert_eq!(
            l.old_lnks(),
            [
                PathBuf::from(r"C:\ProgramData\Microsoft\Windows\Start Menu\Programs\원격.lnk"),
                PathBuf::from(r"C:\Users\Public\Desktop\원격.lnk"),
            ]
        );
    }

    #[test]
    fn service_command_quotes_path() {
        assert_eq!(
            service_command(Path::new(r"C:\Program Files\Remote\remote.exe")),
            r#""C:\Program Files\Remote\remote.exe" --service"#
        );
    }

    #[test]
    fn fixed_names() {
        assert_eq!(SERVICE_NAME, "RemoteDesktopHost");
        assert_eq!(SERVICE_DISPLAY, "ONVIA 호스트");
        assert_eq!(DATA_SDDL, "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)");
        assert_eq!(SERVICE_DESCRIPTION, "로그인 화면과 관리자 권한 창에서도 이 컴퓨터를 원격으로 조작할 수 있게 합니다.");
    }

    #[test]
    fn install_question_text() {
        // The location is asked right after (location_question).
        let fresh = "ONVIA를 이 컴퓨터에 설치할까요?\n\n· 컴퓨터가 켜지면 서비스로 자동 실행되어, 로그인 전 화면과 관리자 권한 창도 원격으로 조작할 수 있습니다.\n· 로그인하면 ONVIA 창이 최소화된 채로 열립니다.\n· 시작 메뉴와 바탕 화면에 바로 가기를 만듭니다.";
        assert_eq!(install_question("0.1.0", false, false), fresh);
        assert_eq!(
            install_question("0.1.0", false, true),
            format!("{fresh}\n\n이전에 설치한 원격(사용자별 설치)은 지우고, 코드와 등록된 기기는 그대로 옮깁니다.")
        );
        let update = install_question("0.2.0", true, false);
        assert!(update.starts_with("ONVIA를 새 버전(0.2.0)으로 업데이트할까요?"), "{update}");
        assert!(update.contains("다음에 로그인할 때 다시 열립니다"), "{update}");
    }

    #[test]
    fn location_question_text() {
        assert_eq!(
            location_question(Path::new(r"C:\Program Files\Remote")),
            "설치 위치: C:\\Program Files\\Remote\n\n이 위치에 설치할까요?\n\n[예] 이 위치에 설치\n[아니요] 다른 폴더 선택\n[취소] 설치 취소"
        );
    }

    #[test]
    fn uninstall_entry_uses_machine_uninstaller() {
        let l = MachineLayout::new(Path::new(r"C:\Program Files"), Path::new(r"C:\ProgramData"), Path::new(r"C:\Users\Public\Desktop"));
        let e = uninstall_entry(&l, "0.1.0", 2048);
        let get = |k: &str| e.strings.iter().find(|(n, _)| *n == k).map(|(_, v)| v.as_str());
        assert_eq!(get("UninstallString"), Some(r#""C:\Program Files\Remote\uninstall.exe" --uninstall"#));
        assert_eq!(get("InstallLocation"), Some(r"C:\Program Files\Remote"));
        assert_eq!(get("DisplayIcon"), Some(r"C:\Program Files\Remote\remote.exe"));
    }

    #[test]
    fn sas_policy_is_undone_only_when_the_installer_changed_it() {
        // Absent before: remember that, uninstall deletes it.
        assert_eq!(sas_marker(None, None), Some(SAS_ABSENT));
        assert_eq!(sas_undo(Some(SAS_ABSENT)), SasUndo::Delete);
        // Another value before: uninstall restores it.
        assert_eq!(sas_marker(Some(1), None), Some(1));
        assert_eq!(sas_undo(Some(1)), SasUndo::Restore(1));
        // Already 3 (an administrator's): nothing remembered, uninstall leaves it.
        assert_eq!(sas_marker(Some(3), None), None);
        assert_eq!(sas_undo(None), SasUndo::Leave);
        // Update: the first marker is kept.
        assert_eq!(sas_marker(Some(3), Some(SAS_ABSENT)), None);
        assert_eq!(sas_marker(Some(0), Some(1)), None);
    }

    #[test]
    fn per_user_locations() {
        let l = layout();
        assert_eq!(l.app_exe(), Path::new(r"C:\Users\Kim Lee\AppData\Local\Programs\Remote\remote.exe"));
        assert_eq!(l.data_dir, Path::new(r"C:\Users\Kim Lee\AppData\Roaming\Remote"));
        assert_eq!(
            l.start_menu_lnk,
            Path::new(r"C:\Users\Kim Lee\AppData\Roaming\Microsoft\Windows\Start Menu\Programs\ONVIA.lnk")
        );
        assert_eq!(l.desktop_lnk, Path::new(r"C:\Users\Kim Lee\OneDrive\바탕 화면\ONVIA.lnk"));
    }

    #[test]
    fn autostart_command_quotes_paths_with_spaces() {
        assert_eq!(
            autostart_command(&layout().app_exe()),
            r#""C:\Users\Kim Lee\AppData\Local\Programs\Remote\remote.exe" --autostart"#
        );
    }

    #[test]
    fn uninstall_entry_points_at_the_installed_uninstaller() {
        let m = MachineLayout::new(Path::new(r"D:\Apps"), Path::new(r"C:\ProgramData"), Path::new(r"C:\Users\Public\Desktop"));
        let e = uninstall_entry(&m, "0.1.0", 10 * 1024 * 1024);
        let get = |k: &str| e.strings.iter().find(|(n, _)| *n == k).map(|(_, v)| v.as_str());
        assert_eq!(get("DisplayName"), Some("ONVIA"));
        assert_eq!(
            get("UninstallString"),
            Some(r#""D:\Apps\Remote\uninstall.exe" --uninstall"#)
        );
        assert_eq!(
            get("QuietUninstallString"),
            Some(r#""D:\Apps\Remote\uninstall.exe" --uninstall --silent"#)
        );
        assert!(e.dwords.contains(&("EstimatedSize", 10 * 1024)));
    }
}
