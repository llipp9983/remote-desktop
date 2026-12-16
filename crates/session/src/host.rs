//! Host side: the session loop and the desktop frame source.
use crate::monitors::{self, MONITOR_POLL, SELECT_INTERVAL};
use crate::streams::{accept_loop, AbortOnDrop, StreamHandler, Streams};
use crate::{
    read_control, write_control, FrameSource, InputSink, Result, SessionError, SourceEvent,
    CLOSE_ERROR, CLOSE_NORMAL, CLOSE_NOT_TRUSTED,
};
use bytes::Bytes;
use input::Rect;
use link::Link;
use media::windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use media::{CaptureResult, Capturer, EncodedFrame, Encoder, Gpu, MediaError, Nv12Converter};
use proto::{fragment, ByeReason, Control, MonitorInfo};
use quinn::SendDatagramError;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// The viewer must open the control stream and send `Hello` within this time.
pub const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
/// Keyframe requests closer together than this are ignored (one is enough). The
/// viewer requests at most every 200 ms; the host window is shorter so a repeated
/// request is never swallowed by jitter.
pub const KEYFRAME_REQUEST_INTERVAL: Duration = Duration::from_millis(150);
/// Latency budget of the datagram send queue: once more than this much video
/// (at the current bitrate) is still queued from earlier frames, frames are dropped
/// and a keyframe forced instead of queueing more.
pub const SEND_BUDGET: Duration = Duration::from_millis(100);
/// Floor of the send budget in bytes.
pub const MIN_SEND_BUDGET: usize = 64 * 1024;
/// Bitrate assumed for the send budget when the source does not report one.
pub const DEFAULT_KBPS: u32 = 20_000;
/// `SecureAttention` requests closer together than this are ignored.
pub const SAS_INTERVAL: Duration = Duration::from_secs(1);
/// While a keyframe is wanted but has not come out, `force_key` is passed again at
/// this interval (an async encoder may return the forced frame a call or two late).
const FORCE_KEY_RETRY: Duration = Duration::from_millis(100);
/// How long the host waits for its last control message (`Bye`) to be acknowledged
/// before closing the connection.
const BYE_LINGER: Duration = Duration::from_millis(200);
/// Encoded frames waiting for the network side. Small on purpose: when the network
/// side falls behind, frames are dropped (and a keyframe forced), never queued.
const FRAME_QUEUE: usize = 2;
/// Frame rates a viewer may ask for (`Control::SetFps`), clamped to this range.
pub const MIN_FPS: u32 = 10;
pub const MAX_FPS: u32 = 240;

/// Ends a host session from outside, with the reason the viewer is told.
/// Cloning shares it; `From<CancellationToken>` gives one that says `User`.
#[derive(Clone, Debug, Default)]
pub struct HostStop {
    token: CancellationToken,
    reason: Arc<Mutex<Option<ByeReason>>>,
}

impl HostStop {
    pub fn new() -> HostStop {
        HostStop::default()
    }

    /// Ends the session with `Bye{User}`.
    pub fn cancel(&self) {
        self.cancel_with(ByeReason::User);
    }

    /// Ends the session with `Bye{reason}` (the first reason given wins).
    pub fn cancel_with(&self, reason: ByeReason) {
        self.reason.lock().unwrap().get_or_insert(reason);
        self.token.cancel();
    }

    pub fn is_cancelled(&self) -> bool {
        self.token.is_cancelled()
    }

    pub async fn cancelled(&self) {
        self.token.cancelled().await
    }

    /// The reason given to `cancel`/`cancel_with`, if any (cancelling through the
    /// token alone means `User`).
    pub fn reason(&self) -> Option<ByeReason> {
        *self.reason.lock().unwrap()
    }

    fn bye_reason(&self) -> ByeReason {
        self.reason().unwrap_or(ByeReason::User)
    }
}

impl From<CancellationToken> for HostStop {
    fn from(token: CancellationToken) -> HostStop {
        HostStop { token, reason: Arc::default() }
    }
}

fn close_code(bye: Option<ByeReason>, ok: bool) -> u32 {
    match bye {
        Some(ByeReason::NotTrusted) => CLOSE_NOT_TRUSTED,
        _ if ok => CLOSE_NORMAL,
        _ => CLOSE_ERROR,
    }
}

/// Turns a connection away without a session: waits (briefly) for the viewer's
/// control stream, says `Bye{reason}` and closes. Used when the host will not serve
/// it (session limit, registration removed meanwhile).
pub async fn reject(link: Link, reason: ByeReason) {
    let conn = link.conn;
    let said = tokio::time::timeout(HELLO_TIMEOUT, async {
        let (mut send, _recv) = conn.accept_bi().await.ok()?;
        write_control(&mut send, &Control::Bye { reason }).await.ok()?;
        _ = send.finish();
        _ = tokio::time::timeout(BYE_LINGER, send.stopped()).await;
        Some(())
    })
    .await;
    if said.is_err() {
        eprintln!("session: rejected viewer opened no control stream");
    }
    let ok = !matches!(reason, ByeReason::Error);
    conn.close(close_code(Some(reason), ok).into(), b"bye");
}

/// Test hook: called with every datagram before it is sent; `false` drops it (as if
/// the network lost it).
#[doc(hidden)]
pub type DatagramFilter = Box<dyn FnMut(&[u8]) -> bool + Send>;

/// Reads the host's monitor list in screen order ([`monitors::order`]). Blocking
/// (it enumerates DXGI outputs): the host calls it on the blocking pool.
pub type MonitorList = Arc<dyn Fn() -> Vec<MonitorInfo> + Send + Sync>;

/// Optional parts of a host session.
#[derive(Default)]
pub struct HostOptions {
    /// The host's monitors: told to rmt/2 viewers (`Control::Monitors`), re-read
    /// every [`MONITOR_POLL`], and the set `SelectMonitor` may choose from. `None`
    /// = no monitor list (the viewer shows no monitor buttons).
    pub monitors: Option<MonitorList>,
    /// Side streams this host accepts ([`proto::features`] bits), told to rmt/2
    /// viewers in `Control::Features` right after `HostCaps`. 0 (the default) =
    /// none, and no `Features` message is sent (the wire stays as before).
    pub features: u32,
    /// Handles the side streams the viewer opens (only kinds in `features`), and
    /// gets the session's [`Streams`] for opening streams towards the viewer from
    /// [`StreamHandler::on_session`] (right after `Hello`) and with every stream.
    /// `None` = streams the viewer opens are stopped.
    pub handler: Option<Arc<dyn StreamHandler>>,
    /// Test hook, see [`DatagramFilter`].
    #[doc(hidden)]
    pub filter: Option<DatagramFilter>,
}

