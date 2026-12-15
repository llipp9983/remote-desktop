//! Pushes over a real loopback QUIC link: success, cancel by stream reset, and
//! the control stream staying fast while a big push runs.
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use proto::{features, InputEvent, StreamKind};
use session::{
    run_host_with, FrameSource, HostOptions, InputSink, SessionError, SourceEvent, StreamHandler, Streams,
    ViewerSession,
};
use tokio::sync::mpsc;
use xfer::quic::duplex_of;
use xfer::{plan_push, receive_push, send_push, CancellationToken, Limits, Progress, PushError};

fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> =
        fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    v.sort();
    v
}

fn big_file(dir: &Path, name: &str, len: u64) -> PathBuf {
    let p = dir.join(name);
    fs::File::create(&p).unwrap().set_len(len).unwrap();
    p
}

#[tokio::test(flavor = "multi_thread")]
async fn push_over_quic_and_cancel_by_reset() {
    let (host, viewer) = link::testutil::linked_pair().await;
    let src = tempfile::tempdir().unwrap();
    let dest = tempfile::tempdir().unwrap();
    let limits = Limits::default();

    // 1. A whole push succeeds.
    let plan = plan_push(&[big_file(src.path(), "big.bin", 50 << 20)], &limits).unwrap();
    let (send, recv) = viewer.conn.open_bi().await.unwrap();
    let progress = Arc::new(Progress::default());
    let sender = {
        let (plan, progress) = (plan.clone(), progress.clone());
        tokio::spawn(async move { send_push(&plan, duplex_of(send, recv), &progress, &CancellationToken::new()).await })
    };
    let (hs, hr) = host.conn.accept_bi().await.unwrap();
    let got = receive_push(dest.path(), duplex_of(hs, hr), &limits, &CancellationToken::new()).await;
    assert_eq!(got.unwrap(), ["big.bin"]);
    assert_eq!(sender.await.unwrap().unwrap(), ["big.bin"]);
    assert_eq!(fs::metadata(dest.path().join("big.bin")).unwrap().len(), 50 << 20);
    assert_eq!(progress.done.load(Ordering::Relaxed), 50 << 20);

    // 2. The sender cancels at 5 MiB: its stream is reset, nothing is kept.
    let plan = plan_push(&[big_file(src.path(), "second.bin", 50 << 20)], &limits).unwrap();
    let (send, recv) = viewer.conn.open_bi().await.unwrap();
    let progress = Arc::new(Progress::default());
    let cancel = CancellationToken::new();
    let sender = {
        let (plan, progress, cancel) = (plan.clone(), progress.clone(), cancel.clone());
        tokio::spawn(async move { send_push(&plan, duplex_of(send, recv), &progress, &cancel).await })
    };
    let watcher = {
        let (progress, cancel) = (progress.clone(), cancel.clone());
        tokio::spawn(async move {
            while progress.done.load(Ordering::Relaxed) < 5 << 20 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            cancel.cancel();
        })
    };
    let (hs, hr) = host.conn.accept_bi().await.unwrap();
    let got = receive_push(dest.path(), duplex_of(hs, hr), &limits, &CancellationToken::new()).await;
    watcher.await.unwrap();
    assert_eq!(sender.await.unwrap().unwrap_err(), PushError::Cancelled);
    assert_eq!(got.unwrap_err(), PushError::PeerCancelled);
    assert_eq!(names(dest.path()), ["big.bin"], "no .partial left");
}

#[tokio::test(flavor = "multi_thread")]
async fn drop_without_shutdown_is_a_reset() {
    use tokio::io::AsyncWriteExt;
    let (host, viewer) = link::testutil::linked_pair().await;

    // Shut down: the peer reads a clean end.
    let (send, recv) = viewer.conn.open_bi().await.unwrap();
    let mut d = duplex_of(send, recv);
    d.send.write_all(b"ok").await.unwrap();
    d.send.shutdown().await.unwrap();
    drop(d);
    let (_hs, mut hr) = host.conn.accept_bi().await.unwrap();
    assert_eq!(hr.read_to_end(16).await.unwrap(), b"ok");

    // Dropped without shutdown: the peer sees a reset with CANCELLED.
    let (send, recv) = viewer.conn.open_bi().await.unwrap();
    let mut d = duplex_of(send, recv);
    d.send.write_all(b"half").await.unwrap();
    d.send.flush().await.unwrap();
    drop(d);
    let (_hs, mut hr) = host.conn.accept_bi().await.unwrap();
    match hr.read_to_end(16).await {
        Err(quinn::ReadToEndError::Read(quinn::ReadError::Reset(code))) => {
            assert_eq!(code, quinn::VarInt::from_u32(xfer::quic::CANCELLED));
        }
        other => panic!("expected a reset, got {other:?}"),
    }
}

