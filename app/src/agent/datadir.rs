//! Machine data folder of the agent: `%ProgramData%\Remote\` (identity.json,
//! trusted.json, agent.log), owned by Administrators and readable only by
//! SYSTEM and Administrators.
//!
//! Standard users may create folders in `%ProgramData%` and own them. A folder
//! that was there before the agent (owner not SYSTEM/Administrators, or a
//! junction/link) is never trusted: its files could plant a trusted device. It is
//! moved aside and a fresh folder is made.
use std::io;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::{LocalFree, HLOCAL};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, GetNamedSecurityInfoW,
    SetNamedSecurityInfoW, SDDL_REVISION_1, SE_FILE_OBJECT,
};
use windows::Win32::Security::{
    CreateWellKnownSid, EqualSid, GetSecurityDescriptorDacl, WinBuiltinAdministratorsSid,
    WinLocalSystemSid, ACL, DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION,
    PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, WELL_KNOWN_SID_TYPE,
};

/// SYSTEM and Administrators full control (inherited by files), nobody else,
/// inheritance from `%ProgramData%` cut.
pub const DATA_SDDL: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";

const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
/// Large enough for any SID (SECURITY_MAX_SID_SIZE = 68).
const MAX_SID: usize = 68;

/// `(REMOTE_DATA_DIR, true)` if set (development override), else
/// `(%ProgramData%\Remote, false)`.
pub fn machine_data_dir() -> (PathBuf, bool) {
    if let Some(d) = std::env::var_os("REMOTE_DATA_DIR").filter(|d| !d.is_empty()) {
        return (PathBuf::from(d), true);
    }
    let base = std::env::var_os("ProgramData")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
    (base.join("Remote"), false)
}

/// Makes `dir` safe to load: an existing folder with an untrusted owner (or a
/// reparse point) is renamed aside (returned, for the log); then the folder is
/// created if needed and given owner = Administrators plus the protected
/// [`DATA_SDDL`] DACL. Only for the real machine folder, never for a
/// `REMOTE_DATA_DIR` override.
pub fn secure_dir(dir: &Path) -> io::Result<Option<PathBuf>> {
    let mut moved = None;
    if let Ok(meta) = std::fs::symlink_metadata(dir) {
        let reparse = meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0;
        if reparse || !meta.is_dir() || !dir_owner_trusted(dir)? {
            moved = Some(move_aside(dir)?);
        }
    }
    std::fs::create_dir_all(dir)?;
    set_owner_and_dacl(dir)?;
    Ok(moved)
}

/// Renames `dir` to `<name>.untrusted-<unix seconds>` next to it.
pub fn move_aside(dir: &Path) -> io::Result<PathBuf> {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut name = dir.file_name().unwrap_or_default().to_owned();
    name.push(format!(".untrusted-{secs}"));
    let to = dir.with_file_name(name);
    std::fs::rename(dir, &to)?;
    Ok(to)
}

fn well_known(kind: WELL_KNOWN_SID_TYPE) -> io::Result<[u8; MAX_SID]> {
    let mut buf = [0u8; MAX_SID];
    let mut size = MAX_SID as u32;
    unsafe {
        CreateWellKnownSid(kind, None, Some(PSID(buf.as_mut_ptr().cast())), &mut size)
            .map_err(io::Error::other)?;
    }
    Ok(buf)
}

/// Only LocalSystem and BUILTIN\Administrators may own the machine folder.
///
/// # Safety
/// `owner` must point to a valid SID.
pub unsafe fn owner_trusted(owner: PSID) -> bool {
    [WinLocalSystemSid, WinBuiltinAdministratorsSid]
        .into_iter()
        .any(|kind| match well_known(kind) {
            Ok(mut sid) => unsafe { EqualSid(owner, PSID(sid.as_mut_ptr().cast())).is_ok() },
            Err(_) => false,
        })
}

