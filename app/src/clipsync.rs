//! Clipboard sync glue, the same on both ends: the local clipboard
//! ([`clip::Clipboard`]) <-> [`ClipMsg`]s <-> the peer. On the wire the
//! messages travel on the viewer-opened `Clip` stream (service mode: relayed
//! by the agent to the user helper's pipe one message at a time).
//!
//! No ping-pong: the clipboard thread does not report changes this process
//! made (what came from the peer), and [`TextEcho`] skips text the peer is
//! already known to have (two processes on one PC share one clipboard).
//!
//! Clipboard files: copied files are announced as `ClipMsg::Files { offer }`
//! only (no paths); the peer puts delayed virtual files on its clipboard and
//! fetches the list and each file's bytes over `Fetch` streams when something
//! pastes ([`RemoteFiles`]). This side answers those from its current
//! [`ClipOffers`] only.
use crate::log;
use clip::{Clipboard, FileSource, LocalClip};
use proto::{features, ClipMsg, EntryHeader, StreamKind};
use session::{StreamHandler, Streams, STREAM_UNKNOWN};
use std::future::Future;
use std::io::{self, Read};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::runtime::Handle;
use tokio::sync::{broadcast, mpsc, OwnedSemaphorePermit, Semaphore};
use xfer::{read_msg, write_msg, BoxRead, Duplex, Offer, MAX_IMAGE, MAX_TEXT};

pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;

/// The peer's `Features` bits as a clipboard sync sees them; the service
/// mode's helper learns them from the agent after the sync started.
pub type PeerBits = Arc<AtomicU32>;

pub fn peer_bits(bits: u32) -> PeerBits {
    Arc::new(AtomicU32::new(bits))
}

/// Fetch streams one clipboard sync has open at once (the link allows 16
/// bidirectional streams per direction, one of them the control stream):
/// more wait for a free one.
pub const MAX_FETCHES: usize = 4;
/// Getting the peer's file list (stream, request, answer) gives up after this.
pub const MANIFEST_WAIT: Duration = Duration::from_secs(15);
/// Starting a file (a free fetch slot, stream, request, answer) gives up after this.
pub const FILE_OPEN_WAIT: Duration = Duration::from_secs(15);
/// A file read that gets no bytes for this long fails (Explorer then stops).
pub const READ_IDLE: Duration = Duration::from_secs(15);

/// Viewer: how long to wait for the host's `Features` before going without
/// clipboard sync for the session.
pub const VIEWER_FEATURES_WAIT: Duration = Duration::from_secs(2);
/// Largest clipboard message read from the peer (text or a picture, plus
/// framing).
pub const MAX_CLIP_MSG: usize = if MAX_IMAGE > MAX_TEXT { MAX_IMAGE } else { MAX_TEXT } + 1024;
/// Messages queued each way.
const QUEUE: usize = 16;

/// Starts this process's clipboard thread, its failures going to our log;
/// `None` (logged, `who` = log prefix) if it cannot start: no clipboard sync.
pub fn start_clipboard(who: &str) -> Option<Clipboard> {
    clip::set_log(crate::logfile::write);
    match Clipboard::start() {
        Ok(c) => Some(c),
        Err(e) => {
            log!("{who}: {e}; clipboard sync off");
            None
        }
    }
}

/// Opens a `Fetch` stream to the peer (clipboard files).
pub trait FetchOpener: Send + Sync + 'static {
    fn open_fetch(&self) -> BoxFuture<io::Result<Duplex>>;
}

/// [`FetchOpener`] over the session's QUIC connection.
pub struct QuicOpener(pub Streams);

impl FetchOpener for QuicOpener {
    fn open_fetch(&self) -> BoxFuture<io::Result<Duplex>> {
        let streams = self.0.clone();
        Box::pin(async move {
            let (send, recv) = streams
                .open(StreamKind::Fetch)
                .await
                .map_err(|e| io::Error::other(e.to_string()))?;
            Ok(xfer::quic::duplex_of(send, recv))
        })
    }
}

/// The message for local clipboard text, if it goes to the peer: the peer
/// announced [`features::CLIP_TEXT`] and the text is at most [`MAX_TEXT`] bytes.
/// (Plain text only; the bridge uses [`outgoing`].)
#[cfg(test)]
pub fn outgoing_text(s: String, peer_features: u32) -> Option<ClipMsg> {
    outgoing(s, false, peer_features)
}

/// [`outgoing_text`]; `private` text goes as `ClipMsg::PrivateText`.
pub fn outgoing(s: String, private: bool, peer_features: u32) -> Option<ClipMsg> {
    if peer_features & features::CLIP_TEXT == 0 || s.len() > MAX_TEXT {
        return None;
    }
    Some(match private {
        true => ClipMsg::PrivateText(s),
        false => ClipMsg::Text(s),
    })
}

