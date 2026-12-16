//! Choosing and securing the install folder.
//!
//! The service runs `<dir>\remote.exe` as LocalSystem, so whoever can replace that
//! file (or rename a folder on its path and put another one there) owns the
//! computer. Program Files is safe by default; a folder elsewhere (e.g. `D:\Games`)
//! usually is not. So for any folder:
//!
//! - only a fixed local NTFS drive (no network, removable, USB/1394/SD, `subst`
//!   or FAT drives);
//! - the folder is `<picked>\Remote` unless the picked folder is itself named
//!   `Remote` (so files never land straight in e.g. `D:\`);
//! - no junction or link in place of the folder or any folder above it;
//! - every existing folder above it must be one standard users cannot rename,
//!   delete or re-permission (owner SYSTEM/Administrators/TrustedInstaller, no
//!   delete/re-permission rights for anyone else, nobody else may delete its
//!   children), else they could move ours away and put their own in its place;
//! - missing folders are created by us, already protected; an existing install
//!   folder (fresh install) must already be admin-only like the folders above
//!   and hold only our files, which are deleted so every exe is written new (our
//!   own previous install is an update and is re-locked instead);
//! - then owner = Administrators and a protected DACL ([`APP_DIR_SDDL`]), before
//!   any exe is copied.
use crate::paths::REG_NAME;
use std::io;
use std::path::{Component, Path, PathBuf, Prefix};

/// Install folder ACL: SYSTEM and Administrators full, Users read and execute;
/// protected (nothing inherited from the folder above).
pub const APP_DIR_SDDL: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU)";

/// The only files the installer puts in the install folder.
pub const OUR_FILES: [&str; 3] = ["remote.exe", "remote.exe.new", "uninstall.exe"];

/// `GetDriveTypeW` results we care about.
pub const DRIVE_FIXED: u32 = 3;
pub const DRIVE_REMOTE: u32 = 4;

pub const MSG_NOT_FIXED: &str = "이 위치에는 설치할 수 없습니다: 내 PC의 고정 드라이브를 선택하세요.";
pub const MSG_EXTERNAL: &str = "외장 드라이브에는 설치할 수 없습니다. 내 PC 안의 드라이브를 선택하세요.";

/// Whether a `STORAGE_BUS_TYPE` is a hot-plug bus (1394, USB, SD, MMC): such a
/// drive may report itself as fixed but can be unplugged and swapped. Unknown
/// (the query failed) counts as internal.
pub fn external_bus(bus: Option<u32>) -> bool {
    matches!(bus, Some(4 | 7 | 12 | 13))
}

/// Whether a drive letter's DOS device target (`QueryDosDeviceW("X:")`) is a
/// real disk volume; `subst` letters (`\??\C:\...`) and redirectors are not.
pub fn dos_target_ok(target: Option<&str>) -> bool {
    target.is_some_and(|t| t.starts_with(r"\Device\HarddiskVolume"))
}

/// Flags that end a `/D=` path that has spaces.
const FLAGS: [&str; 3] = ["--silent", "/S", "--uninstall"];

/// The install folder for a folder the user picked (or gave with `/D=`).
pub fn final_dir(picked: &Path) -> PathBuf {
    let named = picked
        .file_name()
        .is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case(app_folder()));
    if named {
        picked.components().collect()
    } else {
        picked.join(app_folder())
    }
}

/// `/D=<path>` (NSIS style): the last argument; the path may contain spaces, so
/// the following arguments are part of it too, up to a known flag.
pub fn dir_argument(args: &[String]) -> Option<PathBuf> {
    let i = args
        .iter()
        .position(|a| a.get(..3).is_some_and(|p| p.eq_ignore_ascii_case("/D=")))?;
    let first = args[i][3..].trim();
    if first.is_empty() {
        return None;
    }
    let mut path = first.to_string();
    for a in args[i + 1..].iter().take_while(|a| !FLAGS.iter().any(|f| f.eq_ignore_ascii_case(a))) {
        path.push(' ');
        path.push_str(a);
    }
    let path = path.trim().trim_matches('"').trim();
    (!path.is_empty()).then(|| PathBuf::from(path))
}

/// The folder of the exe in a service command line (`"<dir>\remote.exe" --service`).
pub fn image_path_dir(command: &str) -> Option<PathBuf> {
    let c = command.trim();
    let exe = match c.strip_prefix('"') {
        Some(rest) => &rest[..rest.find('"')?],
        None => c.split_whitespace().next()?,
    };
    let exe = Path::new(exe);
    if !exe.file_name()?.to_string_lossy().eq_ignore_ascii_case("remote.exe") {
        return None;
    }
    normalize(exe.parent()?).ok().map(|(_, dir)| dir)
}

/// Where the existing install is: the apps entry's `InstallLocation`, else (installs
/// from before it was read back) the service's exe folder, else `default`.
/// Returns whether any trace of an install was found.
pub fn existing_location(install_location: Option<String>, service_command: Option<String>, default: &Path) -> (PathBuf, bool) {
    let found = install_location.is_some() || service_command.is_some();
    let dir = install_location
        .and_then(|s| normalize(Path::new(s.trim())).ok().map(|(_, dir)| dir))
        .or_else(|| service_command.and_then(|c| image_path_dir(&c)))
        .unwrap_or_else(|| default.to_path_buf());
    (dir, found)
}