/// Reads `dir`'s owner and checks it with [`owner_trusted`].
pub fn dir_owner_trusted(dir: &Path) -> io::Result<bool> {
    let path = HSTRING::from(dir.as_os_str());
    let mut owner = PSID::default();
    let mut sd = PSECURITY_DESCRIPTOR::default();
    unsafe {
        let err = GetNamedSecurityInfoW(
            PCWSTR(path.as_ptr()),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            None,
            None,
            &mut sd,
        );
        if err.is_err() {
            return Err(io::Error::from_raw_os_error(err.0 as i32));
        }
        let ok = !owner.0.is_null() && owner_trusted(owner);
        let _ = LocalFree(Some(HLOCAL(sd.0)));
        Ok(ok)
    }
}

/// Owner = Administrators and the protected DACL, in one call (children inherit).
fn set_owner_and_dacl(dir: &Path) -> io::Result<()> {
    let mut admins = well_known(WinBuiltinAdministratorsSid)?;
    let sddl = HSTRING::from(DATA_SDDL);
    let mut sd = PSECURITY_DESCRIPTOR::default();
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(&sddl, SDDL_REVISION_1, &mut sd, None)
            .map_err(io::Error::other)?;
        let r = apply(dir, sd, PSID(admins.as_mut_ptr().cast()));
        let _ = LocalFree(Some(HLOCAL(sd.0)));
        r
    }
}

unsafe fn apply(dir: &Path, sd: PSECURITY_DESCRIPTOR, owner: PSID) -> io::Result<()> {
    let mut present = false.into();
    let mut defaulted = false.into();
    let mut dacl: *mut ACL = std::ptr::null_mut();
    GetSecurityDescriptorDacl(sd, &mut present, &mut dacl, &mut defaulted)
        .map_err(io::Error::other)?;
    let path = HSTRING::from(dir.as_os_str());
    let err = SetNamedSecurityInfoW(
        PCWSTR(path.as_ptr()),
        SE_FILE_OBJECT,
        OWNER_SECURITY_INFORMATION
            | DACL_SECURITY_INFORMATION
            | PROTECTED_DACL_SECURITY_INFORMATION,
        Some(owner),
        None,
        Some(dacl),
        None,
    );
    if err.is_err() {
        return Err(io::Error::from_raw_os_error(err.0 as i32));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Security::WinWorldSid;

    #[test]
    fn data_dir_override_skips_acl() {
        let saved = std::env::var_os("REMOTE_DATA_DIR");
        std::env::set_var("REMOTE_DATA_DIR", r"D:\rt\agent");
        assert_eq!(machine_data_dir(), (PathBuf::from(r"D:\rt\agent"), true));
        std::env::remove_var("REMOTE_DATA_DIR");
        let (dir, overridden) = machine_data_dir();
        assert!(!overridden);
        assert!(
            dir.ends_with(Path::new("ProgramData").join("Remote")),
            "{dir:?}"
        );
        if let Some(v) = saved {
            std::env::set_var("REMOTE_DATA_DIR", v);
        }
    }

    #[test]
    fn sddl_is_system_and_admins_only() {
        assert_eq!(DATA_SDDL, "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)");
        assert!(!DATA_SDDL.contains(";BU)"));
    }

    #[test]
    fn only_system_and_administrators_are_trusted_owners() {
        let mut sys = well_known(WinLocalSystemSid).unwrap();
        let mut admins = well_known(WinBuiltinAdministratorsSid).unwrap();
        let mut everyone = well_known(WinWorldSid).unwrap();
        unsafe {
            assert!(owner_trusted(PSID(sys.as_mut_ptr().cast())));
            assert!(owner_trusted(PSID(admins.as_mut_ptr().cast())));
            assert!(!owner_trusted(PSID(everyone.as_mut_ptr().cast())));
        }
    }

    #[test]
    fn folder_made_by_a_user_is_untrusted_and_moves_aside() {
        // The test runs unelevated: a folder it creates is owned by the user.
        let parent = tempfile::tempdir().unwrap();
        let dir = parent.path().join("Remote");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("trusted.json"), b"[]").unwrap();
        assert!(!dir_owner_trusted(&dir).unwrap());
        let to = move_aside(&dir).unwrap();
        assert!(!dir.exists());
        assert!(to.join("trusted.json").exists());
        let name = to.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("Remote.untrusted-"), "{name}");
        assert!(
            name["Remote.untrusted-".len()..].parse::<u64>().is_ok(),
            "{name}"
        );
    }
}
