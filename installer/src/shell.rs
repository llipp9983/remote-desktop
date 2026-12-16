//! Starting the UI without administrator rights from the elevated installer.
//!
//! The installer runs elevated; a child it spawns would be elevated too, and the
//! UI must never run that way. Instead the desktop's shell (explorer.exe, running
//! as the signed-in user, unelevated) is asked to start it: desktop window →
//! `IShellBrowser` → `IShellView` → `IShellFolderViewDual` → `Application`
//! (`IShellDispatch2`) → `ShellExecute`.
use std::path::Path;
use windows::core::{Interface, BSTR};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, IDispatch, IServiceProvider, CLSCTX_LOCAL_SERVER, COINIT_APARTMENTTHREADED,
};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Shell::{
    IShellBrowser, IShellDispatch2, IShellFolderViewDual, IShellView, IShellWindows, ShellWindows, CSIDL_DESKTOP,
    SID_STopLevelBrowser, SVGIO_BACKGROUND, SWC_DESKTOP, SWFO_NEEDDISPATCH,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

pub fn launch_unelevated(exe: &Path, args: &str, workdir: &Path) -> Result<(), String> {
    unsafe { shell_execute(exe, args, workdir) }.map_err(|e| format!("ONVIA를 실행할 수 없습니다: {e}"))
}

unsafe fn shell_execute(exe: &Path, args: &str, workdir: &Path) -> windows::core::Result<()> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let windows: IShellWindows = CoCreateInstance(&ShellWindows, None, CLSCTX_LOCAL_SERVER)?;
        let location = VARIANT::from(CSIDL_DESKTOP as i32);
        let root = VARIANT::default();
        let mut hwnd = 0i32;
        let desktop: IDispatch = windows.FindWindowSW(&location, &root, SWC_DESKTOP, &mut hwnd, SWFO_NEEDDISPATCH)?;
        let provider: IServiceProvider = desktop.cast()?;
        let browser: IShellBrowser = provider.QueryService(&SID_STopLevelBrowser)?;
        let view: IShellView = browser.QueryActiveShellView()?;
        // The desktop view answers only IDispatch here; asking for
        // IShellFolderViewDual directly fails with E_NOINTERFACE.
        let background: IDispatch = view.GetItemObject(SVGIO_BACKGROUND)?;
        let folder_view: IShellFolderViewDual = background.cast()?;
        let shell: IShellDispatch2 = folder_view.Application()?.cast()?;
        shell.ShellExecute(
            &BSTR::from(exe.to_string_lossy().as_ref()),
            &VARIANT::from(args),
            &VARIANT::from(workdir.to_string_lossy().as_ref()),
            &VARIANT::from("open"),
            &VARIANT::from(SW_SHOWNORMAL.0),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Starts a harmless program through the desktop shell (works unelevated too).
    #[test]
    #[ignore = "starts a process through explorer"]
    fn shell_starts_a_program() {
        let dir = std::env::temp_dir();
        let marker = dir.join(format!("remote-shell-test-{}.txt", std::process::id()));
        let _ = std::fs::remove_file(&marker);
        let cmd = std::path::PathBuf::from(std::env::var("ComSpec").unwrap());
        let args = format!("/c echo ok > \"{}\"", marker.display());
        launch_unelevated(&cmd, &args, &dir).expect("launch");
        for _ in 0..50 {
            if marker.exists() {
                let _ = std::fs::remove_file(&marker);
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        panic!("program did not run");
    }
}