/// Send budget in bytes for `kbps`: [`SEND_BUDGET`] of video, at least
/// [`MIN_SEND_BUDGET`].
pub fn send_budget(kbps: u32) -> usize {
    let per_sec = kbps as u64 * 1000 / 8;
    ((per_sec * SEND_BUDGET.as_millis() as u64 / 1000) as usize).max(MIN_SEND_BUDGET)
}

/// "The next frame that goes out must be a keyframe" tracking. Once required, every
/// non-keyframe is refused until a keyframe is admitted.
#[derive(Debug)]
struct KeyGate {
    waiting: bool,
}

impl KeyGate {
    fn new() -> KeyGate {
        KeyGate { waiting: true }
    }
    fn require(&mut self) {
        self.waiting = true;
    }
    fn admit(&mut self, keyframe: bool) -> bool {
        if keyframe {
            self.waiting = false;
        }
        !self.waiting
    }
}

/// Where fragments go; `quinn::Connection` in production.
trait DatagramOut {
    /// Bytes that can be queued without quinn discarding older queued datagrams.
    fn space(&self) -> usize;
    /// Bytes queued and not yet sent.
    fn queued(&self) -> usize;
    fn send(&self, d: Bytes) -> Result<(), SendDatagramError>;
}

impl DatagramOut for quinn::Connection {
    fn space(&self) -> usize {
        self.datagram_send_buffer_space()
    }
    fn queued(&self) -> usize {
        link::DATAGRAM_BUFFER.saturating_sub(self.datagram_send_buffer_space())
    }
    fn send(&self, d: Bytes) -> Result<(), SendDatagramError> {
        self.send_datagram(d)
    }
}

enum Sent {
    All,
    /// Over the latency budget or out of buffer (or a fragment was refused): the
    /// rest of the frame was dropped.
    Partial,
    Disconnected,
}

/// Sends one frame's fragments. The rest of the frame is dropped when the bytes
/// still queued from *earlier* frames exceed `budget` (so the queue never holds more
/// than about [`SEND_BUDGET`] of video) or when quinn's buffer has no room. The
/// frame's own already-queued fragments are not counted against the budget, so a
/// keyframe larger than the budget still gets through on an idle queue (otherwise
/// recovery could never succeed at low bitrates).
fn send_frame(
    out: &impl DatagramOut,
    frame_id: u32,
    frame: &EncodedFrame,
    budget: usize,
    filter: &mut Option<DatagramFilter>,
) -> Result<Sent> {
    let mut own = 0usize;
    for d in fragment(frame_id, frame.keyframe, &frame.data) {
        if out.queued().saturating_sub(own) > budget || out.space() < d.len() {
            return Ok(Sent::Partial);
        }
        if let Some(f) = filter.as_mut() {
            if !f(&d) {
                continue;
            }
        }
        let len = d.len();
        match out.send(Bytes::from(d)) {
            Ok(()) => own += len,
            Err(SendDatagramError::ConnectionLost(_)) => return Ok(Sent::Disconnected),
            Err(SendDatagramError::TooLarge) => {
                eprintln!("session: datagram too large for the path; frame dropped");
                return Ok(Sent::Partial);
            }
            Err(e) => return Err(SessionError::Protocol(format!("datagrams unusable: {e}"))),
        }
    }
    Ok(Sent::All)
}

/// State shared between the async loop and the encoding thread.
struct Shared {
    /// A keyframe is wanted. Set by the network side (keyframe request, dropped
    /// frame); taken by the encoding thread, which then forces until one comes out.
    want_key: AtomicBool,
    stop: AtomicBool,
    /// Pending bitrate change in kbps (0 = none).
    bitrate: AtomicU32,
    /// Pending frame rate change (0 = none).
    fps: AtomicU32,
    /// Display the viewer chose, taken by the encoding thread; `select_pending`
    /// says one is there, so the thread's per-frame check is one atomic swap.
    select: Mutex<Option<String>>,
    select_pending: AtomicBool,
}

impl Shared {
    fn request_select(&self, device: &str) {
        *self.select.lock().unwrap() = Some(device.to_string());
        self.select_pending.store(true, Ordering::Release);
    }
}

enum HostEvent {
    Frame(EncodedFrame),
    /// `display` = the source's `current_display()` after the change.
    Resized { width: u32, height: u32, rect: Option<Rect>, display: Option<String> },
    Failed(SessionError),
}

/// When to pass `force_key`: once when a keyframe becomes needed, again every
/// [`FORCE_KEY_RETRY`] while none has come out, never once one has (so an async
/// encoder's late keyframe does not cause a second, back-to-back one).
struct ForceKey {
    needed: bool,
    last_forced: Option<Instant>,
}

impl ForceKey {
    fn need(&mut self) {
        if !self.needed {
            self.needed = true;
            self.last_forced = None;
        }
    }
    fn force_now(&mut self, now: Instant) -> bool {
        if self.needed && self.last_forced.is_none_or(|t| now - t >= FORCE_KEY_RETRY) {
            self.last_forced = Some(now);
            return true;
        }
        false
    }
    fn got_keyframe(&mut self) {
        self.needed = false;
        self.last_forced = None;
    }
}

