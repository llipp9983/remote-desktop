//! Monitor switching over a real loopback QUIC `Link` pair, without a GPU: a fake
//! source pretends to capture one of two "outputs" and switches on
//! `select_display` (or falls back to the primary when told it lost one).
use input::Rect;
use proto::{Control, InputEvent, MonitorInfo};
use session::monitors::{MONITOR_POLL, SELECT_INTERVAL};
use session::{
    read_control, run_host_with, write_control, CancellationToken, FrameSource, HostOptions,
    InputSink, SessionError, SourceEvent, ViewerSession,
};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const A: &str = r"\\.\DISPLAY1";
const B: &str = r"\\.\DISPLAY2";

fn mon(device: &str, width: u32, height: u32, primary: bool) -> MonitorInfo {
    MonitorInfo { device: device.into(), width, height, primary }
}

fn two() -> Vec<MonitorInfo> {
    vec![mon(A, 1920, 1080, true), mon(B, 1280, 1024, false)]
}

/// Where each fake output sits on the desktop.
fn rect_of(device: &str) -> Rect {
    if device == B {
        Rect { x: 1920, y: 0, w: 1280, h: 1024 }
    } else {
        Rect { x: 0, y: 0, w: 1920, h: 1080 }
    }
}

fn size_of(device: &str) -> (u32, u32) {
    let r = rect_of(device);
    (r.w as u32, r.h as u32)
}

/// Captures "A" or "B"; never encodes anything (the viewer needs no decoder work).
struct TwoOutputs {
    current: String,
    wanted: Option<String>,
    /// Calls to `select_display`, and the last device passed.
    selects: Arc<AtomicUsize>,
    last: Arc<Mutex<Option<String>>>,
    /// Set by the test: the output being shown is gone (falls back to A).
    lose: Arc<AtomicBool>,
}

impl FrameSource for TwoOutputs {
    fn size(&self) -> (u32, u32) {
        size_of(&self.current)
    }
    fn next(&mut self, _force_key: bool) -> Result<SourceEvent, SessionError> {
        std::thread::sleep(Duration::from_millis(5));
        if self.lose.swap(false, Ordering::SeqCst) && self.current != A {
            self.current = A.into();
            let (width, height) = size_of(A);
            return Ok(SourceEvent::Resized { width, height });
        }
        if let Some(d) = self.wanted.take() {
            if d != self.current && (d == A || d == B) {
                self.current = d;
                let (width, height) = size_of(&self.current);
                return Ok(SourceEvent::Resized { width, height });
            }
        }
        Ok(SourceEvent::Idle)
    }
    fn set_bitrate(&mut self, _kbps: u32) {}
    fn desktop_rect(&self) -> Option<Rect> {
        Some(rect_of(&self.current))
    }
    fn select_display(&mut self, device: &str) {
        self.selects.fetch_add(1, Ordering::SeqCst);
        *self.last.lock().unwrap() = Some(device.to_string());
        self.wanted = Some(device.to_string());
    }
    fn current_display(&self) -> Option<String> {
        Some(self.current.clone())
    }
}

#[derive(Clone, Default)]
struct Seen {
    events: Arc<Mutex<Vec<InputEvent>>>,
    monitors: Arc<Mutex<Vec<Rect>>>,
}

struct SeenSink(Seen);

impl InputSink for SeenSink {
    fn inject(&mut self, ev: &InputEvent) {
        self.0.events.lock().unwrap().push(ev.clone());
    }
    fn release_all(&mut self) {}
    fn set_monitor(&mut self, rect: Rect) {
        self.0.monitors.lock().unwrap().push(rect);
    }
}

struct Host {
    list: Arc<Mutex<Vec<MonitorInfo>>>,
    selects: Arc<AtomicUsize>,
    last: Arc<Mutex<Option<String>>>,
    lose: Arc<AtomicBool>,
    seen: Seen,
    stop: CancellationToken,
    task: tokio::task::JoinHandle<Result<(), SessionError>>,
}

