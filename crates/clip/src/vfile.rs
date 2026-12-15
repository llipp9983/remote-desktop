//! Delayed virtual files for an Explorer paste: an `IDataObject` offering
//! `CFSTR_FILEDESCRIPTORW` (the entry list, asked of the [`FileSource`] the
//! first time Explorer wants it) and `CFSTR_FILECONTENTS` (one `IStream` per
//! file, reading from the source as Explorer reads). Explorer shows progress
//! and a Cancel button (`FD_PROGRESSUI`); cancelling releases the stream,
//! which drops the source's reader.
//!
//! The data object is put on the clipboard by the clipboard thread (an STA).
//! Each file's stream is made in the process MTA (see [`in_mta`]) and is not
//! agile, so Explorer's reads always run on COM's MTA threads: a read waiting
//! for the network never stalls the clipboard thread, which other programs'
//! copies wait on (`WM_DESTROYCLIPBOARD`). Both objects take calls from
//! several threads at once (state behind a mutex or atomics).
use crate::log;
use proto::EntryHeader;
use std::io::{self, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use windows::core::{implement, Ref, BOOL, HRESULT, PCWSTR};
use windows::Win32::Foundation::{
    GlobalFree, DATA_S_SAMEFORMATETC, DV_E_DVASPECT, DV_E_FORMATETC, DV_E_LINDEX, DV_E_TYMED, E_FAIL, E_NOTIMPL, E_POINTER, FILETIME,
    HGLOBAL, OLE_E_ADVISENOTSUPPORTED, STG_E_ACCESSDENIED, STG_E_INVALIDFUNCTION, S_FALSE, S_OK,
};
use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;
use windows::Win32::System::Com::{
    IAdviseSink, IBindCtx, IDataObject, IDataObject_Impl, IEnumFORMATETC, IEnumSTATDATA, ISequentialStream_Impl,
    IStream, IStream_Impl, DATADIR_GET, DVASPECT_CONTENT, FORMATETC, LOCKTYPE, STATFLAG, STATSTG, STGC, STGMEDIUM,
    STGMEDIUM_0, STGM_READ, STGTY_STREAM, STREAM_SEEK, STREAM_SEEK_CUR, STREAM_SEEK_SET, TYMED_HGLOBAL,
    TYMED_ISTREAM, CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED,
};
use windows::Win32::System::Com::Marshal::CoMarshalInterThreadInterfaceInStream;
use windows::Win32::System::Com::StructuredStorage::CoGetInterfaceAndReleaseStream;
use windows::core::Interface;
use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::System::Ole::DROPEFFECT_COPY;
use windows::Win32::UI::Shell::{
    IDataObjectAsyncCapability, IDataObjectAsyncCapability_Impl, SHCreateStdEnumFmtEtc, CFSTR_FILECONTENTS,
    CFSTR_FILEDESCRIPTORW, CFSTR_PREFERREDDROPEFFECT, FD_ATTRIBUTES, FD_FILESIZE, FD_PROGRESSUI, FD_UNICODE,
    FD_WRITESTIME, FILEDESCRIPTORW,
};

/// Where virtual files come from (Task 9: the peer, over `Fetch` streams).
/// Both calls block: they run on the clipboard thread or on a thread COM
/// calls us on, and may wait for the network. They must not wait forever
/// (Explorer waits for them): give up after a bounded time with an error.
pub trait FileSource: Send + Sync + 'static {
    /// The entries, in order. Paths are untrusted (checked here before use).
    fn manifest(&self) -> io::Result<Vec<EntryHeader>>;
    /// The bytes of entry `index` (its position in [`manifest`](Self::manifest)).
    /// Dropping the reader before its end = cancelled.
    fn open(&self, index: u32) -> io::Result<Box<dyn Read + Send>>;
}