/// The drive root (`X:\`) and the folder rebuilt from plain components; refuses
/// relative paths, `..`, network (UNC) and device paths, and a drive root itself.
pub fn normalize(dir: &Path) -> Result<(PathBuf, PathBuf), String> {
    let not_full = || format!("설치 위치는 드라이브 문자로 시작하는 전체 경로여야 합니다.\n\n{}", dir.display());
    let mut comps = dir.components();
    let letter = match comps.next() {
        Some(Component::Prefix(p)) => match p.kind() {
            Prefix::Disk(l) | Prefix::VerbatimDisk(l) => l,
            _ => return Err(format!("{MSG_NOT_FIXED}\n\n{}", dir.display())),
        },
        _ => return Err(not_full()),
    };
    if comps.next() != Some(Component::RootDir) {
        return Err(not_full());
    }
    let root = PathBuf::from(format!("{}:\\", letter as char));
    let mut out = root.clone();
    for c in comps {
        match c {
            // '%' would be expanded by the cmd line that removes the folder
            // after uninstall.
            Component::Normal(n) if n.to_string_lossy().contains('%') => {
                return Err(format!("설치 위치에 % 문자는 쓸 수 없습니다.\n\n{}", dir.display()));
            }
            Component::Normal(n) => out.push(n),
            Component::CurDir => {}
            _ => return Err(not_full()),
        }
    }
    if out == root {
        return Err(format!("드라이브 바로 그 자리에는 설치할 수 없습니다.\n\n{}", dir.display()));
    }
    Ok((root, out))
}

/// What is at a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Node {
    Missing,
    Dir,
    /// A junction, symbolic link or other reparse point.
    Reparse,
    /// A file (or anything else that is not a folder).
    NotDir,
}

/// The system calls [`check`] and [`prepare`] make (real ones in
/// `sys::RealInstallFs`; tests fake them).
pub trait InstallFs {
    /// `GetDriveTypeW` of the drive root.
    fn drive_type(&mut self, root: &Path) -> u32;
    /// Whether the volume keeps ACLs (NTFS: `FILE_PERSISTENT_ACLS`).
    fn has_acls(&mut self, root: &Path) -> bool;
    /// `QueryDosDeviceW` of the drive letter (`X:`).
    fn dos_device(&mut self, root: &Path) -> Option<String>;
    /// `STORAGE_BUS_TYPE` of the drive's device (`None`: could not be read).
    fn bus_type(&mut self, root: &Path) -> Option<u32>;
    /// The drive root of the Windows folder (`C:\`).
    fn system_root(&mut self) -> Option<PathBuf>;
    fn node(&mut self, path: &Path) -> io::Result<Node>;
    /// Whether this existing folder is owned by one of [`TRUSTED_SIDS`] and only
    /// they can rename or delete it, change its permissions, or delete its
    /// children (`is_root`: a drive root, which cannot be renamed).
    fn admin_only(&mut self, dir: &Path, is_root: bool) -> io::Result<bool>;
    fn entries(&mut self, dir: &Path) -> io::Result<Vec<String>>;
    /// Creates the folder with owner Administrators and [`APP_DIR_SDDL`];
    /// `AlreadyExists` if anything is at the path.
    fn create(&mut self, dir: &Path) -> io::Result<()>;
    /// Owner = Administrators and the protected [`APP_DIR_SDDL`].
    fn lock(&mut self, dir: &Path) -> io::Result<()>;
    fn remove_file(&mut self, path: &Path) -> io::Result<()>;
}

/// What [`check`] found: the folders to create (top first), and whether the
/// install folder itself already exists.
#[derive(Debug, PartialEq, Eq)]
pub struct Plan {
    pub create: Vec<PathBuf>,
    pub exists: bool,
}

/// Whether a fresh install may go into `dir` (changes nothing).
pub fn check(fs: &mut impl InstallFs, dir: &Path) -> Result<Plan, String> {
    let (root, dir) = normalize(dir)?;
    if fs.drive_type(&root) != DRIVE_FIXED || !dos_target_ok(fs.dos_device(&root).as_deref()) {
        return Err(format!("{MSG_NOT_FIXED}\n\n{}", dir.display()));
    }
    // eMMC devices report SD/MMC and Windows To Go reports USB for the Windows
    // drive itself; that drive is as safe as Windows is, so it is never refused.
    let system = fs
        .system_root()
        .is_some_and(|s| s.to_string_lossy().eq_ignore_ascii_case(&root.to_string_lossy()));
    if !system && external_bus(fs.bus_type(&root)) {
        return Err(format!("{MSG_EXTERNAL}\n\n{}", dir.display()));
    }
    if !fs.has_acls(&root) {
        return Err(format!(
            "이 드라이브는 NTFS가 아니어서 폴더 권한을 지킬 수 없습니다. NTFS 드라이브를 선택하세요.\n\n{}",
            dir.display()
        ));
    }
    let mut chain: Vec<PathBuf> = dir.ancestors().map(Path::to_path_buf).collect();
    chain.reverse(); // drive root first
    let last = chain.len() - 1;
    for (i, p) in chain.iter().enumerate() {
        match fs.node(p).map_err(|e| io_msg(p, e))? {
            Node::Missing if i == 0 => return Err(format!("{MSG_NOT_FIXED}\n\n{}", dir.display())),
            Node::Missing => return Ok(Plan { create: chain[i..].to_vec(), exists: false }),
            Node::Reparse => return Err(reparse_msg(p)),
            Node::NotDir => {
                return Err(format!("폴더가 아닌 파일이 있어 설치할 수 없습니다.\n\n{}", p.display()));
            }
            Node::Dir if i < last => {
                if !fs.admin_only(p, i == 0).map_err(|e| io_msg(p, e))? {
                    return Err(unsafe_folder_msg(p));
                }
            }
            Node::Dir => {
                // Its current permissions count, not just its owner: a handle a
                // user opened before our lock keeps the rights it was granted.
                // (Our own install is an update and never gets here.)
                if !fs.admin_only(p, false).map_err(|e| io_msg(p, e))? {
                    return Err(existing_dir_msg(p));
                }
                foreign_check(fs, p)?;
                return Ok(Plan { create: vec![], exists: true });
            }
        }
    }
    unreachable!("the loop returns at the install folder")
}

