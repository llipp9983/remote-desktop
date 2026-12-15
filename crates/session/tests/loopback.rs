//! End-to-end session tests over a real loopback QUIC `Link` pair.
//!
//! GPU tests encode with the real `media::Encoder` and decode with the real
//! `media::Decoder`; they take [`GPU`] so encoder sessions do not pile up and the
//! timing assertions are not disturbed by each other. "Raw" tests drive the host with
//! a scripted source and talk to it with bare control messages and datagrams.
use media::windows::Win32::Graphics::Direct3D11::{
    ID3D11Texture2D, D3D11_BIND_SHADER_RESOURCE, D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT,
};
use media::windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use media::{EncodedFrame, Encoder, Gpu, Nv12Converter};
use proto::{Control, InputEvent};
use session::{
    read_control, reject, run_host, run_host_filtered, write_control, CancellationToken,
    DesktopSource, EndReason, FrameSource, HostStop, InputSink, SessionError, SourceEvent,
    ViewerSession,
};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

static GPU: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

// ------------------------------------------------------------------ helpers

#[derive(Clone, Default)]
struct Recorder {
    events: Arc<Mutex<Vec<InputEvent>>>,
    releases: Arc<AtomicUsize>,
}

struct RecordingSink(Recorder);

impl InputSink for RecordingSink {
    fn inject(&mut self, ev: &InputEvent) {
        self.0.events.lock().unwrap().push(ev.clone());
    }
    fn release_all(&mut self) {
        self.0.releases.fetch_add(1, Ordering::SeqCst);
    }
}

/// A sink that can send Ctrl+Alt+Del and counts how often it was asked to.
struct SasSink(Arc<AtomicUsize>);

