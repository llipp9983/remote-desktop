//! Windows calls: dialogs, processes, registry (HKLM), shortcuts, folder ACLs.
use crate::installdir::{self, Ace, InstallFs, Node, APP_DIR_SDDL, TRUSTED_SIDS};
use crate::paths::{sas_marker, sas_undo, SasUndo, UninstallEntry, APP_NAME, DATA_SDDL, REG_NAME, SAS_BEFORE, SAS_WANT};
use std::io;
use std::os::windows::fs::MetadataExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use windows::core::{Interface, GUID, HSTRING, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, LocalFree, HANDLE, HLOCAL, MAX_PATH};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetNamedSecurityInfoW,
    SetNamedSecurityInfoW, SDDL_REVISION_1, SE_FILE_OBJECT,
};
use windows::Win32::Security::{
    CreateWellKnownSid, EqualSid, GetAce, GetLengthSid, ACCESS_ALLOWED_ACE, ACE_HEADER, GetSecurityDescriptorDacl, GetTokenInformation, TokenUser,
    TOKEN_QUERY, TOKEN_USER, WinBuiltinAdministratorsSid, WinLocalSystemSid, ACL,
    DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
    PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES, WELL_KNOWN_SID_TYPE,
};
use windows::Win32::Storage::FileSystem::{
    CreateDirectoryW, CreateFileW, GetDriveTypeW, GetVolumeInformationW, QueryDosDeviceW, FILE_FLAGS_AND_ATTRIBUTES,
    FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::Ioctl::{
    PropertyStandardQuery, StorageDeviceProperty, IOCTL_STORAGE_QUERY_PROPERTY, STORAGE_DEVICE_DESCRIPTOR,
    STORAGE_PROPERTY_QUERY,
};
use windows::Win32::System::IO::DeviceIoControl;
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, IPersistFile, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, QueryFullProcessImageNameW, TerminateProcess, WaitForSingleObject,
    PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
};
use windows::Win32::UI::Shell::{
    FileOpenDialog, IFileOpenDialog, IShellItem, IShellLinkW, SHCreateItemFromParsingName, SHGetKnownFolderPath,
    ShellLink, FOLDERID_Desktop, FOS_FORCEFILESYSTEM, FOS_NOCHANGEDIR, FOS_PATHMUSTEXIST, FOS_PICKFOLDERS,
    KF_FLAG_DEFAULT, SIGDN_FILESYSPATH,
};
use windows::Win32::UI::WindowsAndMessaging::{
    MessageBoxW, IDNO, IDYES, MB_DEFBUTTON2, MB_ICONERROR, MB_ICONINFORMATION, MB_ICONQUESTION, MB_OK,
    MB_YESNO, MB_YESNOCANCEL, MESSAGEBOX_STYLE,
};

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const UNINSTALL_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall";
const POLICY_KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System";
const SAS_VALUE: &str = "SoftwareSASGeneration";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn message(text: &str, style: MESSAGEBOX_STYLE) -> bool {
    let caption = format!("{APP_NAME} 설치");
    unsafe { MessageBoxW(None, &HSTRING::from(text), &HSTRING::from(caption), style) == IDYES }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Yes,
    No,
    Cancel,
}

/// Yes/No/Cancel, Yes is the default button.
pub fn ask3(text: &str) -> Answer {
    let caption = format!("{APP_NAME} 설치");
    let r = unsafe { MessageBoxW(None, &HSTRING::from(text), &HSTRING::from(caption), MB_YESNOCANCEL | MB_ICONQUESTION) };
    match r {
        IDYES => Answer::Yes,
        IDNO => Answer::No,
        _ => Answer::Cancel,
    }
}

