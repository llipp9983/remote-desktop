//! Host side: the session loop and the desktop frame source.
use crate::{read_control, write_control, FrameSource, InputSink, Result, SessionError, SourceEvent};
use bytes::Bytes;
use input::Rect;
use link::Link;
use media::windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use media::{CaptureResult, Capturer, EncodedFrame, Encoder, Gpu, MediaError, Nv12Converter};
use proto::{fragment, ByeReason, Control};
use quinn::SendDatagramError;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// The viewer must open the control stream and send `Hello` within this time.
pub const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
/// Keyframe requests closer together than this are ignored (one is enough).
pub const KEYFRAME_REQUEST_INTERVAL: Duration = Duration::from_millis(200);
/// Encoded frames waiting for the network side. Small on purpose: when the network
/// side falls behind, frames are dropped (and a keyframe forced), never queued.
const FRAME_QUEUE: usize = 2;

/// Test hook: called with every datagram before it is sent; `false` drops it (as if
/// the network lost it).
#[doc(hidden)]
pub type DatagramFilter = Box<dyn FnMut(&[u8]) -> bool + Send>;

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
    fn send(&self, d: Bytes) -> Result<(), SendDatagramError>;
}

impl DatagramOut for quinn::Connection {
    fn space(&self) -> usize {
        self.datagram_send_buffer_space()
    }
    fn send(&self, d: Bytes) -> Result<(), SendDatagramError> {
        self.send_datagram(d)
    }
}

enum Sent {
    All,
    /// The send buffer was full (or a fragment was refused): the rest of the frame
    /// was dropped.
    Partial,
    Disconnected,
}

