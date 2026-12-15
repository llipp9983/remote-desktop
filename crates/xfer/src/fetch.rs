//! Clipboard files fetched on paste (a `Fetch` stream; one request per stream).
//!
//! The side whose clipboard has the files publishes an [`Offer`] (only its
//! id goes to the peer, in `ClipMsg::Files`). The peer asks on a stream of its
//! own for the entry list (`Manifest`) or for one entry's bytes (`File`); the
//! owner answers from the offer's own walked list only, never from a path the
//! peer names, and says `Gone` once the offer is no longer current.

use std::fs;
use std::future::Future;
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;

use proto::{EntryHeader, FetchMsg};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt, ReadBuf};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Storage::FileSystem::{
    FileAttributeTagInfo, GetFileInformationByHandle, GetFileInformationByHandleEx, BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
};

use crate::walk::is_name_surrogate;
use crate::wire::{read_msg, write_msg, MAX_MANIFEST, MAX_MSG};
use crate::{walk, BoxRead, BoxWrite, Duplex, Limits, LocalEntry};

/// The owner waits this long for the request on a new stream.
const REQUEST_WAIT: Duration = Duration::from_secs(15);
/// File bytes are read and written in pieces of this size.
const CHUNK: usize = 256 * 1024;

/// Files on this side's clipboard, offered to the peer under `id`.
pub struct Offer {
    pub id: u64,
    roots: Vec<PathBuf>,
    /// The roots walked (links not followed, at most `max_entries`), on the
    /// first request.
    walked: OnceLock<io::Result<Vec<LocalEntry>>>,
}

impl Offer {
    pub fn new(id: u64, roots: Vec<PathBuf>) -> Offer {
        Offer { id, roots, walked: OnceLock::new() }
    }

    /// The walked entries (walked now if this is the first use). Blocking.
    fn entries(&self) -> io::Result<&[LocalEntry]> {
        let walked = self.walked.get_or_init(|| walk(&self.roots, &Limits::default()));
        match walked {
            Ok(v) => Ok(v),
            Err(e) => Err(io::Error::new(e.kind(), e.to_string())),
        }
    }
}

impl std::fmt::Debug for Offer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Offer").field("id", &self.id).field("roots", &self.roots.len()).finish()
    }
}

/// Answers one request on `d` from the offer `current()` returns (the one
/// on the clipboard now, if any): `Manifest` -> `ManifestIs` with its walked
/// entries; `File` -> `FileIs { size }` and exactly `size` bytes of that
/// entry (a file that got shorter cuts the stream: the asker sees an error).
/// Anything not in the current offer is `Gone`. Only files of the offer's own
/// list are ever opened (shared for reading only; links refused).
pub async fn serve_fetch(d: Duplex, current: impl Fn() -> Option<Arc<Offer>>) {
    let Duplex { mut send, mut recv } = d;
    let req = match tokio::time::timeout(REQUEST_WAIT, read_msg::<FetchMsg>(&mut recv, MAX_MSG)).await {
        Ok(Ok(Some(m))) => m,
        Ok(Ok(None)) => return,
        Ok(Err(e)) => return eprintln!("xfer: fetch request: {e}"),
        Err(_) => return eprintln!("xfer: fetch: no request in time"),
    };
    let r = match req {
        FetchMsg::Manifest { offer } => serve_manifest(&mut send, current(), offer).await,
        FetchMsg::File { offer, index } => serve_file(&mut send, current(), offer, index).await,
        other => return eprintln!("xfer: fetch: unexpected request {other:?}; closed"),
    };
    match r {
        // The answer is complete: end the stream cleanly.
        Ok(()) => _ = send.shutdown().await,
        // Dropped without a clean end: the asker sees the stream cut.
        Err(e) => eprintln!("xfer: fetch: {e}"),
    }
}

/// The offer's entries if `offer` is the current one; walked off the runtime.
async fn current_entries(cur: Option<Arc<Offer>>, offer: u64) -> Option<(Arc<Offer>, usize)> {
    let cur = cur.filter(|o| o.id == offer)?;
    let walked = cur.clone();
    let n = tokio::task::spawn_blocking(move || walked.entries().map(|e| e.len())).await;
    match n {
        Ok(Ok(n)) => Some((cur, n)),
        Ok(Err(e)) => {
            eprintln!("xfer: fetch: cannot list offer {offer}: {e}");
            None
        }
        Err(e) => {
            eprintln!("xfer: fetch: listing offer {offer} failed: {e}");
            None
        }
    }
}

