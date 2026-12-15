//! Machine data folder of the agent: `%ProgramData%\Remote\` (identity.json,
//! trusted.json, settings.json, agent.log, service.log), owned by Administrators
//! and readable only by SYSTEM and Administrators.
//!
//! Standard users may create folders in `%ProgramData%` and own them, and write
//! into a folder that still carries `%ProgramData%`'s inherited ACL. Anything
//! there that SYSTEM/Administrators did not make (a user-owned folder, a
//! junction/link, a user-owned file inside) could plant a trusted device, so the
//! folder is moved aside and a fresh one is made. Same logic as the installer's
//! `sys::secure_with` (separate workspace; keep the two in step).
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
    PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES,
    WELL_KNOWN_SID_TYPE,
};
use windows::Win32::Storage::FileSystem::CreateDirectoryW;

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

/// What is at the machine data folder's path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirState {
    Missing,
    /// A real folder (not a reparse point) owned by SYSTEM or Administrators.
    Trusted,
    /// Anything else: a user-owned folder, a junction or link, a file.
    Untrusted,
}

/// The steps [`secure_with`] takes (real ones in [`RealDir`]; tests fake them).
pub trait DirOps {
    fn inspect(&mut self, dir: &Path) -> io::Result<DirState>;
    fn move_aside(&mut self, dir: &Path) -> io::Result<PathBuf>;
    /// Creates the folder already protected; `AlreadyExists` if anything is there.
    fn create(&mut self, dir: &Path) -> io::Result<()>;
    /// Owner = Administrators and the protected DACL.
    fn lock(&mut self, dir: &Path) -> io::Result<()>;
    /// Whether every entry in the folder is owned by SYSTEM/Administrators and is
    /// not a reparse point. Top level only: the store keeps no subfolders, and a
    /// subfolder a user made is itself a user-owned entry.
    fn children_trusted(&mut self, dir: &Path) -> io::Result<bool>;
}

pub const SECURE_ATTEMPTS: usize = 3;