/// The folder picker (`IFileOpenDialog`, folders only), opened at `start`.
/// `Ok(None)`: the user cancelled.
pub fn pick_folder(start: &Path) -> Result<Option<PathBuf>, String> {
    const CANCELLED: u32 = 0x8007_04C7; // HRESULT_FROM_WIN32(ERROR_CANCELLED)
    let fail = |e: windows::core::Error| format!("폴더 선택 창을 열 수 없습니다: {e}");
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let dialog: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).map_err(fail)?;
        let options = dialog.GetOptions().map_err(fail)?;
        dialog
            .SetOptions(options | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST | FOS_NOCHANGEDIR)
            .map_err(fail)?;
        let _ = dialog.SetTitle(&HSTRING::from("ONVIA를 설치할 폴더 선택"));
        let _ = dialog.SetOkButtonLabel(&HSTRING::from("이 폴더에 설치"));
        if let Ok(folder) = SHCreateItemFromParsingName::<_, _, IShellItem>(&HSTRING::from(start.as_os_str()), None) {
            let _ = dialog.SetFolder(&folder);
        }
        match dialog.Show(None) {
            Ok(()) => {}
            Err(e) if e.code().0 as u32 == CANCELLED => return Ok(None),
            Err(e) => return Err(fail(e)),
        }
        let item = dialog.GetResult().map_err(fail)?;
        let name = item.GetDisplayName(SIGDN_FILESYSPATH).map_err(fail)?;
        let path = name.to_string().map_err(|e| e.to_string());
        CoTaskMemFree(Some(name.0 as *const _));
        path.map(|p| Some(PathBuf::from(p)))
    }
}

/// Yes/No, Yes is the default button.
pub fn ask(text: &str) -> bool {
    message(text, MB_YESNO | MB_ICONQUESTION)
}

/// Yes/No, No is the default button (for destructive choices).
pub fn ask_no_default(text: &str) -> bool {
    message(text, MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2)
}

pub fn info(text: &str) {
    message(text, MB_OK | MB_ICONINFORMATION);
}

pub fn error(text: &str, silent: bool) {
    if !silent {
        message(text, MB_OK | MB_ICONERROR);
    }
}

/// The user's real desktop folder (it may be redirected, e.g. to OneDrive).
pub fn desktop_dir() -> Result<PathBuf, String> {
    known_folder(&FOLDERID_Desktop)
}

pub fn known_folder(id: &GUID) -> Result<PathBuf, String> {
    unsafe {
        let p = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).map_err(|e| e.to_string())?;
        let s = p.to_string().map_err(|e| e.to_string());
        CoTaskMemFree(Some(p.0 as *const _));
        s.map(PathBuf::from)
    }
}

/// The user SID of a process's token (`None` if it cannot be read, e.g. SYSTEM
/// processes opened with limited rights).
unsafe fn process_user(process: HANDLE) -> Option<Vec<u8>> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(process, TOKEN_QUERY, &mut token).ok()?;
        // u64s: aligned for the TOKEN_USER (pointer) read below.
        let mut buf = [0u64; 64];
        let mut len = 0u32;
        let size = std::mem::size_of_val(&buf) as u32;
        let r = GetTokenInformation(token, TokenUser, Some(buf.as_mut_ptr().cast()), size, &mut len);
        let _ = CloseHandle(token);
        r.ok()?;
        let user = &*(buf.as_ptr() as *const TOKEN_USER);
        let sid = user.User.Sid;
        let n = GetLengthSid(sid) as usize;
        Some(std::slice::from_raw_parts(sid.0 as *const u8, n).to_vec())
    }
}