/// Longest path in a `FILEDESCRIPTORW` (`cFileName` holds 260 units with the NUL).
const MAX_NAME_UNITS: usize = 259;
/// Unix epoch (1970) in FILETIME units (100 ns since 1601).
const EPOCH_AS_FILETIME: i64 = 116_444_736_000_000_000;

/// One entry Explorer is shown.
struct Shown {
    /// Its position in the source's manifest.
    index: u32,
    desc: FILEDESCRIPTORW,
    dir: bool,
    size: u64,
}

fn format(name: PCWSTR) -> u16 {
    // SAFETY: a static NUL-terminated name; registering twice gives the same
    // id. Registered ids fit in 16 bits (0xC000..=0xFFFF).
    unsafe { RegisterClipboardFormatW(name) as u16 }
}

fn filetime(mtime_ms: i64) -> FILETIME {
    let t = mtime_ms
        .saturating_mul(10_000)
        .saturating_add(EPOCH_AS_FILETIME)
        .max(0) as u64;
    FILETIME {
        dwLowDateTime: t as u32,
        dwHighDateTime: (t >> 32) as u32,
    }
}

/// The entries Explorer may see: names that pass `safe_rel_path` and fit in
/// `cFileName`, with `'\\'` separators. Others are left out (and logged).
fn shown(entries: Vec<EntryHeader>) -> Vec<Shown> {
    let limits = xfer::Limits::default();
    let flags = [FD_ATTRIBUTES, FD_FILESIZE, FD_WRITESTIME, FD_PROGRESSUI, FD_UNICODE]
        .iter()
        .fold(0u32, |acc, f| acc | f.0 as u32);
    let total = entries.len();
    let mut out = Vec::new();
    for (i, e) in entries.into_iter().enumerate() {
        if out.len() >= limits.max_entries as usize {
            log(&format!(
                "clip: only the first {} of {total} copied entries are offered",
                out.len()
            ));
            break;
        }
        if let Err(err) = xfer::safe_rel_path(&e.path, &limits) {
            log(&format!("clip: virtual file {:?} left out: {err}", e.path));
            continue;
        }
        let name: Vec<u16> = e.path.replace('/', "\\").encode_utf16().collect();
        if name.len() > MAX_NAME_UNITS {
            log(&format!("clip: virtual file {:?} left out: path too long", e.path));
            continue;
        }
        let mut desc = FILEDESCRIPTORW {
            dwFlags: flags,
            dwFileAttributes: if e.dir { FILE_ATTRIBUTE_DIRECTORY.0 } else { 0 },
            ftLastWriteTime: filetime(e.mtime_ms),
            nFileSizeHigh: (e.size >> 32) as u32,
            nFileSizeLow: e.size as u32,
            ..Default::default()
        };
        let mut file_name = [0u16; 260];
        file_name[..name.len()].copy_from_slice(&name);
        desc.cFileName = file_name;
        out.push(Shown {
            index: i as u32,
            desc,
            dir: e.dir,
            size: if e.dir { 0 } else { e.size },
        });
    }
    out
}