/// Makes `dir` a folder that only SYSTEM and Administrators could have written:
///
/// - anything untrusted at the path is moved aside;
/// - a missing (or just moved) folder must be created by us, protected from the
///   start: if someone else creates it first (`AlreadyExists`), the check starts
///   over;
/// - a trusted existing folder is locked first (no more writes by users), then
///   its entries are checked: any not owned by SYSTEM/Administrators (planted
///   while the folder was still writable) and the whole folder is moved aside.
///
/// Gives up after [`SECURE_ATTEMPTS`]. Returns where untrusted folders went.
pub fn secure_with(ops: &mut impl DirOps, dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut moved = Vec::new();
    for _ in 0..SECURE_ATTEMPTS {
        let state = ops.inspect(dir)?;
        if state == DirState::Untrusted {
            moved.push(ops.move_aside(dir)?);
        }
        if state != DirState::Trusted {
            match ops.create(dir) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        ops.lock(dir)?;
        if ops.children_trusted(dir)? {
            return Ok(moved);
        }
        moved.push(ops.move_aside(dir)?);
    }
    Err(io::Error::other(format!(
        "the folder was changed by someone else {SECURE_ATTEMPTS} times in a row"
    )))
}

/// Makes the machine data folder safe to load (see [`secure_with`]). Only for the
/// real machine folder, never for a `REMOTE_DATA_DIR` override. Returns where
/// untrusted folders went (for the log, which may be opened only after this
/// returned `Ok`).
pub fn secure_dir(dir: &Path) -> io::Result<Vec<PathBuf>> {
    secure_with(&mut RealDir, dir)
}

pub struct RealDir;

impl DirOps for RealDir {
    fn inspect(&mut self, dir: &Path) -> io::Result<DirState> {
        let Ok(meta) = std::fs::symlink_metadata(dir) else {
            return Ok(DirState::Missing);
        };
        let reparse = meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0;
        Ok(if !reparse && meta.is_dir() && path_owner_trusted(dir)? {
            DirState::Trusted
        } else {
            DirState::Untrusted
        })
    }

    fn move_aside(&mut self, dir: &Path) -> io::Result<PathBuf> {
        move_aside(dir)
    }

    fn create(&mut self, dir: &Path) -> io::Result<()> {
        create_protected(dir)
    }

    fn lock(&mut self, dir: &Path) -> io::Result<()> {
        set_owner_and_dacl(dir)
    }

    fn children_trusted(&mut self, dir: &Path) -> io::Result<bool> {
        for entry in std::fs::read_dir(dir)? {
            let path = entry?.path();
            let meta = std::fs::symlink_metadata(&path)?;
            if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
                || !path_owner_trusted(&path)?
            {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// Renames `dir` to `<name>.untrusted-<unix seconds>` next to it (with a counter
/// when that name is taken, e.g. several moves in one second).
pub fn move_aside(dir: &Path) -> io::Result<PathBuf> {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut name = dir.file_name().unwrap_or_default().to_owned();
    name.push(format!(".untrusted-{secs}"));
    let mut to = dir.with_file_name(&name);
    let mut n = 1;
    while std::fs::symlink_metadata(&to).is_ok() {
        to = dir.with_file_name(format!("{}-{n}", name.to_string_lossy()));
        n += 1;
    }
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

/// Reads the owner of `path` (folder or file) and checks it with [`owner_trusted`].
pub fn path_owner_trusted(path: &Path) -> io::Result<bool> {
    let path = HSTRING::from(path.as_os_str());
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

/// Security descriptor from SDDL, freed on drop.
struct Sd(PSECURITY_DESCRIPTOR);

impl Sd {
    fn parse(sddl: &str) -> io::Result<Sd> {
        let mut sd = PSECURITY_DESCRIPTOR::default();
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                &HSTRING::from(sddl),
                SDDL_REVISION_1,
                &mut sd,
                None,
            )
            .map_err(io::Error::other)?;
        }
        Ok(Sd(sd))
    }
}

impl Drop for Sd {
    fn drop(&mut self) {
        unsafe {
            let _ = LocalFree(Some(HLOCAL(self.0 .0)));
        }
    }
}

/// Creates `dir` with owner Administrators and the protected DACL from the start,
/// so there is no moment where users may write into it. Fails with
/// `AlreadyExists` if anything is already at the path.
fn create_protected(dir: &Path) -> io::Result<()> {
    let sd = Sd::parse(&format!("O:BA{DATA_SDDL}"))?;
    let sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0 .0,
        bInheritHandle: false.into(),
    };
    unsafe { CreateDirectoryW(&HSTRING::from(dir.as_os_str()), Some(&sa)) }.map_err(win32_io)
}

/// A Win32 error as an `io::Error` with the right kind (e.g. `AlreadyExists`).
fn win32_io(e: windows::core::Error) -> io::Error {
    let hr = e.code().0 as u32;
    if hr & 0xFFFF_0000 == 0x8007_0000 {
        io::Error::from_raw_os_error((hr & 0xFFFF) as i32)
    } else {
        io::Error::other(e)
    }
}

/// Owner = Administrators and the protected DACL, in one call (children inherit).
fn set_owner_and_dacl(dir: &Path) -> io::Result<()> {
    let mut admins = well_known(WinBuiltinAdministratorsSid)?;
    let sd = Sd::parse(DATA_SDDL)?;
    let mut present = false.into();
    let mut defaulted = false.into();
    let mut dacl: *mut ACL = std::ptr::null_mut();
    unsafe {
        GetSecurityDescriptorDacl(sd.0, &mut present, &mut dacl, &mut defaulted)
            .map_err(io::Error::other)?;
        let path = HSTRING::from(dir.as_os_str());
        let err = SetNamedSecurityInfoW(
            PCWSTR(path.as_ptr()),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION
                | DACL_SECURITY_INFORMATION
                | PROTECTED_DACL_SECURITY_INFORMATION,
            Some(PSID(admins.as_mut_ptr().cast())),
            None,
            Some(dacl),
            None,
        );
        if err.is_err() {
            return Err(io::Error::from_raw_os_error(err.0 as i32));
        }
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
        assert!(!path_owner_trusted(&dir).unwrap());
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

    #[test]
    fn user_owned_files_in_a_folder_are_untrusted_children() {
        // Unelevated: files the test writes are owned by the user, like files a
        // standard user planted while the folder was still writable.
        let parent = tempfile::tempdir().unwrap();
        let dir = parent.path().join("Remote");
        std::fs::create_dir(&dir).unwrap();
        assert!(RealDir.children_trusted(&dir).unwrap(), "an empty folder is fine");
        std::fs::write(dir.join("trusted.json"), b"[]").unwrap();
        assert_eq!(RealDir.inspect(&dir).unwrap(), DirState::Untrusted);
        assert!(!RealDir.children_trusted(&dir).unwrap());
        // Several moves in the same second get their own names.
        let a = RealDir.move_aside(&dir).unwrap();
        std::fs::create_dir(&dir).unwrap();
        let b = RealDir.move_aside(&dir).unwrap();
        assert_ne!(a, b);
        assert!(a.join("trusted.json").exists() && b.exists());
    }

    #[test]
    fn a_file_or_junction_in_place_of_the_folder_is_untrusted() {
        let parent = tempfile::tempdir().unwrap();
        let file = parent.path().join("RemoteFile");
        std::fs::write(&file, b"x").unwrap();
        assert_eq!(RealDir.inspect(&file).unwrap(), DirState::Untrusted);
        let target = parent.path().join("elsewhere");
        std::fs::create_dir(&target).unwrap();
        let junction = parent.path().join("RemoteJunction");
        let ok = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(&junction)
            .arg(&target)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        assert!(ok, "mklink /J failed");
        assert_eq!(RealDir.inspect(&junction).unwrap(), DirState::Untrusted);
        RealDir.move_aside(&junction).unwrap();
        assert!(!junction.exists());
        assert!(target.exists(), "the junction's target is left alone");
        assert_eq!(
            RealDir.inspect(&parent.path().join("Missing")).unwrap(),
            DirState::Missing
        );
    }

    #[test]
    fn create_fails_with_already_exists() {
        // CreateDirectoryW with `O:BA` needs elevation to set that owner, so only
        // the "something is there" case is testable unelevated.
        let parent = tempfile::tempdir().unwrap();
        let err = RealDir.create(parent.path()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{err}");
    }

    #[test]
    fn data_sddl_parses_with_owner() {
        Sd::parse(&format!("O:BA{DATA_SDDL}")).unwrap();
    }

    /// What is at the path in the fake world.
    #[derive(Clone, Copy, PartialEq, Debug)]
    enum Node {
        None,
        User,
        Admin { children_ok: bool },
    }

    /// A fake file system with an attacker who creates a user folder right after
    /// each of the agent's moves or checks, `races` times.
    struct Fake {
        node: Node,
        races: usize,
        log: Vec<&'static str>,
    }

    impl Fake {
        fn race(&mut self) {
            if self.races > 0 && self.node == Node::None {
                self.races -= 1;
                self.node = Node::User;
            }
        }
    }

    impl DirOps for Fake {
        fn inspect(&mut self, _: &Path) -> io::Result<DirState> {
            self.log.push("inspect");
            let state = match self.node {
                Node::None => DirState::Missing,
                Node::User => DirState::Untrusted,
                Node::Admin { .. } => DirState::Trusted,
            };
            self.race(); // the gap after "nothing there"
            Ok(state)
        }
        fn move_aside(&mut self, _: &Path) -> io::Result<PathBuf> {
            self.log.push("move");
            self.node = Node::None;
            self.race(); // the gap after the move
            Ok(PathBuf::from(format!("aside{}", self.log.len())))
        }
        fn create(&mut self, _: &Path) -> io::Result<()> {
            self.log.push("create");
            if self.node != Node::None {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            self.node = Node::Admin { children_ok: true };
            Ok(())
        }
        fn lock(&mut self, _: &Path) -> io::Result<()> {
            self.log.push("lock");
            assert!(
                matches!(self.node, Node::Admin { .. }),
                "never locks (re-owns) a user's folder"
            );
            Ok(())
        }
        fn children_trusted(&mut self, _: &Path) -> io::Result<bool> {
            self.log.push("children");
            Ok(matches!(self.node, Node::Admin { children_ok: true }))
        }
    }

    fn run(node: Node, races: usize) -> (io::Result<Vec<PathBuf>>, Fake) {
        let mut f = Fake {
            node,
            races,
            log: vec![],
        };
        let r = secure_with(&mut f, Path::new(r"C:\ProgramData\Remote"));
        (r, f)
    }

    #[test]
    fn missing_folder_is_created_protected() {
        let (r, f) = run(Node::None, 0);
        assert!(r.unwrap().is_empty());
        assert_eq!(f.log, ["inspect", "create", "lock", "children"]);
    }

    #[test]
    fn trusted_folder_is_locked_then_checked() {
        let (r, f) = run(Node::Admin { children_ok: true }, 0);
        assert!(r.unwrap().is_empty());
        assert_eq!(f.log, ["inspect", "lock", "children"]);
    }

    #[test]
    fn trusted_folder_with_planted_files_is_replaced() {
        let (r, f) = run(Node::Admin { children_ok: false }, 0);
        assert_eq!(r.unwrap().len(), 1);
        assert_eq!(
            f.log,
            ["inspect", "lock", "children", "move", "inspect", "create", "lock", "children"]
        );
        assert_eq!(f.node, Node::Admin { children_ok: true });
    }

    #[test]
    fn user_folder_is_moved_and_replaced() {
        let (r, f) = run(Node::User, 0);
        assert_eq!(r.unwrap().len(), 1);
        assert_eq!(f.log, ["inspect", "move", "create", "lock", "children"]);
    }

    #[test]
    fn attacker_winning_the_gap_is_retried() {
        // Folder missing, attacker creates one before our CreateDirectory.
        let (r, f) = run(Node::None, 1);
        assert_eq!(r.unwrap().len(), 1);
        assert_eq!(f.node, Node::Admin { children_ok: true });
        // Squatted folder, attacker recreates it right after the move, twice.
        let (r, f) = run(Node::User, 2);
        assert!(r.unwrap().len() >= 2);
        assert_eq!(f.node, Node::Admin { children_ok: true });
    }

    #[test]
    fn gives_up_when_the_attacker_keeps_winning() {
        let (r, f) = run(Node::User, 100);
        assert!(r.is_err());
        assert_eq!(
            f.log.iter().filter(|s| **s == "inspect").count(),
            SECURE_ATTEMPTS
        );
        assert!(!f.log.contains(&"lock"));
    }
}