/// Ends every process running `exe` in every session (compared by full path, so a
/// copy elsewhere, e.g. a development build, is left alone), the agent included.
/// Returns how many of them were this user's, in this session (the UI, to start
/// again): processes of other users or of SYSTEM do not count.
pub fn close_running(exe: &Path) -> usize {
    let want = exe.to_string_lossy().to_lowercase();
    let mut mine = u32::MAX;
    let me = unsafe {
        let _ = ProcessIdToSessionId(std::process::id(), &mut mine);
        process_user(GetCurrentProcess())
    };
    let mut ended = 0;
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return 0;
        };
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut ok = Process32FirstW(snap, &mut entry).is_ok();
        while ok {
            let name = String::from_utf16_lossy(&entry.szExeFile);
            if name.trim_end_matches('\0').eq_ignore_ascii_case("remote.exe") {
                if let Ok(h) = OpenProcess(
                    PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE | PROCESS_SYNCHRONIZE,
                    false,
                    entry.th32ProcessID,
                ) {
                    let mut buf = [0u16; MAX_PATH as usize * 2];
                    let mut len = buf.len() as u32;
                    let mut session = u32::MAX - 1;
                    let _ = ProcessIdToSessionId(entry.th32ProcessID, &mut session);
                    let ours = session == mine && me.is_some() && process_user(h) == me;
                    if QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, windows::core::PWSTR(buf.as_mut_ptr()), &mut len).is_ok()
                        && String::from_utf16_lossy(&buf[..len as usize]).to_lowercase() == want
                        && TerminateProcess(h, 0).is_ok()
                    {
                        WaitForSingleObject(h, 5000);
                        if ours {
                            ended += 1;
                        }
                    }
                    let _ = CloseHandle(h);
                }
            }
            ok = Process32NextW(snap, &mut entry).is_ok();
        }
        let _ = CloseHandle(snap);
    }
    ended
}

pub fn set_autostart(command: &str) -> windows_registry::Result<()> {
    windows_registry::LOCAL_MACHINE
        .create(RUN_KEY)?
        .set_string(REG_NAME, command)
}

pub fn remove_autostart() {
    if let Ok(k) = windows_registry::LOCAL_MACHINE.create(RUN_KEY) {
        let _ = k.remove_value(REG_NAME);
    }
}

pub fn register_uninstall(e: &UninstallEntry) -> windows_registry::Result<()> {
    let k = windows_registry::LOCAL_MACHINE.create(format!(r"{UNINSTALL_KEY}\{REG_NAME}"))?;
    for (name, value) in &e.strings {
        k.set_string(*name, value)?;
    }
    for (name, value) in &e.dwords {
        k.set_u32(*name, *value)?;
    }
    Ok(())
}

/// `InstallLocation` of our Settings → Apps entry (where the install is).
pub fn install_location() -> Option<String> {
    windows_registry::LOCAL_MACHINE
        .open(format!(r"{UNINSTALL_KEY}\{REG_NAME}"))
        .and_then(|k| k.get_string("InstallLocation"))
        .ok()
}

pub fn unregister_uninstall() {
    if let Ok(k) = windows_registry::LOCAL_MACHINE.create(UNINSTALL_KEY) {
        let _ = k.remove_tree(REG_NAME);
    }
}

/// Creates (or replaces) a `.lnk` at `lnk` that starts `target` in `workdir`.
pub fn shortcut(lnk: &Path, target: &Path, workdir: &Path) -> std::io::Result<()> {
    if let Some(parent) = lnk.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let io = |e: windows::core::Error| std::io::Error::other(e.to_string());
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).map_err(io)?;
        link.SetPath(&HSTRING::from(target.as_os_str())).map_err(io)?;
        link.SetWorkingDirectory(&HSTRING::from(workdir.as_os_str())).map_err(io)?;
        link.SetIconLocation(&HSTRING::from(target.as_os_str()), 0).map_err(io)?;
        link.SetDescription(&HSTRING::from("원격 데스크톱")).map_err(io)?;
        let file: IPersistFile = link.cast().map_err(io)?;
        file.Save(PCWSTR(HSTRING::from(lnk.as_os_str()).as_ptr()), true).map_err(io)?;
    }
    Ok(())
}

/// Sets `SoftwareSASGeneration` = 3 (services may send Ctrl+Alt+Del), remembering
/// in our Uninstall key what was there before, the first time it changes it.
pub fn set_sas_policy() -> windows_registry::Result<()> {
    let policy = windows_registry::LOCAL_MACHINE.create(POLICY_KEY)?;
    let ours = windows_registry::LOCAL_MACHINE.create(format!(r"{UNINSTALL_KEY}\{REG_NAME}"))?;
    if let Some(before) = sas_marker(policy.get_u32(SAS_VALUE).ok(), ours.get_u32(SAS_BEFORE).ok()) {
        ours.set_u32(SAS_BEFORE, before)?;
    }
    policy.set_u32(SAS_VALUE, SAS_WANT)
}