/// A movable global memory block holding `bytes`.
fn global(bytes: &[u8]) -> windows::core::Result<HGLOBAL> {
    // SAFETY: allocated with the needed size and written while locked; freed
    // here on failure, otherwise the caller (through STGMEDIUM) owns it.
    unsafe {
        let mem = GlobalAlloc(GMEM_MOVEABLE, bytes.len().max(1))?;
        let p = GlobalLock(mem) as *mut u8;
        if p.is_null() {
            let e = windows::core::Error::from_thread();
            _ = GlobalFree(Some(mem));
            return Err(e);
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
        _ = GlobalUnlock(mem);
        Ok(mem)
    }
}

fn hglobal_medium(mem: HGLOBAL) -> STGMEDIUM {
    STGMEDIUM {
        tymed: TYMED_HGLOBAL.0 as u32,
        u: STGMEDIUM_0 { hGlobal: mem },
        pUnkForRelease: std::mem::ManuallyDrop::new(None),
    }
}

/// The data object put on the clipboard for the peer's copied files.
/// Agile (the `implement` default): other processes' calls on it run on COM
/// threads, not the clipboard thread (OLE's own rendering of a format for a
/// non-OLE program does run there).
#[implement(IDataObject, IDataObjectAsyncCapability)]
pub(crate) struct VirtualFiles {
    src: Arc<dyn FileSource>,
    /// The checked entries, once fetched (a failed fetch is tried again on
    /// the next request).
    entries: Mutex<Option<Arc<Vec<Shown>>>>,
    in_operation: AtomicBool,
}

impl VirtualFiles {
    pub(crate) fn object(src: Arc<dyn FileSource>) -> IDataObject {
        VirtualFiles {
            src,
            entries: Mutex::new(None),
            in_operation: AtomicBool::new(false),
        }
        .into()
    }

    fn entries(&self) -> windows::core::Result<Arc<Vec<Shown>>> {
        let mut slot = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(e) = &*slot {
            return Ok(e.clone());
        }
        let list = self.src.manifest().map_err(|e| {
            log(&format!("clip: cannot get the copied file list: {e}"));
            windows::core::Error::from(E_FAIL)
        })?;
        let e = Arc::new(shown(list));
        *slot = Some(e.clone());
        Ok(e)
    }

    fn descriptor(&self) -> windows::core::Result<STGMEDIUM> {
        let entries = self.entries()?;
        let one = std::mem::size_of::<FILEDESCRIPTORW>();
        let mut bytes = Vec::with_capacity(4 + entries.len() * one);
        bytes.extend_from_slice(&(entries.len() as u32).to_le_bytes());
        for e in entries.iter() {
            // SAFETY: FILEDESCRIPTORW is plain old data (packed, no padding
            // to leave uninitialized); viewed as its bytes.
            let raw = unsafe { std::slice::from_raw_parts((&e.desc as *const FILEDESCRIPTORW).cast::<u8>(), one) };
            bytes.extend_from_slice(raw);
        }
        Ok(hglobal_medium(global(&bytes)?))
    }

    fn contents(&self, lindex: i32) -> windows::core::Result<STGMEDIUM> {
        let entries = self.entries()?;
        let entry = usize::try_from(lindex)
            .ok()
            .and_then(|i| entries.get(i))
            .filter(|e| !e.dir)
            .ok_or(windows::core::Error::from(DV_E_LINDEX))?;
        let reader = self.src.open(entry.index).map_err(|e| {
            log(&format!("clip: cannot open copied file {}: {e}", entry.index));
            windows::core::Error::from(E_FAIL)
        })?;
        let pull = Pull {
            reader,
            size: entry.size,
            pos: 0,
        };
        let stream = in_mta(pull)?;
        Ok(STGMEDIUM {
            tymed: TYMED_ISTREAM.0 as u32,
            u: STGMEDIUM_0 {
                pstm: std::mem::ManuallyDrop::new(Some(stream)),
            },
            pUnkForRelease: std::mem::ManuallyDrop::new(None),
        })
    }
}

/// Makes the stream for `pull` on a thread of the process MTA (kept alive by
/// the clipboard thread's `CoIncrementMTAUsage`) and returns a proxy to it
/// for the calling thread. Handed to Explorer, the proxy is marshaled as a
/// reference to the MTA object, so Explorer's `Read` calls go to COM's MTA
/// threads, never to the clipboard thread.
fn in_mta(pull: Pull) -> windows::core::Result<IStream> {
    // The marshaled interface crosses threads as a raw pointer (COM streams
    // made by CoMarshalInterThreadInterfaceInStream may be used anywhere).
    struct Marshaled(*mut core::ffi::c_void);
    // SAFETY: see above; the stream is only read once, by the caller.
    unsafe impl Send for Marshaled {}

    let made = std::thread::Builder::new()
        .name("clip-stream".into())
        .spawn(move || -> windows::core::Result<Marshaled> {
            // SAFETY: undone below on this thread.
            unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok()?;
            let stream: IStream = PullStream {
                inner: Mutex::new(pull),
            }
            .into();
            // SAFETY: an interface of this apartment, marshaled for another
            // thread of this process.
            let r = unsafe { CoMarshalInterThreadInterfaceInStream(&IStream::IID, &stream) }
                .map(|m| Marshaled(m.into_raw()));
            drop(stream);
            // SAFETY: matches the CoInitializeEx above. The MTA (and so the
            // object, held by its marshaled reference) outlives this thread.
            unsafe { CoUninitialize() };
            r
        })
        .map_err(|e| {
            log(&format!("clip: cannot start a stream thread: {e}"));
            windows::core::Error::from(E_FAIL)
        })?
        .join()
        .map_err(|_| windows::core::Error::from(E_FAIL))??;
    // SAFETY: the stream made above; CoGetInterfaceAndReleaseStream releases
    // its reference (so not dropped here). Read on this thread it yields a
    // proxy (or the object itself in an MTA).
    unsafe {
        let marshaled = std::mem::ManuallyDrop::new(IStream::from_raw(made.0));
        CoGetInterfaceAndReleaseStream(&*marshaled)
    }
}

/// Which of our formats `f` asks for, if its aspect and medium fit.
enum Asked {
    Descriptor,
    Contents(i32),
    DropEffect,
}

fn asked(f: *const FORMATETC) -> Result<Asked, HRESULT> {
    // SAFETY: COM passes a valid FORMATETC (or null, refused).
    let f = unsafe { f.as_ref() }.ok_or(E_POINTER)?;
    let (kind, tymed) = if f.cfFormat == format(CFSTR_FILEDESCRIPTORW) {
        (Asked::Descriptor, TYMED_HGLOBAL)
    } else if f.cfFormat == format(CFSTR_FILECONTENTS) {
        (Asked::Contents(f.lindex), TYMED_ISTREAM)
    } else if f.cfFormat == format(CFSTR_PREFERREDDROPEFFECT) {
        (Asked::DropEffect, TYMED_HGLOBAL)
    } else {
        return Err(DV_E_FORMATETC);
    };
    if f.dwAspect != DVASPECT_CONTENT.0 {
        return Err(DV_E_DVASPECT);
    }
    if f.tymed & tymed.0 as u32 == 0 {
        return Err(DV_E_TYMED);
    }
    Ok(kind)
}

fn our_formats() -> [FORMATETC; 3] {
    let f = |name, lindex, tymed: i32| FORMATETC {
        cfFormat: format(name),
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex,
        tymed: tymed as u32,
    };
    [
        f(CFSTR_FILEDESCRIPTORW, -1, TYMED_HGLOBAL.0),
        f(CFSTR_FILECONTENTS, -1, TYMED_ISTREAM.0),
        f(CFSTR_PREFERREDDROPEFFECT, -1, TYMED_HGLOBAL.0),
    ]
}

impl IDataObject_Impl for VirtualFiles_Impl {
    fn GetData(&self, f: *const FORMATETC) -> windows::core::Result<STGMEDIUM> {
        match asked(f)? {
            Asked::Descriptor => self.descriptor(),
            Asked::Contents(lindex) => self.contents(lindex),
            Asked::DropEffect => Ok(hglobal_medium(global(&DROPEFFECT_COPY.0.to_le_bytes())?)),
        }
    }

    fn GetDataHere(&self, _: *const FORMATETC, _: *mut STGMEDIUM) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn QueryGetData(&self, f: *const FORMATETC) -> HRESULT {
        match asked(f) {
            Ok(_) => S_OK,
            Err(hr) => hr,
        }
    }

    fn GetCanonicalFormatEtc(&self, f: *const FORMATETC, out: *mut FORMATETC) -> HRESULT {
        // SAFETY: COM passes a readable and a writable FORMATETC (or null).
        let Some(out) = (unsafe { out.as_mut() }) else {
            return E_POINTER;
        };
        // SAFETY: as above.
        if let Some(f) = unsafe { f.as_ref() } {
            *out = *f;
        }
        out.ptd = std::ptr::null_mut();
        DATA_S_SAMEFORMATETC
    }

    fn SetData(&self, _: *const FORMATETC, _: *const STGMEDIUM, _: BOOL) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn EnumFormatEtc(&self, direction: u32) -> windows::core::Result<IEnumFORMATETC> {
        if direction != DATADIR_GET.0 as u32 {
            return Err(E_NOTIMPL.into());
        }
        // SAFETY: a valid array; the enumerator copies it.
        unsafe { SHCreateStdEnumFmtEtc(&our_formats()) }
    }

    fn DAdvise(&self, _: *const FORMATETC, _: u32, _: Ref<IAdviseSink>) -> windows::core::Result<u32> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn DUnadvise(&self, _: u32) -> windows::core::Result<()> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn EnumDAdvise(&self) -> windows::core::Result<IEnumSTATDATA> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
}

/// Lets Explorer copy on a background thread of its own.
impl IDataObjectAsyncCapability_Impl for VirtualFiles_Impl {
    fn SetAsyncMode(&self, _: BOOL) -> windows::core::Result<()> {
        Ok(())
    }

    fn GetAsyncMode(&self) -> windows::core::Result<BOOL> {
        Ok(true.into())
    }

    fn StartOperation(&self, _: Ref<IBindCtx>) -> windows::core::Result<()> {
        self.in_operation.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn InOperation(&self) -> windows::core::Result<BOOL> {
        Ok(self.in_operation.load(Ordering::SeqCst).into())
    }

    fn EndOperation(&self, _: HRESULT, _: Ref<IBindCtx>, _: u32) -> windows::core::Result<()> {
        self.in_operation.store(false, Ordering::SeqCst);
        Ok(())
    }
}

struct Pull {
    reader: Box<dyn Read + Send>,
    /// Declared size: reading stops there, and an end before it is an error
    /// (the peer cancelled), so Explorer never keeps a cut-short file.
    size: u64,
    pos: u64,
}

impl Pull {
    /// Fills `buf` (up to the declared size); returns the count.
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let want = buf.len().min((self.size - self.pos).try_into().unwrap_or(usize::MAX));
        let mut got = 0;
        while got < want {
            match self.reader.read(&mut buf[got..want]) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "the file ended before its size",
                    ))
                }
                Ok(n) => got += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        self.pos += got as u64;
        Ok(got)
    }
}

