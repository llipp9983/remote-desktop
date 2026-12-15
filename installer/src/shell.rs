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
    unsafe { shell_execute(exe, args, workdir) }.map_err(|e| format!("원격을 실행할 수 없습니다: {e}"))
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
        let folder_view: IShellFolderViewDual = view.GetItemObject(SVGIO_BACKGROUND)?;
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