async fn gone(send: &mut BoxWrite) -> io::Result<()> {
    write_msg(send, &FetchMsg::Gone).await
}

async fn serve_manifest(send: &mut BoxWrite, cur: Option<Arc<Offer>>, offer: u64) -> io::Result<()> {
    let Some((cur, _)) = current_entries(cur, offer).await else {
        return gone(send).await;
    };
    let headers: Vec<EntryHeader> = match cur.entries() {
        Ok(e) => e.iter().map(|e| e.header.clone()).collect(),
        Err(_) => return gone(send).await,
    };
    let m = FetchMsg::ManifestIs(headers);
    if proto::encode(&m).len() > MAX_MANIFEST {
        eprintln!("xfer: fetch: entry list of offer {offer} too big to send");
        return gone(send).await;
    }
    write_msg(send, &m).await
}

async fn serve_file(send: &mut BoxWrite, cur: Option<Arc<Offer>>, offer: u64, index: u32) -> io::Result<()> {
    let Some((cur, n)) = current_entries(cur, offer).await else {
        return gone(send).await;
    };
    let entry = match cur.entries() {
        Ok(e) if (index as usize) < n && !e[index as usize].header.dir => e[index as usize].clone(),
        _ => return gone(send).await,
    };
    let abs = entry.abs.clone();
    let file = match tokio::task::spawn_blocking(move || open_listed(&abs)).await {
        Ok(Ok(f)) => f,
        Ok(Err(e)) => {
            eprintln!("xfer: fetch: cannot open {}: {e}", entry.abs.display());
            return gone(send).await;
        }
        Err(e) => return Err(io::Error::other(e.to_string())),
    };
    let size = entry.header.size;
    write_msg(send, &FetchMsg::FileIs { size }).await?;
    let mut file = tokio::fs::File::from_std(file);
    let mut buf = vec![0u8; CHUNK];
    let mut left = size;
    while left > 0 {
        let want = left.min(CHUNK as u64) as usize;
        let n = file.read(&mut buf[..want]).await?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, format!("{} got shorter", entry.header.path)));
        }
        send.write_all(&buf[..n]).await?;
        left -= n as u64;
    }
    Ok(())
}

/// Opens a listed file for reading, sharing it for reading only. A link
/// (symbolic link, junction: a name-surrogate reparse point) put in its place
/// since the walk is refused, never followed; other reparse points (cloud
/// files) are opened normally so their contents can be read.
fn open_listed(abs: &std::path::Path) -> io::Result<fs::File> {
    let open = |flags: u32| fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_READ.0).custom_flags(flags).open(abs);
    let f = open(FILE_FLAG_OPEN_REPARSE_POINT.0)?;
    let meta = f.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a file"));
    }
    let mut info = FILE_ATTRIBUTE_TAG_INFO::default();
    // SAFETY: a valid open handle and a correctly sized out-buffer.
    unsafe {
        GetFileInformationByHandleEx(
            HANDLE(f.as_raw_handle()),
            FileAttributeTagInfo,
            (&mut info as *mut FILE_ATTRIBUTE_TAG_INFO).cast(),
            std::mem::size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )
    }
    .map_err(io::Error::from)?;
    if info.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0 {
        return Ok(f);
    }
    if is_name_surrogate(info.ReparseTag) {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "is a link"));
    }
    // Opened again following the reparse point, so the cloud filter can
    // supply the contents. It must still be the file checked above: a swap in
    // between (e.g. a parent folder replaced by a junction) is refused. Such a
    // swap needs write access to the folders here, i.e. a local program of
    // this user, not the peer.
    let again = open(0)?;
    if file_id(&again)? != file_id(&f)? {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "changed while opening"));
    }
    Ok(again)
}

/// Volume serial number and file index: which file a handle is open on.
fn file_id(f: &fs::File) -> io::Result<(u32, u32, u32)> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: a valid open handle and out-pointer.
    unsafe { GetFileInformationByHandle(HANDLE(f.as_raw_handle()), &mut info) }.map_err(io::Error::from)?;
    Ok((info.dwVolumeSerialNumber, info.nFileIndexHigh, info.nFileIndexLow))
}

