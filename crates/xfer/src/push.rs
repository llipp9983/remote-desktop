//! Sending files and folders to the peer (a `Push` stream) and receiving them.
//!
//! Sender: `Begin` -> waits for `Accept`/`Reject` -> per entry `Entry` (a
//! file's exact bytes follow) -> `End` -> shutdown -> waits for
//! `Done`/`Failed`. Either side cancels by dropping its [`Duplex`] without a
//! shutdown; the other side then sees a reset or an early end.

use std::collections::HashSet;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use proto::{EntryHeader, PushMsg, Refusal};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use windows::core::PCWSTR;
use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

use crate::unique::wide;
use crate::walk::is_too_many;
use crate::wire::{read_msg, write_msg, MAX_MSG};
use crate::{safe_rel_path, walk, BoxRead, BoxWrite, CancellationToken, Duplex, Limits, LocalEntry, Progress, Staging};

/// File bytes are read and written in pieces of this size.
const CHUNK: usize = 256 * 1024;
/// After a failed write, how long the sender waits for the receiver's reason
/// (`Reject` / `Failed`) before reporting the write error itself.
const REASON_WAIT: Duration = Duration::from_secs(2);

/// Why a push did not complete. `Display` is the text the viewer shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PushError {
    /// The receiver turned the push down before anything was sent.
    Refused(Refusal),
    /// This side cancelled.
    Cancelled,
    /// The other side cancelled (or gave up) mid-way.
    PeerCancelled,
    /// A local file could not be read (its relative path); the push stops.
    Read(String),
    /// The receiver could not save what was sent.
    Save(Refusal),
    Connection,
    Protocol,
}

fn refusal_text(r: &Refusal) -> &'static str {
    match r {
        Refusal::NoUser => "상대 컴퓨터에 로그인한 사용자가 없어 파일을 받을 수 없습니다",
        Refusal::Busy => "상대 PC가 다른 파일을 받는 중입니다. 잠시 후 다시 보내세요",
        Refusal::DiskFull => "상대 PC의 디스크 공간이 부족합니다",
        Refusal::BadName => "받을 수 없는 이름의 파일이 있습니다",
        Refusal::TooMany => "파일이 너무 많습니다 (최대 100,000개)",
        Refusal::SaveFailed => "상대 PC에서 파일을 저장하지 못했습니다",
    }
}

impl fmt::Display for PushError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PushError::Refused(r) | PushError::Save(r) => f.write_str(refusal_text(r)),
            PushError::Cancelled => f.write_str("취소했습니다"),
            PushError::PeerCancelled => f.write_str("상대 PC에서 받기를 취소했습니다"),
            PushError::Read(name) => write!(f, "파일을 읽지 못했습니다: {name}"),
            PushError::Connection => f.write_str("연결이 끊어졌습니다"),
            PushError::Protocol => f.write_str("상대 PC와 주고받는 중 오류가 났습니다"),
        }
    }
}

impl std::error::Error for PushError {}

/// What a push will send.
#[derive(Debug, Clone)]
pub struct PushPlan {
    pub entries: Vec<LocalEntry>,
    pub total_bytes: u64,
    /// For the transfer list: the top-level name, or `"{first} 외 {n-1}개"`.
    pub label: String,
}

/// A root's name as the user knows it (its last component).
fn root_name(root: &Path) -> String {
    let clean: PathBuf = root.components().collect();
    match clean.file_name() {
        Some(n) => n.to_string_lossy().into_owned(),
        None => root.display().to_string(),
    }
}

/// Lists what `roots` would send. An unreadable root is `Read(its name)`;
/// more than `limits.max_entries` entries is `Refused(TooMany)` (the words
/// the receiver would use); nothing to send at all (e.g. only links) is
/// `Read(first root's name)`, so no empty push is started.
pub fn plan_push(roots: &[PathBuf], limits: &Limits) -> Result<PushPlan, PushError> {
    let first = roots.first().map(|r| root_name(r)).unwrap_or_default();
    let entries = walk(roots, limits).map_err(|e| {
        if is_too_many(&e) {
            return PushError::Refused(Refusal::TooMany);
        }
        // walk does not say which root failed: find the first that cannot be read.
        let bad = roots.iter().find(|r| {
            let clean: PathBuf = r.components().collect();
            match std::fs::symlink_metadata(&clean) {
                Err(_) => true,
                Ok(m) => clean.file_name().is_none() || (m.is_dir() && std::fs::read_dir(&clean).is_err()),
            }
        });
        let name = bad.map(|r| root_name(r)).unwrap_or_else(|| first.clone());
        eprintln!("xfer: cannot list {name}: {e}");
        PushError::Read(name)
    })?;
    if entries.is_empty() {
        eprintln!("xfer: nothing to send (links are skipped)");
        return Err(PushError::Read(first));
    }
    let total_bytes = entries.iter().fold(0u64, |sum, e| sum.saturating_add(e.header.size));
    let tops: Vec<&str> =
        entries.iter().map(|e| e.header.path.as_str()).filter(|p| !p.contains('/')).collect();
    let label = match tops.len() {
        0 | 1 => tops.first().copied().unwrap_or_default().to_owned(),
        n => format!("{} 외 {}개", tops[0], n - 1),
    };
    Ok(PushPlan { entries, total_bytes, label })
}

