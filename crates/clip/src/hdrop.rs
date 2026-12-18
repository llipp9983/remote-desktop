//! Reading and writing clipboard formats: `CF_HDROP` (copied files),
//! `CF_UNICODETEXT` and pictures (`PNG`, `CF_DIB`). Every function here expects the clipboard to be open
//! (`OpenClipboard`) on the calling thread.
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use windows::core::{w, Result, PCWSTR};
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
use windows::Win32::System::DataExchange::{
    EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, RegisterClipboardFormatW,
    SetClipboardData,
};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::System::Ole::{CF_DIB, CF_HDROP, CF_UNICODETEXT};
use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};

pub(crate) fn has_files() -> bool {
    // SAFETY: plain query.
    unsafe { IsClipboardFormatAvailable(CF_HDROP.0 as u32).is_ok() }
}

pub(crate) fn has_text() -> bool {
    // SAFETY: plain query.
    unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT.0 as u32).is_ok() }
}

/// The registered format browsers and the Snipping Tool put pictures in.
const PNG: PCWSTR = w!("PNG");

pub(crate) fn has_image() -> bool {
    // SAFETY: plain queries.
    unsafe { IsClipboardFormatAvailable(format(PNG)).is_ok() || IsClipboardFormatAvailable(CF_DIB.0 as u32).is_ok() }
}

/// A copy of the memory block in format `fmt`; `None` if it is bigger than
/// `max` bytes.
fn read_block(fmt: u32, max: usize) -> Result<Option<Vec<u8>>> {
    // SAFETY: the clipboard is open; the block is locked while copied, within
    // its size.
    unsafe {
        let mem = HGLOBAL(GetClipboardData(fmt)?.0);
        let size = GlobalSize(mem);
        if size > max {
            return Ok(None);
        }
        let p = GlobalLock(mem) as *const u8;
        if p.is_null() {
            return Err(windows::core::Error::from_thread());
        }
        let v = std::slice::from_raw_parts(p, size).to_vec();
        _ = GlobalUnlock(mem);
        Ok(Some(v))
    }
}

/// The picture on the clipboard as PNG: its `PNG` format if there is one,
/// else `CF_DIB` converted. `None`: too big (over `max` bytes of PNG, or a
/// `CF_DIB` over 4 times that) or not a picture this can read.
pub(crate) fn read_image(max: usize) -> Result<Option<Vec<u8>>> {
    // SAFETY: plain query.
    if unsafe { IsClipboardFormatAvailable(format(PNG)).is_ok() } {
        if let Ok(Some(png)) = read_block(format(PNG), max) {
            if png.starts_with(b"\x89PNG") {
                return Ok(Some(png));
            }
        }
    }
    let Some(dib) = read_block(CF_DIB.0 as u32, max.saturating_mul(4))? else {
        return Ok(None);
    };
    Ok(crate::image::dib_to_png(&dib).filter(|png| png.len() <= max))
}