fn send_frame(
    out: &impl DatagramOut,
    frame_id: u32,
    frame: &EncodedFrame,
    filter: &mut Option<DatagramFilter>,
) -> Result<Sent> {
    for d in fragment(frame_id, frame.keyframe, &frame.data) {
        if out.space() < d.len() {
            return Ok(Sent::Partial);
        }
        if let Some(f) = filter.as_mut() {
            if !f(&d) {
                continue;
            }
        }
        match out.send(Bytes::from(d)) {
            Ok(()) => {}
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
    /// Ask the source for a keyframe. Set by the network side (keyframe request,
    /// dropped frame) and the encoding thread; cleared by the encoding thread when a
    /// keyframe comes out.
    want_key: AtomicBool,
    stop: AtomicBool,
    /// Pending bitrate change in kbps (0 = none).
    bitrate: AtomicU32,
}

enum HostEvent {
    Frame(EncodedFrame),
    Resized { width: u32, height: u32, rect: Option<Rect> },
    Failed(SessionError),
}

fn encode_loop(mut source: Box<dyn FrameSource>, shared: Arc<Shared>, tx: mpsc::Sender<HostEvent>) {
    let mut gate = KeyGate::new();
    while !shared.stop.load(Ordering::Acquire) {
        let kbps = shared.bitrate.swap(0, Ordering::AcqRel);
        if kbps > 0 {
            source.set_bitrate(kbps);
        }
        let force = shared.want_key.load(Ordering::Acquire);
        match source.next(force) {
            Ok(SourceEvent::Encoded(f)) => {
                if !gate.admit(f.keyframe) {
                    continue;
                }
                if f.keyframe {
                    shared.want_key.store(false, Ordering::Release);
                }
                match tx.try_send(HostEvent::Frame(f)) {
                    Ok(()) => {}
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        gate.require();
                        shared.want_key.store(true, Ordering::Release);
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => return,
                }
            }
            Ok(SourceEvent::Idle) => {}
            Ok(SourceEvent::Resized { width, height }) => {
                gate.require();
                shared.want_key.store(true, Ordering::Release);
                let rect = source.desktop_rect();
                if tx.blocking_send(HostEvent::Resized { width, height, rect }).is_err() {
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

/// Runs a host session until the viewer says `Bye`, the connection drops, or the
/// source fails. Accepts the viewer's control stream and `Hello`, sends
/// `VideoConfig`, then streams frames from `source` (on a dedicated OS thread) as
/// datagrams and feeds `Input` to `sink`. `sink.release_all()` is always called on
/// the way out. A disconnect or `Bye` is `Ok(())`.
pub async fn run_host(link: Link, source: Box<dyn FrameSource>, sink: Box<dyn InputSink>) -> Result<()> {
    run_host_filtered(link, source, sink, None).await
}

/// [`run_host`] with a datagram filter (tests simulate loss with it).
#[doc(hidden)]
pub async fn run_host_filtered(
    link: Link,
    source: Box<dyn FrameSource>,
    mut sink: Box<dyn InputSink>,
    mut filter: Option<DatagramFilter>,
) -> Result<()> {
    let conn = link.conn;
    let lost = |e: &dyn std::fmt::Display| SessionError::Connection(e.to_string());
    let (mut send, mut recv) = tokio::time::timeout(HELLO_TIMEOUT, async {
        let (send, mut recv) = conn.accept_bi().await.map_err(|e| lost(&e))?;
        match read_control(&mut recv).await.map_err(|e| lost(&e))? {
            Some(Control::Hello { .. }) => Ok((send, recv)),
            other => Err(SessionError::Protocol(format!("expected Hello, got {other:?}"))),
        }
    })
    .await
    .map_err(|_| SessionError::Connection("viewer sent no Hello".into()))??;

    let (width, height) = source.size();
    if let Some(r) = source.desktop_rect() {
        sink.set_monitor(r);
    }
    write_control(&mut send, &Control::VideoConfig { width, height })
        .await
        .map_err(|e| lost(&e))?;

    let (ctrl_tx, mut ctrl_rx) = mpsc::channel::<Control>(64);
    let reader = tokio::spawn(async move {
        while let Ok(Some(m)) = read_control(&mut recv).await {
            if ctrl_tx.send(m).await.is_err() {
                break;
            }
        }
    });

    let shared = Arc::new(Shared {
        want_key: AtomicBool::new(true),
        stop: AtomicBool::new(false),
        bitrate: AtomicU32::new(0),
    });
    let (ev_tx, mut ev_rx) = mpsc::channel::<HostEvent>(FRAME_QUEUE);
    let thread_shared = shared.clone();
    let encoder = std::thread::Builder::new()
        .name("session-encode".into())
        .spawn(move || encode_loop(source, thread_shared, ev_tx))
        .map_err(|e| SessionError::Protocol(format!("spawn encode thread: {e}")))?;

    let mut gate = KeyGate::new();
    let mut frame_id: u32 = 0;
    let mut last_key_request: Option<Instant> = None;
    let result = loop {
        tokio::select! {
            ev = ev_rx.recv() => match ev {
                Some(HostEvent::Frame(f)) => {
                    if !gate.admit(f.keyframe) {
                        continue;
                    }
                    let sent = send_frame(&conn, frame_id, &f, &mut filter);
                    frame_id = frame_id.wrapping_add(1);
                    match sent {
                        Ok(Sent::All) => {}
                        Ok(Sent::Partial) => {
                            gate.require();
                            shared.want_key.store(true, Ordering::Release);
                        }
                        Ok(Sent::Disconnected) => break Ok(()),
                        Err(e) => break Err(e),
                    }
                }
                Some(HostEvent::Resized { width, height, rect }) => {
                    if let Some(r) = rect {
                        sink.set_monitor(r);
                    }
                    gate.require();
                    if write_control(&mut send, &Control::VideoConfig { width, height }).await.is_err() {
                        break Ok(());
                    }
                }
                Some(HostEvent::Failed(e)) => {
                    _ = write_control(&mut send, &Control::Bye { reason: ByeReason::Error }).await;
                    break Err(e);
                }
                None => break Err(SessionError::Protocol("encode thread stopped".into())),
            },
            msg = ctrl_rx.recv() => match msg {
                Some(Control::Input(ev)) => sink.inject(&ev),
                Some(Control::RequestKeyframe) => {
                    if last_key_request.is_none_or(|t| t.elapsed() >= KEYFRAME_REQUEST_INTERVAL) {
                        last_key_request = Some(Instant::now());
                        shared.want_key.store(true, Ordering::Release);
                    }
                }
                Some(Control::SetBitrate { kbps }) => shared.bitrate.store(kbps.max(1), Ordering::Release),
                Some(Control::Ping { t_us }) => {
                    if write_control(&mut send, &Control::Pong { t_us }).await.is_err() {
                        break Ok(());
                    }
                }
                Some(Control::Bye { .. }) | None => break Ok(()),
                Some(_) => {}
            },
        }
    };

    sink.release_all();
    shared.stop.store(true, Ordering::Release);
    drop(ev_rx);
    reader.abort();
    _ = send.finish();
    conn.close(0u32.into(), b"bye");
    _ = tokio::task::spawn_blocking(move || encoder.join()).await;
    result
}

// ---------------------------------------------------------------- DesktopSource

/// How long one `next` call waits for a desktop update (also the `Encoder::poll`
/// cadence while the screen is static).
const CAPTURE_WAIT_MS: u32 = 10;
/// Retry interval for rebuilding the pipeline after a device loss.
pub const REBUILD_INTERVAL: Duration = Duration::from_millis(500);

struct Pipeline {
    // Field order = drop order: encoder and converter before the device.
    enc: Encoder,
    conv: Nv12Converter,
    cap: Capturer,
    gpu: Gpu,
}

impl Pipeline {
    fn build(display_index: u32, fps: u32, kbps: u32) -> Result<Pipeline, MediaError> {
        let gpu = Gpu::for_output(display_index)?;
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
}

/// Desktop capture -> NV12 -> H.264 for one display. Frames are encoded at most
/// `fps` times a second (a faster update is held and sent when its slot comes).
/// When the duplication is recreated the converter/encoder follow the new size and
/// `Resized` is reported; when the device is lost (or the pipeline fails) the whole
/// pipeline is rebuilt every [`REBUILD_INTERVAL`] until it works, then `Resized`.
pub struct DesktopSource {
    display_index: u32,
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
}

// SAFETY: the held texture belongs to the pipeline's multithread-protected device
// and is only used by the thread that owns the source (media threading rule).
unsafe impl Send for DesktopSource {}

impl DesktopSource {
    pub fn new(display_index: u32, fps: u32, kbps: u32) -> Result<DesktopSource> {
        let pipe = Pipeline::build(display_index, fps, kbps)?;
        Ok(DesktopSource {
            display_index,
            fps: fps.max(1),
            kbps,
            size: pipe.cap.size(),
            rect: Some(pipe.rect()),
            pipe: Some(pipe),
            pending_key: true,
            last_rebuild: Instant::now(),
            last_encode: None,
            held: None,
        })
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
        match Pipeline::build(self.display_index, self.fps, self.kbps) {
            Ok(p) => {
                self.size = p.cap.size();
                self.rect = Some(p.rect());
                self.pipe = Some(p);
                self.pending_key = true;
                SourceEvent::Resized { width: self.size.0, height: self.size.1 }
            }
            Err(e) => {
                eprintln!("session: pipeline rebuild failed: {e}");
                SourceEvent::Idle
            }
        }
    }

    fn slot_open(&self) -> bool {
        let interval = Duration::from_secs(1) / self.fps;
        self.last_encode.is_none_or(|t| t.elapsed() >= interval)
    }

    fn encode(&mut self, tex: &ID3D11Texture2D) -> Result<Option<EncodedFrame>, MediaError> {
        let p = self.pipe.as_mut().expect("pipeline present");
        let nv12 = p.conv.convert(tex)?;
        let out = p.enc.encode(&nv12, self.pending_key)?;
        self.pending_key = false;
        self.last_encode = Some(Instant::now());
        match out {
            Some(f) => Ok(Some(f)),
            None => p.enc.poll(),
        }
    }

    fn poll(&mut self) -> Result<Option<EncodedFrame>, MediaError> {
        self.pipe.as_mut().expect("pipeline present").enc.poll()
    }

    fn step(&mut self) -> Result<SourceEvent, MediaError> {
        let captured = self
            .pipe
            .as_mut()
            .expect("pipeline present")
            .cap
            .next_frame(CAPTURE_WAIT_MS)?;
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
        if self.pipe.is_none() {
            return Ok(self.rebuild());
        }
        match self.step() {
            Ok(ev) => Ok(ev),
            Err(e) => {
                // DEVICE_REMOVED/RESET from capture, or a converter/encoder failure:
                // start over with a fresh device.
                self.lose(&e);
                Ok(SourceEvent::Idle)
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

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

    struct FakeOut {
        space: Cell<usize>,
        sent: RefCell<Vec<Bytes>>,
    }

    impl DatagramOut for FakeOut {
        fn space(&self) -> usize {
            self.space.get()
        }
        fn send(&self, d: Bytes) -> Result<(), SendDatagramError> {
            self.space.set(self.space.get().saturating_sub(d.len()));
            self.sent.borrow_mut().push(d);
            Ok(())
        }
    }

    fn frame(len: usize) -> EncodedFrame {
        EncodedFrame { data: vec![7; len], keyframe: false }
    }

    #[test]
    fn full_send_buffer_drops_rest_of_frame() {
        let one = proto::MAX_FRAG_PAYLOAD + 9;
        let out = FakeOut { space: Cell::new(one * 2), sent: RefCell::new(vec![]) };
        let r = send_frame(&out, 3, &frame(proto::MAX_FRAG_PAYLOAD * 5), &mut None).unwrap();
        assert!(matches!(r, Sent::Partial));
        assert_eq!(out.sent.borrow().len(), 2);

        let out = FakeOut { space: Cell::new(1 << 20), sent: RefCell::new(vec![]) };
        let r = send_frame(&out, 4, &frame(proto::MAX_FRAG_PAYLOAD * 5), &mut None).unwrap();
        assert!(matches!(r, Sent::All));
        assert_eq!(out.sent.borrow().len(), 5);
    }

    #[test]
    fn filter_drops_individual_fragments() {
        let out = FakeOut { space: Cell::new(1 << 20), sent: RefCell::new(vec![]) };
        let mut filter: Option<DatagramFilter> = Some(Box::new(|d: &[u8]| d[4] != 1));
        let r = send_frame(&out, 0, &frame(proto::MAX_FRAG_PAYLOAD * 3), &mut filter).unwrap();
        assert!(matches!(r, Sent::All));
        assert_eq!(out.sent.borrow().len(), 2);
    }
}