impl InputSink for SasSink {
    fn inject(&mut self, _ev: &InputEvent) {}
    fn release_all(&mut self) {}
    fn supports_secure_attention(&self) -> bool {
        true
    }
    fn secure_attention(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

/// A `w`x`h` BGRA texture filled with one color.
fn solid_bgra_texture(gpu: &Gpu, w: u32, h: u32, bgra: [u8; 4]) -> ID3D11Texture2D {
    let pixels: Vec<u8> = bgra.iter().copied().cycle().take((w * h * 4) as usize).collect();
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let init = D3D11_SUBRESOURCE_DATA {
        pSysMem: pixels.as_ptr() as *const _,
        SysMemPitch: w * 4,
        SysMemSlicePitch: 0,
    };
    let mut tex = None;
    unsafe { gpu.device.CreateTexture2D(&desc, Some(&init), Some(&mut tex)) }.unwrap();
    tex.unwrap()
}

/// Encodes a solid-color frame with the real encoder every ~16 ms. Optionally
/// switches to another size after `resize_after` frames (emitting `Resized`).
struct FakeSource {
    gpu: Gpu,
    size: (u32, u32),
    conv: Nv12Converter,
    enc: Encoder,
    tex: ID3D11Texture2D,
    last: Option<Instant>,
    frames: u32,
    resize_after: Option<(u32, (u32, u32))>,
    /// Fail with an error after this many frames.
    fail_after: Option<u32>,
    /// Number of `next(force_key = true)` calls.
    forced: Arc<AtomicUsize>,
}

// SAFETY: test-only; the texture belongs to the multithread-protected device of
// `gpu` and is used from one thread at a time (media crate threading rule).
unsafe impl Send for FakeSource {}

impl FakeSource {
    fn new(w: u32, h: u32) -> FakeSource {
        let gpu = Gpu::for_output(0).unwrap();
        let conv = Nv12Converter::new(&gpu, w, h).unwrap();
        let enc = Encoder::new(&gpu, w, h, 60, 4_000).unwrap();
        let tex = solid_bgra_texture(&gpu, w, h, [0, 128, 255, 255]);
        FakeSource {
            gpu,
            size: (w, h),
            conv,
            enc,
            tex,
            last: None,
            frames: 0,
            resize_after: None,
            fail_after: None,
            forced: Arc::new(AtomicUsize::new(0)),
        }
    }
}

impl FrameSource for FakeSource {
    fn size(&self) -> (u32, u32) {
        self.size
    }

    fn next(&mut self, force_key: bool) -> Result<SourceEvent, SessionError> {
        if let Some(last) = self.last {
            let due = last + Duration::from_millis(16);
            let now = Instant::now();
            if due > now {
                std::thread::sleep(due - now);
            }
        }
        self.last = Some(Instant::now());
        if force_key {
            self.forced.fetch_add(1, Ordering::SeqCst);
        }
        if let Some((n, (w, h))) = self.resize_after {
            if self.frames == n {
                self.resize_after = None;
                self.conv = Nv12Converter::new(&self.gpu, w, h).unwrap();
                self.enc = Encoder::new(&self.gpu, w, h, 60, 4_000).unwrap();
                self.tex = solid_bgra_texture(&self.gpu, w, h, [255, 0, 0, 255]);
                self.size = (w, h);
                return Ok(SourceEvent::Resized { width: w, height: h });
            }
        }
        if self.fail_after == Some(self.frames) {
            return Err(SessionError::Protocol("fake source failure".into()));
        }
        self.frames += 1;
        let nv12 = self.conv.convert(&self.tex)?;
        if let Some(f) = self.enc.encode(&nv12, force_key)? {
            return Ok(SourceEvent::Encoded(f));
        }
        Ok(match self.enc.poll()? {
            Some(f) => SourceEvent::Encoded(f),
            None => SourceEvent::Idle,
        })
    }

    fn set_bitrate(&mut self, kbps: u32) {
        self.enc.set_bitrate(kbps);
    }
}

async fn wait_until(limit: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + limit;
    while Instant::now() < end {
        if cond() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    cond()
}

fn frame_size(v: &ViewerSession) -> Option<(u32, u32)> {
    v.latest_frame().map(|f| (f.width, f.height))
}

// ------------------------------------------------------------------ GPU tests

#[tokio::test(flavor = "multi_thread")]
async fn frames_flow_and_input_arrives() {
    let _gpu = GPU.lock().await;
    let source = FakeSource::new(320, 240);
    let rec = Recorder::default();
    let (host, viewer_link) = link::testutil::linked_pair().await;
    let host_task = tokio::spawn(run_host(host, Box::new(source), Box::new(RecordingSink(rec.clone())), CancellationToken::new()));
    let viewer = ViewerSession::start(viewer_link).await.unwrap();
    let repaints = Arc::new(AtomicUsize::new(0));
    let r = repaints.clone();
    viewer.on_frame(Box::new(move || {
        r.fetch_add(1, Ordering::SeqCst);
    }));

    assert!(
        wait_until(Duration::from_secs(1), || frame_size(&viewer) == Some((320, 240))).await,
        "no 320x240 frame within 1 s"
    );
    let key = InputEvent::Key { scancode: 0x1E, extended: false, down: true };
    viewer.send_input(key.clone());
    assert!(
        wait_until(Duration::from_secs(1), || rec.events.lock().unwrap().contains(&key)).await,
        "input did not reach the sink within 1 s"
    );
    assert!(wait_until(Duration::from_secs(1), || repaints.load(Ordering::SeqCst) > 0).await);
    viewer.set_bitrate(2_000);
    viewer.close();
    tokio::time::timeout(Duration::from_secs(5), host_task).await.unwrap().unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn resize_reaches_viewer() {
    let _gpu = GPU.lock().await;
    let mut source = FakeSource::new(320, 240);
    source.resize_after = Some((20, (640, 480)));
    let (host, viewer_link) = link::testutil::linked_pair().await;
    let host_task =
        tokio::spawn(run_host(host, Box::new(source), Box::new(RecordingSink(Recorder::default())), CancellationToken::new()));
    let viewer = ViewerSession::start(viewer_link).await.unwrap();
    assert!(
        wait_until(Duration::from_secs(1), || frame_size(&viewer) == Some((320, 240))).await,
        "no 320x240 frame"
    );
    assert!(
        wait_until(Duration::from_secs(3), || frame_size(&viewer) == Some((640, 480))).await,
        "viewer never showed the resized 640x480 frame"
    );
    viewer.close();
    tokio::time::timeout(Duration::from_secs(5), host_task).await.unwrap().unwrap().unwrap();
}

fn header(d: &[u8]) -> (u32, u16, u16, bool) {
    (
        u32::from_le_bytes(d[0..4].try_into().unwrap()),
        u16::from_le_bytes(d[4..6].try_into().unwrap()),
        u16::from_le_bytes(d[6..8].try_into().unwrap()),
        d[8] & 1 != 0,
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn dropped_datagrams_recover_via_keyframe() {
    let _gpu = GPU.lock().await;
    let source = FakeSource::new(320, 240);
    let forced = source.forced.clone();
    let dropped = Arc::new(AtomicBool::new(false));
    let forced_at_drop = Arc::new(AtomicUsize::new(usize::MAX));
    let (d, f, fad) = (dropped.clone(), forced.clone(), forced_at_drop.clone());
    // Lose the first fragment of frame 15 (a P frame: frames 0.. start with one key).
    let filter = Box::new(move |dg: &[u8]| {
        let (id, idx, _, key) = header(dg);
        if id == 15 && idx == 0 && !key {
            fad.store(f.load(Ordering::SeqCst), Ordering::SeqCst);
            d.store(true, Ordering::SeqCst);
            return false;
        }
        true
    });
    let (host, viewer_link) = link::testutil::linked_pair().await;
    let host_task = tokio::spawn(run_host_filtered(
        host,
        Box::new(source),
        Box::new(RecordingSink(Recorder::default())),
        CancellationToken::new(),
        Some(filter),
    ));
    let viewer = ViewerSession::start(viewer_link).await.unwrap();
    let frames = Arc::new(AtomicUsize::new(0));
    let fr = frames.clone();
    viewer.on_frame(Box::new(move || {
        fr.fetch_add(1, Ordering::SeqCst);
    }));

    assert!(wait_until(Duration::from_secs(2), || dropped.load(Ordering::SeqCst)).await, "no drop");
    let t0 = Instant::now();
    assert!(
        wait_until(Duration::from_secs(2), || {
            forced.load(Ordering::SeqCst) > forced_at_drop.load(Ordering::SeqCst)
        })
        .await,
        "source was never asked for a keyframe after the loss"
    );
    let after_key = frames.load(Ordering::SeqCst);
    assert!(
        wait_until(Duration::from_secs(2).saturating_sub(t0.elapsed()), || {
            frames.load(Ordering::SeqCst) > after_key
        })
        .await,
        "no new frame after the recovery keyframe"
    );
    viewer.close();
    tokio::time::timeout(Duration::from_secs(5), host_task).await.unwrap().unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn disconnect_releases_keys() {
    let _gpu = GPU.lock().await;
    let source = FakeSource::new(320, 240);
    let rec = Recorder::default();
    let (host, viewer_link) = link::testutil::linked_pair().await;
    let host_task = tokio::spawn(run_host(host, Box::new(source), Box::new(RecordingSink(rec.clone())), CancellationToken::new()));
    let viewer = ViewerSession::start(viewer_link).await.unwrap();
    let key = InputEvent::Key { scancode: 0x2A, extended: false, down: true };
    viewer.send_input(key.clone());
    assert!(wait_until(Duration::from_secs(1), || rec.events.lock().unwrap().contains(&key)).await);
    assert_eq!(rec.releases.load(Ordering::SeqCst), 0);
    viewer.close();
    assert!(
        wait_until(Duration::from_secs(2), || rec.releases.load(Ordering::SeqCst) > 0).await,
        "release_all not called after the viewer closed"
    );
    tokio::time::timeout(Duration::from_secs(5), host_task).await.unwrap().unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn stats_report_rtt() {
    let _gpu = GPU.lock().await;
    let source = FakeSource::new(320, 240);
    let (host, viewer_link) = link::testutil::linked_pair().await;
    let host_task =
        tokio::spawn(run_host(host, Box::new(source), Box::new(RecordingSink(Recorder::default())), CancellationToken::new()));
    let viewer = ViewerSession::start(viewer_link).await.unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    let s = viewer.stats();
    assert!(s.rtt_ms > 0.0, "rtt {}", s.rtt_ms);
    assert!(s.fps > 10.0, "fps {}", s.fps);
    assert!(s.kbps > 0.0, "kbps {}", s.kbps);
    viewer.close();
    tokio::time::timeout(Duration::from_secs(5), host_task).await.unwrap().unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn desktop_source_produces_keyframe() {
    let _gpu = GPU.lock().await;
    let mut src = DesktopSource::new(0, 60, 8_000).unwrap();
    let (w, h) = src.size();
    assert!(w > 0 && h > 0);
    let rect = src.desktop_rect().expect("desktop rect");
    assert!(rect.w > 0 && rect.h > 0);
    let end = Instant::now() + Duration::from_secs(3);
    let mut got = None;
    while Instant::now() < end && got.is_none() {
        if let SourceEvent::Encoded(f) = src.next(true).unwrap() {
            got = Some(f);
        }
    }
    let f: EncodedFrame = got.expect("no encoded desktop frame within 3 s");
    assert!(f.keyframe);
}

/// Selecting the display already shown rebuilds nothing: the next `next` is not
/// `Resized`.
#[tokio::test(flavor = "multi_thread")]
async fn desktop_source_select_same_display_does_not_rebuild() {
    let _gpu = GPU.lock().await;
    let mut src = DesktopSource::new_primary(60, 8_000).unwrap();
    let device = src.current_display().expect("device name");
    assert!(device.starts_with(r"\\.\DISPLAY"), "{device}");
    let listed = media::list_displays().unwrap();
    let primary = listed.iter().find(|d| d.x == 0 && d.y == 0).map(|d| d.device.clone());
    assert_eq!(Some(device.clone()), primary.or_else(|| listed.first().map(|d| d.device.clone())));
    src.select_display(&device);
    assert!(!matches!(src.next(true).unwrap(), SourceEvent::Resized { .. }));
    assert_eq!(src.current_display(), Some(device));
}

/// A display that does not exist falls back to the primary through a real
/// rebuild (`Resized`), and frames flow again afterwards.
#[tokio::test(flavor = "multi_thread")]
async fn desktop_source_unknown_display_falls_back_to_primary() {
    let _gpu = GPU.lock().await;
    let mut src = DesktopSource::new_primary(60, 8_000).unwrap();
    let device = src.current_display().unwrap();
    src.select_display(r"\\.\DISPLAY99");
    let t = Instant::now();
    assert!(matches!(src.next(false).unwrap(), SourceEvent::Resized { .. }));
    assert!(t.elapsed() < Duration::from_millis(500), "rebuild took {:?}", t.elapsed());
    assert_eq!(src.current_display(), Some(device));
    let end = Instant::now() + Duration::from_secs(3);
    let mut key = false;
    while Instant::now() < end && !key {
        if let SourceEvent::Encoded(f) = src.next(false).unwrap() {
            key = f.keyframe;
        }
    }
    assert!(key, "no keyframe after the rebuild");
}

/// A switch whose pipeline cannot be built goes back to the display shown
/// before (`Resized`, same device), frames flow again, and the same switch can be
/// asked for again (it is not mistaken for the display already shown).
#[tokio::test(flavor = "multi_thread")]
async fn desktop_source_failed_switch_returns_to_previous_display() {
    let _gpu = GPU.lock().await;
    let mut src = DesktopSource::new_primary(60, 8_000).unwrap();
    let device = src.current_display().unwrap();
    let other = r"\\.\DISPLAY99";
    src.simulate_build_failures(1);
    src.select_display(other);
    assert!(matches!(src.next(false).unwrap(), SourceEvent::Resized { .. }));
    assert_eq!(src.current_display(), Some(device.clone()));
    let end = Instant::now() + Duration::from_secs(3);
    let mut key = false;
    while Instant::now() < end && !key {
        if let SourceEvent::Encoded(f) = src.next(false).unwrap() {
            key = f.keyframe;
        }
    }
    assert!(key, "no keyframe after going back");

    // Both builds fail: no picture for now, but the rebuild targets the previous
    // display and gets there.
    src.simulate_build_failures(2);
    src.select_display(other);
    assert!(matches!(src.next(false).unwrap(), SourceEvent::Idle));
    assert_eq!(src.current_display(), Some(device.clone()));
    let end = Instant::now() + Duration::from_secs(3);
    let mut resized = false;
    while Instant::now() < end && !resized {
        resized = matches!(src.next(false).unwrap(), SourceEvent::Resized { .. });
    }
    assert!(resized, "no rebuild onto the previous display");
    assert_eq!(src.current_display(), Some(device));
}

/// The thread that builds the capture pipeline (as the app does, via
/// `spawn_blocking`) must stay able to change desktop: `SetThreadDesktop` fails with
/// `ERROR_BUSY` once a thread owns a window or hook, and capture follows the input
/// desktop from that thread. `attach_to_input_desktop` always calls it.
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn desktop_source_thread_can_switch_desktop() {
    let _gpu = GPU.lock().await;
    tokio::task::spawn_blocking(|| {
        let mut src = DesktopSource::new(0, 60, 20_000).unwrap();
        // Encode a little too: the host's encode thread both encodes and rebuilds.
        let end = Instant::now() + Duration::from_millis(300);
        while Instant::now() < end {
            src.next(true).unwrap();
        }
        desktop::attach_to_input_desktop().expect("SetThreadDesktop on the source thread");
        assert!(desktop::follow_input_desktop().is_ok());
        drop(src);
    })
    .await
    .unwrap();
}

// ------------------------------------------------------------------ raw host tests

/// Emits tiny fake frames every 5 ms. The first frame is never a keyframe (even
/// when forced) so the host's "keyframe first" gate can be checked; afterwards a
/// frame is a keyframe exactly when forced.
struct ScriptSource {
    calls: u32,
    keyframes: Arc<AtomicUsize>,
}

impl FrameSource for ScriptSource {
    fn size(&self) -> (u32, u32) {
        (64, 48)
    }
    fn next(&mut self, force_key: bool) -> Result<SourceEvent, SessionError> {
        std::thread::sleep(Duration::from_millis(5));
        self.calls += 1;
        let keyframe = force_key && self.calls > 1;
        if keyframe {
            self.keyframes.fetch_add(1, Ordering::SeqCst);
        }
        Ok(SourceEvent::Encoded(EncodedFrame { data: vec![self.calls as u8; 32], keyframe }))
    }
    fn set_bitrate(&mut self, _kbps: u32) {}
}

struct RawViewer {
    conn: quinn::Connection,
    send: quinn::SendStream,
    recv: quinn::RecvStream,
}

async fn raw_session() -> (RawViewer, Arc<AtomicUsize>, Recorder, tokio::task::JoinHandle<Result<(), SessionError>>) {
    let keyframes = Arc::new(AtomicUsize::new(0));
    let rec = Recorder::default();
    let (host, viewer) = link::testutil::linked_pair().await;
    let task = tokio::spawn(run_host(
        host,
        Box::new(ScriptSource { calls: 0, keyframes: keyframes.clone() }),
        Box::new(RecordingSink(rec.clone())),
        CancellationToken::new(),
    ));
    let (mut send, mut recv) = viewer.conn.open_bi().await.unwrap();
    write_control(&mut send, &Control::Hello { device_id: uuid::Uuid::nil(), name: String::new() })
        .await
        .unwrap();
    let first = tokio::time::timeout(Duration::from_secs(2), read_control(&mut recv))
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(first, Control::VideoConfig { width: 64, height: 48 });
    let caps = tokio::time::timeout(Duration::from_secs(2), read_control(&mut recv))
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(caps, Control::HostCaps { sas: false }, "HostCaps right after the first VideoConfig");
    (RawViewer { conn: viewer.conn, send, recv }, keyframes, rec, task)
}

#[tokio::test]
async fn first_frame_after_video_config_is_keyframe() {
    let (v, _, _, _task) = raw_session().await;
    let d = tokio::time::timeout(Duration::from_secs(2), v.conn.read_datagram())
        .await
        .unwrap()
        .unwrap();
    let (id, _, _, key) = header(&d);
    assert!(key, "first datagram after VideoConfig is not a keyframe");
    assert_eq!(id, 0);
}

#[tokio::test]
async fn keyframe_requests_are_rate_limited() {
    let (mut v, keyframes, _, _task) = raw_session().await;
    tokio::time::timeout(Duration::from_secs(2), v.conn.read_datagram()).await.unwrap().unwrap();
    tokio::time::sleep(Duration::from_millis(250)).await;
    let k0 = keyframes.load(Ordering::SeqCst);
    for _ in 0..3 {
        write_control(&mut v.send, &Control::RequestKeyframe).await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(keyframes.load(Ordering::SeqCst), k0 + 1, "a burst must give exactly one keyframe");
    tokio::time::sleep(Duration::from_millis(150)).await;
    write_control(&mut v.send, &Control::RequestKeyframe).await.unwrap();
    assert!(
        wait_until(Duration::from_millis(500), || keyframes.load(Ordering::SeqCst) == k0 + 2).await,
        "request after 200 ms not honored"
    );
}

#[tokio::test]
async fn ping_gets_pong() {
    let (mut v, _, _, _task) = raw_session().await;
    write_control(&mut v.send, &Control::Ping { t_us: 4242 }).await.unwrap();
    let got = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match read_control(&mut v.recv).await.unwrap() {
                Some(Control::Pong { t_us }) => return t_us,
                Some(_) => continue,
                None => panic!("stream ended"),
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(got, 4242);
}

#[tokio::test]
async fn bye_releases_keys_and_ends_host() {
    let (mut v, _, rec, task) = raw_session().await;
    let key = InputEvent::Key { scancode: 0x1D, extended: false, down: true };
    write_control(&mut v.send, &Control::Input(key.clone())).await.unwrap();
    assert!(wait_until(Duration::from_secs(1), || rec.events.lock().unwrap().contains(&key)).await);
    write_control(&mut v.send, &Control::Bye { reason: proto::ByeReason::User }).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), task).await.unwrap().unwrap().unwrap();
    assert_eq!(rec.releases.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn connection_loss_releases_keys() {
    let (v, _, rec, task) = raw_session().await;
    v.conn.close(0u32.into(), b"gone");
    tokio::time::timeout(Duration::from_secs(3), task).await.unwrap().unwrap().unwrap();
    assert_eq!(rec.releases.load(Ordering::SeqCst), 1);
}

// ------------------------------------------------------------------ ending tests

#[tokio::test(flavor = "multi_thread")]
async fn host_stop_tells_viewer_host_closed() {
    let _gpu = GPU.lock().await;
    let source = FakeSource::new(320, 240);
    let rec = Recorder::default();
    let stop = CancellationToken::new();
    let (host, viewer_link) = link::testutil::linked_pair().await;
    let host_task =
        tokio::spawn(run_host(host, Box::new(source), Box::new(RecordingSink(rec.clone())), stop.clone()));
    let viewer = ViewerSession::start(viewer_link).await.unwrap();
    assert!(wait_until(Duration::from_secs(1), || viewer.latest_frame().is_some()).await);
    assert_eq!(viewer.end_reason(), None);
    stop.cancel();
    tokio::time::timeout(Duration::from_secs(2), host_task).await.unwrap().unwrap().unwrap();
    assert_eq!(rec.releases.load(Ordering::SeqCst), 1);
    assert!(
        wait_until(Duration::from_secs(1), || viewer.end_reason().is_some()).await,
        "viewer did not notice the end"
    );
    assert_eq!(viewer.end_reason(), Some(EndReason::HostClosed));
}

#[tokio::test(flavor = "multi_thread")]
async fn host_failure_tells_viewer_host_error() {
    let _gpu = GPU.lock().await;
    let mut source = FakeSource::new(320, 240);
    source.fail_after = Some(10);
    let (host, viewer_link) = link::testutil::linked_pair().await;
    let host_task = tokio::spawn(run_host(
        host,
        Box::new(source),
        Box::new(RecordingSink(Recorder::default())),
        CancellationToken::new(),
    ));
    let viewer = ViewerSession::start(viewer_link).await.unwrap();
    let r = tokio::time::timeout(Duration::from_secs(3), host_task).await.unwrap().unwrap();
    assert!(r.is_err());
    assert!(wait_until(Duration::from_secs(1), || viewer.end_reason().is_some()).await);
    assert_eq!(viewer.end_reason(), Some(EndReason::HostError));
}

/// Always idle (a static screen); reports when the encode thread dropped it.
struct IdleSource {
    dropped: Arc<AtomicBool>,
}

impl FrameSource for IdleSource {
    fn size(&self) -> (u32, u32) {
        (64, 48)
    }
    fn next(&mut self, _force_key: bool) -> Result<SourceEvent, SessionError> {
        std::thread::sleep(Duration::from_millis(10));
        Ok(SourceEvent::Idle)
    }
    fn set_bitrate(&mut self, _kbps: u32) {}
}

impl Drop for IdleSource {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::SeqCst);
    }
}

async fn idle_session(
    stop: CancellationToken,
) -> (RawViewer, Arc<AtomicBool>, Recorder, tokio::task::JoinHandle<Result<(), SessionError>>) {
    let dropped = Arc::new(AtomicBool::new(false));
    let rec = Recorder::default();
    let (host, viewer) = link::testutil::linked_pair().await;
    let task = tokio::spawn(run_host(
        host,
        Box::new(IdleSource { dropped: dropped.clone() }),
        Box::new(RecordingSink(rec.clone())),
        stop,
    ));
    let (mut send, mut recv) = viewer.conn.open_bi().await.unwrap();
    write_control(&mut send, &Control::Hello { device_id: uuid::Uuid::nil(), name: String::new() })
        .await
        .unwrap();
    let first = read_control(&mut recv).await.unwrap().unwrap();
    assert!(matches!(first, Control::VideoConfig { .. }));
    let caps = read_control(&mut recv).await.unwrap().unwrap();
    assert_eq!(caps, Control::HostCaps { sas: false });
    (RawViewer { conn: viewer.conn, send, recv }, dropped, rec, task)
}

#[tokio::test]
async fn cancel_says_bye_releases_keys_and_stops_thread() {
    let stop = CancellationToken::new();
    let (mut v, dropped, rec, task) = idle_session(stop.clone()).await;
    stop.cancel();
    let t0 = Instant::now();
    let bye = tokio::time::timeout(Duration::from_secs(1), read_control(&mut v.recv))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(bye, Some(Control::Bye { reason: proto::ByeReason::User }));
    tokio::time::timeout(Duration::from_secs(1), task).await.unwrap().unwrap().unwrap();
    assert_eq!(rec.releases.load(Ordering::SeqCst), 1);
    assert!(
        wait_until(Duration::from_millis(500).saturating_sub(t0.elapsed()), || dropped.load(Ordering::SeqCst)).await,
        "encode thread still running 500 ms after cancel"
    );
}

#[tokio::test]
async fn aborted_host_still_releases_keys_and_stops_thread() {
    let (v, dropped, rec, task) = idle_session(CancellationToken::new()).await;
    task.abort();
    let t0 = Instant::now();
    assert!(task.await.unwrap_err().is_cancelled());
    assert_eq!(rec.releases.load(Ordering::SeqCst), 1);
    assert!(
        wait_until(Duration::from_millis(500).saturating_sub(t0.elapsed()), || dropped.load(Ordering::SeqCst)).await,
        "encode thread still running 500 ms after abort"
    );
    drop(v);
}

/// Removing the viewer's registration ends its live session with `Bye{NotTrusted}`;
/// the viewer reports `Revoked`.
#[tokio::test(flavor = "multi_thread")]
async fn revoked_stop_tells_viewer_revoked() {
    let dropped = Arc::new(AtomicBool::new(false));
    let stop = HostStop::new();
    let (host, viewer_link) = link::testutil::linked_pair().await;
    let task = tokio::spawn(run_host(
        host,
        Box::new(IdleSource { dropped }),
        Box::new(RecordingSink(Recorder::default())),
        stop.clone(),
    ));
    let viewer = ViewerSession::start(viewer_link).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(viewer.end_reason(), None);
    stop.cancel_with(proto::ByeReason::NotTrusted);
    tokio::time::timeout(Duration::from_secs(2), task).await.unwrap().unwrap().unwrap();
    assert!(wait_until(Duration::from_secs(1), || viewer.end_reason().is_some()).await);
    assert_eq!(viewer.end_reason(), Some(EndReason::Revoked));
}

/// A connection the host will not serve (session limit) gets `Bye{Error}`.
#[tokio::test(flavor = "multi_thread")]
async fn rejected_link_tells_viewer_host_error() {
    let (host, viewer_link) = link::testutil::linked_pair().await;
    let rejecting = tokio::spawn(reject(host, proto::ByeReason::Error));
    let viewer = ViewerSession::start(viewer_link).await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), rejecting).await.unwrap().unwrap();
    assert!(wait_until(Duration::from_secs(1), || viewer.end_reason().is_some()).await);
    assert_eq!(viewer.end_reason(), Some(EndReason::HostError));
}

// ------------------------------------------------------------------ Ctrl+Alt+Del

#[tokio::test(flavor = "multi_thread")]
async fn host_caps_follow_sink_capability() {
    for (sink, want) in [
        (Box::new(SasSink(Arc::default())) as Box<dyn InputSink>, true),
        (Box::new(RecordingSink(Recorder::default())) as Box<dyn InputSink>, false),
    ] {
        let dropped = Arc::new(AtomicBool::new(false));
        let stop = CancellationToken::new();
        let (host, viewer_link) = link::testutil::linked_pair().await;
        let task = tokio::spawn(run_host(host, Box::new(IdleSource { dropped }), sink, stop.clone()));
        let viewer = ViewerSession::start(viewer_link).await.unwrap();
        assert!(
            wait_until(Duration::from_secs(1), || viewer.host_caps().is_some()).await,
            "no HostCaps within 1 s"
        );
        assert_eq!(viewer.host_caps(), Some(want));
        stop.cancel();
        tokio::time::timeout(Duration::from_secs(2), task).await.unwrap().unwrap().unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn secure_attention_reaches_sink_rate_limited() {
    let count = Arc::new(AtomicUsize::new(0));
    let dropped = Arc::new(AtomicBool::new(false));
    let stop = CancellationToken::new();
    let (host, viewer_link) = link::testutil::linked_pair().await;
    let task = tokio::spawn(run_host(
        host,
        Box::new(IdleSource { dropped }),
        Box::new(SasSink(count.clone())),
        stop.clone(),
    ));
    let viewer = ViewerSession::start(viewer_link).await.unwrap();
    // The viewer sends it only once the host said it can.
    assert!(wait_until(Duration::from_secs(1), || viewer.host_caps() == Some(true)).await);
    for _ in 0..3 {
        viewer.send_secure_attention();
    }
    assert!(wait_until(Duration::from_secs(1), || count.load(Ordering::SeqCst) >= 1).await);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(count.load(Ordering::SeqCst), 1, "a burst must reach the sink once");
    tokio::time::sleep(Duration::from_millis(1100)).await;
    viewer.send_secure_attention();
    assert!(
        wait_until(Duration::from_secs(1), || count.load(Ordering::SeqCst) == 2).await,
        "a request after {:?} must reach the sink",
        session::SAS_INTERVAL
    );
    stop.cancel();
    tokio::time::timeout(Duration::from_secs(2), task).await.unwrap().unwrap().unwrap();
}

/// A viewer that asks for Ctrl+Alt+Del of a host that cannot send it: ignored,
/// the session goes on.
#[tokio::test]
async fn secure_attention_unsupported_is_ignored() {
    let (mut v, _, rec, task) = raw_session().await;
    write_control(&mut v.send, &Control::SecureAttention).await.unwrap();
    let key = InputEvent::Key { scancode: 0x1E, extended: false, down: true };
    write_control(&mut v.send, &Control::Input(key.clone())).await.unwrap();
    assert!(wait_until(Duration::from_secs(1), || rec.events.lock().unwrap().contains(&key)).await);
    assert!(!task.is_finished());
}

// ------------------------------------------------------------------ protocol versions

/// Writes one control frame with an arbitrary body (e.g. a variant this build
/// does not know).
async fn write_raw_frame(send: &mut quinn::SendStream, body: &[u8]) {
    let mut buf = (body.len() as u32).to_le_bytes().to_vec();
    buf.extend_from_slice(body);
    send.write_all(&buf).await.unwrap();
}

/// An old (rmt/1) viewer gets no `HostCaps`: the message after `VideoConfig` is
/// the `Pong` to its ping, and the session stays up.
#[tokio::test]
async fn rmt1_viewer_gets_no_host_caps() {
    let (host, viewer) = link::testutil::linked_pair_offering(&[link::quic::ALPN_V1]).await;
    assert_eq!(link::protocol_version(&host.conn), 1);
    let rec = Recorder::default();
    let dropped = Arc::new(AtomicBool::new(false));
    let task = tokio::spawn(run_host(
        host,
        Box::new(IdleSource { dropped }),
        Box::new(SasSink(Arc::default())),
        CancellationToken::new(),
    ));
    let (mut send, mut recv) = viewer.conn.open_bi().await.unwrap();
    write_control(&mut send, &Control::Hello { device_id: uuid::Uuid::nil(), name: String::new() })
        .await
        .unwrap();
    let first = read_control(&mut recv).await.unwrap().unwrap();
    assert!(matches!(first, Control::VideoConfig { .. }));
    write_control(&mut send, &Control::Ping { t_us: 9 }).await.unwrap();
    let next = tokio::time::timeout(Duration::from_secs(2), read_control(&mut recv))
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(next, Control::Pong { t_us: 9 }, "no HostCaps for an rmt/1 viewer");
    assert!(!task.is_finished());
    drop(rec);
}

/// A new viewer on an old (rmt/1) host never sends `SecureAttention` (an old host
/// could not decode it), and reports no caps.
#[tokio::test(flavor = "multi_thread")]
async fn viewer_on_rmt1_host_sends_no_secure_attention() {
    let (host, viewer_link) = link::testutil::linked_pair_offering(&[link::quic::ALPN_V1]).await;
    let count = Arc::new(AtomicUsize::new(0));
    let dropped = Arc::new(AtomicBool::new(false));
    let task = tokio::spawn(run_host(
        host,
        Box::new(IdleSource { dropped }),
        Box::new(SasSink(count.clone())),
        CancellationToken::new(),
    ));
    let viewer = ViewerSession::start(viewer_link).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(viewer.host_caps(), None);
    viewer.send_secure_attention();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(count.load(Ordering::SeqCst), 0);
    assert!(!task.is_finished());
}

/// A frame the host cannot decode (a newer variant) is skipped, not fatal.
#[tokio::test]
async fn host_skips_unknown_control_frame() {
    let (mut v, _, rec, task) = raw_session().await;
    write_raw_frame(&mut v.send, &[200, 1, 2, 3]).await;
    let key = InputEvent::Key { scancode: 0x1E, extended: false, down: true };
    write_control(&mut v.send, &Control::Input(key.clone())).await.unwrap();
    assert!(wait_until(Duration::from_secs(1), || rec.events.lock().unwrap().contains(&key)).await);
    assert!(!task.is_finished());
}

/// A frame the viewer cannot decode is skipped: later messages still arrive and
/// the session is not ended.
#[tokio::test(flavor = "multi_thread")]
async fn viewer_skips_unknown_control_frame() {
    let (host, viewer_link) = link::testutil::linked_pair().await;
    let viewer = ViewerSession::start(viewer_link).await.unwrap();
    let (mut send, mut recv) = host.conn.accept_bi().await.unwrap();
    assert!(matches!(read_control(&mut recv).await.unwrap(), Some(Control::Hello { .. })));
    write_control(&mut send, &Control::VideoConfig { width: 64, height: 48 }).await.unwrap();
    write_raw_frame(&mut send, &[200]).await;
    write_control(&mut send, &Control::HostCaps { sas: true }).await.unwrap();
    assert!(
        wait_until(Duration::from_secs(1), || viewer.host_caps() == Some(true)).await,
        "message after the unknown frame was not handled"
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(viewer.end_reason(), None);
    assert!(!viewer.is_closed());
}