/// What the owner said instead of the expected answer.
fn not_answer(m: Option<FetchMsg>) -> io::Error {
    match m {
        Some(FetchMsg::Gone) => io::Error::new(io::ErrorKind::NotFound, "the copied files are no longer offered"),
        None => io::Error::new(io::ErrorKind::UnexpectedEof, "the peer ended the stream"),
        Some(other) => io::Error::new(io::ErrorKind::InvalidData, format!("unexpected answer {other:?}")),
    }
}

/// Sends `req` and ends our half (one request per stream).
async fn ask(d: &mut Duplex, req: &FetchMsg) -> io::Result<()> {
    write_msg(&mut d.send, req).await?;
    d.send.shutdown().await
}

/// The entry list of the peer's offer `offer`. `Gone` (no longer on the
/// peer's clipboard) is `NotFound`. Paths are untrusted.
pub async fn fetch_manifest(mut d: Duplex, offer: u64) -> io::Result<Vec<EntryHeader>> {
    ask(&mut d, &FetchMsg::Manifest { offer }).await?;
    match read_msg::<FetchMsg>(&mut d.recv, MAX_MANIFEST).await? {
        Some(FetchMsg::ManifestIs(list)) => Ok(list),
        other => Err(not_answer(other)),
    }
}

/// The bytes of entry `index` of the peer's offer `offer`: its size and a
/// reader of exactly that many bytes (the stream ending sooner is
/// `UnexpectedEof`). `Gone` is `NotFound`. Dropping the reader early cancels.
pub async fn fetch_file(mut d: Duplex, offer: u64, index: u32) -> io::Result<(u64, BoxRead)> {
    ask(&mut d, &FetchMsg::File { offer, index }).await?;
    match read_msg::<FetchMsg>(&mut d.recv, MAX_MSG).await? {
        Some(FetchMsg::FileIs { size }) => {
            let stream = (size > 0).then_some((d.recv, d.send));
            Ok((size, Box::new(Exact { stream, left: size })))
        }
        other => Err(not_answer(other)),
    }
}

/// Reads exactly `left` more bytes, then reports the end. The stream is let
/// go of as soon as the last byte is read (not when the reader is dropped):
/// the owner's side of it, and the asker's fetch slot, are free at once.
struct Exact {
    /// Receiving half, and the sending half kept so the stream is not
    /// cancelled while being read; `None` once all bytes are read.
    stream: Option<(BoxRead, BoxWrite)>,
    left: u64,
}

impl AsyncRead for Exact {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        let want = (buf.remaining() as u64).min(self.left) as usize;
        let Some((inner, _)) = self.stream.as_mut() else {
            return Poll::Ready(Ok(()));
        };
        let mut part = buf.take(want);
        match Pin::new(inner).poll_read(cx, &mut part) {
            Poll::Ready(Ok(())) => {
                let n = part.filled().len();
                if n == 0 {
                    return Poll::Ready(Err(io::Error::new(io::ErrorKind::UnexpectedEof, "file cut short by the peer")));
                }
                // SAFETY: `part` filled these bytes of `buf`'s unfilled part.
                unsafe { buf.assume_init(n) };
                buf.advance(n);
                self.left -= n as u64;
                if self.left == 0 {
                    self.stream = None;
                }
                Poll::Ready(Ok(()))
            }
            other => other,
        }
    }
}

/// `r`, where a read that gets no bytes for `idle` fails with `TimedOut`
/// (a stalled peer must not hang whoever reads).
pub fn with_idle_timeout(r: BoxRead, idle: Duration) -> BoxRead {
    Box::new(Idle { inner: r, idle, timer: None })
}

struct Idle {
    inner: BoxRead,
    idle: Duration,
    /// Armed while a read waits.
    timer: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl AsyncRead for Idle {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        if let Poll::Ready(r) = Pin::new(&mut self.inner).poll_read(cx, buf) {
            self.timer = None;
            return Poll::Ready(r);
        }
        let idle = self.idle;
        let timer = self.timer.get_or_insert_with(|| Box::pin(tokio::time::sleep(idle)));
        match timer.as_mut().poll(cx) {
            Poll::Ready(()) => {
                self.timer = None;
                Poll::Ready(Err(io::Error::new(io::ErrorKind::TimedOut, "no data from the peer")))
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

#[cfg(test)]
#[path = "fetch_tests.rs"]
mod tests;
