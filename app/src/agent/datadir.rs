//! Machine data folder of the agent: `%ProgramData%\Remote\` (identity.json,
//! trusted.json, agent.log), readable only by SYSTEM and Administrators.
use std::io;
use std::path::{Path, PathBuf};
use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::{LocalFree, HLOCAL};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SetNamedSecurityInfoW, SDDL_REVISION_1,
    SE_FILE_OBJECT,
};
use windows::Win32::Security::{
    GetSecurityDescriptorDacl, ACL, DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
    PSECURITY_DESCRIPTOR,
};

/// SYSTEM and Administrators full control (inherited by files), nobody else,
/// inheritance from `%ProgramData%` cut.
pub const DATA_SDDL: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";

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

/// Creates `dir` and replaces its DACL with [`DATA_SDDL`] (children inherit it).
/// Only for the real machine folder, never for a `REMOTE_DATA_DIR` override.
pub fn secure_dir(dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let sddl = HSTRING::from(DATA_SDDL);
    let mut sd = PSECURITY_DESCRIPTOR::default();
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(&sddl, SDDL_REVISION_1, &mut sd, None)
            .map_err(io::Error::other)?;
        let r = apply_dacl(dir, sd);
        let _ = LocalFree(Some(HLOCAL(sd.0)));
        r
    }
}

unsafe fn apply_dacl(dir: &Path, sd: PSECURITY_DESCRIPTOR) -> io::Result<()> {
    let mut present = false.into();
    let mut defaulted = false.into();
    let mut dacl: *mut ACL = std::ptr::null_mut();
    GetSecurityDescriptorDacl(sd, &mut present, &mut dacl, &mut defaulted)
        .map_err(io::Error::other)?;
    let path = HSTRING::from(dir.as_os_str());
    let err = SetNamedSecurityInfoW(
        PCWSTR(path.as_ptr()),
        SE_FILE_OBJECT,
        DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
        None,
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

    #[test]
    fn data_dir_override_skips_acl() {
        let saved = std::env::var_os("REMOTE_DATA_DIR");
        std::env::set_var("REMOTE_DATA_DIR", r"D:\rt\agent");
        assert_eq!(machine_data_dir(), (PathBuf::from(r"D:\rt\agent"), true));
        std::env::remove_var("REMOTE_DATA_DIR");
        let (dir, overridden) = machine_data_dir();
        assert!(!overridden);
        assert!(dir.ends_with(Path::new("ProgramData").join("Remote")), "{dir:?}");
        if let Some(v) = saved {
            std::env::set_var("REMOTE_DATA_DIR", v);
        }
    }

    #[test]
    fn sddl_is_system_and_admins_only() {
        assert_eq!(DATA_SDDL, "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)");
        assert!(!DATA_SDDL.contains(";BU)"));
    }
}
