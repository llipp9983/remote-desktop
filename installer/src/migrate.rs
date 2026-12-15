//! Moving from the phase-1 per-user install to the machine-wide one.
use crate::paths::{UserLayout, REG_NAME};
use std::io;
use std::path::Path;

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const UNINSTALL_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall";

#[derive(Debug, PartialEq, Eq)]
pub enum Migrated {
    Nothing,
    Copied(Vec<&'static str>),
}

/// Copies the host side of the user's phase-1 data (`identity.json`: the code;
/// `trusted.json`: the registered viewers) into the machine store, so the code and
/// registered devices survive the move. Never overwrites an existing machine
/// identity. `peers.json` and logs stay in the user folder (the viewer side).
///
/// `machine_data` must already exist and be secured (`sys::secure_dir`): a folder
/// a user created there beforehand is moved aside first, so it never counts as an
/// existing machine store. Copied files inherit its protected DACL.
pub fn copy_host_data(user_data: &Path, machine_data: &Path) -> io::Result<Migrated> {
    let identity = user_data.join("identity.json");
    if machine_data.join("identity.json").exists() || !identity.is_file() {
        return Ok(Migrated::Nothing);
    }
    let mut copied = vec!["identity.json"];
    // trusted.json first, identity.json last: identity.json marks the store as
    // present, so an interrupted copy is retried next time.
    let trusted = user_data.join("trusted.json");
    if trusted.is_file() {
        std::fs::copy(&trusted, machine_data.join("trusted.json"))?;
        copied.push("trusted.json");
    }
    let tmp = machine_data.join("identity.json.tmp");
    std::fs::copy(&identity, &tmp)?;
    std::fs::rename(&tmp, machine_data.join("identity.json"))?;
    Ok(Migrated::Copied(copied))
}

/// Whether the phase-1 per-user install is on this account.
pub fn per_user_install_present(u: &UserLayout) -> bool {
    u.app_exe().exists()
}

/// Removes the phase-1 per-user install of this account (best effort): ends it,
/// deletes its sign-in entry, Settings → Apps entry, shortcuts and folder.
/// `%APPDATA%\Remote` stays (the viewer side keeps using it).
pub fn remove_per_user_install(u: &UserLayout) {
    crate::sys::close_running(&u.app_exe());
    if let Ok(k) = windows_registry::CURRENT_USER.create(RUN_KEY) {
        let _ = k.remove_value(REG_NAME);
    }
    if let Ok(k) = windows_registry::CURRENT_USER.create(UNINSTALL_KEY) {
        let _ = k.remove_tree(REG_NAME);
    }
    let _ = std::fs::remove_file(&u.start_menu_lnk);
    let _ = std::fs::remove_file(&u.desktop_lnk);
    // The exe may stay locked for a moment after its process ended.
    for _ in 0..10 {
        if std::fs::remove_dir_all(&u.dir).is_ok() || !u.dir.exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{read_to_string as read, write};
    use tempfile::tempdir;

    #[test]
    fn copies_identity_and_trusted_when_machine_store_is_empty() {
        let (u, m) = (tempdir().unwrap(), tempdir().unwrap());
        write(u.path().join("identity.json"), "I").unwrap();
        write(u.path().join("trusted.json"), "T").unwrap();
        write(u.path().join("peers.json"), "P").unwrap();
        assert_eq!(
            copy_host_data(u.path(), m.path()).unwrap(),
            Migrated::Copied(vec!["identity.json", "trusted.json"])
        );
        assert_eq!(read(m.path().join("identity.json")).unwrap(), "I");
        assert_eq!(read(m.path().join("trusted.json")).unwrap(), "T");
        assert!(!m.path().join("peers.json").exists());
    }

    #[test]
    fn never_overwrites_existing_machine_identity() {
        let (u, m) = (tempdir().unwrap(), tempdir().unwrap());
        write(u.path().join("identity.json"), "USER").unwrap();
        write(u.path().join("trusted.json"), "USER").unwrap();
        write(m.path().join("identity.json"), "MACHINE").unwrap();
        assert_eq!(copy_host_data(u.path(), m.path()).unwrap(), Migrated::Nothing);
        assert_eq!(read(m.path().join("identity.json")).unwrap(), "MACHINE");
        assert!(!m.path().join("trusted.json").exists());
    }

    #[test]
    fn nothing_to_copy_without_user_identity() {
        let (u, m) = (tempdir().unwrap(), tempdir().unwrap());
        // Empty user folder.
        assert_eq!(copy_host_data(u.path(), m.path()).unwrap(), Migrated::Nothing);
        // Missing user folder, but a stray trusted.json elsewhere does not count.
        let missing = u.path().join("no-such-folder");
        assert_eq!(copy_host_data(&missing, m.path()).unwrap(), Migrated::Nothing);
        write(u.path().join("trusted.json"), "T").unwrap();
        assert_eq!(copy_host_data(u.path(), m.path()).unwrap(), Migrated::Nothing);
        assert_eq!(std::fs::read_dir(m.path()).unwrap().count(), 0);
    }

    #[test]
    fn identity_without_trusted_copies_identity_only() {
        let (u, m) = (tempdir().unwrap(), tempdir().unwrap());
        write(u.path().join("identity.json"), "I").unwrap();
        assert_eq!(
            copy_host_data(u.path(), m.path()).unwrap(),
            Migrated::Copied(vec!["identity.json"])
        );
        assert!(!m.path().join("trusted.json").exists());
    }

    #[test]
    fn user_layout_is_not_found_when_absent() {
        let root = tempdir().unwrap();
        let u = UserLayout::new(root.path(), root.path(), root.path());
        assert!(!per_user_install_present(&u));
        std::fs::create_dir_all(&u.dir).unwrap();
        write(u.app_exe(), "exe").unwrap();
        assert!(per_user_install_present(&u));
    }
}