/// A network read/write error, as the transfer's outcome.
fn net_error(e: io::Error) -> PushError {
    match e.kind() {
        io::ErrorKind::ConnectionReset
        | io::ErrorKind::BrokenPipe
        | io::ErrorKind::UnexpectedEof
        | io::ErrorKind::ConnectionAborted => PushError::PeerCancelled,
        io::ErrorKind::InvalidData => {
            eprintln!("xfer: bad message: {e}");
            PushError::Protocol
        }
        _ => {
            eprintln!("xfer: connection: {e}");
            PushError::Connection
        }
    }
}

/// The next message; the stream ending first means the peer gave up.
async fn next_msg(recv: &mut BoxRead) -> Result<PushMsg, PushError> {
    match read_msg::<PushMsg>(recv, MAX_MSG).await {
        Ok(Some(m)) => Ok(m),
        Ok(None) => Err(PushError::PeerCancelled),
        Err(e) => Err(net_error(e)),
    }
}

fn unexpected(m: &PushMsg) -> PushError {
    eprintln!("xfer: unexpected push message {m:?}");
    PushError::Protocol
}

/// Sends `plan`. Progress counts file bytes written to the stream. Cancelled
/// (or failing to read a local file), the stream is dropped without a clean
/// end, so the receiver discards everything.
pub async fn send_push(
    plan: &PushPlan,
    d: Duplex,
    progress: &Progress,
    cancel: &CancellationToken,
) -> Result<Vec<String>, PushError> {
    progress.total.store(plan.total_bytes, Ordering::Relaxed);
    progress.done.store(0, Ordering::Relaxed);
    let Duplex { mut send, mut recv } = d;
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(PushError::Cancelled),
        r = send_all(plan, &mut send, &mut recv, progress) => r,
    }
}

/// A write failed: the receiver may have said why before it stopped reading.
async fn write_failed(recv: &mut BoxRead, e: io::Error) -> PushError {
    match tokio::time::timeout(REASON_WAIT, read_msg::<PushMsg>(recv, MAX_MSG)).await {
        Ok(Ok(Some(PushMsg::Reject(r)))) => PushError::Refused(r),
        Ok(Ok(Some(PushMsg::Failed(r)))) => PushError::Save(r),
        _ => net_error(e),
    }
}

fn read_failed(h: &EntryHeader, e: io::Error) -> PushError {
    eprintln!("xfer: cannot read {}: {e}", h.path);
    PushError::Read(h.path.clone())
}

async fn send_all(
    plan: &PushPlan,
    send: &mut BoxWrite,
    recv: &mut BoxRead,
    progress: &Progress,
) -> Result<Vec<String>, PushError> {
    let entries = u32::try_from(plan.entries.len()).unwrap_or(u32::MAX);
    if let Err(e) = write_msg(send, &PushMsg::Begin { entries, total_bytes: plan.total_bytes }).await {
        return Err(write_failed(recv, e).await);
    }
    match next_msg(recv).await? {
        PushMsg::Accept => {}
        PushMsg::Reject(r) => return Err(PushError::Refused(r)),
        other => return Err(unexpected(&other)),
    }
    let mut buf = vec![0u8; CHUNK];
    for entry in &plan.entries {
        let h = &entry.header;
        // Opened before its header goes out: a file that is gone, locked or
        // not a readable file (e.g. an app execution alias) stops the push.
        let mut file = match h.dir {
            true => None,
            false => Some(tokio::fs::File::open(&entry.abs).await.map_err(|e| read_failed(h, e))?),
        };
        if let Err(e) = write_msg(send, &PushMsg::Entry(h.clone())).await {
            return Err(write_failed(recv, e).await);
        }
        if let Some(file) = &mut file {
            let mut left = h.size;
            while left > 0 {
                let want = left.min(CHUNK as u64) as usize;
                let n = file.read(&mut buf[..want]).await.map_err(|e| read_failed(h, e))?;
                if n == 0 {
                    return Err(read_failed(h, io::Error::new(io::ErrorKind::UnexpectedEof, "shorter than listed")));
                }
                if let Err(e) = send.write_all(&buf[..n]).await {
                    return Err(write_failed(recv, e).await);
                }
                left -= n as u64;
                progress.done.fetch_add(n as u64, Ordering::Relaxed);
            }
        }
    }
    if let Err(e) = write_msg(send, &PushMsg::End).await {
        return Err(write_failed(recv, e).await);
    }
    if let Err(e) = send.shutdown().await {
        return Err(write_failed(recv, e).await);
    }
    match next_msg(recv).await? {
        PushMsg::Done { saved } => Ok(saved),
        PushMsg::Failed(r) => Err(PushError::Save(r)),
        other => Err(unexpected(&other)),
    }
}