/// Undoes [`set_sas_policy`]: deletes the value or puts the old one back, and
/// leaves it alone if the installer did not change it. Call before
/// [`unregister_uninstall`] (which deletes the marker).
pub fn remove_sas_policy() {
    let marker = windows_registry::LOCAL_MACHINE
        .open(format!(r"{UNINSTALL_KEY}\{REG_NAME}"))
        .and_then(|k| k.get_u32(SAS_BEFORE))
        .ok();
    let Ok(policy) = windows_registry::LOCAL_MACHINE.create(POLICY_KEY) else {
        return;
    };
    match sas_undo(marker) {
        SasUndo::Leave => {}
        SasUndo::Delete => {
            let _ = policy.remove_value(SAS_VALUE);
        }
        SasUndo::Restore(v) => {
            let _ = policy.set_u32(SAS_VALUE, v);
        }
    }
}

const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
/// Large enough for any SID (SECURITY_MAX_SID_SIZE = 68).
const MAX_SID: usize = 68;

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
    /// not a reparse point.
    fn children_trusted(&mut self, dir: &Path) -> io::Result<bool>;
}

pub const SECURE_ATTEMPTS: usize = 3;

/// Makes `dir` a folder that only SYSTEM and Administrators could have written:
///
/// - anything untrusted at the path is moved aside;
/// - a missing (or just moved) folder must be created by us: if someone else
///   creates it first (`AlreadyExists`), the check starts over;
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
        "폴더가 {SECURE_ATTEMPTS}번 연속으로 다른 사용자에 의해 바뀌었습니다"
    )))
}

/// Makes the machine data folder safe before anything is copied into it (see
/// [`secure_with`]; mirrors the agent's `datadir::secure_dir`, stricter): a
/// folder that a standard user made there beforehand never counts as an existing
/// machine store. Returns where untrusted folders went.
pub fn secure_dir(dir: &Path) -> Result<Vec<PathBuf>, String> {
    secure_with(&mut RealDir, dir)
        .map_err(|e| format!("데이터 폴더를 안전하게 만들 수 없습니다.\n\n{}\n{e}", dir.display()))
}

pub struct RealDir;

impl DirOps for RealDir {
    fn inspect(&mut self, dir: &Path) -> io::Result<DirState> {
        let Ok(meta) = std::fs::symlink_metadata(dir) else {
            return Ok(DirState::Missing);
        };
        let reparse = meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0;
        Ok(if !reparse && meta.is_dir() && owner_trusted(dir)? {
            DirState::Trusted
        } else {
            DirState::Untrusted
        })
    }

    fn move_aside(&mut self, dir: &Path) -> io::Result<PathBuf> {
        move_aside(dir)
    }

    fn create(&mut self, dir: &Path) -> io::Result<()> {
        create_protected(dir, DATA_SDDL)
    }

    fn lock(&mut self, dir: &Path) -> io::Result<()> {
        set_owner_and_dacl(dir, DATA_SDDL)
    }