fn encode_loop(mut source: Box<dyn FrameSource>, shared: Arc<Shared>, tx: mpsc::Sender<HostEvent>) {
    // Join the COM MTA explicitly (media's threading rule) before touching the source.
    unsafe {
        use media::windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
        _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let mut gate = KeyGate::new();
    let mut force = ForceKey { needed: true, last_forced: None };
    while !shared.stop.load(Ordering::Acquire) {
        let kbps = shared.bitrate.swap(0, Ordering::AcqRel);
        if kbps > 0 {
            source.set_bitrate(kbps);
        }
        let fps = shared.fps.swap(0, Ordering::AcqRel);
        if fps > 0 {
            source.set_fps(fps);
        }
        if shared.want_key.swap(false, Ordering::AcqRel) {
            force.need();
        }
        if shared.select_pending.swap(false, Ordering::AcqRel) {
            let wanted = shared.select.lock().unwrap().take();
            if let Some(device) = wanted {
                source.select_display(&device);
            }
        }
        match source.next(force.force_now(Instant::now())) {
            Ok(SourceEvent::Encoded(f)) => {
                if !gate.admit(f.keyframe) {
                    continue;
                }
                if f.keyframe {
                    force.got_keyframe();
                }
                match tx.try_send(HostEvent::Frame(f)) {
                    Ok(()) => {}
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        gate.require();
                        force.need();
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => return,
                }
            }
            Ok(SourceEvent::Idle) => {}
            Ok(SourceEvent::Resized { width, height }) => {
                gate.require();
                force.need();
                let rect = source.desktop_rect();
                let display = source.current_display();
                if tx.blocking_send(HostEvent::Resized { width, height, rect, display }).is_err() {
                    return;
                }
            }
            Err(e) => {
                _ = tx.blocking_send(HostEvent::Failed(e));
                return;
            }
        }
    }
}

/// Owns what must be cleaned up however the host session ends, including when the
/// `run_host` future is dropped or aborted: releases held keys and stops the
/// encoding thread (which then drops the source, i.e. the duplication and encoder).
struct HostGuard {
    sink: Box<dyn InputSink>,
    shared: Option<Arc<Shared>>,
    encoder: Option<JoinHandle<()>>,
    done: bool,
}

impl HostGuard {
    /// Normal shutdown (keys already released by the caller): stop and join the
    /// encoding thread.
    async fn finish(mut self) {
        if let Some(s) = self.shared.take() {
            s.stop.store(true, Ordering::Release);
        }
        if let Some(h) = self.encoder.take() {
            _ = tokio::task::spawn_blocking(move || h.join()).await;
        }
        self.done = true;
    }
}

impl Drop for HostGuard {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        // Cancelled (or an early error return) mid-session: do the same without waiting (the thread notices
        // `stop` within one `next` call and exits on its own).
        self.sink.release_all();
        if let Some(s) = &self.shared {
            s.stop.store(true, Ordering::Release);
        }
    }
}

/// Runs a host session until the viewer says `Bye`, the connection drops, `stop` is
/// cancelled, or the source fails. Accepts the viewer's control stream and `Hello`,
/// sends `VideoConfig`, then streams frames from `source` (on a dedicated OS thread)
/// as datagrams and feeds `Input` to `sink`.
///
/// Cancelling `stop` sends `Bye{User}` (or the reason given to
/// [`HostStop::cancel_with`]) and ends the session with `Ok(())`. A
/// disconnect or the viewer's `Bye` is `Ok(())` too; a source failure sends
/// `Bye{Error}` and returns the error. However it ends (also if this future is
/// dropped or aborted), `sink.release_all()` is called and the encoding thread
/// stops. The connection is closed with [`CLOSE_NORMAL`] or [`CLOSE_ERROR`].
pub async fn run_host(
    link: Link,
    source: Box<dyn FrameSource>,
    sink: Box<dyn InputSink>,
    stop: impl Into<HostStop>,
) -> Result<()> {
    run_host_with(link, source, sink, stop, HostOptions::default()).await
}

/// [`run_host`] with a datagram filter (tests simulate loss with it).
#[doc(hidden)]
pub async fn run_host_filtered(
    link: Link,
    source: Box<dyn FrameSource>,
    sink: Box<dyn InputSink>,
    stop: impl Into<HostStop>,
    filter: Option<DatagramFilter>,
) -> Result<()> {
    run_host_with(link, source, sink, stop, HostOptions { filter, ..Default::default() }).await
}