/// Answers a push stream with `Reject(r)` and ends it (its `Begin` need not
/// have been read).
pub async fn refuse_push(mut d: Duplex, r: Refusal) {
    if let Err(e) = write_msg(&mut d.send, &PushMsg::Reject(r)).await {
        eprintln!("xfer: refusal not sent: {e}");
        return;
    }
    _ = d.send.shutdown().await;
}

/// Receives a push into `dest`: everything goes into a hidden staging folder
/// and only gets its final (never overwriting) names after `End`. On any
/// failure or cancel the staging folder is deleted. Turning the push down
/// returns `Refused`; a save failure `Save` (the sender is told either way).
/// `Save(SaveFailed)` / `Save(DiskFull)` after `End` can mean some top-level
/// items were already moved to their final names in `dest` (they stay).
///
/// Cancel with the token; aborting the task may leave a file being written,
/// which can keep the staging folder from being deleted.
pub async fn receive_push(
    dest: &Path,
    d: Duplex,
    limits: &Limits,
    cancel: &CancellationToken,
) -> Result<Vec<String>, PushError> {
    let Duplex { mut send, mut recv } = d;
    let mut rx = Receiver { file: None, staging: None };
    let r = rx.run(dest, &mut recv, &mut send, limits, cancel).await;
    // An open file must be closed before its folder can be deleted.
    rx.close_file().await;
    drop(rx.staging.take());
    let reply = match &r {
        Ok(saved) => Some(PushMsg::Done { saved: saved.clone() }),
        Err(PushError::Refused(why)) => Some(PushMsg::Reject(why.clone())),
        Err(PushError::Save(why)) => Some(PushMsg::Failed(why.clone())),
        // Cancelled / broken: drop the stream without a clean end.
        Err(_) => None,
    };
    if let Some(reply) = reply {
        match write_msg(&mut send, &reply).await {
            Ok(()) => _ = send.shutdown().await,
            Err(e) => eprintln!("xfer: push answer not sent: {e}"),
        }
    }
    if let Err(e) = &r {
        eprintln!("xfer: push not received: {e:?}");
    }
    r
}

/// What a receive keeps open, so it can be closed before the cleanup.
/// Field order matters: fields drop in declaration order, so if the future is
/// dropped mid-way the open file goes before the staging folder is deleted.
struct Receiver {
    file: Option<tokio::fs::File>,
    staging: Option<Staging>,
}

/// Waits for `fut` unless `cancel` fires first.
async fn or_cancel<T>(cancel: &CancellationToken, fut: impl std::future::Future<Output = T>) -> Result<T, PushError> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(PushError::Cancelled),
        r = fut => Ok(r),
    }
}

fn is_disk_full(e: &io::Error) -> bool {
    // ERROR_HANDLE_DISK_FULL = 39, ERROR_DISK_FULL = 112.
    e.kind() == io::ErrorKind::StorageFull || matches!(e.raw_os_error(), Some(39 | 112))
}

/// A local save error, as the refusal told to the sender.
fn save_refusal(e: &io::Error) -> Refusal {
    eprintln!("xfer: save failed: {e}");
    if is_disk_full(e) {
        Refusal::DiskFull
    } else if e.kind() == io::ErrorKind::AlreadyExists {
        Refusal::BadName
    } else {
        Refusal::SaveFailed
    }
}

/// Free bytes on `dest`'s drive available to this user.
fn free_bytes(dest: &Path, limits: &Limits) -> io::Result<u64> {
    if let Some(free) = limits.free_bytes_override {
        return Ok(free);
    }
    // GetDiskFreeSpaceExW wants a directory name ending in a backslash.
    let mut dir = dest.as_os_str().to_owned();
    if !dir.to_string_lossy().ends_with(['\\', '/']) {
        dir.push("\\");
    }
    let w = wide(Path::new(&dir));
    let mut free = 0u64;
    // SAFETY: `w` is NUL-terminated and outlives the call; `free` is a valid out-pointer.
    unsafe { GetDiskFreeSpaceExW(PCWSTR(w.as_ptr()), Some(&mut free), None, None) }.map_err(io::Error::from)?;
    Ok(free)
}

fn system_time(ms: i64) -> Option<SystemTime> {
    if ms >= 0 {
        UNIX_EPOCH.checked_add(Duration::from_millis(ms as u64))
    } else {
        UNIX_EPOCH.checked_sub(Duration::from_millis(ms.unsigned_abs()))
    }
}

