//! The [파일 보내기 ▾] pickers: the Windows file-open dialog on its own STA
//! thread (blocking the egui thread would freeze every window). One dialog
//! cannot pick files and folders together, so there is one per kind.
use crate::log;
use std::path::PathBuf;
use windows::core::HSTRING;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
};
use windows::Win32::UI::Shell::{
    FileOpenDialog, IFileOpenDialog, FILEOPENDIALOGOPTIONS, FOS_ALLOWMULTISELECT,
    FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, SIGDN_FILESYSPATH,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickKind {
    Files,
    Folders,
}

/// The dialog's title.
pub fn title(kind: PickKind) -> &'static str {
    match kind {
        PickKind::Files => "상대 PC로 보낼 파일 선택",
        PickKind::Folders => "상대 PC로 보낼 폴더 선택",
    }
}

/// Options added to the dialog's defaults.
pub fn options(kind: PickKind) -> FILEOPENDIALOGOPTIONS {
    let base = FOS_ALLOWMULTISELECT | FOS_FORCEFILESYSTEM;
    match kind {
        PickKind::Files => base,
        PickKind::Folders => base | FOS_PICKFOLDERS,
    }
}

/// Shows the picker on a new thread and calls `done` there with the chosen
/// paths (empty if cancelled or the dialog failed).
pub fn pick_async(kind: PickKind, done: Box<dyn FnOnce(Vec<PathBuf>) + Send>) {
    let spawned = std::thread::Builder::new()
        .name("file-picker".into())
        .spawn(move || {
            let paths = match pick(kind) {
                Ok(p) => p,
                Err(e) => {
                    log!("viewer: file picker failed: {e}");
                    Vec::new()
                }
            };
            done(paths);
        });
    if let Err(e) = spawned {
        log!("viewer: file picker thread failed: {e}");
    }
}

/// `HRESULT_FROM_WIN32(ERROR_CANCELLED)`: the user closed the dialog.
const CANCELLED: windows::core::HRESULT = windows::core::HRESULT(0x8007_04C7_u32 as i32);

fn pick(kind: PickKind) -> windows::core::Result<Vec<PathBuf>> {
    // SAFETY: COM is initialised for this (new) thread only and uninitialised
    // after every interface pointer is released (the inner scope ends first).
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE).ok()?;
        let r = show(kind);
        CoUninitialize();
        r
    }
}

/// SAFETY: call on an STA thread.
unsafe fn show(kind: PickKind) -> windows::core::Result<Vec<PathBuf>> {
    unsafe {
        let dlg: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        dlg.SetOptions(dlg.GetOptions()? | options(kind))?;
        dlg.SetTitle(&HSTRING::from(title(kind)))?;
        match dlg.Show(None) {
            Ok(()) => {}
            Err(e) if e.code() == CANCELLED => return Ok(Vec::new()),
            Err(e) => return Err(e),
        }
        let items = dlg.GetResults()?;
        let mut paths = Vec::new();
        for i in 0..items.GetCount()? {
            let p = items.GetItemAt(i)?.GetDisplayName(SIGDN_FILESYSPATH)?;
            let s = p.to_string();
            CoTaskMemFree(Some(p.0 as *const _));
            match s {
                Ok(s) => paths.push(PathBuf::from(s)),
                Err(e) => log!("viewer: picked path unreadable: {e}"),
            }
        }
        Ok(paths)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles_and_options() {
        assert_eq!(title(PickKind::Files), "상대 PC로 보낼 파일 선택");
        assert_eq!(title(PickKind::Folders), "상대 PC로 보낼 폴더 선택");
        assert_eq!(
            options(PickKind::Files),
            FOS_ALLOWMULTISELECT | FOS_FORCEFILESYSTEM
        );
        assert_eq!(
            options(PickKind::Folders),
            FOS_ALLOWMULTISELECT | FOS_FORCEFILESYSTEM | FOS_PICKFOLDERS
        );
    }
}