/// [`run_host`] with options. With `opts.monitors` (and an rmt/2 viewer) the host
/// sends `Monitors` right after `HostCaps`, again whenever the list (re-read every
/// [`MONITOR_POLL`]) or the shown display changes, and honours `SelectMonitor`
/// for a device in the last list sent, at most once per [`SELECT_INTERVAL`].
pub async fn run_host_with(
    link: Link,
    source: Box<dyn FrameSource>,
    sink: Box<dyn InputSink>,
    stop: impl Into<HostStop>,
    opts: HostOptions,
) -> Result<()> {
    let HostOptions { monitors, features, handler, mut filter } = opts;
    let stop: HostStop = stop.into();
    let conn = link.conn;
    let mut guard = HostGuard { sink, shared: None, encoder: None, done: false };
    let lost = |e: &dyn std::fmt::Display| SessionError::Connection(e.to_string());
    let hello = tokio::time::timeout(HELLO_TIMEOUT, async {
        let (send, mut recv) = conn.accept_bi().await.map_err(|e| lost(&e))?;
        match read_control(&mut recv).await.map_err(|e| lost(&e))? {
            Some(Control::Hello { .. }) => Ok((send, recv)),
            other => Err(SessionError::Protocol(format!("expected Hello, got {other:?}"))),
        }
    });
    let (mut send, recv) = tokio::select! {
        r = hello => r.map_err(|_| SessionError::Connection("viewer sent no Hello".into()))??,
        _ = stop.cancelled() => {
            conn.close(close_code(Some(stop.bye_reason()), true).into(), b"bye");
            guard.sink.release_all();
            guard.finish().await;
            return Ok(());
        }
    };

    let (width, height) = source.size();
    let mut kbps = source.bitrate_kbps().unwrap_or(DEFAULT_KBPS);
    if let Some(r) = source.desktop_rect() {
        guard.sink.set_monitor(r);
    }
    write_control(&mut send, &Control::VideoConfig { width, height })
        .await
        .map_err(|e| lost(&e))?;
    let sas = guard.sink.supports_secure_attention();
    // rmt/1 viewers cannot decode `HostCaps` or `Monitors` (it would end their session).
    let v2 = sends_host_caps(link::protocol_version(&conn));
    if v2 {
        write_control(&mut send, &Control::HostCaps { sas })
            .await
            .map_err(|e| lost(&e))?;
    }
    if v2 && features != 0 {
        write_control(&mut send, &Control::Features { bits: features })
            .await
            .map_err(|e| lost(&e))?;
    }
    // The control stream (the viewer's first) is taken: from here on every
    // stream the viewer opens is a side stream.
    let streams = Streams::new(conn.clone(), v2);
    let own = if v2 { features } else { 0 };
    if let Some(h) = &handler {
        h.on_session(streams.clone());
    }
    let _side_streams = AbortOnDrop(tokio::spawn(accept_loop(streams.clone(), own, handler)));
    let monitors = monitors.filter(|_| v2);
    let mut current = source.current_display().unwrap_or_default();
    let mut list: Vec<MonitorInfo> = Vec::new();
    if let Some(read) = monitors.clone() {
        list = tokio::task::spawn_blocking(move || read()).await.unwrap_or_default();
        write_control(&mut send, &Control::Monitors { list: list.clone(), current: current.clone() })
            .await
            .map_err(|e| lost(&e))?;
    }
    // Re-reads the list off the session loop (enumeration blocks for a moment).
    let polling = monitors.is_some();
    let (mon_tx, mut mon_rx) = mpsc::channel::<Vec<MonitorInfo>>(1);
    let _poller = monitors.map(|read| AbortOnDrop(tokio::spawn(poll_monitors(read, mon_tx))));

    let (ctrl_tx, mut ctrl_rx) = mpsc::channel::<Control>(64);
    let reader = tokio::spawn(crate::forward_controls(recv, ctrl_tx, "host"));
    let _reader_abort = AbortOnDrop(reader);

    let shared = Arc::new(Shared {
        want_key: AtomicBool::new(false),
        stop: AtomicBool::new(false),
        bitrate: AtomicU32::new(0),
        fps: AtomicU32::new(0),
        select: Mutex::new(None),
        select_pending: AtomicBool::new(false),
    });
    guard.shared = Some(shared.clone());
    let (ev_tx, mut ev_rx) = mpsc::channel::<HostEvent>(FRAME_QUEUE);
    let thread_shared = shared.clone();
    guard.encoder = Some(
        std::thread::Builder::new()
            .name("session-encode".into())
            .spawn(move || encode_loop(source, thread_shared, ev_tx))
            .map_err(|e| SessionError::Protocol(format!("spawn encode thread: {e}")))?,
    );

    let mut gate = KeyGate::new();
    let mut frame_id: u32 = 0;
    let mut last_key_request: Option<Instant> = None;
    let mut sas_limit = RateLimit::new(SAS_INTERVAL);
    let mut sas_refused_logged = false;
    let mut select_limit = RateLimit::new(SELECT_INTERVAL);
    let mut unknown_monitor_logged = false;
    // Whether the viewer announces `Features` is settled by its first message.
    let mut features_settled = false;
    // A `SelectMonitor` that came too soon, applied when `select_limit` allows.
    let mut later_select: Option<String> = None;
    // `Some(reason)` = we end the session and tell the viewer why.
    let (result, bye): (Result<()>, Option<ByeReason>) = loop {
        tokio::select! {
            _ = stop.cancelled() => break (Ok(()), Some(stop.bye_reason())),
            ev = ev_rx.recv() => match ev {
                Some(HostEvent::Frame(f)) => {
                    if !gate.admit(f.keyframe) {
                        continue;
                    }
                    let sent = send_frame(&conn, frame_id, &f, send_budget(kbps), &mut filter);
                    frame_id = frame_id.wrapping_add(1);
                    match sent {
                        Ok(Sent::All) => {}
                        Ok(Sent::Partial) => {
                            gate.require();
                            shared.want_key.store(true, Ordering::Release);
                        }
                        Ok(Sent::Disconnected) => break (Ok(()), None),
                        Err(e) => break (Err(e), Some(ByeReason::Error)),
                    }
                }
                Some(HostEvent::Resized { width, height, rect, display }) => {
                    if let Some(r) = rect {
                        guard.sink.set_monitor(r);
                    }
                    gate.require();
                    if write_control(&mut send, &Control::VideoConfig { width, height }).await.is_err() {
                        break (Ok(()), None);
                    }
                    if let Some(d) = display.filter(|d| *d != current) {
                        current = d;
                        if polling {
                            let m = Control::Monitors { list: list.clone(), current: current.clone() };
                            if write_control(&mut send, &m).await.is_err() {
                                break (Ok(()), None);
                            }
                        }
                    }
                }
                Some(HostEvent::Failed(e)) => break (Err(e), Some(ByeReason::Error)),
                None => break (
                    Err(SessionError::Protocol("encode thread stopped".into())),
                    Some(ByeReason::Error),
                ),
            },
            _ = sleep_until_allowed(&select_limit), if later_select.is_some() => {
                if let Some(device) = later_select.take() {
                    if list.iter().any(|m| m.device == device) && select_limit.allow(Instant::now()) {
                        shared.request_select(&device);
                    }
                }
            }
            Some(fresh) = mon_rx.recv(), if polling => {
                // The shown display left the list and the source has not moved on
                // (e.g. its duplication cannot reopen): back to the primary.
                if !current.is_empty() && !fresh.iter().any(|m| m.device == current) {
                    if let Some(p) = monitors::primary(&fresh) {
                        eprintln!("session: display {current} is gone; switching to {p}");
                        shared.request_select(p);
                    }
                }
                if fresh != list {
                    list = fresh;
                    let m = Control::Monitors { list: list.clone(), current: current.clone() };
                    if write_control(&mut send, &m).await.is_err() {
                        break (Ok(()), None);
                    }
                }
            }
            msg = ctrl_rx.recv() => {
                // The viewer sends `Features` (if at all) right after `Hello`:
                // anything else first means none is coming.
                if !features_settled {
                    features_settled = true;
                    if !matches!(msg, Some(Control::Features { .. })) {
                        streams.no_peer_features();
                    }
                }
                match msg {
                    Some(Control::Features { bits }) => streams.set_peer_features(bits),
                    Some(Control::Input(ev)) => guard.sink.inject(&ev),
                    Some(Control::SelectMonitor { device }) => {
                        if !list.iter().any(|m| m.device == device) {
                            if !unknown_monitor_logged {
                                unknown_monitor_logged = true;
                                eprintln!("session: viewer asked for unknown display {device:?}; ignored");
                            }
                        } else if select_limit.allow(Instant::now()) {
                            // The switch itself forces the keyframe (`Resized`).
                            shared.request_select(&device);
                            later_select = None;
                        } else {
                            // Too soon after the last one: the latest request is applied
                            // when the interval ends (the user's last click wins).
                            later_select = Some(device);
                        }
                    }
                    Some(Control::RequestKeyframe) => {
                        if last_key_request.is_none_or(|t| t.elapsed() >= KEYFRAME_REQUEST_INTERVAL) {
                            last_key_request = Some(Instant::now());
                            shared.want_key.store(true, Ordering::Release);
                        }
                    }
                    Some(Control::SecureAttention) => {
                        if !sas {
                            if !sas_refused_logged {
                                sas_refused_logged = true;
                                eprintln!("session: Ctrl+Alt+Del requested but not supported here; ignored");
                            }
                        } else if sas_limit.allow(Instant::now()) {
                            guard.sink.secure_attention();
                        }
                    }
                    Some(Control::SetFps { fps }) => {
                        shared.fps.store(fps.clamp(MIN_FPS, MAX_FPS), Ordering::Release);
                    }
                    Some(Control::SetBitrate { kbps: k }) => {
                        kbps = k.max(1);
                        shared.bitrate.store(kbps, Ordering::Release);
                    }
                    Some(Control::Ping { t_us }) => {
                        if write_control(&mut send, &Control::Pong { t_us }).await.is_err() {
                            break (Ok(()), None);
                        }
                    }
                    Some(Control::Bye { .. }) | None => break (Ok(()), None),
                    Some(_) => {}
                }
            }
        }
    };

    // Keys first: the viewer is gone or going.
    guard.sink.release_all();
    drop(ev_rx);
    if let Some(reason) = bye {
        if write_control(&mut send, &Control::Bye { reason }).await.is_ok() {
            _ = send.finish();
            _ = tokio::time::timeout(BYE_LINGER, send.stopped()).await;
        }
    } else {
        _ = send.finish();
    }
    conn.close(close_code(bye, result.is_ok()).into(), b"bye");
    guard.finish().await;
    result
}