impl Receiver {
    async fn close_file(&mut self) {
        if let Some(mut f) = self.file.take() {
            // Waits for a write still in flight; then the handle closes on drop.
            _ = f.flush().await;
            drop(f.into_std().await);
        }
    }

    async fn run(
        &mut self,
        dest: &Path,
        recv: &mut BoxRead,
        send: &mut BoxWrite,
        limits: &Limits,
        cancel: &CancellationToken,
    ) -> Result<Vec<String>, PushError> {
        let (entries, total) = match or_cancel(cancel, next_msg(recv)).await?? {
            PushMsg::Begin { entries, total_bytes } => (entries, total_bytes),
            other => return Err(unexpected(&other)),
        };
        if entries > limits.max_entries {
            return Err(PushError::Refused(Refusal::TooMany));
        }
        match free_bytes(dest, limits) {
            Ok(free) if total.saturating_add(limits.reserve_bytes) > free => {
                return Err(PushError::Refused(Refusal::DiskFull));
            }
            Ok(_) => {}
            // Unknown: go ahead; a real shortage shows up as DiskFull on write.
            Err(e) => eprintln!("xfer: free space of {} unknown ({e}); not checked", dest.display()),
        }
        let staging = Staging::create(dest).map_err(|e| PushError::Refused(save_refusal(&e)))?;
        let root = staging.path().to_owned();
        self.staging = Some(staging);
        write_msg(send, &PushMsg::Accept).await.map_err(net_error)?;

        let bad_name = || PushError::Save(Refusal::BadName);
        let save = |e: io::Error| PushError::Save(save_refusal(&e));
        // Lower-cased '/'-joined paths (Windows names ignore case).
        let mut seen: HashSet<String> = HashSet::new();
        let mut dirs: HashSet<String> = HashSet::new();
        let mut tops: Vec<String> = Vec::new();
        let (mut count, mut received) = (0u32, 0u64);
        let mut buf = vec![0u8; CHUNK];
        loop {
            let h = match or_cancel(cancel, next_msg(recv)).await?? {
                PushMsg::Entry(h) => h,
                PushMsg::End => break,
                other => return Err(unexpected(&other)),
            };
            count += 1;
            if count > entries {
                eprintln!("xfer: more entries than the {entries} announced");
                return Err(PushError::Protocol);
            }
            let rel = safe_rel_path(&h.path, limits).map_err(|e| {
                eprintln!("xfer: refused name {:?}: {e}", h.path);
                bad_name()
            })?;
            let parts: Vec<String> = rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
            let key = parts.join("/").to_lowercase();
            if !seen.insert(key.clone()) {
                eprintln!("xfer: refused repeated name {:?}", h.path);
                return Err(bad_name());
            }
            match parts.len() {
                1 => tops.push(parts[0].clone()),
                n => {
                    if !dirs.contains(&parts[..n - 1].join("/").to_lowercase()) {
                        eprintln!("xfer: refused {:?}: its folder was not sent first", h.path);
                        return Err(bad_name());
                    }
                }
            }
            let abs = root.join(&rel);
            if h.dir {
                tokio::fs::create_dir(&abs).await.map_err(save)?;
                dirs.insert(key);
                continue;
            }
            if h.size > total - received {
                eprintln!("xfer: more bytes than the {total} announced");
                return Err(PushError::Protocol);
            }
            let file = tokio::fs::OpenOptions::new().write(true).create_new(true).open(&abs).await.map_err(save)?;
            let file = self.file.insert(file);
            let mut left = h.size;
            while left > 0 {
                let want = left.min(CHUNK as u64) as usize;
                let n = or_cancel(cancel, recv.read(&mut buf[..want])).await?.map_err(net_error)?;
                if n == 0 {
                    return Err(PushError::PeerCancelled);
                }
                file.write_all(&buf[..n]).await.map_err(save)?;
                left -= n as u64;
            }
            received += h.size;
            // Surfaces the last write's error; then the handle is closed.
            file.flush().await.map_err(save)?;
            let file = self.file.take().expect("just written").into_std().await;
            if let Some(t) = system_time(h.mtime_ms) {
                if let Err(e) = file.set_modified(t) {
                    eprintln!("xfer: time of {:?} not set: {e}", h.path);
                }
            }
        }
        let staging = self.staging.take().expect("created above");
        staging.finish(&tops).map_err(|e| {
            let saved = e.get_ref().and_then(|e| e.downcast_ref::<crate::FinishError>()).map(|f| f.saved.clone());
            eprintln!("xfer: final names failed ({e}); already saved: {saved:?}");
            save(e)
        })
    }
}

#[cfg(test)]
#[path = "push_tests.rs"]
mod tests;