/// One file's contents as Explorer reads them (`CFSTR_FILECONTENTS`).
/// Not agile (no free-threaded marshaler): it stays in the apartment it was
/// made in, the MTA (see [`in_mta`]), so its calls run on COM's MTA threads.
#[implement(IStream, Agile = false)]
struct PullStream {
    inner: Mutex<Pull>,
}

impl PullStream_Impl {
    fn pull(&self) -> std::sync::MutexGuard<'_, Pull> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl ISequentialStream_Impl for PullStream_Impl {
    fn Read(&self, pv: *mut core::ffi::c_void, cb: u32, pcbread: *mut u32) -> HRESULT {
        if pv.is_null() && cb > 0 {
            return E_POINTER;
        }
        let mut pull = self.pull();
        let buf: &mut [u8] = match cb {
            0 => &mut [],
            // SAFETY: COM gives a buffer of `cb` writable bytes.
            _ => unsafe { std::slice::from_raw_parts_mut(pv.cast::<u8>(), cb as usize) },
        };
        let (n, hr) = match pull.read(buf) {
            Ok(n) if n == cb as usize => (n, S_OK),
            // Fewer bytes than asked: the end of the file.
            Ok(n) => (n, S_FALSE),
            Err(e) => {
                log(&format!("clip: reading a copied file failed: {e}"));
                (0, E_FAIL)
            }
        };
        if !pcbread.is_null() {
            // SAFETY: COM passes a writable count (or null).
            unsafe { *pcbread = n as u32 };
        }
        hr
    }