/// Empties the clipboard and puts the picture `png` on it, as `PNG` and as
/// `CF_DIB` (Windows makes `CF_BITMAP` from that). Fails, leaving the
/// clipboard empty, if `png` is not a picture this can read.
pub(crate) fn write_image(png: &[u8]) -> Result<()> {
    let dib = crate::image::png_to_dib(png);
    // SAFETY: the clipboard is open on this thread.
    unsafe { EmptyClipboard()? };
    let Some(dib) = dib else {
        return Err(windows::core::Error::new(windows::core::HRESULT(0x8007_000Du32 as i32), "not a picture"));
    };
    set_bytes(format(PNG), png)?;
    set_bytes(CF_DIB.0 as u32, &dib)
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

/// Present (any data): the source asks monitors to leave the content alone.
const EXCLUDE: PCWSTR = w!("ExcludeClipboardContentFromMonitorProcessing");
/// DWORD; 0 = keep out of clipboard history (Win+V).
const IN_HISTORY: PCWSTR = w!("CanIncludeInClipboardHistory");
/// DWORD; 0 = do not upload to the cloud clipboard.
const TO_CLOUD: PCWSTR = w!("CanUploadToCloudClipboard");

fn format(name: PCWSTR) -> u32 {
    // SAFETY: a static NUL-terminated name; registering twice returns the
    // same id.
    unsafe { RegisterClipboardFormatW(name) }
}

/// The DWORD in format `name`, if it is there.
fn read_dword(name: PCWSTR) -> Option<u32> {
    // SAFETY: the clipboard is open; at most 4 bytes are read from a locked
    // block of at least 4 bytes.
    unsafe {
        let mem = HGLOBAL(GetClipboardData(format(name)).ok()?.0);
        if GlobalSize(mem) < 4 {
            return None;
        }
        let p = GlobalLock(mem) as *const u8;
        if p.is_null() {
            return None;
        }
        let v = u32::from_le_bytes(std::ptr::read_unaligned(p as *const [u8; 4]));
        _ = GlobalUnlock(mem);
        Some(v)
    }
}

/// The source marked the content private (password managers do).
pub(crate) fn is_private() -> bool {
    // SAFETY: plain query.
    let excluded = unsafe { IsClipboardFormatAvailable(format(EXCLUDE)).is_ok() };
    excluded || read_dword(IN_HISTORY) == Some(0)
}

/// Puts a copy of `bytes` on the clipboard as format `fmt`.
fn set_bytes(fmt: u32, bytes: &[u8]) -> Result<()> {
    // SAFETY: the memory is allocated with the needed size and written while
    // locked; once SetClipboardData succeeds the system owns it, otherwise it
    // is freed here.
    unsafe {
        let mem = GlobalAlloc(GMEM_MOVEABLE, bytes.len())?;
        let p = GlobalLock(mem) as *mut u8;
        if p.is_null() {
            let e = windows::core::Error::from_thread();
            _ = GlobalFree(Some(mem));
            return Err(e);
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
        _ = GlobalUnlock(mem);
        if let Err(e) = SetClipboardData(fmt, Some(HANDLE(mem.0))) {
            _ = GlobalFree(Some(mem));
            return Err(e);
        }
        Ok(())
    }
}

/// The `CF_UNICODETEXT` text (up to its first NUL); `None` if its memory
/// block holds more than `max_units` UTF-16 units (not decoded at all).
pub(crate) fn read_text(max_units: usize) -> Result<Option<String>> {
    // SAFETY: the clipboard is open; the global memory is locked while read,
    // and reading stays within its size.
    unsafe {
        let h = GetClipboardData(CF_UNICODETEXT.0 as u32)?;
        let mem = HGLOBAL(h.0);
        let p = GlobalLock(mem) as *const u16;
        if p.is_null() {
            return Err(windows::core::Error::from_thread());
        }
        let size = GlobalSize(mem) / 2;
        // One unit more for the terminating NUL.
        if size > max_units + 1 {
            _ = GlobalUnlock(mem);
            return Ok(None);
        }
        let units = std::slice::from_raw_parts(p, size);
        let end = units.iter().position(|&u| u == 0).unwrap_or(units.len());
        let s = String::from_utf16_lossy(&units[..end]);
        _ = GlobalUnlock(mem);
        Ok(Some(s))
    }
}

/// Empties the clipboard (making the window that opened it the owner) and
/// puts `s` on it as `CF_UNICODETEXT`; `private`: with
/// `CanIncludeInClipboardHistory` and `CanUploadToCloudClipboard` = 0. If
/// those cannot be set, the clipboard is left empty (never private text
/// without its markers).
pub(crate) fn write_text(s: &str, private: bool) -> Result<()> {
    let bytes: Vec<u8> = s.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect();
    // SAFETY: the clipboard is open on this thread.
    unsafe { EmptyClipboard()? };
    if private {
        let zero = 0u32.to_le_bytes();
        let marked = set_bytes(format(IN_HISTORY), &zero).and_then(|()| set_bytes(format(TO_CLOUD), &zero));
        if let Err(e) = marked {
            // SAFETY: as above.
            _ = unsafe { EmptyClipboard() };
            return Err(e);
        }
    }
    set_bytes(CF_UNICODETEXT.0 as u32, &bytes)
}