    fn children_trusted(&mut self, dir: &Path) -> io::Result<bool> {
        for entry in std::fs::read_dir(dir)? {
            let path = entry?.path();
            let meta = std::fs::symlink_metadata(&path)?;
            if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 || !owner_trusted(&path)? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// Renames `dir` to `<name>.untrusted-<unix seconds>` next to it.
fn move_aside(dir: &Path) -> io::Result<PathBuf> {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut name = dir.file_name().unwrap_or_default().to_owned();
    name.push(format!(".untrusted-{secs}"));
    let mut to = dir.with_file_name(&name);
    // Several moves in the same second (retries): add a counter.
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
        CreateWellKnownSid(kind, None, Some(PSID(buf.as_mut_ptr().cast())), &mut size).map_err(io::Error::other)?;
    }
    Ok(buf)
}

/// Whether `path` (folder or file) is owned by LocalSystem or BUILTIN\Administrators.
fn owner_trusted(path: &Path) -> io::Result<bool> {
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
        let mut ok = false;
        if !owner.0.is_null() {
            for kind in [WinLocalSystemSid, WinBuiltinAdministratorsSid] {
                if let Ok(mut sid) = well_known(kind) {
                    ok |= EqualSid(owner, PSID(sid.as_mut_ptr().cast())).is_ok();
                }
            }
        }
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
            ConvertStringSecurityDescriptorToSecurityDescriptorW(&HSTRING::from(sddl), SDDL_REVISION_1, &mut sd, None)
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

/// Creates `dir` with owner Administrators and the protected DACL `sddl` from the
/// start, so there is no moment where users may write into it. Fails with
/// `AlreadyExists` if anything is already at the path.
fn create_protected(dir: &Path, sddl: &str) -> io::Result<()> {
    let sd = Sd::parse(&format!("O:BA{sddl}"))?;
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

/// Makes BUILTIN\Administrators the owner of `path` (a file the installer wrote
/// into the machine data folder). An elevated token's default owner may be the
/// admin's own SID (owner policy "object creator", UAC off), which the next
/// [`secure_dir`] would take for a planted file.
pub fn own_by_admins(path: &Path) -> io::Result<()> {
    let mut admins = well_known(WinBuiltinAdministratorsSid)?;
    let path = HSTRING::from(path.as_os_str());
    let err = unsafe {
        SetNamedSecurityInfoW(
            PCWSTR(path.as_ptr()),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            Some(PSID(admins.as_mut_ptr().cast())),
            None,
            None,
            None,
        )
    };
    if err.is_err() {
        return Err(io::Error::from_raw_os_error(err.0 as i32));
    }
    Ok(())
}

/// Owner = Administrators and the protected DACL `sddl`, in one call (children
/// inherit).
fn set_owner_and_dacl(dir: &Path, sddl: &str) -> io::Result<()> {
    let mut admins = well_known(WinBuiltinAdministratorsSid)?;
    let sd = Sd::parse(sddl)?;
    let mut present = false.into();
    let mut defaulted = false.into();
    let mut dacl: *mut ACL = std::ptr::null_mut();
    unsafe {
        GetSecurityDescriptorDacl(sd.0, &mut present, &mut dacl, &mut defaulted).map_err(io::Error::other)?;
        let path = HSTRING::from(dir.as_os_str());
        let err = SetNamedSecurityInfoW(
            PCWSTR(path.as_ptr()),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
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

/// Deletes `file` (the running exe) shortly after this process exits, then `dir`
/// if that left it empty (never recursively: the folder may hold others' files).
pub fn delete_after_exit(file: &Path, dir: &Path) {
    let script = format!(
        "ping -n 3 127.0.0.1 >nul & del /f /q \"{}\" & rmdir \"{}\"",
        file.display(),
        dir.display()
    );
    let _ = std::process::Command::new("cmd")
        .arg("/c")
        .raw_arg(&script)
        .current_dir(std::env::temp_dir())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
}

/// Owner (string SID) and DACL entries (`None`: a NULL DACL) of `path`.
fn read_security(path: &Path) -> io::Result<(Option<String>, Option<Vec<Ace>>)> {
    let wide = HSTRING::from(path.as_os_str());
    let mut owner = PSID::default();
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let mut sd = PSECURITY_DESCRIPTOR::default();
    unsafe {
        let err = GetNamedSecurityInfoW(
            PCWSTR(wide.as_ptr()),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            Some(&mut dacl),
            None,
            &mut sd,
        );
        if err.is_err() {
            return Err(io::Error::from_raw_os_error(err.0 as i32));
        }
        let result = (|| {
            let owner = if owner.0.is_null() { None } else { Some(sid_string(owner)?) };
            if dacl.is_null() {
                return Ok((owner, None));
            }
            let mut aces = Vec::new();
            for i in 0..(*dacl).AceCount as u32 {
                let mut ace: *mut core::ffi::c_void = std::ptr::null_mut();
                GetAce(dacl, i, &mut ace).map_err(io::Error::other)?;
                let header = &*(ace as *const ACE_HEADER);
                let (mask, sid) = if header.AceType == installdir::ACCESS_ALLOWED_ACE_TYPE {
                    let allowed = &*(ace as *const ACCESS_ALLOWED_ACE);
                    (allowed.Mask, sid_string(PSID(&allowed.SidStart as *const u32 as *mut _))?)
                } else {
                    (0, String::new()) // other kinds are judged by their type alone
                };
                aces.push(Ace { kind: header.AceType, flags: header.AceFlags, mask, sid });
            }
            Ok((owner, Some(aces)))
        })();
        let _ = LocalFree(Some(HLOCAL(sd.0)));
        result
    }
}

unsafe fn sid_string(sid: PSID) -> io::Result<String> {
    unsafe {
        let mut s = windows::core::PWSTR::null();
        ConvertSidToStringSidW(sid, &mut s).map_err(io::Error::other)?;
        let out = s.to_string().map_err(io::Error::other);
        let _ = LocalFree(Some(HLOCAL(s.0.cast())));
        out
    }
}

/// `FILE_PERSISTENT_ACLS`: the volume keeps ACLs (NTFS).
const FILE_PERSISTENT_ACLS: u32 = 0x8;

/// The real calls behind [`installdir::check`] and [`installdir::prepare`].
pub struct RealInstallFs;

impl InstallFs for RealInstallFs {
    fn drive_type(&mut self, root: &Path) -> u32 {
        unsafe { GetDriveTypeW(&HSTRING::from(root.as_os_str())) }
    }

    fn has_acls(&mut self, root: &Path) -> bool {
        let mut flags = 0u32;
        unsafe {
            GetVolumeInformationW(&HSTRING::from(root.as_os_str()), None, None, None, Some(&mut flags), None).is_ok()
                && flags & FILE_PERSISTENT_ACLS != 0
        }
    }

    fn node(&mut self, path: &Path) -> io::Result<Node> {
        Ok(match std::fs::symlink_metadata(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Node::Missing,
            Err(e) => return Err(e),
            Ok(m) if m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 => Node::Reparse,
            Ok(m) if m.is_dir() => Node::Dir,
            Ok(_) => Node::NotDir,
        })
    }

    fn admin_only(&mut self, dir: &Path, is_root: bool) -> io::Result<bool> {
        let (owner, dacl) = read_security(dir)?;
        // The owner may always change the permissions, so it must be trusted too.
        let owner_ok = owner.is_some_and(|o| TRUSTED_SIDS.contains(&o.as_str()));
        Ok(owner_ok && !installdir::grants_untrusted(dacl.as_deref(), installdir::dangerous_rights(is_root)))
    }

    fn dos_device(&mut self, root: &Path) -> Option<String> {
        let letter: String = root.to_string_lossy().chars().take(2).collect(); // "D:"
        let mut buf = [0u16; 1024];
        let n = unsafe { QueryDosDeviceW(&HSTRING::from(letter), Some(&mut buf)) } as usize;
        // The result is a list of NUL-terminated strings; the first is the target.
        let first = buf[..n].split(|c| *c == 0).next()?;
        (n > 0).then(|| String::from_utf16_lossy(first))
    }

    fn bus_type(&mut self, root: &Path) -> Option<u32> {
        let letter: String = root.to_string_lossy().chars().take(2).collect();
        let volume = HSTRING::from(format!(r"\\.\{letter}"));
        unsafe {
            // No access rights needed to ask for the device descriptor.
            let h = CreateFileW(
                &volume,
                0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(0),
                None,
            )
            .ok()?;
            let query = STORAGE_PROPERTY_QUERY {
                PropertyId: StorageDeviceProperty,
                QueryType: PropertyStandardQuery,
                AdditionalParameters: [0],
            };
            // u64s: aligned for the descriptor read below.
            let mut out = [0u64; 128];
            let mut got = 0u32;
            let r = DeviceIoControl(
                h,
                IOCTL_STORAGE_QUERY_PROPERTY,
                Some(&query as *const _ as *const _),
                std::mem::size_of::<STORAGE_PROPERTY_QUERY>() as u32,
                Some(out.as_mut_ptr().cast()),
                std::mem::size_of_val(&out) as u32,
                Some(&mut got),
                None,
            );
            let _ = CloseHandle(h);
            r.ok()?;
            if (got as usize) < std::mem::size_of::<STORAGE_DEVICE_DESCRIPTOR>() {
                return None;
            }
            let desc = &*(out.as_ptr() as *const STORAGE_DEVICE_DESCRIPTOR);
            Some(desc.BusType.0 as u32)
        }
    }

    fn system_root(&mut self) -> Option<PathBuf> {
        let windows = known_folder(&windows::Win32::UI::Shell::FOLDERID_Windows).ok()?;
        installdir::normalize(&windows).ok().map(|(root, _)| root)
    }

    fn entries(&mut self, dir: &Path) -> io::Result<Vec<String>> {
        std::fs::read_dir(dir)?
            .map(|e| e.map(|e| e.file_name().to_string_lossy().into_owned()))
            .collect()
    }

    fn create(&mut self, dir: &Path) -> io::Result<()> {
        create_protected(dir, APP_DIR_SDDL)
    }

    fn lock(&mut self, dir: &Path) -> io::Result<()> {
        set_owner_and_dacl(dir, APP_DIR_SDDL)
    }

    fn remove_file(&mut self, path: &Path) -> io::Result<()> {
        std::fs::remove_file(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn program_files_is_admin_only_and_a_users_folder_is_not() {
        // Read-only checks against the real system (work unelevated).
        let pf = known_folder(&windows::Win32::UI::Shell::FOLDERID_ProgramFiles).unwrap();
        let root = PathBuf::from(format!("{}\\", &pf.to_string_lossy()[..2]));
        let mut fs = RealInstallFs;
        assert_eq!(fs.drive_type(&root), installdir::DRIVE_FIXED);
        assert!(fs.has_acls(&root));
        let target = fs.dos_device(&root);
        assert!(installdir::dos_target_ok(target.as_deref()), "{target:?}");
        let bus = fs.bus_type(&root);
        assert!(bus.is_some(), "bus type readable unelevated");
        let system = fs.system_root().expect("Windows drive");
        assert!(system.to_string_lossy().ends_with(":\\"), "{}", system.display());
        // eMMC / Windows To Go machines report SD/MMC/USB for the Windows drive.
        assert!(!installdir::external_bus(bus) || system == root, "{bus:?}");
        assert!(fs.admin_only(&root, true).unwrap(), "{}", root.display());
        assert!(fs.admin_only(&pf, false).unwrap(), "{}", pf.display());
        let plan = installdir::check(&mut fs, &pf.join("RemoteInstallDirTest-none")).unwrap();
        assert_eq!(plan.create, vec![pf.join("RemoteInstallDirTest-none")]);
        // A folder this (unelevated) user made: they own it, so they could rename it.
        let t = tempfile::tempdir().unwrap();
        assert!(!fs.admin_only(t.path(), false).unwrap());
        let e = installdir::check(&mut fs, &t.path().join("Remote")).unwrap_err();
        assert!(e.contains("안전하지 않습니다"), "{e}");
    }

    #[test]
    fn app_sddl_parses_with_owner() {
        Sd::parse(&format!("O:BA{APP_DIR_SDDL}")).unwrap();
    }

    #[test]
    fn folder_made_by_a_user_is_untrusted_and_moves_aside() {
        // The test runs unelevated: a folder it creates is owned by the user, like
        // one a standard user squats in %ProgramData% before the install.
        let parent = tempfile::tempdir().unwrap();
        let dir = parent.path().join("Remote");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("identity.json"), b"planted").unwrap();
        std::fs::write(dir.join("trusted.json"), b"[]").unwrap();
        assert_eq!(RealDir.inspect(&dir).unwrap(), DirState::Untrusted);
        assert!(!RealDir.children_trusted(&dir).unwrap(), "user-owned files are not trusted");
        let to = RealDir.move_aside(&dir).unwrap();
        assert!(!dir.exists());
        assert!(to.join("trusted.json").exists());
        let name = to.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("Remote.untrusted-"), "{name}");
        assert!(name["Remote.untrusted-".len()..].parse::<u64>().is_ok(), "{name}");
        // A second move in the same second gets its own name.
        std::fs::create_dir(&dir).unwrap();
        let again = RealDir.move_aside(&dir).unwrap();
        assert_ne!(again, to);
        assert!(again.exists() && to.exists());

        // Then the migration sees no machine store and copies the user's data.
        let user = parent.path().join("user");
        std::fs::create_dir(&user).unwrap();
        std::fs::write(user.join("identity.json"), b"USER").unwrap();
        std::fs::create_dir(&dir).unwrap(); // stands in for create_protected
        assert_eq!(
            crate::migrate::copy_host_data(&user, &dir, &mut |_: &Path| Ok(())).unwrap(),
            crate::migrate::Migrated::Copied(vec!["identity.json"])
        );
        assert_eq!(std::fs::read(dir.join("identity.json")).unwrap(), b"USER");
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
    }

    #[test]
    fn missing_folder_is_missing() {
        let parent = tempfile::tempdir().unwrap();
        assert_eq!(RealDir.inspect(&parent.path().join("Remote")).unwrap(), DirState::Missing);
    }

    #[test]
    fn already_exists_keeps_its_kind() {
        let e = windows::core::Error::from(windows::Win32::Foundation::ERROR_ALREADY_EXISTS.to_hresult());
        assert_eq!(win32_io(e).kind(), io::ErrorKind::AlreadyExists);
    }

    #[test]
    fn own_process_user_is_readable() {
        let me = unsafe { process_user(GetCurrentProcess()) }.expect("own token user");
        assert!(me.len() >= 12 && me[0] == 1, "a SID (revision 1)");
        let mut system = well_known(WinLocalSystemSid).unwrap();
        let n = unsafe { GetLengthSid(PSID(system.as_mut_ptr().cast())) } as usize;
        assert_ne!(me, system[..n].to_vec(), "tests do not run as SYSTEM");
    }

    #[test]
    fn reowning_needs_elevation_and_unelevated_files_stay_untrusted() {
        // Unelevated, Administrators is deny-only in the token, so it cannot be
        // made the owner; elevated (the installer) it can. Either way a file is
        // trusted only once its owner is SYSTEM/Administrators.
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("setup.log");
        std::fs::write(&f, b"x").unwrap();
        match own_by_admins(&f) {
            Ok(()) => assert!(owner_trusted(&f).unwrap(), "re-owned to Administrators"),
            Err(_) => assert!(!owner_trusted(&f).unwrap()),
        }
        assert_eq!(RealDir.children_trusted(dir.path()).unwrap(), owner_trusted(&f).unwrap());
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
    /// each of the installer's moves or checks, `races` times.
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
            assert!(matches!(self.node, Node::Admin { .. }), "never locks (re-owns) a user's folder");
            Ok(())
        }
        fn children_trusted(&mut self, _: &Path) -> io::Result<bool> {
            self.log.push("children");
            Ok(matches!(self.node, Node::Admin { children_ok: true }))
        }
    }

    fn run(node: Node, races: usize) -> (io::Result<Vec<PathBuf>>, Fake) {
        let mut f = Fake { node, races, log: vec![] };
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
        assert_eq!(f.log, ["inspect", "lock", "children", "move", "inspect", "create", "lock", "children"]);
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
        assert_eq!(f.log.iter().filter(|s| **s == "inspect").count(), SECURE_ATTEMPTS);
        assert!(!f.log.contains(&"lock"));
    }
}
