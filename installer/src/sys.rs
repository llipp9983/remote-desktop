//! Windows calls: dialogs, processes, registry (HKLM), shortcuts, folder ACLs.
use crate::paths::{sas_marker, sas_undo, SasUndo, UninstallEntry, APP_NAME, DATA_SDDL, REG_NAME, SAS_BEFORE, SAS_WANT};
use std::io;
use std::os::windows::fs::MetadataExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use windows::core::{Interface, GUID, HSTRING, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, LocalFree, HLOCAL, MAX_PATH};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, GetNamedSecurityInfoW, SetNamedSecurityInfoW,
    SDDL_REVISION_1, SE_FILE_OBJECT,
};
use windows::Win32::Security::{
    CreateWellKnownSid, EqualSid, GetSecurityDescriptorDacl, WinBuiltinAdministratorsSid, WinLocalSystemSid, ACL,
    DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
    PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES, WELL_KNOWN_SID_TYPE,
};
use windows::Win32::Storage::FileSystem::CreateDirectoryW;
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, IPersistFile, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, TerminateProcess, WaitForSingleObject,
    PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
};
use windows::Win32::UI::Shell::{FOLDERID_Desktop, IShellLinkW, SHGetKnownFolderPath, ShellLink, KF_FLAG_DEFAULT};
use windows::Win32::UI::WindowsAndMessaging::{
    MessageBoxW, IDYES, MB_DEFBUTTON2, MB_ICONERROR, MB_ICONINFORMATION, MB_ICONQUESTION, MB_OK,
    MB_YESNO, MESSAGEBOX_STYLE,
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

/// Ends every process running `exe` in every session (compared by full path, so a
/// copy elsewhere, e.g. a development build, is left alone). Returns how many of
/// them ran in this installer's session (this user's UI, to start again).
pub fn close_running(exe: &Path) -> usize {
    let want = exe.to_string_lossy().to_lowercase();
    let mut mine = u32::MAX;
    unsafe {
        let _ = ProcessIdToSessionId(std::process::id(), &mut mine);
    }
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
                    if QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, windows::core::PWSTR(buf.as_mut_ptr()), &mut len).is_ok()
                        && String::from_utf16_lossy(&buf[..len as usize]).to_lowercase() == want
                        && TerminateProcess(h, 0).is_ok()
                    {
                        WaitForSingleObject(h, 5000);
                        if session == mine {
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

/// Makes the machine data folder safe before anything is copied into it (mirrors
/// the agent's `datadir::secure_dir`): a folder that a standard user made there
/// beforehand (owner not SYSTEM/Administrators, a junction, or a file) is moved
/// aside, so its planted files never count as an existing machine store; then the
/// folder is created already protected and given owner = Administrators plus the
/// protected [`DATA_SDDL`] DACL. Returns where an untrusted folder went.
pub fn secure_dir(dir: &Path) -> Result<Option<PathBuf>, String> {
    let fail = |what: &str, e: io::Error| format!("{what}.\n\n{}\n{e}", dir.display());
    let moved = quarantine_untrusted(dir).map_err(|e| fail("믿을 수 없는 데이터 폴더를 치울 수 없습니다", e))?;
    create_protected(dir).map_err(|e| fail("데이터 폴더를 만들 수 없습니다", e))?;
    set_owner_and_dacl(dir).map_err(|e| fail("데이터 폴더 권한을 설정할 수 없습니다", e))?;
    Ok(moved)
}

/// Renames `dir` aside if it exists but is not a folder owned by SYSTEM or
/// Administrators (or is a reparse point).
fn quarantine_untrusted(dir: &Path) -> io::Result<Option<PathBuf>> {
    let Ok(meta) = std::fs::symlink_metadata(dir) else {
        return Ok(None);
    };
    let reparse = meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0;
    if reparse || !meta.is_dir() || !dir_owner_trusted(dir)? {
        return move_aside(dir).map(Some);
    }
    Ok(None)
}

/// Renames `dir` to `<name>.untrusted-<unix seconds>` next to it.
fn move_aside(dir: &Path) -> io::Result<PathBuf> {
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
        CreateWellKnownSid(kind, None, Some(PSID(buf.as_mut_ptr().cast())), &mut size).map_err(io::Error::other)?;
    }
    Ok(buf)
}

/// Whether `dir` is owned by LocalSystem or BUILTIN\Administrators.
fn dir_owner_trusted(dir: &Path) -> io::Result<bool> {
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

/// Creates `dir` (if missing) with owner Administrators and the protected DACL
/// from the start, so there is no moment where users may write into it.
fn create_protected(dir: &Path) -> io::Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    let sd = Sd::parse(&format!("O:BA{DATA_SDDL}"))?;
    let sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0 .0,
        bInheritHandle: false.into(),
    };
    unsafe { CreateDirectoryW(&HSTRING::from(dir.as_os_str()), Some(&sa)) }.map_err(io::Error::other)
}

/// Owner = Administrators and the protected DACL, in one call (children inherit).
fn set_owner_and_dacl(dir: &Path) -> io::Result<()> {
    let mut admins = well_known(WinBuiltinAdministratorsSid)?;
    let sd = Sd::parse(DATA_SDDL)?;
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

/// Deletes `dir` (which holds the running exe) shortly after this process exits.
pub fn delete_dir_after_exit(dir: &Path) {
    let script = format!(
        "ping -n 3 127.0.0.1 >nul & rmdir /s /q \"{}\"",
        dir.display()
    );
    let _ = std::process::Command::new("cmd")
        .arg("/c")
        .raw_arg(&script)
        .current_dir(std::env::temp_dir())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_made_by_a_user_is_untrusted_and_moves_aside() {
        // The test runs unelevated: a folder it creates is owned by the user, like
        // one a standard user squats in %ProgramData% before the install.
        let parent = tempfile::tempdir().unwrap();
        let dir = parent.path().join("Remote");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("identity.json"), b"planted").unwrap();
        std::fs::write(dir.join("trusted.json"), b"[]").unwrap();
        assert!(!dir_owner_trusted(&dir).unwrap());
        let to = quarantine_untrusted(&dir).unwrap().expect("moved aside");
        assert!(!dir.exists());
        assert!(to.join("trusted.json").exists());
        let name = to.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("Remote.untrusted-"), "{name}");
        assert!(name["Remote.untrusted-".len()..].parse::<u64>().is_ok(), "{name}");

        // Then the migration sees no machine store and copies the user's data.
        let user = parent.path().join("user");
        std::fs::create_dir(&user).unwrap();
        std::fs::write(user.join("identity.json"), b"USER").unwrap();
        std::fs::create_dir(&dir).unwrap(); // stands in for create_protected
        assert_eq!(
            crate::migrate::copy_host_data(&user, &dir).unwrap(),
            crate::migrate::Migrated::Copied(vec!["identity.json"])
        );
        assert_eq!(std::fs::read(dir.join("identity.json")).unwrap(), b"USER");
    }

    #[test]
    fn a_file_or_junction_in_place_of_the_folder_moves_aside() {
        let parent = tempfile::tempdir().unwrap();
        let file = parent.path().join("RemoteFile");
        std::fs::write(&file, b"x").unwrap();
        assert!(quarantine_untrusted(&file).unwrap().is_some());
        assert!(!file.exists());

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
        assert!(quarantine_untrusted(&junction).unwrap().is_some());
        assert!(!junction.exists());
        assert!(target.exists(), "the junction's target is left alone");
    }

    #[test]
    fn missing_folder_is_not_moved() {
        let parent = tempfile::tempdir().unwrap();
        assert_eq!(quarantine_untrusted(&parent.path().join("Remote")).unwrap(), None);
    }

    #[test]
    fn data_sddl_parses_with_owner() {
        Sd::parse(&format!("O:BA{DATA_SDDL}")).unwrap();
    }
}