fn start_host(host: link::Link) -> Host {
    let list = Arc::new(Mutex::new(two()));
    let selects = Arc::new(AtomicUsize::new(0));
    let last = Arc::new(Mutex::new(None));
    let lose = Arc::new(AtomicBool::new(false));
    let seen = Seen::default();
    let stop = CancellationToken::new();
    let source = TwoOutputs {
        current: A.into(),
        wanted: None,
        selects: selects.clone(),
        last: last.clone(),
        lose: lose.clone(),
    };
    let l = list.clone();
    let opts = HostOptions {
        monitors: Some(Arc::new(move || l.lock().unwrap().clone())),
        ..Default::default()
    };
    let task = tokio::spawn(run_host_with(
        host,
        Box::new(source),
        Box::new(SeenSink(seen.clone())),
        stop.clone(),
        opts,
    ));
    Host { list, selects, last, lose, seen, stop, task }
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

fn current(v: &ViewerSession) -> Option<String> {
    v.monitors().map(|(_, c)| c)
}

#[tokio::test(flavor = "multi_thread")]
async fn viewer_gets_list_and_switch_moves_video_and_input() {
    let (host_link, viewer_link) = link::testutil::linked_pair().await;
    let h = start_host(host_link);
    let viewer = ViewerSession::start(viewer_link).await.unwrap();
    assert!(
        wait_until(Duration::from_secs(2), || viewer.monitors() == Some((two(), A.into()))).await,
        "no monitor list within 2 s: {:?}",
        viewer.monitors()
    );
    assert_eq!(viewer.video_size(), Some(size_of(A)));

    viewer.select_monitor(B);
    assert!(
        wait_until(Duration::from_millis(500), || {
            viewer.video_size() == Some(size_of(B)) && current(&viewer).as_deref() == Some(B)
        })
        .await,
        "switch not seen within 500 ms: {:?} {:?}",
        viewer.video_size(),
        viewer.monitors()
    );
    assert_eq!(h.seen.monitors.lock().unwrap().last().copied(), Some(rect_of(B)));
    let ev = InputEvent::MouseAbs { x: 100, y: 200 };
    viewer.send_input(ev.clone());
    assert!(wait_until(Duration::from_secs(1), || h.seen.events.lock().unwrap().contains(&ev)).await);
    h.stop.cancel();
    tokio::time::timeout(Duration::from_secs(2), h.task).await.unwrap().unwrap().unwrap();
}

/// A raw rmt/2 viewer: `Hello`, then everything up to and including `Monitors`.
async fn raw_viewer(viewer: link::Link) -> (quinn::SendStream, quinn::RecvStream, quinn::Connection) {
    let (mut send, mut recv) = viewer.conn.open_bi().await.unwrap();
    write_control(&mut send, &Control::Hello { device_id: uuid::Uuid::nil(), name: String::new() })
        .await
        .unwrap();
    let mut got = Vec::new();
    loop {
        let m = tokio::time::timeout(Duration::from_secs(2), read_control(&mut recv))
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let done = matches!(m, Control::Monitors { .. });
        got.push(m);
        if done {
            break;
        }
    }
    assert!(matches!(got[0], Control::VideoConfig { width: 1920, height: 1080 }), "{got:?}");
    assert!(matches!(got[1], Control::HostCaps { .. }), "{got:?}");
    assert_eq!(got[2], Control::Monitors { list: two(), current: A.into() });
    (send, recv, viewer.conn)
}

#[tokio::test(flavor = "multi_thread")]
async fn unknown_or_rapid_selects_ignored() {
    // The viewer API does not send a device outside the list.
    let (host_link, viewer_link) = link::testutil::linked_pair().await;
    let h = start_host(host_link);
    let viewer = ViewerSession::start(viewer_link).await.unwrap();
    viewer.select_monitor(B); // before the list arrived: not sent
    assert!(wait_until(Duration::from_secs(2), || viewer.monitors().is_some()).await);
    viewer.select_monitor(r"\\.\DISPLAY9");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(h.selects.load(Ordering::SeqCst), 0);
    assert_eq!(current(&viewer).as_deref(), Some(A));
    h.stop.cancel();
    tokio::time::timeout(Duration::from_secs(2), h.task).await.unwrap().unwrap().unwrap();

    // A raw viewer that sends them anyway: the host ignores unknown devices and
    // takes at most one request per SELECT_INTERVAL; one that comes too soon is
    // applied when the interval ends (the latest wins).
    let (host_link, viewer_link) = link::testutil::linked_pair().await;
    let h = start_host(host_link);
    let (mut send, _recv, _conn) = raw_viewer(viewer_link).await;
    write_control(&mut send, &Control::SelectMonitor { device: r"\\.\DISPLAY9".into() })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(h.selects.load(Ordering::SeqCst), 0, "unknown device must be ignored");
    for d in [A, B, A] {
        write_control(&mut send, &Control::SelectMonitor { device: d.into() }).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    // A at once; B was replaced by the last A, applied once the interval ended.
    let n = h.selects.load(Ordering::SeqCst);
    assert_eq!(n, 2, "rapid requests reached the source {n} times");
    assert_eq!(h.last.lock().unwrap().as_deref(), Some(A));
    // After the interval a request goes through at once again.
    tokio::time::sleep(SELECT_INTERVAL).await;
    write_control(&mut send, &Control::SelectMonitor { device: B.into() }).await.unwrap();
    assert!(wait_until(Duration::from_millis(150), || h.selects.load(Ordering::SeqCst) == n + 1).await);
    assert_eq!(h.last.lock().unwrap().as_deref(), Some(B));
    assert!(!h.task.is_finished());
    h.stop.cancel();
    tokio::time::timeout(Duration::from_secs(2), h.task).await.unwrap().unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn list_change_is_pushed() {
    let (host_link, viewer_link) = link::testutil::linked_pair().await;
    let h = start_host(host_link);
    let viewer = ViewerSession::start(viewer_link).await.unwrap();
    assert!(wait_until(Duration::from_secs(2), || viewer.monitors().is_some()).await);
    h.list.lock().unwrap().retain(|m| m.device != B);
    assert!(
        wait_until(MONITOR_POLL + Duration::from_secs(1), || {
            viewer.monitors().is_some_and(|(l, _)| l.len() == 1)
        })
        .await,
        "list change not pushed within {MONITOR_POLL:?}: {:?}",
        viewer.monitors()
    );
    h.stop.cancel();
    tokio::time::timeout(Duration::from_secs(2), h.task).await.unwrap().unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn removed_monitor_falls_back_to_primary() {
    let (host_link, viewer_link) = link::testutil::linked_pair().await;
    let h = start_host(host_link);
    let viewer = ViewerSession::start(viewer_link).await.unwrap();
    assert!(wait_until(Duration::from_secs(2), || viewer.monitors().is_some()).await);
    viewer.select_monitor(B);
    assert!(wait_until(Duration::from_secs(1), || current(&viewer).as_deref() == Some(B)).await);
    h.lose.store(true, Ordering::SeqCst);
    assert!(
        wait_until(Duration::from_secs(1), || current(&viewer).as_deref() == Some(A)).await,
        "no fallback to the primary: {:?}",
        viewer.monitors()
    );
    assert_eq!(viewer.video_size(), Some(size_of(A)));
    assert_eq!(h.seen.monitors.lock().unwrap().last().copied(), Some(rect_of(A)));
    h.stop.cancel();
    tokio::time::timeout(Duration::from_secs(2), h.task).await.unwrap().unwrap().unwrap();
}

/// An rmt/1 viewer cannot decode `Monitors` (it would end its session): after
/// `VideoConfig` the next message it reads is the `Pong` to its ping.
#[tokio::test(flavor = "multi_thread")]
async fn rmt1_viewer_gets_no_monitor_list() {
    let (host_link, viewer) = link::testutil::linked_pair_offering(&[link::quic::ALPN_V1]).await;
    assert_eq!(link::protocol_version(&host_link.conn), 1);
    let h = start_host(host_link);
    let (mut send, mut recv) = viewer.conn.open_bi().await.unwrap();
    write_control(&mut send, &Control::Hello { device_id: uuid::Uuid::nil(), name: String::new() })
        .await
        .unwrap();
    let first = read_control(&mut recv).await.unwrap().unwrap();
    assert!(matches!(first, Control::VideoConfig { .. }));
    write_control(&mut send, &Control::Ping { t_us: 5 }).await.unwrap();
    let next = tokio::time::timeout(Duration::from_secs(2), read_control(&mut recv))
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(next, Control::Pong { t_us: 5 });
    assert!(!h.task.is_finished());
    h.stop.cancel();
    tokio::time::timeout(Duration::from_secs(2), h.task).await.unwrap().unwrap().unwrap();
}