/// Remembers the text both sides are known to have (the last sent or
/// received), so the same text is not sent again. Needed when both processes
/// share one clipboard (two portable apps on one PC): each one sees the
/// other's change as a change by another process. (Cost: copying the same
/// text again after the peer's clipboard changed to something that is not
/// synced, e.g. a picture, does not resend it.)
/// Pictures are remembered the same way, by a hash of their PNG (the
/// Snipping Tool also reports one capture more than once).
#[derive(Debug, Default)]
pub struct TextEcho {
    last: Option<String>,
    last_image: Option<u64>,
}

fn image_key(png: &[u8]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    png.hash(&mut h);
    h.finish()
}

impl TextEcho {
    /// The peer's clipboard now holds something else (files).
    pub fn forget(&mut self) {
        self.last = None;
        self.last_image = None;
    }

    /// Local text `s` should go to the peer (it does not have it yet).
    pub fn should_send(&self, s: &str) -> bool {
        self.last.as_deref() != Some(s)
    }

    /// `s` went to the peer or came from it.
    pub fn shared(&mut self, s: &str) {
        self.last = Some(s.to_string());
        self.last_image = None;
    }

    /// The local picture `png` should go to the peer.
    pub fn should_send_image(&self, png: &[u8]) -> bool {
        self.last_image != Some(image_key(png))
    }

    /// The picture `png` went to the peer or came from it.
    pub fn shared_image(&mut self, png: &[u8]) {
        self.last = None;
        self.last_image = Some(image_key(png));
    }
}

/// The message for a local picture, if it goes to the peer: the peer takes
/// pictures ([`features::CLIP_IMAGE`]) and it is at most [`MAX_IMAGE`] bytes.
pub fn outgoing_image(png: Vec<u8>, peer_features: u32) -> Option<ClipMsg> {
    (peer_features & features::CLIP_IMAGE != 0 && !png.is_empty() && png.len() <= MAX_IMAGE)
        .then_some(ClipMsg::Image(png))
}

/// The files this side offers the peer: at most one offer, the files last
/// copied here. Pure state (see [`ClipOffers`] for the shared one).
#[derive(Debug)]
pub struct OfferState {
    last_id: u64,
    current: Option<Arc<Offer>>,
}

impl Default for OfferState {
    /// Ids start at a random point: a restarted helper must not reuse an id
    /// the viewer may still hold for an older offer.
    fn default() -> Self {
        OfferState { last_id: rand::random(), current: None }
    }
}

impl OfferState {
    /// Files were copied here: they become the current offer (replacing an
    /// older one) and the announcement for the peer is returned, if the peer
    /// takes clipboard files ([`features::CLIP_FILES`]); otherwise nothing is
    /// offered at all.
    pub fn local_files(&mut self, paths: Vec<PathBuf>, peer_features: u32) -> Option<ClipMsg> {
        if peer_features & features::CLIP_FILES == 0 || paths.is_empty() {
            self.current = None;
            return None;
        }
        self.last_id = self.last_id.wrapping_add(1);
        let count = u32::try_from(paths.len()).unwrap_or(u32::MAX);
        self.current = Some(Arc::new(Offer::new(self.last_id, paths)));
        Some(ClipMsg::Files { offer: self.last_id, count })
    }

    /// The local clipboard changed to something else (or the sync ended):
    /// the old offer is no longer fetchable.
    pub fn clear(&mut self) {
        self.current = None;
    }

    pub fn current(&self) -> Option<Arc<Offer>> {
        self.current.clone()
    }
}

/// [`OfferState`] shared by the clipboard sync (which publishes offers) and
/// the `Fetch` streams the peer opens (served from it). Exists for the whole
/// session, so a `Fetch` arriving before the sync started is answered `Gone`.
#[derive(Clone, Default)]
pub struct ClipOffers(Arc<Mutex<OfferState>>);

