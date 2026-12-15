//! Where things go, and the exact strings written to the registry (pure, tested).
use std::path::{Path, PathBuf};

pub const APP_NAME: &str = "원격";
/// Value name under `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`, and key
/// name under `...\Uninstall`.
pub const REG_NAME: &str = "Remote";

pub struct Layout {
    /// `%LOCALAPPDATA%\Programs\Remote`
    pub dir: PathBuf,
    /// `%APPDATA%\Remote` (the app's data: identity, peers, log)
    pub data_dir: PathBuf,
    pub start_menu_lnk: PathBuf,
    pub desktop_lnk: PathBuf,
}

impl Layout {
    pub fn current_user() -> Result<Layout, String> {
        let env = |k: &str| {
            std::env::var_os(k)
                .map(PathBuf::from)
                .ok_or_else(|| format!("환경 변수 {k}가 없습니다"))
        };
        let desktop = crate::sys::desktop_dir().or_else(|_| env("USERPROFILE").map(|p| p.join("Desktop")))?;
        Ok(Layout::new(&env("LOCALAPPDATA")?, &env("APPDATA")?, &desktop))
    }

    pub fn new(local_app_data: &Path, app_data: &Path, desktop: &Path) -> Layout {
        let lnk = format!("{APP_NAME}.lnk");
        Layout {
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

    pub fn uninstaller(&self) -> PathBuf {
        self.dir.join("uninstall.exe")
    }
}

/// The sign-in command: quoted path (it may contain spaces) plus `--autostart`.
pub fn autostart_command(exe: &Path) -> String {
    format!("\"{}\" --autostart", exe.display())
}

/// Values of the Settings → Apps entry.
pub struct UninstallEntry {
    pub strings: Vec<(&'static str, String)>,
    pub dwords: Vec<(&'static str, u32)>,
}

pub fn uninstall_entry(l: &Layout, version: &str, exe_bytes: u64) -> UninstallEntry {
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

    fn layout() -> Layout {
        Layout::new(
            Path::new(r"C:\Users\Kim Lee\AppData\Local"),
            Path::new(r"C:\Users\Kim Lee\AppData\Roaming"),
            Path::new(r"C:\Users\Kim Lee\OneDrive\바탕 화면"),
        )
    }

    #[test]
    fn per_user_locations() {
        let l = layout();
        assert_eq!(l.app_exe(), Path::new(r"C:\Users\Kim Lee\AppData\Local\Programs\Remote\remote.exe"));
        assert_eq!(l.uninstaller(), Path::new(r"C:\Users\Kim Lee\AppData\Local\Programs\Remote\uninstall.exe"));
        assert_eq!(l.data_dir, Path::new(r"C:\Users\Kim Lee\AppData\Roaming\Remote"));
        assert_eq!(
            l.start_menu_lnk,
            Path::new(r"C:\Users\Kim Lee\AppData\Roaming\Microsoft\Windows\Start Menu\Programs\원격.lnk")
        );
        assert_eq!(l.desktop_lnk, Path::new(r"C:\Users\Kim Lee\OneDrive\바탕 화면\원격.lnk"));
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
        let e = uninstall_entry(&layout(), "0.1.0", 10 * 1024 * 1024);
        let get = |k: &str| e.strings.iter().find(|(n, _)| *n == k).map(|(_, v)| v.as_str());
        assert_eq!(get("DisplayName"), Some("원격"));
        assert_eq!(
            get("UninstallString"),
            Some(r#""C:\Users\Kim Lee\AppData\Local\Programs\Remote\uninstall.exe" --uninstall"#)
        );
        assert_eq!(
            get("QuietUninstallString"),
            Some(r#""C:\Users\Kim Lee\AppData\Local\Programs\Remote\uninstall.exe" --uninstall --silent"#)
        );
        assert!(e.dwords.contains(&("EstimatedSize", 10 * 1024)));
    }
}