/// Refuses a folder holding anything but [`OUR_FILES`].
fn foreign_check(fs: &mut impl InstallFs, dir: &Path) -> Result<Vec<String>, String> {
    let names = fs.entries(dir).map_err(|e| io_msg(dir, e))?;
    let foreign: Vec<&str> = names.iter().map(String::as_str).filter(|n| !is_ours(n)).collect();
    if !foreign.is_empty() {
        return Err(foreign_msg(dir, &foreign));
    }
    Ok(names)
}

/// Refusal for an existing install folder holding files that are not ours.
pub fn foreign_msg(dir: &Path, foreign: &[&str]) -> String {
    format!(
        "이미 있는 폴더에 다른 파일이 있어 설치할 수 없습니다: {}\n({})\n\n\
         이 폴더를 지운 뒤 다시 고르거나, 다른 위치를 고르세요.",
        dir.display(),
        foreign.join(", ")
    )
}

fn lock(fs: &mut impl InstallFs, dir: &Path) -> Result<(), String> {
    fs.lock(dir)
        .map_err(|e| format!("설치 폴더의 권한을 설정할 수 없습니다.\n\n{}\n{e}", dir.display()))
}

/// Refusal for an existing install folder that we may not adopt (made by a user,
/// or changeable without administrator rights). Picking the drive again would
/// lead to the same folder, so it says to delete it or pick another place.
pub fn existing_dir_msg(p: &Path) -> String {
    format!(
        "이미 있는 폴더라 그대로는 설치할 수 없습니다: {}\n\n이 폴더를 지운 뒤 다시 고르거나, 다른 위치를 고르세요.",
        p.display()
    )
}

/// Refusal for a folder above the install folder that can be changed without
/// administrator rights. Usually the user made it themselves, so it says why the
/// place is unsafe, not who made it.
pub fn unsafe_folder_msg(p: &Path) -> String {
    format!(
        "이 폴더는 관리자 권한 없이도 바꿀 수 있는 곳이라, 로그인 화면에서도 도는 ONVIA 서비스를 두기에 안전하지 않습니다.\n\n\
         드라이브(예: D:\\)를 고르면 D:\\Remote에 설치됩니다. 또는 Program Files 안을 고르세요.\n\n{}",
        p.display()
    )
}

fn reparse_msg(p: &Path) -> String {
    format!(
        "연결된 폴더(정션, 심볼릭 링크)에는 설치할 수 없습니다. 다른 위치를 선택하세요.\n\n{}",
        p.display()
    )
}

fn io_msg(p: &Path, e: io::Error) -> String {
    format!("설치 폴더를 확인할 수 없습니다.\n\n{}\n{e}", p.display())
}

/// Makes `dir` ready for the exe files (see the module docs). `fresh`: no install
/// there yet. An update only re-locks the folder it already uses (or, if that
/// folder is gone, prepares it like a fresh install).
pub fn prepare(fs: &mut impl InstallFs, dir: &Path, fresh: bool) -> Result<(), String> {
    let (_, dir) = normalize(dir)?;
    if !fresh {
        match fs.node(&dir).map_err(|e| io_msg(&dir, e))? {
            Node::Dir => return lock(fs, &dir),
            Node::Missing => {}
            Node::Reparse => return Err(reparse_msg(&dir)),
            Node::NotDir => return Err(format!("폴더가 아닌 파일이 있어 설치할 수 없습니다.\n\n{}", dir.display())),
        }
    }
    let plan = check(fs, &dir)?;
    for p in &plan.create {
        fs.create(p).map_err(|e| {
            if e.kind() == io::ErrorKind::AlreadyExists {
                format!("설치하는 동안 다른 프로그램이 폴더를 만들었습니다. 다시 시도하세요.\n\n{}", p.display())
            } else {
                format!("폴더를 만들 수 없습니다.\n\n{}\n{e}", p.display())
            }
        })?;
    }
    if plan.exists {
        lock(fs, &dir)?;
        // Checked again now that nobody else can add anything; our old files go,
        // so every exe is written new (inheriting the folder's protection).
        for name in foreign_check(fs, &dir)? {
            let p = dir.join(&name);
            fs.remove_file(&p)
                .map_err(|e| format!("이전 파일을 지울 수 없습니다.\n\n{}\n{e}", p.display()))?;
        }
    }
    Ok(())
}

/// Removes our files from `dir` (except `keep`, the running uninstaller) and then
/// the folder if that left it empty; never anything else.
pub fn remove_our_files(dir: &Path, keep: Option<&Path>) {
    for name in OUR_FILES {
        let p = dir.join(name);
        if keep.is_some_and(|k| same_path(k, &p)) {
            continue;
        }
        let _ = std::fs::remove_file(&p);
    }
    let _ = std::fs::remove_dir(dir); // only if empty
}

fn same_path(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy()),
    }
}

/// One allow/deny entry of a DACL, as read from the system.
#[derive(Debug, Clone)]
pub struct Ace {
    pub kind: u8,
    pub flags: u8,
    pub mask: u32,
    /// String SID (`S-1-5-18`)
    pub sid: String,
}

pub const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
pub const INHERIT_ONLY_ACE: u8 = 0x08;
pub const DELETE: u32 = 0x0001_0000;
pub const WRITE_DAC: u32 = 0x0004_0000;
pub const WRITE_OWNER: u32 = 0x0008_0000;
pub const GENERIC_ALL: u32 = 0x1000_0000;
pub const FILE_DELETE_CHILD: u32 = 0x40;

/// SIDs that may hold dangerous rights: SYSTEM, Administrators, TrustedInstaller.
pub const TRUSTED_SIDS: [&str; 3] = [
    "S-1-5-18",
    "S-1-5-32-544",
    "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464",
];