impl ClipOffers {
    fn with<T>(&self, f: impl FnOnce(&mut OfferState) -> T) -> T {
        f(&mut self.0.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// Answers one `Fetch` stream from the peer from the current offer. Must
    /// be called inside the runtime.
    pub fn serve(&self, d: Duplex) {
        let offers = self.clone();
        tokio::spawn(xfer::serve_fetch(d, move || offers.with(|s| s.current())));
    }
}

/// Side streams the host opens to the viewer: only `Fetch` (clipboard files
/// pasted on the host), served from the viewer's offers.
pub struct FetchHandler(pub ClipOffers);

impl StreamHandler for FetchHandler {
    fn on_stream(&self, kind: StreamKind, send: quinn::SendStream, mut recv: quinn::RecvStream, _streams: Streams) {
        match kind {
            StreamKind::Fetch => self.0.serve(xfer::quic::duplex_of(send, recv)),
            other => {
                log!("viewer: side stream {other:?} not handled here; stopped");
                _ = recv.stop(STREAM_UNKNOWN.into());
            }
        }
    }
}

/// Time limits of [`RemoteFiles`] (tests shorten them).
#[derive(Debug, Clone, Copy)]
struct Waits {
    manifest: Duration,
    open: Duration,
    idle: Duration,
}

const WAITS: Waits = Waits {
    manifest: MANIFEST_WAIT,
    open: FILE_OPEN_WAIT,
    idle: READ_IDLE,
};

/// The peer's copied files (offer `offer`) as virtual files on our clipboard.
/// Called by COM on threads that are not the runtime's (blocking there is
/// fine); never waits on the clipboard thread; every wait is bounded, and a
/// failure is an error (Explorer stops).
struct RemoteFiles {
    offer: u64,
    opener: Arc<dyn FetchOpener>,
    rt: Handle,
    slots: Arc<Semaphore>,
    waits: Waits,
}

/// Runs `fut` on the runtime from a thread outside it. Refused on a runtime
/// thread (blocking there would panic) and when the runtime is going away.
fn block<T>(rt: &Handle, fut: impl Future<Output = io::Result<T>>) -> io::Result<T> {
    if Handle::try_current().is_ok() {
        return Err(io::Error::other("clipboard files read on a runtime thread"));
    }
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| rt.block_on(fut)))
        .unwrap_or_else(|_| Err(io::Error::other("the network runtime is gone")))
}

fn timed_out(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, format!("{what}: no answer in time"))
}

impl FileSource for RemoteFiles {
    fn manifest(&self) -> io::Result<Vec<EntryHeader>> {
        let work = async {
            let _slot = self.slots.acquire().await.map_err(io::Error::other)?;
            let d = self.opener.open_fetch().await?;
            xfer::fetch_manifest(d, self.offer).await
        };
        block(&self.rt, async {
            tokio::time::timeout(self.waits.manifest, work)
                .await
                .map_err(|_| timed_out("file list"))?
        })
    }

    fn open(&self, index: u32) -> io::Result<Box<dyn Read + Send>> {
        // The stream is opened on the first read: a reader Explorer holds but
        // does not read takes no stream (nor fetch slot).
        Ok(Box::new(RemoteReader {
            offer: self.offer,
            index,
            opener: self.opener.clone(),
            rt: self.rt.clone(),
            slots: self.slots.clone(),
            waits: self.waits,
            open: None,
            left: 0,
            done: false,
        }))
    }
}

/// One file's bytes from the peer, for a blocking reader.
struct RemoteReader {
    offer: u64,
    index: u32,
    opener: Arc<dyn FetchOpener>,
    rt: Handle,
    slots: Arc<Semaphore>,
    waits: Waits,
    /// The stream once opened, with the fetch slot it holds.
    open: Option<(BoxRead, OwnedSemaphorePermit)>,
    /// Bytes still to come from the open stream (its declared size minus
    /// what was read): at 0 the stream and slot are let go of, even if the
    /// reader never asks again (Explorer stops at the size it was told).
    left: u64,
    /// All bytes were read: the stream and its slot are let go of at once
    /// (Explorer may hold readers it is done with), later reads are the end.
    done: bool,
}

impl Read for RemoteReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.done || buf.is_empty() {
            return Ok(0);
        }
        let rt = self.rt.clone();
        block(&rt, async {
            if self.open.is_none() {
                let work = async {
                    let slot = self.slots.clone().acquire_owned().await.map_err(io::Error::other)?;
                    let d = self.opener.open_fetch().await?;
                    let (size, r) = xfer::fetch_file(d, self.offer, self.index).await?;
                    io::Result::Ok((xfer::with_idle_timeout(r, self.waits.idle), slot, size))
                };
                let opened = tokio::time::timeout(self.waits.open, work)
                    .await
                    .map_err(|_| timed_out("copied file"))??;
                let (r, slot, size) = opened;
                self.open = Some((r, slot));
                self.left = size;
            }
            let (r, _) = self.open.as_mut().expect("opened above");
            let n = r.read(buf).await?;
            self.left = self.left.saturating_sub(n as u64);
            if n == 0 || self.left == 0 {
                self.open = None;
                self.done = true;
            }
            Ok(n)
        })
    }
}

