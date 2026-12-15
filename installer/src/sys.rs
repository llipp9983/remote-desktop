//! Windows calls: dialogs, processes, registry, shortcuts.
use crate::paths::{UninstallEntry, APP_NAME, REG_NAME};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use windows::core::{Interface, HSTRING, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, MAX_PATH};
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
    unsafe {
        let p = SHGetKnownFolderPath(&FOLDERID_Desktop, KF_FLAG_DEFAULT, None).map_err(|e| e.to_string())?;
        let s = p.to_string().map_err(|e| e.to_string());
        CoTaskMemFree(Some(p.0 as *const _));
        s.map(PathBuf::from)
    }
}

/// Ends every process running `exe` (compared by full path, so a copy elsewhere,
/// e.g. a development build, is left alone). Returns how many were ended.
pub fn close_running(exe: &Path) -> usize {
    let want = exe.to_string_lossy().to_lowercase();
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
                    if QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, windows::core::PWSTR(buf.as_mut_ptr()), &mut len).is_ok()
                        && String::from_utf16_lossy(&buf[..len as usize]).to_lowercase() == want
                        && TerminateProcess(h, 0).is_ok()
                    {
                        WaitForSingleObject(h, 5000);
                        ended += 1;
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
    windows_registry::CURRENT_USER
        .create(RUN_KEY)?
        .set_string(REG_NAME, command)
}

pub fn remove_autostart() {
    if let Ok(k) = windows_registry::CURRENT_USER.create(RUN_KEY) {
        let _ = k.remove_value(REG_NAME);
    }
}

pub fn register_uninstall(e: &UninstallEntry) -> windows_registry::Result<()> {
    let k = windows_registry::CURRENT_USER.create(format!(r"{UNINSTALL_KEY}\{REG_NAME}"))?;
    for (name, value) in &e.strings {
        k.set_string(*name, value)?;
    }
    for (name, value) in &e.dwords {
        k.set_u32(*name, *value)?;
    }
    Ok(())
}

pub fn unregister_uninstall() {
    if let Ok(k) = windows_registry::CURRENT_USER.create(UNINSTALL_KEY) {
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

pub fn launch(exe: &Path, workdir: &Path) {
    let _ = std::process::Command::new(exe).current_dir(workdir).spawn();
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