/// The rights on a folder above the install folder that let its holder replace
/// what is below it (`is_root`: a drive root cannot be renamed, so `DELETE` on it
/// does not matter).
pub fn dangerous_rights(is_root: bool) -> u32 {
    let replace_children = FILE_DELETE_CHILD | WRITE_DAC | WRITE_OWNER | GENERIC_ALL;
    if is_root {
        replace_children
    } else {
        replace_children | DELETE
    }
}

/// Whether any entry that applies to the folder itself (not inherit-only) allows
/// someone other than [`TRUSTED_SIDS`] any of `mask`. Allow entries of other kinds
/// (callback, object, compound) count as untrusted: we do not parse them.
pub fn grants_untrusted(dacl: Option<&[Ace]>, mask: u32) -> bool {
    let Some(aces) = dacl else {
        return true; // a NULL DACL allows everyone everything
    };
    aces.iter().any(|a| {
        if a.flags & INHERIT_ONLY_ACE != 0 {
            return false;
        }
        match a.kind {
            ACCESS_ALLOWED_ACE_TYPE => a.mask & mask != 0 && !TRUSTED_SIDS.contains(&a.sid.as_str()),
            // compound, object, callback, callback object allow entries
            4 | 5 | 9 | 11 => true,
            _ => false, // deny entries (and anything else) never grant
        }
    })
}

/// The name of the install folder in [`final_dir`].
fn app_folder() -> &'static str {
    REG_NAME
}