/// Frames <-> channels for a clipboard stream (or pipe): messages put on the
/// returned sender are written to `d`; messages read from `d` come out of the
/// receiver, which ends when the peer ends the stream (or on a bad frame).
/// Dropping both ends the stream cleanly. Must be called inside the runtime.
pub fn clip_channels(d: Duplex) -> (mpsc::Sender<ClipMsg>, mpsc::Receiver<ClipMsg>) {
    let Duplex { mut send, mut recv } = d;
    let (out_tx, mut out_rx) = mpsc::channel::<ClipMsg>(QUEUE);
    let (in_tx, in_rx) = mpsc::channel::<ClipMsg>(QUEUE);
    tokio::spawn(async move {
        while let Some(m) = out_rx.recv().await {
            if write_msg(&mut send, &m).await.is_err() {
                return;
            }
        }
        _ = send.shutdown().await;
    });
    tokio::spawn(async move {
        loop {
            let m = tokio::select! {
                m = read_msg::<ClipMsg>(&mut recv, MAX_CLIP_MSG) => m,
                _ = in_tx.closed() => return,
            };
            match m {
                Ok(Some(m)) => {
                    if in_tx.send(m).await.is_err() {
                        return;
                    }
                }
                Ok(None) => return,
                Err(e) => return log!("clipboard: stream: {e}"),
            }
        }
    });
    (out_tx, in_rx)
}

/// Syncs the local clipboard with one peer. Dropping it stops the sync.
pub struct ClipBridge {
    task: tokio::task::JoinHandle<()>,
    offers: ClipOffers,
}

impl ClipBridge {
    /// Local text goes to the peer as `ClipMsg::Text` (if [`outgoing_text`]
    /// allows it; too long is only logged); the peer's text goes on the local
    /// clipboard. Locally copied files become the current offer in `offers`
    /// and are announced if the peer takes them; the peer's announced files go
    /// on the local clipboard as virtual files fetched with `opener`. Ends
    /// when `from_peer` ends. Must be called inside the runtime.
    pub fn start(
        clip: Clipboard,
        to_peer: mpsc::Sender<ClipMsg>,
        from_peer: mpsc::Receiver<ClipMsg>,
        opener: Arc<dyn FetchOpener>,
        offers: ClipOffers,
        peer: PeerBits,
    ) -> ClipBridge {
        let local = clip.subscribe();
        offers.with(|s| s.clear());
        let link = Link { to_peer, opener, offers: offers.clone(), peer };
        ClipBridge {
            task: tokio::spawn(run(clip, local, from_peer, link)),
            offers,
        }
    }

    /// The viewer's side: once the host's `Features` are known (at most
    /// [`VIEWER_FEATURES_WAIT`]) and include [`features::CLIP_TEXT`], opens the
    /// `Clip` stream and syncs over it until the session ends. `offers`: the
    /// ones [`FetchHandler`] serves. Must be called inside the runtime.
    pub fn for_viewer(clip: Clipboard, streams: Streams, offers: ClipOffers) -> ClipBridge {
        let local = clip.subscribe();
        offers.with(|s| s.clear());
        let task_offers = offers.clone();
        let task = tokio::spawn(async move {
            let bits = streams.wait_peer_features(VIEWER_FEATURES_WAIT).await;
            if bits & features::CLIP_TEXT == 0 {
                return;
            }
            let (send, recv) = match streams.open(StreamKind::Clip).await {
                Ok(s) => s,
                Err(e) => return log!("viewer: clipboard stream: {e}"),
            };
            log!("viewer: clipboard sync on");
            let (to_peer, from_peer) = clip_channels(xfer::quic::duplex_of(send, recv));
            let link = Link {
                to_peer,
                opener: Arc::new(QuicOpener(streams)),
                offers: task_offers,
                peer: peer_bits(bits),
            };
            run(clip, local, from_peer, link).await;
        });
        ClipBridge { task, offers }
    }
}

impl Drop for ClipBridge {
    fn drop(&mut self) {
        self.task.abort();
        // The session's sync is over: nothing stays fetchable.
        self.offers.with(|s| s.clear());
    }
}

/// What [`run`] talks to besides the clipboard.
struct Link {
    to_peer: mpsc::Sender<ClipMsg>,
    opener: Arc<dyn FetchOpener>,
    offers: ClipOffers,
    peer: PeerBits,
}

/// What became of one local clipboard change.
#[derive(Debug, PartialEq, Eq)]
enum Flow {
    Go,
    /// The peer's side of the sync is gone.
    Stop,
}