    fn Write(&self, _: *const core::ffi::c_void, _: u32, _: *mut u32) -> HRESULT {
        STG_E_ACCESSDENIED
    }
}

impl IStream_Impl for PullStream_Impl {
    fn Seek(&self, distance: i64, origin: STREAM_SEEK, new_pos: *mut u64) -> windows::core::Result<()> {
        // Only "where am I" (0 from the current position, or the current
        // position from the start): the bytes come from the network, once,
        // in order.
        let pos = self.pull().pos;
        let stays = match origin {
            STREAM_SEEK_CUR => distance == 0,
            STREAM_SEEK_SET => u64::try_from(distance) == Ok(pos),
            _ => false,
        };
        if !stays {
            return Err(STG_E_INVALIDFUNCTION.into());
        }
        if !new_pos.is_null() {
            // SAFETY: COM passes a writable position (or null).
            unsafe { *new_pos = pos };
        }
        Ok(())
    }

    fn SetSize(&self, _: u64) -> windows::core::Result<()> {
        Err(STG_E_ACCESSDENIED.into())
    }

    fn CopyTo(&self, _: Ref<IStream>, _: u64, _: *mut u64, _: *mut u64) -> windows::core::Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }

    fn Commit(&self, _: &STGC) -> windows::core::Result<()> {
        Err(STG_E_ACCESSDENIED.into())
    }

    fn Revert(&self) -> windows::core::Result<()> {
        Err(STG_E_ACCESSDENIED.into())
    }

    fn LockRegion(&self, _: u64, _: u64, _: &LOCKTYPE) -> windows::core::Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }

    fn UnlockRegion(&self, _: u64, _: u64, _: u32) -> windows::core::Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }

    fn Stat(&self, st: *mut STATSTG, _: &STATFLAG) -> windows::core::Result<()> {
        // SAFETY: COM passes a writable STATSTG (or null, refused).
        let st = unsafe { st.as_mut() }.ok_or(windows::core::Error::from(E_POINTER))?;
        // No name, even if asked: callers free it with CoTaskMemFree, which
        // takes null.
        *st = STATSTG {
            r#type: STGTY_STREAM.0 as u32,
            cbSize: self.pull().size,
            grfMode: STGM_READ,
            ..Default::default()
        };
        Ok(())
    }

    fn Clone(&self) -> windows::core::Result<IStream> {
        Err(STG_E_INVALIDFUNCTION.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    struct Two;

    impl FileSource for Two {
        fn manifest(&self) -> io::Result<Vec<EntryHeader>> {
            let e = |path: &str, dir| EntryHeader {
                path: path.into(),
                dir,
                size: if dir { 0 } else { 3 },
                mtime_ms: 0,
            };
            Ok(vec![e("d", true), e("d/f", false)])
        }
        fn open(&self, _: u32) -> io::Result<Box<dyn Read + Send>> {
            Ok(Box::new(Cursor::new(b"abc".to_vec())))
        }
    }

    /// The test thread in the MTA (streams are made there; see `in_mta`).
    fn mta() {
        // SAFETY: a thread of the test harness; left initialized (it ends
        // with the test).
        _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    }

    fn contents(obj: &IDataObject, lindex: i32) -> windows::core::Result<STGMEDIUM> {
        mta();
        let f = FORMATETC {
            cfFormat: format(CFSTR_FILECONTENTS),
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex,
            tymed: TYMED_ISTREAM.0 as u32,
        };
        // SAFETY: a valid FORMATETC, on our own (in-process) object.
        unsafe { obj.GetData(&f) }
    }

    #[test]
    fn folder_and_out_of_range_are_dv_e_lindex() {
        let obj = VirtualFiles::object(Arc::new(Two));
        for i in [0, 2, -1] {
            assert_eq!(contents(&obj, i).err().map(|e| e.code()), Some(DV_E_LINDEX), "lindex {i}");
        }
        let mut m = contents(&obj, 1).unwrap();
        // SAFETY: the medium we got; its stream reference is released.
        unsafe { std::mem::ManuallyDrop::drop(&mut m.u.pstm) };
    }

    #[test]
    fn seek_only_tells_the_position() {
        let obj = VirtualFiles::object(Arc::new(Two));
        let m = contents(&obj, 1).unwrap();
        // SAFETY: taking over the medium's stream reference.
        let s = unsafe { std::mem::ManuallyDrop::into_inner(m.u.pstm) }.unwrap();
        let mut buf = [0u8; 2];
        let mut got = 0;
        // SAFETY: valid buffer and count.
        assert_eq!(unsafe { s.Read(buf.as_mut_ptr().cast(), 2, Some(&mut got)) }, S_OK);
        let mut pos = 0;
        // SAFETY: valid position out-pointer.
        unsafe { s.Seek(0, STREAM_SEEK_CUR, Some(&mut pos)) }.unwrap();
        assert_eq!(pos, 2);
        // To the current position from the start: allowed.
        pos = 0;
        // SAFETY: valid position out-pointer.
        unsafe { s.Seek(2, STREAM_SEEK_SET, Some(&mut pos)) }.unwrap();
        assert_eq!(pos, 2);
        for (d, o) in [(0, STREAM_SEEK_SET), (1, STREAM_SEEK_CUR), (3, STREAM_SEEK_SET)] {
            // SAFETY: as above.
            let e = unsafe { s.Seek(d, o, None) }.unwrap_err();
            assert_eq!(e.code(), STG_E_INVALIDFUNCTION, "seek {d} from {o:?}");
        }
        // SAFETY: valid buffer.
        let hr = unsafe { s.Write(buf.as_ptr().cast(), 1, None) };
        assert_eq!(hr, STG_E_ACCESSDENIED);
        // The last byte, then the end: fewer than asked = S_FALSE.
        let mut big = [0u8; 8];
        // SAFETY: valid buffer and count.
        assert_eq!(unsafe { s.Read(big.as_mut_ptr().cast(), 8, Some(&mut got)) }, S_FALSE);
        assert_eq!((got, big[0]), (1, b'c'));
    }

    #[test]
    fn filetime_from_unix_ms() {
        let t = filetime(1_000);
        let v = (t.dwHighDateTime as i64) << 32 | t.dwLowDateTime as i64;
        assert_eq!(v, EPOCH_AS_FILETIME + 10_000_000);
        let t = filetime(i64::MIN);
        assert_eq!((t.dwHighDateTime, t.dwLowDateTime), (0, 0));
    }

    #[test]
    fn long_paths_are_left_out() {
        let long = "가".repeat(260);
        let list = shown(vec![
            EntryHeader { path: long, dir: false, size: 1, mtime_ms: 0 },
            EntryHeader { path: "a/b".into(), dir: false, size: 1, mtime_ms: 0 },
        ]);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].index, 1);
    }

    #[test]
    fn entries_are_capped_at_max_entries() {
        let max = xfer::Limits::default().max_entries as usize;
        let many = (0..max + 5)
            .map(|i| EntryHeader { path: format!("f{i}"), dir: false, size: 0, mtime_ms: 0 })
            .collect();
        assert_eq!(shown(many).len(), max);
    }

    #[test]
    fn canonical_format_is_the_same() {
        let obj = VirtualFiles::object(Arc::new(Two));
        let f = our_formats()[0];
        let mut out = FORMATETC::default();
        // SAFETY: valid FORMATETCs.
        assert_eq!(unsafe { obj.GetCanonicalFormatEtc(&f, &mut out) }, DATA_S_SAMEFORMATETC);
        assert_eq!((out.cfFormat, out.ptd), (f.cfFormat, std::ptr::null_mut()));
    }
}
