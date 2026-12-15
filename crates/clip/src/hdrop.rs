//! Reading and writing clipboard formats: `CF_HDROP` (copied files) and
//! `CF_UNICODETEXT`. Every function here expects the clipboard to be open
//! (`OpenClipboard`) on the calling thread.
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use windows::core::Result;
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
use windows::Win32::System::DataExchange::{
    EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, SetClipboardData,
};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::System::Ole::{CF_HDROP, CF_UNICODETEXT};
use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};

pub(crate) fn has_files() -> bool {
    // SAFETY: plain query.
    unsafe { IsClipboardFormatAvailable(CF_HDROP.0 as u32).is_ok() }
}

pub(crate) fn has_text() -> bool {
    // SAFETY: plain query.
    unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT.0 as u32).is_ok() }
}

/// The paths in `CF_HDROP`.
pub(crate) fn read_files() -> Result<Vec<PathBuf>> {
    // SAFETY: the clipboard is open; the handle stays valid until it closes
    // and belongs to the clipboard (not freed here). DragQueryFileW reads it
    // with the buffer lengths given.
    unsafe {
        let h = GetClipboardData(CF_HDROP.0 as u32)?;
        let drop = HDROP(h.0);
        let count = DragQueryFileW(drop, u32::MAX, None);
        let mut files = Vec::with_capacity(count as usize);
        for i in 0..count {
            let len = DragQueryFileW(drop, i, None) as usize;
            let mut buf = vec![0u16; len + 1];
            let got = DragQueryFileW(drop, i, Some(&mut buf)) as usize;
            files.push(PathBuf::from(OsString::from_wide(&buf[..got.min(len)])));
        }
        Ok(files)
    }
}

/// The `CF_UNICODETEXT` text (up to its first NUL).
pub(crate) fn read_text() -> Result<String> {
    // SAFETY: the clipboard is open; the global memory is locked while read,
    // and reading stays within its size.
    unsafe {
        let h = GetClipboardData(CF_UNICODETEXT.0 as u32)?;
        let mem = HGLOBAL(h.0);
        let p = GlobalLock(mem) as *const u16;
        if p.is_null() {
            return Err(windows::core::Error::from_thread());
        }
        let units = std::slice::from_raw_parts(p, GlobalSize(mem) / 2);
        let end = units.iter().position(|&u| u == 0).unwrap_or(units.len());
        let s = String::from_utf16_lossy(&units[..end]);
        _ = GlobalUnlock(mem);
        Ok(s)
    }
}

/// Empties the clipboard (making the window that opened it the owner) and
/// puts `s` on it as `CF_UNICODETEXT`.
pub(crate) fn write_text(s: &str) -> Result<()> {
    let mut wide: Vec<u16> = s.encode_utf16().collect();
    wide.push(0);
    // SAFETY: the memory is allocated with the needed size and written while
    // locked; once SetClipboardData succeeds the system owns it, otherwise it
    // is freed here.
    unsafe {
        let mem = GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2)?;
        let p = GlobalLock(mem) as *mut u16;
        if p.is_null() {
            let e = windows::core::Error::from_thread();
            _ = GlobalFree(Some(mem));
            return Err(e);
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr(), p, wide.len());
        _ = GlobalUnlock(mem);
        let set = EmptyClipboard().and_then(|()| SetClipboardData(CF_UNICODETEXT.0 as u32, Some(HANDLE(mem.0))));
        if let Err(e) = set {
            _ = GlobalFree(Some(mem));
            return Err(e);
        }
        Ok(())
    }
}