/// One change of the local clipboard: files become the current offer
/// (announced if the peer takes them), text goes to the peer. The peer's
/// bits are read here, at the point of use: the service mode's helper learns
/// them after the sync started.
fn on_local(c: LocalClip, peer: &PeerBits, offers: &ClipOffers, echo: &mut TextEcho, to_peer: &mpsc::Sender<ClipMsg>) -> Flow {
    let (s, private) = match c {
        LocalClip::Text(s) => (s, false),
        LocalClip::PrivateText(s) => (s, true),
        LocalClip::Files(paths) => {
            let n = paths.len();
            let bits = peer.load(Ordering::Relaxed);
            let Some(m) = offers.with(|o| o.local_files(paths, bits)) else {
                return Flow::Go;
            };
            match to_peer.try_send(m) {
                Ok(()) => {
                    log!("clipboard: {n} copied item(s) offered");
                    echo.forget();
                }
                Err(mpsc::error::TrySendError::Full(_)) => log!("clipboard: peer is slow; file offer dropped"),
                Err(mpsc::error::TrySendError::Closed(_)) => return Flow::Stop,
            }
            return Flow::Go;
        }
        LocalClip::Image(png) => {
            offers.with(|o| o.clear());
            if !echo.should_send_image(&png) {
                return Flow::Go;
            }
            let len = png.len();
            let key = png.clone();
            let Some(m) = outgoing_image(png, peer.load(Ordering::Relaxed)) else {
                log!("clipboard: picture of {len} bytes not sent (peer too old, or over {MAX_IMAGE})");
                return Flow::Go;
            };
            match to_peer.try_send(m) {
                Ok(()) => {
                    log!("clipboard: picture of {len} bytes sent");
                    echo.shared_image(&key);
                }
                Err(mpsc::error::TrySendError::Full(_)) => log!("clipboard: peer is slow; picture dropped"),
                Err(mpsc::error::TrySendError::Closed(_)) => return Flow::Stop,
            }
            return Flow::Go;
        }
    };
    // Something else was copied: the files are no longer offered.
    offers.with(|o| o.clear());
    if !echo.should_send(&s) {
        return Flow::Go;
    }
    let len = s.len();
    let Some(m) = outgoing(s, private, peer.load(Ordering::Relaxed)) else {
        if len > MAX_TEXT {
            log!("clipboard: text of {len} bytes not sent (max {MAX_TEXT})");
        }
        return Flow::Go;
    };
    let sent = match &m {
        ClipMsg::Text(t) | ClipMsg::PrivateText(t) => t.clone(),
        ClipMsg::Files { .. } | ClipMsg::Image(_) => String::new(),
    };
    // Never wait on the peer here: the peer's messages must keep flowing. A
    // full queue drops this text (newer content follows).
    match to_peer.try_send(m) {
        Ok(()) => echo.shared(&sent),
        Err(mpsc::error::TrySendError::Full(_)) => log!("clipboard: peer is slow; text of {len} bytes dropped"),
        Err(mpsc::error::TrySendError::Closed(_)) => return Flow::Stop,
    }
    Flow::Go
}

