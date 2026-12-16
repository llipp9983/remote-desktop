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
/// existing machine store. Copied files inherit its protected DACL; `reown`
/// (`sys::own_by_admins`) then makes Administrators their owner, since only
/// SYSTEM/Administrators-owned entries pass the next `secure_dir`. A file that
/// cannot be re-owned is deleted again (error).
pub fn copy_host_data(
    user_data: &Path,
    machine_data: &Path,
    reown: &mut impl FnMut(&Path) -> io::Result<()>,
) -> io::Result<Migrated> {
    let identity = user_data.join("identity.json");
    if machine_data.join("identity.json").exists() || !identity.is_file() {
        return Ok(Migrated::Nothing);
    }
    let mut copied = vec!["identity.json"];
    // trusted.json first, identity.json last: identity.json marks the store as
    // present, so an interrupted copy is retried next time.
    let trusted = user_data.join("trusted.json");
    if trusted.is_file() {
        let to = machine_data.join("trusted.json");
        std::fs::copy(&trusted, &to)?;
        reown_or_remove(&to, reown)?;
        copied.push("trusted.json");
    }
    let tmp = machine_data.join("identity.json.tmp");
    std::fs::copy(&identity, &tmp)?;
    let to = machine_data.join("identity.json");
    std::fs::rename(&tmp, &to)?;
    reown_or_remove(&to, reown)?;
    Ok(Migrated::Copied(copied))
}

fn reown_or_remove(path: &Path, reown: &mut impl FnMut(&Path) -> io::Result<()>) -> io::Result<()> {
    reown(path).inspect_err(|_| {
        let _ = std::fs::remove_file(path);
    })
}

/// Appends `text` to `setup.log` in the machine data folder and re-owns it (see
/// [`copy_host_data`]); best effort: a log that cannot be re-owned is deleted, so
/// it never makes the store look planted.
pub fn append_setup_log(data_dir: &Path, text: &str, reown: &mut impl FnMut(&Path) -> io::Result<()>) {
    use std::io::Write;
    let path = data_dir.join("setup.log");
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = f.write_all(text.as_bytes());
    }
    if path.exists() {
        let _ = reown_or_remove(&path, reown);
    }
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
    for old in u.old_lnks() {
        let _ = std::fs::remove_file(old); // the phase-1 install was "원격"
    }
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

    fn no_reown(_: &Path) -> io::Result<()> {
        Ok(())
    }

    /// Records the files handed to the re-own step.
    #[derive(Default)]
    struct Reowned(Vec<String>);

    impl Reowned {
        fn f(&mut self) -> impl FnMut(&Path) -> io::Result<()> + '_ {
            |p: &Path| {
                assert!(p.exists(), "re-owned after it was written: {}", p.display());
                self.0.push(p.file_name().unwrap().to_string_lossy().into_owned());
                Ok(())
            }
        }
    }

    fn entries(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn every_file_the_installer_writes_into_the_data_folder_is_reowned() {
        // The elevated installer's files may get the admin's own SID as owner
        // (owner policy, UAC off); `children_trusted` accepts only
        // SYSTEM/Administrators, so each one must be re-owned to Administrators
        // or the next update would move the live store aside.
        let (u, m) = (tempdir().unwrap(), tempdir().unwrap());
        write(u.path().join("identity.json"), "I").unwrap();
        write(u.path().join("trusted.json"), "T").unwrap();
        let mut r = Reowned::default();
        copy_host_data(u.path(), m.path(), &mut r.f()).unwrap();
        append_setup_log(m.path(), "[1] setup\n", &mut r.f());
        append_setup_log(m.path(), "[2] setup\n", &mut r.f());
        assert_eq!(read(m.path().join("setup.log")).unwrap(), "[1] setup\n[2] setup\n");
        let mut got = r.0.clone();
        got.sort();
        got.dedup();
        assert_eq!(got, entries(m.path()), "re-owned = everything in the folder");
        assert_eq!(r.0.iter().filter(|n| *n == "setup.log").count(), 2, "after each append");
    }

    #[test]
    fn a_file_that_cannot_be_reowned_is_not_left_behind() {
        let (u, m) = (tempdir().unwrap(), tempdir().unwrap());
        write(u.path().join("identity.json"), "I").unwrap();
        write(u.path().join("trusted.json"), "T").unwrap();
        let mut fail = |_: &Path| -> io::Result<()> { Err(io::ErrorKind::PermissionDenied.into()) };
        assert!(copy_host_data(u.path(), m.path(), &mut fail).is_err());
        append_setup_log(m.path(), "x\n", &mut fail);
        assert!(entries(m.path()).is_empty(), "{:?}", entries(m.path()));
    }

    #[test]
    fn copies_identity_and_trusted_when_machine_store_is_empty() {
        let (u, m) = (tempdir().unwrap(), tempdir().unwrap());
        write(u.path().join("identity.json"), "I").unwrap();
        write(u.path().join("trusted.json"), "T").unwrap();
        write(u.path().join("peers.json"), "P").unwrap();
        assert_eq!(
            copy_host_data(u.path(), m.path(), &mut no_reown).unwrap(),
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
        assert_eq!(copy_host_data(u.path(), m.path(), &mut no_reown).unwrap(), Migrated::Nothing);
        assert_eq!(read(m.path().join("identity.json")).unwrap(), "MACHINE");
        assert!(!m.path().join("trusted.json").exists());
    }

    #[test]
    fn nothing_to_copy_without_user_identity() {
        let (u, m) = (tempdir().unwrap(), tempdir().unwrap());
        // Empty user folder.
        assert_eq!(copy_host_data(u.path(), m.path(), &mut no_reown).unwrap(), Migrated::Nothing);
        // Missing user folder, but a stray trusted.json elsewhere does not count.
        let missing = u.path().join("no-such-folder");
        assert_eq!(copy_host_data(&missing, m.path(), &mut no_reown).unwrap(), Migrated::Nothing);
        write(u.path().join("trusted.json"), "T").unwrap();
        assert_eq!(copy_host_data(u.path(), m.path(), &mut no_reown).unwrap(), Migrated::Nothing);
        assert_eq!(std::fs::read_dir(m.path()).unwrap().count(), 0);
    }

    #[test]
    fn identity_without_trusted_copies_identity_only() {
        let (u, m) = (tempdir().unwrap(), tempdir().unwrap());
        write(u.path().join("identity.json"), "I").unwrap();
        assert_eq!(
            copy_host_data(u.path(), m.path(), &mut no_reown).unwrap(),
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