// ------------------------------------------------------- session-level test

/// A 1x1 static screen.
struct IdleSource;

impl FrameSource for IdleSource {
    fn size(&self) -> (u32, u32) {
        (1, 1)
    }
    fn next(&mut self, _force_key: bool) -> Result<SourceEvent, SessionError> {
        std::thread::sleep(Duration::from_millis(10));
        Ok(SourceEvent::Idle)
    }
    fn set_bitrate(&mut self, _kbps: u32) {}
}

struct NullSink;

impl InputSink for NullSink {
    fn inject(&mut self, _ev: &InputEvent) {}
    fn release_all(&mut self) {}
}

/// Receives every push into `dest`, reporting each outcome.
struct Receive {
    dest: PathBuf,
    done: mpsc::UnboundedSender<Result<Vec<String>, PushError>>,
}

impl StreamHandler for Receive {
    fn on_stream(&self, kind: StreamKind, send: quinn::SendStream, recv: quinn::RecvStream, _streams: Streams) {
        assert_eq!(kind, StreamKind::Push);
        let (dest, done) = (self.dest.clone(), self.done.clone());
        tokio::spawn(async move {
            let r = receive_push(&dest, duplex_of(send, recv), &Limits::default(), &CancellationToken::new()).await;
            _ = done.send(r);
        });
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn control_stays_fast_during_push() {
    let (host, viewer_link) = link::testutil::linked_pair().await;
    let src = tempfile::tempdir().unwrap();
    let dest = tempfile::tempdir().unwrap();
    let (tx, mut done) = mpsc::unbounded_channel();
    let handler: Arc<dyn StreamHandler> = Arc::new(Receive { dest: dest.path().to_owned(), done: tx });
    let opts = HostOptions { features: features::ALL, handler: Some(handler), ..Default::default() };
    let host_task =
        tokio::spawn(run_host_with(host, Box::new(IdleSource), Box::new(NullSink), CancellationToken::new(), opts));
    let viewer = ViewerSession::start_with(viewer_link, features::ALL, None).await.unwrap();

    // Wait for a first round trip so rtt_ms means something.
    let t = tokio::time::Instant::now();
    while viewer.stats().rtt_ms == 0.0 {
        assert!(t.elapsed() < Duration::from_secs(5), "no pongs");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let plan = plan_push(&[big_file(src.path(), "huge.bin", 200 << 20)], &Limits::default()).unwrap();
    let (send, recv) = viewer.streams().open(StreamKind::Push).await.unwrap();
    let progress = Arc::new(Progress::default());
    let sender = {
        let (plan, progress) = (plan.clone(), progress.clone());
        tokio::spawn(async move { send_push(&plan, duplex_of(send, recv), &progress, &CancellationToken::new()).await })
    };
    let mut max_rtt = 0.0f32;
    let mut samples = 0;
    while !sender.is_finished() {
        tokio::time::sleep(Duration::from_millis(100)).await;
        max_rtt = max_rtt.max(viewer.stats().rtt_ms);
        samples += 1;
    }
    assert_eq!(sender.await.unwrap().unwrap(), ["huge.bin"]);
    let got = tokio::time::timeout(Duration::from_secs(10), done.recv()).await.unwrap().unwrap();
    assert_eq!(got.unwrap(), ["huge.bin"]);
    assert_eq!(fs::metadata(dest.path().join("huge.bin")).unwrap().len(), 200 << 20);
    eprintln!("push took {samples} samples, max rtt {max_rtt:.1} ms");
    assert!(max_rtt < 200.0, "control slowed down to {max_rtt} ms during the push");
    assert!(!host_task.is_finished());
}