async fn run(clip: Clipboard, mut local: broadcast::Receiver<LocalClip>, mut from_peer: mpsc::Receiver<ClipMsg>, link: Link) {
    let Link { to_peer, opener, offers, peer } = link;
    let rt = Handle::current();
    let slots = Arc::new(Semaphore::new(MAX_FETCHES));
    let mut echo = TextEcho::default();
    loop {
        tokio::select! {
            c = local.recv() => match c {
                Ok(c) => {
                    if on_local(c, &peer, &offers, &mut echo, &to_peer) == Flow::Stop {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
            },
            m = from_peer.recv() => match m {
                Some(ClipMsg::Text(s)) => {
                    echo.shared(&s);
                    clip.set_text(s);
                }
                Some(ClipMsg::PrivateText(s)) => {
                    echo.shared(&s);
                    clip.set_private_text(s);
                }
                Some(ClipMsg::Image(png)) => {
                    log!("clipboard: peer copied a picture ({} bytes)", png.len());
                    echo.shared_image(&png);
                    clip.set_image(png);
                }
                Some(ClipMsg::Files { offer, count }) => {
                    log!("clipboard: peer copied {count} item(s)");
                    echo.forget();
                    clip.set_virtual_files(Arc::new(RemoteFiles {
                        offer,
                        opener: opener.clone(),
                        rt: rt.clone(),
                        slots: slots.clone(),
                        waits: WAITS,
                    }));
                }
                None => break,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two `Duplex`es wired to each other.
    fn pair() -> (Duplex, Duplex) {
        let (a_w, b_r) = tokio::io::duplex(64 * 1024);
        let (b_w, a_r) = tokio::io::duplex(64 * 1024);
        (
            Duplex {
                send: Box::new(a_w),
                recv: Box::new(a_r),
            },
            Duplex {
                send: Box::new(b_w),
                recv: Box::new(b_r),
            },
        )
    }

    #[test]
    fn local_text_invalidates_file_offer() {
        let mut o = OfferState::default();
        let first = o.last_id.wrapping_add(1);
        let m = o.local_files(vec![PathBuf::from("C:/a")], features::ALL);
        assert_eq!(m, Some(ClipMsg::Files { offer: first, count: 1 }));
        assert_eq!(o.current().map(|c| c.id), Some(first));
        // Text was copied: the files are no longer fetchable.
        o.clear();
        assert!(o.current().is_none());
        let m = o.local_files(vec![PathBuf::from("C:/b"), PathBuf::from("C:/c")], features::ALL);
        let second = first.wrapping_add(1);
        assert_eq!(m, Some(ClipMsg::Files { offer: second, count: 2 }));
        assert_eq!(o.current().map(|c| c.id), Some(second));
    }

    #[test]
    fn offer_ids_start_at_random() {
        // A restarted helper starts elsewhere (not at 1 again).
        let (a, b) = (OfferState::default(), OfferState::default());
        assert_ne!(a.last_id, b.last_id);
        let mut o = OfferState { last_id: u64::MAX, current: None };
        assert_eq!(o.local_files(vec![PathBuf::from("C:/a")], features::ALL), Some(ClipMsg::Files { offer: 0, count: 1 }));
    }

    /// The id of the offer `m` announces.
    fn offer_id(m: Option<ClipMsg>) -> u64 {
        match m {
            Some(ClipMsg::Files { offer, .. }) => offer,
            other => panic!("not a files offer: {other:?}"),
        }
    }

    #[test]
    fn files_offer_needs_peer_feature() {
        let mut o = OfferState::default();
        assert_eq!(o.local_files(vec![PathBuf::from("C:/a")], features::PUSH | features::CLIP_TEXT), None);
        assert!(o.current().is_none());
        // A newer copy the peer cannot take also drops an older offer.
        o.local_files(vec![PathBuf::from("C:/a")], features::ALL).unwrap();
        assert_eq!(o.local_files(vec![PathBuf::from("C:/b")], features::CLIP_TEXT), None);
        assert!(o.current().is_none());
        assert_eq!(o.local_files(Vec::new(), features::ALL), None);
    }

    /// Opens `Fetch` streams answered by `offers` (the peer's side).
    struct ServedBy(ClipOffers);
    impl FetchOpener for ServedBy {
        fn open_fetch(&self) -> BoxFuture<io::Result<Duplex>> {
            let offers = self.0.clone();
            Box::pin(async move {
                let (asker, owner) = pair();
                offers.serve(owner);
                Ok(asker)
            })
        }
    }

    /// Answers every file request with `FileIs { size: 10 }` and then nothing.
    struct Stalls;
    impl FetchOpener for Stalls {
        fn open_fetch(&self) -> BoxFuture<io::Result<Duplex>> {
            Box::pin(async move {
                let (asker, mut owner) = pair();
                tokio::spawn(async move {
                    _ = read_msg::<proto::FetchMsg>(&mut owner.recv, xfer::MAX_MSG).await;
                    _ = write_msg(&mut owner.send, &proto::FetchMsg::FileIs { size: 10 }).await;
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    drop(owner);
                });
                Ok(asker)
            })
        }
    }

    fn remote(opener: Arc<dyn FetchOpener>, offer: u64, rt: &tokio::runtime::Runtime, waits: Waits) -> RemoteFiles {
        RemoteFiles { offer, opener, rt: rt.handle().clone(), slots: Arc::new(Semaphore::new(MAX_FETCHES)), waits }
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap()
    }

    const SHORT: Waits = Waits {
        manifest: Duration::from_millis(500),
        open: Duration::from_millis(500),
        idle: Duration::from_millis(300),
    };

    #[test]
    fn remote_files_read_through_fetch_streams() {
        let rt = runtime();
        let t = tempfile::tempdir().unwrap();
        std::fs::create_dir(t.path().join("d")).unwrap();
        std::fs::write(t.path().join("d").join("x.txt"), "안녕").unwrap();
        let offers = ClipOffers::default();
        let id = offer_id(offers.with(|o| o.local_files(vec![t.path().join("d")], features::ALL)));
        let src = remote(Arc::new(ServedBy(offers.clone())), id, &rt, WAITS);
        // Called on a thread outside the runtime, as COM does.
        std::thread::scope(|s| {
            s.spawn(|| {
                let list = src.manifest().unwrap();
                let paths: Vec<&str> = list.iter().map(|e| e.path.as_str()).collect();
                assert_eq!(paths, ["d", "d/x.txt"]);
                let mut got = String::new();
                src.open(1).unwrap().read_to_string(&mut got).unwrap();
                assert_eq!(got, "안녕");
                // The offer was replaced by text: gone.
                offers.with(|o| o.clear());
                let e = src.manifest().unwrap_err();
                assert_eq!(e.kind(), io::ErrorKind::NotFound);
                let e = src.open(1).unwrap().read(&mut [0u8; 8]).unwrap_err();
                assert_eq!(e.kind(), io::ErrorKind::NotFound);
            });
        });
    }

    #[test]
    fn readers_read_to_the_end_free_their_slot() {
        let rt = runtime();
        let t = tempfile::tempdir().unwrap();
        std::fs::write(t.path().join("x.txt"), "안녕").unwrap();
        let offers = ClipOffers::default();
        let id = offer_id(offers.with(|o| o.local_files(vec![t.path().join("x.txt")], features::ALL)));
        let src = remote(Arc::new(ServedBy(offers)), id, &rt, SHORT);
        std::thread::scope(|s| {
            s.spawn(|| {
                // Explorer may keep readers it is done with: each read to the
                // end must not hold on to a fetch slot.
                let mut kept = Vec::new();
                for _ in 0..MAX_FETCHES + 2 {
                    let mut r = src.open(0).unwrap();
                    // Read exactly the declared size, never asking past it
                    // (as Explorer does): the slot must still be let go of.
                    let mut got = vec![0u8; "안녕".len()];
                    r.read_exact(&mut got).unwrap();
                    assert_eq!(got, "안녕".as_bytes());
                    // Further reads stay at the end (no new stream).
                    assert_eq!(r.read(&mut [0u8; 8]).unwrap(), 0);
                    kept.push(r);
                }
                assert_eq!(src.slots.available_permits(), MAX_FETCHES);
            });
        });
    }

    #[test]
    fn stalled_peer_is_an_error_not_a_hang() {
        let rt = runtime();
        let src = remote(Arc::new(Stalls), 1, &rt, SHORT);
        std::thread::scope(|s| {
            s.spawn(|| {
                let started = std::time::Instant::now();
                let e = src.open(0).unwrap().read(&mut [0u8; 8]).unwrap_err();
                assert_eq!(e.kind(), io::ErrorKind::TimedOut);
                // The manifest answer never comes either (FileIs is not one).
                assert!(src.manifest().is_err());
                assert!(started.elapsed() < Duration::from_secs(5));
            });
        });
    }

    #[test]
    fn fetch_slots_are_limited_and_waits_bounded() {
        let rt = runtime();
        let src = remote(Arc::new(Stalls), 1, &rt, Waits { idle: Duration::from_secs(30), ..SHORT });
        std::thread::scope(|s| {
            s.spawn(|| {
                // Readers that opened their stream hold a slot each...
                let mut held = Vec::new();
                for i in 0..MAX_FETCHES {
                    let mut r = src.open(i as u32).unwrap();
                    // Forces the open; the read itself then waits: give up on
                    // it from another thread is not possible, so read on a
                    // helper thread and keep the reader there.
                    let h = std::thread::spawn(move || r.read(&mut [0u8; 1]).map(|_| ()));
                    held.push(h);
                }
                let t = std::time::Instant::now();
                while src.slots.available_permits() != 0 {
                    assert!(t.elapsed() < Duration::from_secs(5), "slots never all taken");
                    std::thread::sleep(Duration::from_millis(10));
                }
                // ...so one more waits for a slot and gives up in bounded time.
                let started = std::time::Instant::now();
                let e = src.open(9).unwrap().read(&mut [0u8; 1]).unwrap_err();
                assert_eq!(e.kind(), io::ErrorKind::TimedOut);
                assert!(started.elapsed() < Duration::from_secs(5));
                drop(held);
            });
        });
        // Dropping the runtime ends the stalled reads (with an error).
        drop(rt);
    }

    #[tokio::test]
    async fn remote_files_refuse_a_runtime_thread() {
        let src = RemoteFiles {
            offer: 1,
            opener: Arc::new(Stalls),
            rt: Handle::current(),
            slots: Arc::new(Semaphore::new(1)),
            waits: SHORT,
        };
        assert!(src.manifest().is_err());
    }

    #[test]
    fn files_use_the_peer_bits_known_when_copied() {
        // The helper's sync starts with CLIP_TEXT; the viewer's real bits
        // arrive later. A copy after that is offered.
        let peer = peer_bits(features::CLIP_TEXT);
        let offers = ClipOffers::default();
        let mut echo = TextEcho::default();
        let (to_peer, mut out) = mpsc::channel(4);
        let files = || LocalClip::Files(vec![PathBuf::from("C:/a")]);
        assert_eq!(on_local(files(), &peer, &offers, &mut echo, &to_peer), Flow::Go);
        assert!(out.try_recv().is_err());
        peer.store(features::ALL, Ordering::Relaxed);
        assert_eq!(on_local(files(), &peer, &offers, &mut echo, &to_peer), Flow::Go);
        let m = out.try_recv().unwrap();
        assert!(matches!(m, ClipMsg::Files { count: 1, .. }), "{m:?}");
        let id = offer_id(Some(m));
        assert_eq!(offers.with(|o| o.current().map(|c| c.id)), Some(id));
        // Text then: sent, and the offer is gone.
        on_local(LocalClip::Text("t".into()), &peer, &offers, &mut echo, &to_peer);
        assert_eq!(out.try_recv().unwrap(), ClipMsg::Text("t".into()));
        assert!(offers.with(|o| o.current()).is_none());
        drop(out);
        assert_eq!(on_local(files(), &peer, &offers, &mut echo, &to_peer), Flow::Stop);
    }

    #[test]
    fn outgoing_text_rule() {
        assert_eq!(
            outgoing_text("a".into(), features::ALL),
            Some(ClipMsg::Text("a".into()))
        );
        assert!(outgoing_text("a".repeat(MAX_TEXT), features::CLIP_TEXT).is_some());
        assert_eq!(outgoing_text("a".repeat(MAX_TEXT + 1), features::ALL), None);
        assert_eq!(outgoing_text("a".into(), features::PUSH), None);
        assert_eq!(outgoing_text("a".into(), 0), None);
    }

    #[test]
    fn private_text_goes_as_private() {
        assert_eq!(
            outgoing("pw".into(), true, features::CLIP_TEXT),
            Some(ClipMsg::PrivateText("pw".into()))
        );
        assert_eq!(outgoing("pw".into(), true, features::PUSH), None);
        assert_eq!(outgoing("a".repeat(MAX_TEXT + 1), true, features::ALL), None);
        // The clipboard thread reads no more than can be sent.
        assert_eq!(clip::MAX_TEXT_UNITS, MAX_TEXT);
    }

    #[test]
    fn pictures_go_only_to_a_peer_that_takes_them() {
        let png = vec![0x89, b'P', b'N', b'G'];
        assert_eq!(outgoing_image(png.clone(), features::ALL), Some(ClipMsg::Image(png.clone())));
        assert_eq!(outgoing_image(png, features::ALL & !features::CLIP_IMAGE), None, "older peer");
        assert_eq!(outgoing_image(vec![0; MAX_IMAGE + 1], features::ALL), None);
        const { assert!(MAX_CLIP_MSG > MAX_IMAGE) };
        const { assert!(crate::helper::wire::MAX_MAIN > MAX_CLIP_MSG) };
    }

    #[test]
    fn a_picture_is_sent_once_and_text_still_follows() {
        let peer: PeerBits = Arc::new(features::ALL.into());
        let offers = ClipOffers::default();
        let (to_peer, mut out) = mpsc::channel(QUEUE);
        let mut echo = TextEcho::default();
        let shot = || LocalClip::Image(vec![1, 2, 3]);
        on_local(shot(), &peer, &offers, &mut echo, &to_peer);
        assert_eq!(out.try_recv().unwrap(), ClipMsg::Image(vec![1, 2, 3]));
        // The Snipping Tool reports the same capture again: not resent.
        on_local(shot(), &peer, &offers, &mut echo, &to_peer);
        assert!(out.try_recv().is_err());
        // Text after it, and the same text the peer had before: sent.
        on_local(LocalClip::Text("t".into()), &peer, &offers, &mut echo, &to_peer);
        assert_eq!(out.try_recv().unwrap(), ClipMsg::Text("t".into()));
        on_local(shot(), &peer, &offers, &mut echo, &to_peer);
        assert_eq!(out.try_recv().unwrap(), ClipMsg::Image(vec![1, 2, 3]));
    }

    #[test]
    fn text_the_peer_has_is_not_sent_again() {
        let mut echo = TextEcho::default();
        assert!(echo.should_send("x"));
        echo.shared("x");
        assert!(!echo.should_send("x"));
        assert!(echo.should_send("y"));
        // The peer sent "y": "x" goes again, "y" does not.
        echo.shared("y");
        assert!(echo.should_send("x"));
        assert!(!echo.should_send("y"));
    }

    #[tokio::test]
    async fn clip_channels_roundtrip() {
        let (a, b) = pair();
        let (a_tx, mut a_rx) = clip_channels(a);
        let (b_tx, mut b_rx) = clip_channels(b);
        a_tx.send(ClipMsg::Text("가".into())).await.unwrap();
        assert_eq!(b_rx.recv().await, Some(ClipMsg::Text("가".into())));
        // The largest text fits through.
        let big = "b".repeat(MAX_TEXT);
        b_tx.send(ClipMsg::Text(big.clone())).await.unwrap();
        assert_eq!(a_rx.recv().await, Some(ClipMsg::Text(big)));
        // The peer goes away: our receiver ends.
        drop((b_tx, b_rx));
        let end = tokio::time::timeout(Duration::from_secs(3), a_rx.recv()).await;
        assert_eq!(end.unwrap(), None);
    }

    #[tokio::test]
    async fn clip_channels_end_on_a_bad_frame() {
        let (a, mut b) = pair();
        let (_a_tx, mut a_rx) = clip_channels(a);
        let too_big = (MAX_CLIP_MSG as u32 + 1).to_le_bytes();
        b.send.write_all(&too_big).await.unwrap();
        let end = tokio::time::timeout(Duration::from_secs(3), a_rx.recv()).await;
        assert_eq!(end.unwrap(), None);
    }
}