/// Re-reads the monitor list every [`MONITOR_POLL`] and hands it to the session
/// loop. An empty list (enumeration failed for a moment) is not passed on.
async fn poll_monitors(read: MonitorList, tx: mpsc::Sender<Vec<MonitorInfo>>) {
    let mut tick = tokio::time::interval(MONITOR_POLL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    tick.tick().await; // the first tick is immediate; the list was just sent
    loop {
        tick.tick().await;
        let read = read.clone();
        let Ok(list) = tokio::task::spawn_blocking(move || read()).await else {
            return;
        };
        if !list.is_empty() && tx.send(list).await.is_err() {
            return;
        }
    }
}

/// `HostCaps` goes only to viewers that negotiated session protocol 2.
fn sends_host_caps(protocol_version: u32) -> bool {
    protocol_version >= 2
}

/// Lets an action through at most once per `interval` (measured from the last
/// one let through); the rest are dropped, not queued.
struct RateLimit {
    interval: Duration,
    last: Option<Instant>,
}

impl RateLimit {
    fn new(interval: Duration) -> RateLimit {
        RateLimit { interval, last: None }
    }
    fn allow(&mut self, now: Instant) -> bool {
        if self.last.is_none_or(|t| now.saturating_duration_since(t) >= self.interval) {
            self.last = Some(now);
            return true;
        }
        false
    }
    /// When `allow` will next let one through (`None` = now).
    fn next_allowed(&self) -> Option<Instant> {
        self.last.map(|t| t + self.interval)
    }
}

/// Waits until `limit` lets the next action through.
async fn sleep_until_allowed(limit: &RateLimit) {
    if let Some(due) = limit.next_allowed() {
        tokio::time::sleep_until(tokio::time::Instant::from_std(due)).await;
    }
}

// ---------------------------------------------------------------- DesktopSource

/// How long one `next` call waits for a desktop update (also the `Encoder::poll`
/// cadence while the screen is static).
const CAPTURE_WAIT_MS: u32 = 10;
/// Retry interval for rebuilding the pipeline after a device loss.
pub const REBUILD_INTERVAL: Duration = Duration::from_millis(500);

/// Capture wait for one `next` call: the usual [`CAPTURE_WAIT_MS`], but while an
/// image is held only until its frame slot opens (rounded up to whole ms), so the
/// held frame is not delayed by up to a full extra wait.
/// Time until the next frame slot opens (zero = open now): one `1/fps`
/// interval after the last encode started.
fn until_slot(last_encode_start: Option<Instant>, now: Instant, fps: u32) -> Duration {
    let interval = Duration::from_secs(1) / fps.max(1);
    last_encode_start.map_or(Duration::ZERO, |t| interval.saturating_sub(now.saturating_duration_since(t)))
}

fn capture_wait_ms(holding: bool, until_slot: Duration) -> u32 {
    if !holding {
        return CAPTURE_WAIT_MS;
    }
    let ms = until_slot.as_micros().div_ceil(1000) as u32;
    ms.min(CAPTURE_WAIT_MS)
}

/// While capturing, the display and sleep idle timers are reset this often
/// (well under the shortest power-saving timeout, 1 minute).
const KEEP_AWAKE_EVERY: Duration = Duration::from_secs(20);
/// No picture yet this long after the start: nudge the pointer to wake the
/// display, at most `NUDGES` times (at 1.5 s, 3 s, 4.5 s).
const NO_PICTURE_NUDGE: Duration = Duration::from_millis(1500);
const NUDGES: u32 = 3;

struct Pipeline {
    // Field order = drop order: encoder and converter before the device.
    enc: Encoder,
    conv: Nv12Converter,
    cap: Capturer,
    gpu: Gpu,
}

impl Pipeline {
    /// Builds capture -> convert -> encode for `display_index`, on `gpu` if given
    /// (it must drive that output, see [`Gpu::serves_output`]), else a new device.
    fn build(gpu: Option<Gpu>, display_index: u32, fps: u32, kbps: u32) -> Result<Pipeline, MediaError> {
        let gpu = match gpu {
            Some(g) => g,
            None => Gpu::for_output(display_index)?,
        };
        let cap = Capturer::new(&gpu, display_index)?;
        let (w, h) = cap.size();
        let conv = Nv12Converter::new(&gpu, w, h)?;
        let enc = Encoder::new(&gpu, w, h, fps, kbps)?;
        Ok(Pipeline { enc, conv, cap, gpu })
    }

    fn rect(&self) -> Rect {
        let (x, y, w, h) = self.cap.desktop_rect();
        Rect { x, y, w, h }
    }

    /// Drops encoder, converter and capture (encoder first) and keeps the device
    /// for the next pipeline.
    fn into_gpu(self) -> Gpu {
        let Pipeline { enc, conv, cap, gpu } = self;
        drop(enc);
        drop(conv);
        drop(cap);
        gpu
    }
}

/// `display_index` of the primary display (desktop rectangle at (0, 0)); 0 if
/// none is found.
fn primary_index() -> u32 {
    primary_of(&media::list_displays().unwrap_or_default())
}

fn primary_of(displays: &[media::DisplayInfo]) -> u32 {
    displays.iter().find(|d| d.x == 0 && d.y == 0).map_or(0, |d| d.index)
}

/// `display_index` for `device` in one enumeration: its own, or `Err(primary's)`
/// when it is not attached.
fn index_for(displays: &[media::DisplayInfo], device: &str) -> Result<u32, u32> {
    displays
        .iter()
        .find(|d| d.device == device)
        .map(|d| d.index)
        .ok_or_else(|| primary_of(displays))
}

/// Desktop capture -> NV12 -> H.264 for one display. Frames are encoded at most
/// `fps` times a second (a faster update is held and sent when its slot comes).
/// When the duplication is recreated the converter/encoder follow the new size and
/// `Resized` is reported; when the device is lost (or the pipeline fails) the whole
/// pipeline is rebuilt every [`REBUILD_INTERVAL`] until it works, then `Resized`.
///
/// The display is tracked by device name (`\\.\DISPLAY2`), not DXGI index, which
/// changes on hot-plug. [`FrameSource::select_display`] switches displays on the
/// next `next` (reusing the device when the same adapter drives both); a rebuild
/// that cannot find the display any more falls back to the primary one.
pub struct DesktopSource {
    /// Device name of the display captured (or being rebuilt onto).
    device: String,
    /// Switch asked for by `select_display`, done by the next `next`.
    wanted: Option<String>,
    /// Test hook: pipeline builds still to fail.
    fail_builds: u32,
    fps: u32,
    kbps: u32,
    pipe: Option<Pipeline>,
    size: (u32, u32),
    rect: Option<Rect>,
    pending_key: bool,
    last_rebuild: Instant,
    last_encode: Option<Instant>,
    /// Newest captured image not encoded yet (it came before its frame slot).
    held: Option<ID3D11Texture2D>,
    /// Display kept on while captured: when the idle timers were last reset,
    /// and how the wait for the first picture goes (see [`DesktopSource::wake`]).
    awake_at: Option<Instant>,
    started: Instant,
    sent_any: bool,
    nudges: u32,
}

// SAFETY: the held texture belongs to the pipeline's multithread-protected device
// and is only used by the thread that owns the source (media threading rule).
unsafe impl Send for DesktopSource {}

impl DesktopSource {
    /// Captures desktop output `display_index` (DXGI order).
    pub fn new(display_index: u32, fps: u32, kbps: u32) -> Result<DesktopSource> {
        let pipe = Pipeline::build(None, display_index, fps, kbps)?;
        Ok(DesktopSource {
            device: pipe.cap.device_name().to_string(),
            wanted: None,
            fail_builds: 0,
            fps: fps.max(1),
            kbps,
            size: pipe.cap.size(),
            rect: Some(pipe.rect()),
            pipe: Some(pipe),
            pending_key: true,
            last_rebuild: Instant::now(),
            last_encode: None,
            held: None,
            awake_at: None,
            started: Instant::now(),
            sent_any: false,
            nudges: 0,
        })
    }

    /// Keeps the display on while it is captured, and wakes it when no
    /// picture has gone out yet: with the display off (power saving) desktop
    /// duplication delivers nothing, and the viewer waits on "화면을 받는 중".
    fn wake(&mut self) {
        let now = Instant::now();
        if self.awake_at.is_none_or(|t| now - t >= KEEP_AWAKE_EVERY) {
            self.awake_at = Some(now);
            media::power::keep_awake();
        }
        if !self.sent_any
            && self.nudges < NUDGES
            && now - self.started >= NO_PICTURE_NUDGE * (self.nudges + 1)
        {
            self.nudges += 1;
            let ok = media::power::nudge_display();
            eprintln!(
                "session: no picture {:.1} s after the start; display woken ({})",
                (now - self.started).as_secs_f32(),
                if ok { "pointer nudged" } else { "pointer input refused" }
            );
            self.pending_key = true;
        }
    }

    /// Captures the primary display (output 0 if there is no primary).
    pub fn new_primary(fps: u32, kbps: u32) -> Result<DesktopSource> {
        DesktopSource::new(primary_index(), fps, kbps)
    }

    fn lose(&mut self, e: &MediaError) {
        eprintln!("session: capture pipeline lost ({e}); rebuilding");
        self.pipe = None;
        self.held = None;
        self.last_rebuild = Instant::now();
    }

    fn rebuild(&mut self) -> SourceEvent {
        let due = self.last_rebuild + REBUILD_INTERVAL;
        let now = Instant::now();
        if due > now {
            std::thread::sleep((due - now).min(Duration::from_millis(CAPTURE_WAIT_MS as u64)));
            if Instant::now() < due {
                return SourceEvent::Idle;
            }
        }
        self.last_rebuild = Instant::now();
        let device = self.device.clone();
        match self.build_for(&device, None) {
            Ok(ev) => ev,
            Err(e) => {
                eprintln!("session: pipeline rebuild failed: {e}");
                SourceEvent::Idle
            }
        }
    }

    /// Builds the pipeline onto display `device`, or onto the primary display if
    /// it is gone; reuses `gpu` when its adapter drives the output. On failure
    /// there is no pipeline (`next` keeps rebuilding onto `self.device`).
    fn build_for(&mut self, device: &str, gpu: Option<Gpu>) -> Result<SourceEvent, MediaError> {
        self.pipe = None;
        self.held = None;
        let index = match index_for(&media::list_displays().unwrap_or_default(), device) {
            Ok(i) => i,
            Err(p) => {
                eprintln!("session: display {device} not found; capturing the primary (output {p})");
                p
            }
        };
        let gpu = gpu.filter(|g| g.serves_output(index));
        if self.fail_builds > 0 {
            self.fail_builds -= 1;
            return Err(MediaError::Unsupported("simulated pipeline build failure".into()));
        }
        let p = Pipeline::build(gpu, index, self.fps, self.kbps)?;
        self.size = p.cap.size();
        self.rect = Some(p.rect());
        self.device = p.cap.device_name().to_string();
        self.pipe = Some(p);
        self.pending_key = true;
        Ok(SourceEvent::Resized { width: self.size.0, height: self.size.1 })
    }

    /// Moves to the display `select_display` asked for. If that cannot be built,
    /// goes back to the display shown before (or the primary, if it is gone), so
    /// the picture resumes and `current_display` stays true; when even that
    /// fails, the usual rebuild retries the previous display.
    fn switch(&mut self, device: String) -> SourceEvent {
        let started = Instant::now();
        let previous = std::mem::replace(&mut self.device, device.clone());
        self.last_rebuild = started;
        let gpu = self.pipe.take().map(Pipeline::into_gpu);
        let err = match self.build_for(&device, gpu) {
            Ok(ev) => {
                eprintln!(
                    "session: switched to display {} in {} ms",
                    self.device,
                    started.elapsed().as_millis()
                );
                return ev;
            }
            Err(e) => e,
        };
        eprintln!("session: switch to display {device} failed ({err}); back to {previous}");
        self.device = previous.clone();
        match self.build_for(&previous, None) {
            Ok(ev) => ev,
            Err(e) => {
                eprintln!("session: rebuild onto display {previous} failed ({e}); retrying");
                SourceEvent::Idle
            }
        }
    }

    /// Makes the next `n` pipeline builds fail (for tests of the recovery paths).
    #[doc(hidden)]
    pub fn simulate_build_failures(&mut self, n: u32) {
        self.fail_builds = n;
    }

    fn slot_open(&self) -> bool {
        self.until_slot().is_zero()
    }

    /// Time until the next frame slot opens (zero = open now).
    fn until_slot(&self) -> Duration {
        until_slot(self.last_encode, Instant::now(), self.fps)
    }

    fn encode(&mut self, tex: &ID3D11Texture2D) -> Result<Option<EncodedFrame>, MediaError> {
        let p = self.pipe.as_mut().expect("pipeline present");
        // Slots are counted from the start of an encode: counted from its end,
        // the encode time (5-8 ms) was added to every frame (60 fps gave ~40).
        let started = Instant::now();
        let nv12 = p.conv.convert(tex)?;
        let out = p.enc.encode(&nv12, self.pending_key)?;
        self.pending_key = false;
        self.last_encode = Some(started);
        match out {
            Some(f) => Ok(Some(f)),
            None => p.enc.poll(),
        }
    }

    fn poll(&mut self) -> Result<Option<EncodedFrame>, MediaError> {
        self.pipe.as_mut().expect("pipeline present").enc.poll()
    }

    fn step(&mut self) -> Result<SourceEvent, MediaError> {
        // A held image goes out as soon as its slot opens, not after a full capture wait.
        if self.held.is_some() && self.slot_open() {
            let tex = self.held.take().expect("held");
            return Ok(match self.encode(&tex)? {
                Some(f) => SourceEvent::Encoded(f),
                None => SourceEvent::Idle,
            });
        }
        let wait = capture_wait_ms(self.held.is_some(), self.until_slot());
        let captured = self
            .pipe
            .as_mut()
            .expect("pipeline present")
            .cap
            .next_frame(wait)?;
        let encoded = match captured {
            CaptureResult::Frame(tex) => {
                if self.slot_open() {
                    self.held = None;
                    self.encode(&tex)?
                } else {
                    self.held = Some(tex);
                    self.poll()?
                }
            }
            CaptureResult::NoChange => match self.held.take() {
                Some(tex) if self.slot_open() => self.encode(&tex)?,
                held => {
                    self.held = held;
                    self.poll()?
                }
            },
            CaptureResult::Recreated { width, height } => {
                self.held = None;
                if self.pipe.as_ref().expect("pipeline present").cap.device_name() != self.device {
                    // The duplication reopens by DXGI index, which a hot-plug
                    // renumbers: it found another display. Rebuild onto ours (or the
                    // primary, if ours is gone).
                    let gpu = self.pipe.take().map(Pipeline::into_gpu);
                    let device = self.device.clone();
                    return self.build_for(&device, gpu);
                }
                let p = self.pipe.as_mut().expect("pipeline present");
                if (width, height) != self.size {
                    p.conv = Nv12Converter::new(&p.gpu, width, height)?;
                    p.enc = Encoder::new(&p.gpu, width, height, self.fps, self.kbps)?;
                    self.size = (width, height);
                }
                self.rect = Some(p.rect());
                self.pending_key = true;
                return Ok(SourceEvent::Resized { width, height });
            }
        };
        Ok(match encoded {
            Some(f) => SourceEvent::Encoded(f),
            None => SourceEvent::Idle,
        })
    }
}

impl FrameSource for DesktopSource {
    fn size(&self) -> (u32, u32) {
        self.size
    }

    fn next(&mut self, force_key: bool) -> Result<SourceEvent> {
        if force_key {
            self.pending_key = true;
        }
        self.wake();
        if let Some(device) = self.wanted.take() {
            return Ok(self.switch(device));
        }
        if self.pipe.is_none() {
            return Ok(self.rebuild());
        }
        match self.step() {
            Ok(ev) => {
                if matches!(ev, SourceEvent::Encoded(_)) {
                    self.sent_any = true;
                }
                Ok(ev)
            }
            Err(e) => {
                // DEVICE_REMOVED/RESET from capture, or a converter/encoder failure:
                // start over with a fresh device.
                self.lose(&e);
                Ok(SourceEvent::Idle)
            }
        }
    }

    fn set_fps(&mut self, fps: u32) {
        if fps == self.fps {
            return;
        }
        self.fps = fps.max(1);
        if let Some(p) = self.pipe.as_mut() {
            let (w, h) = self.size;
            match Encoder::new(&p.gpu, w, h, self.fps, self.kbps) {
                Ok(e) => {
                    p.enc = e;
                    self.pending_key = true;
                }
                // Built again from scratch (at the new rate) by the next `next`.
                Err(e) => {
                    eprintln!("session: encoder at {} fps: {e}; rebuilding", self.fps);
                    self.pipe = None;
                }
            }
        }
    }

    fn set_bitrate(&mut self, kbps: u32) {
        self.kbps = kbps;
        if let Some(p) = self.pipe.as_mut() {
            p.enc.set_bitrate(kbps);
        }
    }

    fn desktop_rect(&self) -> Option<Rect> {
        self.rect
    }

    fn bitrate_kbps(&self) -> Option<u32> {
        Some(self.kbps)
    }

    fn select_display(&mut self, device: &str) {
        self.wanted = (device != self.device).then(|| device.to_string());
    }

    fn current_display(&self) -> Option<String> {
        Some(self.device.clone())
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn a_60_fps_slot_is_counted_from_the_encode_start() {
        let t0 = Instant::now();
        let ms = |n: u64| Duration::from_millis(n);
        // An encode started at t0 and took 7 ms: at 60 fps the next slot opens
        // 16.7 ms after t0, not 16.7 ms after the encode ended.
        let left = until_slot(Some(t0), t0 + ms(7), 60);
        assert!(left > ms(9) && left < ms(10), "{left:?}");
        assert_eq!(until_slot(Some(t0), t0 + ms(17), 60), Duration::ZERO);
        assert_eq!(until_slot(None, t0, 60), Duration::ZERO);
    }
    use super::*;
    use std::cell::{Cell, RefCell};

    #[test]
    fn index_for_finds_device_or_primary() {
        let d = |index: u32, device: &str, x: i32| media::DisplayInfo {
            index,
            device: device.into(),
            x,
            y: 0,
            width: 1920,
            height: 1080,
        };
        let l = [d(0, "B", 1920), d(1, "A", 0)];
        assert_eq!(index_for(&l, "B"), Ok(0));
        assert_eq!(index_for(&l, "A"), Ok(1));
        assert_eq!(index_for(&l, "gone"), Err(1));
        assert_eq!(index_for(&[d(0, "B", 1920)], "gone"), Err(0));
        assert_eq!(index_for(&[], "gone"), Err(0));
    }

    #[test]
    fn rate_limit_next_allowed() {
        let mut r = RateLimit::new(SELECT_INTERVAL);
        assert_eq!(r.next_allowed(), None);
        let t0 = Instant::now();
        assert!(r.allow(t0));
        assert_eq!(r.next_allowed(), Some(t0 + SELECT_INTERVAL));
    }

    #[test]
    fn host_caps_only_for_protocol_2() {
        assert!(!sends_host_caps(1));
        assert!(sends_host_caps(2));
    }

    #[test]
    fn rate_limit_once_per_interval_from_last_allowed() {
        let mut r = RateLimit::new(SAS_INTERVAL);
        let t0 = Instant::now();
        assert!(r.allow(t0));
        assert!(!r.allow(t0 + Duration::from_millis(10)));
        assert!(!r.allow(t0 + Duration::from_millis(999)));
        assert!(r.allow(t0 + SAS_INTERVAL));
        // Refused attempts do not push the window forward.
        assert!(!r.allow(t0 + Duration::from_millis(1500)));
        assert!(r.allow(t0 + Duration::from_millis(2000)));
    }

    #[test]
    fn gate_requires_keyframe_first_and_after_require() {
        let mut g = KeyGate::new();
        assert!(!g.admit(false));
        assert!(g.admit(true));
        assert!(g.admit(false));
        g.require();
        assert!(!g.admit(false));
        assert!(g.admit(true));
    }

    /// A send queue that never drains (worst case: the network is stalled).
    struct FakeOut {
        space: Cell<usize>,
        queued: Cell<usize>,
        sent: RefCell<Vec<Bytes>>,
    }

    impl FakeOut {
        fn new(space: usize) -> FakeOut {
            FakeOut { space: Cell::new(space), queued: Cell::new(0), sent: RefCell::new(vec![]) }
        }
    }

    impl DatagramOut for FakeOut {
        fn space(&self) -> usize {
            self.space.get()
        }
        fn queued(&self) -> usize {
            self.queued.get()
        }
        fn send(&self, d: Bytes) -> Result<(), SendDatagramError> {
            self.space.set(self.space.get().saturating_sub(d.len()));
            self.queued.set(self.queued.get() + d.len());
            self.sent.borrow_mut().push(d);
            Ok(())
        }
    }

    const BIG: usize = 1 << 30;

    fn frame(len: usize) -> EncodedFrame {
        EncodedFrame { data: vec![7; len], keyframe: false }
    }

    #[test]
    fn full_send_buffer_drops_rest_of_frame() {
        let one = proto::MAX_FRAG_PAYLOAD + 9;
        let out = FakeOut::new(one * 2);
        let r = send_frame(&out, 3, &frame(proto::MAX_FRAG_PAYLOAD * 5), BIG, &mut None).unwrap();
        assert!(matches!(r, Sent::Partial));
        assert_eq!(out.sent.borrow().len(), 2);

        let out = FakeOut::new(1 << 20);
        let r = send_frame(&out, 4, &frame(proto::MAX_FRAG_PAYLOAD * 5), BIG, &mut None).unwrap();
        assert!(matches!(r, Sent::All));
        assert_eq!(out.sent.borrow().len(), 5);
    }

    #[test]
    fn filter_drops_individual_fragments() {
        let out = FakeOut::new(1 << 20);
        let mut filter: Option<DatagramFilter> = Some(Box::new(|d: &[u8]| d[4] != 1));
        let r = send_frame(&out, 0, &frame(proto::MAX_FRAG_PAYLOAD * 3), BIG, &mut filter).unwrap();
        assert!(matches!(r, Sent::All));
        assert_eq!(out.sent.borrow().len(), 2);
    }

    #[test]
    fn frames_over_the_latency_budget_are_dropped_not_queued() {
        let budget = 10_000;
        let out = FakeOut::new(1 << 20);
        // A frame bigger than the budget still goes out whole on an empty queue.
        let r = send_frame(&out, 0, &frame(25_000), budget, &mut None).unwrap();
        assert!(matches!(r, Sent::All));
        let after_first = out.sent.borrow().len();
        // The queue is not draining: the next frames are dropped, nothing is queued.
        for id in 1..5 {
            let r = send_frame(&out, id, &frame(3_000), budget, &mut None).unwrap();
            assert!(matches!(r, Sent::Partial));
        }
        assert_eq!(out.sent.borrow().len(), after_first);
        assert_eq!(out.queued.get(), out.sent.borrow().iter().map(|d| d.len()).sum::<usize>());
        // Once the queue drains below the budget, frames flow again.
        out.queued.set(budget / 2);
        let r = send_frame(&out, 5, &frame(3_000), budget, &mut None).unwrap();
        assert!(matches!(r, Sent::All));
    }

    #[test]
    fn budget_is_100ms_of_video_with_a_floor() {
        assert_eq!(send_budget(20_000), 250_000);
        assert_eq!(send_budget(8_000), 100_000);
        assert_eq!(send_budget(1_000), MIN_SEND_BUDGET);
    }

    #[test]
    fn held_frame_waits_only_until_its_slot() {
        assert_eq!(capture_wait_ms(false, Duration::from_millis(3)), CAPTURE_WAIT_MS);
        assert_eq!(capture_wait_ms(true, Duration::from_millis(3)), 3);
        assert_eq!(capture_wait_ms(true, Duration::from_micros(2_100)), 3);
        assert_eq!(capture_wait_ms(true, Duration::from_millis(40)), CAPTURE_WAIT_MS);
        assert_eq!(capture_wait_ms(true, Duration::ZERO), 0);
    }

    #[test]
    fn force_key_once_then_retry_only_after_interval() {
        let t0 = Instant::now();
        let mut f = ForceKey { needed: false, last_forced: None };
        assert!(!f.force_now(t0));
        f.need();
        assert!(f.force_now(t0));
        assert!(!f.force_now(t0 + Duration::from_millis(50)), "no back-to-back force");
        f.need(); // a repeated need while waiting does not restart forcing
        assert!(!f.force_now(t0 + Duration::from_millis(60)));
        assert!(f.force_now(t0 + FORCE_KEY_RETRY));
        f.got_keyframe();
        assert!(!f.force_now(t0 + Duration::from_secs(1)));
    }
}