fn is_ours(name: &str) -> bool {
    OUR_FILES.iter().any(|f| f.eq_ignore_ascii_case(name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn sddl_is_pinned() {
        assert_eq!(APP_DIR_SDDL, "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU)");
        assert_eq!(OUR_FILES, ["remote.exe", "remote.exe.new", "uninstall.exe"]);
    }

    #[test]
    fn picked_folder_gets_a_remote_subfolder() {
        assert_eq!(final_dir(Path::new(r"D:\")), Path::new(r"D:\Remote"));
        assert_eq!(final_dir(Path::new(r"D:\원격테스트")), Path::new(r"D:\원격테스트\Remote"));
        assert_eq!(final_dir(Path::new(r"C:\Program Files")), Path::new(r"C:\Program Files\Remote"));
        // Already named Remote (any case): used as is.
        assert_eq!(final_dir(Path::new(r"D:\Apps\Remote")), Path::new(r"D:\Apps\Remote"));
        assert_eq!(final_dir(Path::new(r"D:\Apps\REMOTE")), Path::new(r"D:\Apps\REMOTE"));
        assert_eq!(final_dir(Path::new(r"D:\Apps\Remote\")), Path::new(r"D:\Apps\Remote"));
        // A name that only contains it is not it.
        assert_eq!(final_dir(Path::new(r"D:\Remote2")), Path::new(r"D:\Remote2\Remote"));
    }

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn silent_dir_argument() {
        assert_eq!(dir_argument(&args(&["--silent"])), None);
        assert_eq!(dir_argument(&args(&["/S", r"/D=D:\Apps"])), Some(PathBuf::from(r"D:\Apps")));
        // Unquoted spaces split it into several arguments: they are all the path.
        assert_eq!(
            dir_argument(&args(&["/S", r"/D=D:\My", "Apps\\원격"])),
            Some(PathBuf::from(r"D:\My Apps\원격"))
        );
        assert_eq!(dir_argument(&args(&[r#"/D="D:\My Apps""#])), Some(PathBuf::from(r"D:\My Apps")));
        assert_eq!(dir_argument(&args(&["/D=", "/S"])), None, "empty");
        // A known flag after it is not part of the path.
        assert_eq!(
            dir_argument(&args(&[r"/D=D:\My", "Apps", "/S"])),
            Some(PathBuf::from(r"D:\My Apps"))
        );
        assert_eq!(dir_argument(&args(&[r"/D=D:\Apps", "--SILENT"])), Some(PathBuf::from(r"D:\Apps")));
        assert_eq!(dir_argument(&args(&["/D="])), None);
        assert_eq!(dir_argument(&args(&["--uninstall"])), None);
    }

    #[test]
    fn service_command_folder() {
        assert_eq!(
            image_path_dir(r#""D:\Apps\Remote\remote.exe" --service"#),
            Some(PathBuf::from(r"D:\Apps\Remote"))
        );
        assert_eq!(image_path_dir(r"D:\Remote\remote.exe --service"), Some(PathBuf::from(r"D:\Remote")));
        assert_eq!(image_path_dir(r#""C:\Program Files\Remote\REMOTE.EXE""#), Some(PathBuf::from(r"C:\Program Files\Remote")));
        assert_eq!(image_path_dir(r#""C:\Other\other.exe" --service"#), None, "not our exe");
        assert_eq!(image_path_dir(r#"remote.exe --service"#), None, "relative");
        assert_eq!(image_path_dir(""), None);
    }

    #[test]
    fn existing_location_fallback_order() {
        let def = Path::new(r"C:\Program Files\Remote");
        let entry = Some(r"D:\Apps\Remote".to_string());
        let svc = Some(r#""E:\Old\Remote\remote.exe" --service"#.to_string());
        assert_eq!(existing_location(entry.clone(), svc.clone(), def), (PathBuf::from(r"D:\Apps\Remote"), true));
        // Installed before InstallLocation was read back (or it is empty/odd): the service.
        assert_eq!(existing_location(None, svc.clone(), def), (PathBuf::from(r"E:\Old\Remote"), true));
        assert_eq!(existing_location(Some(String::new()), svc.clone(), def), (PathBuf::from(r"E:\Old\Remote"), true));
        assert_eq!(existing_location(Some("relative".into()), svc, def), (PathBuf::from(r"E:\Old\Remote"), true));
        // Nothing: the default, not an install.
        assert_eq!(existing_location(None, None, def), (def.to_path_buf(), false));
        // A service whose command is not ours does not move the location.
        let other = Some(r#""C:\x\y.exe""#.to_string());
        assert_eq!(existing_location(None, other, def), (def.to_path_buf(), true));
    }

    #[test]
    fn normalize_accepts_only_local_drive_folders() {
        assert_eq!(
            normalize(Path::new(r"D:\Apps\Remote")).unwrap(),
            (PathBuf::from(r"D:\"), PathBuf::from(r"D:\Apps\Remote"))
        );
        assert_eq!(
            normalize(Path::new(r"\\?\D:\Apps\Remote")).unwrap(),
            (PathBuf::from(r"D:\"), PathBuf::from(r"D:\Apps\Remote"))
        );
        assert_eq!(normalize(Path::new(r"d:/a/./b")).unwrap().1, PathBuf::from(r"d:\a\b"));
        for bad in [
            r"\\server\share\Remote",
            r"\\?\UNC\server\share\Remote",
            r"\\.\pipe\x",
            r"Apps\Remote",
            r"D:Apps",
            r"D:\a\..\Remote",
            r"D:\",
            r"\Remote",
            r"D:\100%\Remote",
        ] {
            assert!(normalize(Path::new(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn dacl_decisions() {
        let ace = |kind: u8, flags: u8, mask: u32, sid: &str| Ace { kind, flags, mask, sid: sid.into() };
        const USERS: &str = "S-1-5-32-545";
        const AUTH: &str = "S-1-5-11";
        const FA: u32 = 0x1F01FF;
        const RX: u32 = 0x1200a9;
        // Program Files-like: full control only for trusted, read for the rest,
        // CREATOR OWNER full but inherit-only.
        let pf = vec![
            ace(0, 0, FA, TRUSTED_SIDS[2]),
            ace(0, 0, 0x1301bf, "S-1-5-18"),
            ace(0, 0, 0x1301bf, "S-1-5-32-544"),
            ace(0, 0, RX, USERS),
            ace(0, 0x0B, GENERIC_ALL, "S-1-3-0"),
            ace(0, 0, RX, "S-1-15-2-1"),
        ];
        assert!(!grants_untrusted(Some(&pf), dangerous_rights(false)));
        // A new NTFS drive root: Authenticated Users may create folders (0x4) and
        // modify sub folders (inherit-only): fine for the root.
        let root = vec![
            ace(0, 0x03, FA, "S-1-5-32-544"),
            ace(0, 0x03, FA, "S-1-5-18"),
            ace(0, 0x03, RX, USERS),
            ace(0, 0x0B, 0x1301bf, AUTH),
            ace(0, 0, 0x4, AUTH),
        ];
        assert!(!grants_untrusted(Some(&root), dangerous_rights(true)));
        // A folder made under that root inherits Modify (with DELETE) for
        // Authenticated Users: they could rename it.
        let made = vec![ace(0, 0x10, FA, "S-1-5-32-544"), ace(0, 0x10, 0x1301bf, AUTH)];
        assert!(grants_untrusted(Some(&made), dangerous_rights(false)));
        // ...but on a root, only FILE_DELETE_CHILD / permissions count.
        assert!(!grants_untrusted(Some(&[ace(0, 0, DELETE, AUTH)]), dangerous_rights(true)));
        assert!(grants_untrusted(Some(&[ace(0, 0, FILE_DELETE_CHILD, AUTH)]), dangerous_rights(true)));
        assert!(grants_untrusted(Some(&[ace(0, 0, WRITE_DAC, USERS)]), dangerous_rights(true)));
        assert!(grants_untrusted(Some(&[ace(0, 0, GENERIC_ALL, USERS)]), dangerous_rights(false)));
        // A user's own SID with full control.
        assert!(grants_untrusted(Some(&[ace(0, 0, FA, "S-1-5-21-1-2-3-1001")]), dangerous_rights(false)));
        // No DACL at all: everyone has full control.
        assert!(grants_untrusted(None, dangerous_rights(false)));
        // Deny entries never grant; unknown allow kinds count as untrusted.
        assert!(!grants_untrusted(Some(&[ace(1, 0, FA, USERS)]), dangerous_rights(false)));
        assert!(grants_untrusted(Some(&[ace(9, 0, FA, "S-1-5-18")]), dangerous_rights(false)));
    }

    #[test]
    fn existing_folder_must_be_empty_or_ours_on_disk() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("Remote");
        std::fs::create_dir(&dir).unwrap();
        let mut fs = DiskFs::default();
        assert_eq!(check(&mut fs, &dir).unwrap(), Plan { create: vec![], exists: true }, "empty");
        std::fs::write(dir.join("Remote.EXE"), b"x").unwrap();
        std::fs::write(dir.join("uninstall.exe"), b"x").unwrap();
        std::fs::write(dir.join("remote.exe.new"), b"x").unwrap();
        assert!(check(&mut fs, &dir).unwrap().exists, "only ours");
        std::fs::write(dir.join("save.dat"), b"x").unwrap();
        let e = check(&mut fs, &dir).unwrap_err();
        assert!(e.contains("다른 파일"), "{e}");
        std::fs::remove_file(dir.join("save.dat")).unwrap();
        std::fs::create_dir(dir.join("sub")).unwrap();
        assert!(check(&mut fs, &dir).is_err(), "a sub folder is not ours");
    }

    #[test]
    fn prepare_on_disk_deletes_our_old_files_and_keeps_going() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("Remote");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("remote.exe"), b"old").unwrap();
        std::fs::write(dir.join("remote.exe.new"), b"half").unwrap();
        let mut fs = DiskFs::default();
        prepare(&mut fs, &dir, true).unwrap();
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "written new, never over a file");
        assert_eq!(fs.locked, vec![dir.clone()]);
        // Missing folders are created (top first), the last one is the install folder.
        let deep = t.path().join(r"a\b\Remote");
        prepare(&mut fs, &deep, true).unwrap();
        assert!(deep.is_dir());
        assert_eq!(fs.created, vec![t.path().join("a"), t.path().join(r"a\b"), deep.clone()]);
    }

    #[test]
    fn junction_as_install_folder_is_refused_on_disk() {
        let t = tempfile::tempdir().unwrap();
        let target = t.path().join("elsewhere");
        std::fs::create_dir(&target).unwrap();
        let junction = t.path().join("Remote");
        let ok = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(&junction)
            .arg(&target)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        assert!(ok, "mklink /J failed");
        let mut fs = DiskFs::default();
        let e = check(&mut fs, &junction).unwrap_err();
        assert!(e.contains("연결"), "{e}");
        assert!(prepare(&mut fs, &junction, false).is_err(), "updates too");
        // ...and as a folder above it.
        assert!(check(&mut fs, &junction.join("Remote")).is_err());
        assert!(fs.locked.is_empty() && fs.created.is_empty());
    }

    #[test]
    fn remove_our_files_leaves_everything_else() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("Remote");
        std::fs::create_dir(&dir).unwrap();
        for f in OUR_FILES {
            std::fs::write(dir.join(f), b"x").unwrap();
        }
        std::fs::write(dir.join("mine.txt"), b"x").unwrap();
        remove_our_files(&dir, None);
        let left: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(left, ["mine.txt"]);
        assert!(t.path().exists());
        std::fs::remove_file(dir.join("mine.txt")).unwrap();
        // The running uninstaller stays (a helper deletes it after exit).
        std::fs::write(dir.join("uninstall.exe"), b"x").unwrap();
        std::fs::write(dir.join("remote.exe"), b"x").unwrap();
        remove_our_files(&dir, Some(&dir.join("uninstall.exe")));
        assert!(dir.join("uninstall.exe").exists() && !dir.join("remote.exe").exists());
        std::fs::remove_file(dir.join("uninstall.exe")).unwrap();
        remove_our_files(&dir, None);
        assert!(!dir.exists(), "empty: removed");
        assert!(t.path().exists(), "never the folder above");
    }

    /// The real file system for nodes, entries, creating and deleting; drive,
    /// owner and ACL answers are "safe" (temp folders are the user's own, which
    /// the real checks refuse: see `sys` tests).
    #[derive(Default)]
    struct DiskFs {
        created: Vec<PathBuf>,
        locked: Vec<PathBuf>,
    }

    impl InstallFs for DiskFs {
        fn drive_type(&mut self, _: &Path) -> u32 {
            DRIVE_FIXED
        }
        fn has_acls(&mut self, _: &Path) -> bool {
            true
        }
        fn dos_device(&mut self, _: &Path) -> Option<String> {
            Some(r"\Device\HarddiskVolume3".into())
        }
        fn bus_type(&mut self, _: &Path) -> Option<u32> {
            None
        }
        fn system_root(&mut self) -> Option<PathBuf> {
            None
        }
        fn node(&mut self, path: &Path) -> io::Result<Node> {
            use std::os::windows::fs::MetadataExt;
            Ok(match std::fs::symlink_metadata(path) {
                Err(_) => Node::Missing,
                Ok(m) if m.file_attributes() & 0x400 != 0 => Node::Reparse,
                Ok(m) if m.is_dir() => Node::Dir,
                Ok(_) => Node::NotDir,
            })
        }
        fn admin_only(&mut self, _: &Path, _: bool) -> io::Result<bool> {
            Ok(true)
        }
        fn entries(&mut self, dir: &Path) -> io::Result<Vec<String>> {
            std::fs::read_dir(dir)?
                .map(|e| e.map(|e| e.file_name().to_string_lossy().into_owned()))
                .collect()
        }
        fn create(&mut self, dir: &Path) -> io::Result<()> {
            std::fs::create_dir(dir)?;
            self.created.push(dir.to_path_buf());
            Ok(())
        }
        fn lock(&mut self, dir: &Path) -> io::Result<()> {
            self.locked.push(dir.to_path_buf());
            Ok(())
        }
        fn remove_file(&mut self, path: &Path) -> io::Result<()> {
            std::fs::remove_file(path)
        }
    }

    /// A fake world: path → (node, admin_only, entries).
    #[derive(Default)]
    struct Fake {
        drive: u32,
        acls: bool,
        nodes: HashMap<PathBuf, (Node, bool, Vec<String>)>,
        log: Vec<String>,
        /// `create` fails with AlreadyExists (someone was faster).
        squat: bool,
        dos: String,
        bus: Option<u32>,
        system: String,
    }

    impl Fake {
        fn new() -> Fake {
            let mut f = Fake {
                drive: DRIVE_FIXED,
                acls: true,
                dos: r"\Device\HarddiskVolume4".into(),
                bus: Some(17),
                system: r"C:\".into(),
                ..Default::default()
            };
            f.dir(r"D:\", true);
            f
        }
        fn dir(&mut self, p: &str, admin_only: bool) {
            self.nodes.insert(PathBuf::from(p), (Node::Dir, admin_only, vec![]));
        }
        fn get(&self, p: &Path) -> (Node, bool, Vec<String>) {
            self.nodes.get(p).cloned().unwrap_or((Node::Missing, false, vec![]))
        }
    }

    impl InstallFs for Fake {
        fn drive_type(&mut self, _: &Path) -> u32 {
            self.drive
        }
        fn has_acls(&mut self, _: &Path) -> bool {
            self.acls
        }
        fn dos_device(&mut self, _: &Path) -> Option<String> {
            Some(self.dos.clone())
        }
        fn bus_type(&mut self, _: &Path) -> Option<u32> {
            self.bus
        }
        fn system_root(&mut self) -> Option<PathBuf> {
            Some(PathBuf::from(&self.system))
        }
        fn node(&mut self, p: &Path) -> io::Result<Node> {
            Ok(self.get(p).0)
        }
        fn admin_only(&mut self, p: &Path, _: bool) -> io::Result<bool> {
            Ok(self.get(p).1)
        }
        fn entries(&mut self, p: &Path) -> io::Result<Vec<String>> {
            Ok(self.get(p).2)
        }
        fn create(&mut self, p: &Path) -> io::Result<()> {
            self.log.push(format!("create {}", p.display()));
            if self.squat {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            self.nodes.insert(p.to_path_buf(), (Node::Dir, true, vec![]));
            Ok(())
        }
        fn lock(&mut self, p: &Path) -> io::Result<()> {
            self.log.push(format!("lock {}", p.display()));
            Ok(())
        }
        fn remove_file(&mut self, p: &Path) -> io::Result<()> {
            self.log.push(format!("remove {}", p.display()));
            Ok(())
        }
    }

    #[test]
    fn network_removable_and_fat_drives_are_refused() {
        for drive in [DRIVE_REMOTE, 2 /* removable */, 5 /* cd */, 1 /* no root */] {
            let mut f = Fake { drive, ..Fake::new() };
            let e = check(&mut f, Path::new(r"D:\Remote")).unwrap_err();
            assert!(e.starts_with(MSG_NOT_FIXED), "{e}");
            assert!(prepare(&mut f, Path::new(r"D:\Remote"), true).is_err());
            assert!(f.log.is_empty(), "nothing changed: {:?}", f.log);
        }
        let mut f = Fake { acls: false, ..Fake::new() };
        assert!(check(&mut f, Path::new(r"D:\Remote")).unwrap_err().contains("NTFS"));
        let e = check(&mut Fake::new(), Path::new(r"\\server\share\Remote")).unwrap_err();
        assert!(e.starts_with(MSG_NOT_FIXED), "{e}");
    }

    #[test]
    fn folders_above_must_be_admin_only() {
        // D:\Games: made by a user (or inheriting "Modify" for users): refused.
        let mut f = Fake::new();
        f.dir(r"D:\Games", false);
        let e = check(&mut f, Path::new(r"D:\Games\Remote")).unwrap_err();
        assert!(e.contains(r"D:\Games"), "{e}");
        // Created by us (missing): fine, and created top first.
        let mut f = Fake::new();
        assert_eq!(
            check(&mut f, Path::new(r"D:\원격테스트\Remote")).unwrap(),
            Plan { create: vec![PathBuf::from(r"D:\원격테스트"), PathBuf::from(r"D:\원격테스트\Remote")], exists: false }
        );
        // A drive root that lets users delete its children: refused.
        let mut f = Fake::new();
        f.dir(r"D:\", false);
        assert!(check(&mut f, Path::new(r"D:\Remote")).is_err());
        // A junction above: refused.
        let mut f = Fake::new();
        f.nodes.insert(PathBuf::from(r"D:\Link"), (Node::Reparse, true, vec![]));
        assert!(check(&mut f, Path::new(r"D:\Link\Remote")).is_err());
        // A file in the way.
        let mut f = Fake::new();
        f.nodes.insert(PathBuf::from(r"D:\Remote"), (Node::NotDir, true, vec![]));
        assert!(check(&mut f, Path::new(r"D:\Remote")).is_err());
    }

    #[test]
    fn existing_admin_folder_that_users_may_modify_is_refused() {
        // Admin-owned D:\Remote inheriting the root's "Modify" for Authenticated
        // Users: a handle opened before our lock keeps DELETE, so the folder could
        // be renamed away after the copy and replaced. Never adopted.
        let mut f = Fake::new();
        f.dir(r"D:\Remote", false);
        assert_eq!(check(&mut f, Path::new(r"D:\Remote")).unwrap_err(), existing_dir_msg(Path::new(r"D:\Remote")));
        assert!(prepare(&mut f, Path::new(r"D:\Remote"), true).is_err());
        assert!(f.log.is_empty(), "{:?}", f.log);
        // Our own previous install (found via InstallLocation/ImagePath) is an
        // update: re-locked, not refused.
        prepare(&mut f, Path::new(r"D:\Remote"), false).unwrap();
        assert_eq!(f.log, [r"lock D:\Remote"]);
    }

    #[test]
    fn existing_dir_text_is_pinned() {
        assert_eq!(
            existing_dir_msg(Path::new(r"D:\Remote")),
            "이미 있는 폴더라 그대로는 설치할 수 없습니다: D:\\Remote\n\n이 폴더를 지운 뒤 다시 고르거나, 다른 위치를 고르세요."
        );
    }

    #[test]
    fn external_drives_are_refused() {
        // STORAGE_BUS_TYPE: 1394 = 4, USB = 7, SD = 12, MMC = 13.
        for bus in [4, 7, 12, 13] {
            assert!(external_bus(Some(bus)), "{bus}");
        }
        // SCSI, ATA, RAID, SAS, SATA, NVMe, Spaces, unknown / unreadable.
        for bus in [0, 1, 3, 8, 10, 11, 16, 17] {
            assert!(!external_bus(Some(bus)), "{bus}");
        }
        assert!(!external_bus(None));
        let mut f = Fake { bus: Some(7), ..Fake::new() };
        let e = check(&mut f, Path::new(r"D:\Remote")).unwrap_err();
        assert!(e.starts_with(MSG_EXTERNAL), "{e}");
    }

    #[test]
    fn the_windows_drive_is_never_refused_for_its_bus() {
        // eMMC laptops/tablets report SD/MMC, Windows To Go reports USB for C:;
        // the default Program Files location must still work there.
        for bus in [7, 12, 13] {
            let mut f = Fake { bus: Some(bus), system: r"d:\".into(), ..Fake::new() };
            assert!(check(&mut f, Path::new(r"D:\Remote")).is_ok(), "{bus} on the system drive");
            let mut f = Fake { bus: Some(bus), system: r"C:\".into(), ..Fake::new() };
            let e = check(&mut f, Path::new(r"D:\Remote")).unwrap_err();
            assert!(e.starts_with(MSG_EXTERNAL), "{bus} on another drive: {e}");
        }
    }

    #[test]
    fn foreign_files_text_is_pinned() {
        assert_eq!(
            foreign_msg(Path::new(r"D:\Remote"), &["save.dat", "sub"]),
            "이미 있는 폴더에 다른 파일이 있어 설치할 수 없습니다: D:\\Remote\n(save.dat, sub)\n\n\
             이 폴더를 지운 뒤 다시 고르거나, 다른 위치를 고르세요."
        );
    }

    #[test]
    fn subst_letters_are_refused() {
        assert!(dos_target_ok(Some(r"\Device\HarddiskVolume3")));
        assert!(!dos_target_ok(Some(r"\??\C:\Users\kim\stuff")), "subst");
        assert!(!dos_target_ok(Some(r"\Device\LanmanRedirector\;Z:0\server\share")));
        assert!(!dos_target_ok(Some(r"\Device\Mup\server")));
        assert!(!dos_target_ok(Some("")));
        assert!(!dos_target_ok(None));
        let mut f = Fake { dos: r"\??\C:\Users\kim".into(), ..Fake::new() };
        let e = check(&mut f, Path::new(r"D:\Remote")).unwrap_err();
        assert!(e.starts_with(MSG_NOT_FIXED), "{e}");
    }

    #[test]
    fn unsafe_folder_text_is_pinned() {
        assert_eq!(
            unsafe_folder_msg(Path::new(r"D:\Games")),
            "이 폴더는 관리자 권한 없이도 바꿀 수 있는 곳이라, 로그인 화면에서도 도는 ONVIA 서비스를 두기에 안전하지 않습니다.\n\n\
             드라이브(예: D:\\)를 고르면 D:\\Remote에 설치됩니다. 또는 Program Files 안을 고르세요.\n\nD:\\Games"
        );
        // A folder above that users can change gets the same text.
        let mut f = Fake::new();
        f.dir(r"D:\Games", false);
        assert_eq!(check(&mut f, Path::new(r"D:\Games\Remote")).unwrap_err(), unsafe_folder_msg(Path::new(r"D:\Games")));
    }

    #[test]
    fn existing_install_folder_made_by_a_user_is_refused() {
        // A standard user may create D:\Remote before the install and keep a handle
        // that survives our re-lock: never adopt it.
        let mut f = Fake::new();
        f.dir(r"D:\Remote", false);
        let e = check(&mut f, Path::new(r"D:\Remote")).unwrap_err();
        assert_eq!(e, existing_dir_msg(Path::new(r"D:\Remote")));
        assert!(prepare(&mut f, Path::new(r"D:\Remote"), true).is_err());
        assert!(f.log.is_empty(), "{:?}", f.log);
    }

    #[test]
    fn fresh_prepare_order() {
        // Existing admin folder with our old files: lock first, then delete them.
        let mut f = Fake::new();
        f.nodes.insert(PathBuf::from(r"D:\Remote"), (Node::Dir, true, vec!["remote.exe".into()]));
        prepare(&mut f, Path::new(r"D:\Remote"), true).unwrap();
        assert_eq!(f.log, [r"lock D:\Remote", r"remove D:\Remote\remote.exe"]);
        // Missing: created protected (no separate lock needed, but harmless).
        let mut f = Fake::new();
        prepare(&mut f, Path::new(r"D:\a\Remote"), true).unwrap();
        assert_eq!(f.log[..2], [r"create D:\a".to_string(), r"create D:\a\Remote".to_string()]);
        // Someone creates it between our check and our create: refused, not adopted.
        let mut f = Fake { squat: true, ..Fake::new() };
        let e = prepare(&mut f, Path::new(r"D:\Remote"), true).unwrap_err();
        assert!(e.contains("다시"), "{e}");
        assert!(!f.log.iter().any(|l| l.starts_with("lock")), "{:?}", f.log);
    }

    #[test]
    fn update_only_relocks_the_folder_in_use() {
        // The folder above is not checked again (it was when installed, or it is
        // Program Files); the folder is re-locked.
        let mut f = Fake::new();
        f.dir(r"D:\Games", false);
        f.nodes.insert(PathBuf::from(r"D:\Games\Remote"), (Node::Dir, true, vec!["remote.exe".into(), "x.log".into()]));
        prepare(&mut f, Path::new(r"D:\Games\Remote"), false).unwrap();
        assert_eq!(f.log, [r"lock D:\Games\Remote"]);
        // Gone: prepared like a fresh install (and so checked).
        let mut f = Fake::new();
        f.dir(r"D:\Games", false);
        assert!(prepare(&mut f, Path::new(r"D:\Games\Remote"), false).is_err());
        let mut f = Fake::new();
        prepare(&mut f, Path::new(r"D:\Remote"), false).unwrap();
        assert_eq!(f.log[0], r"create D:\Remote");
    }

    #[test]
    fn app_folder_name() {
        assert_eq!(app_folder(), "Remote");
        assert!(is_ours("UNINSTALL.EXE") && !is_ours("remote.exe.old"));
    }
}
