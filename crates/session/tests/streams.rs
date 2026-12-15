//! Feature negotiation and tagged side streams over a real loopback QUIC `Link`
//! pair, without a GPU (the host's source only ever idles).
use proto::{features, Control, InputEvent, StreamKind};
use session::{
    read_control, read_frame, run_host_with, write_control, CancellationToken, FrameSource,
    HostOptions, InputSink, SessionError, SourceEvent, StreamHandler, Streams, ViewerSession,
    STREAM_UNKNOWN,
};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

// ------------------------------------------------------------------ helpers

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

type Got = (StreamKind, Vec<u8>, Streams);

/// Reads each stream to its end and reports (kind, bytes, streams); reports the
/// session's `Streams` from `on_session` on the second channel.
struct Recording(mpsc::UnboundedSender<Got>, mpsc::UnboundedSender<Streams>);

impl StreamHandler for Recording {
    fn on_session(&self, streams: Streams) {
        _ = self.1.send(streams);
    }
    fn on_stream(&self, kind: StreamKind, _send: quinn::SendStream, mut recv: quinn::RecvStream, streams: Streams) {
        let tx = self.0.clone();
        tokio::spawn(async move {
            let bytes = recv.read_to_end(1 << 16).await.unwrap_or_default();
            _ = tx.send((kind, bytes, streams));
        });
    }
}

fn recording() -> (Arc<dyn StreamHandler>, mpsc::UnboundedReceiver<Got>) {
    let (h, rx, _) = recording_sessions();
    (h, rx)
}

fn recording_sessions() -> (Arc<dyn StreamHandler>, mpsc::UnboundedReceiver<Got>, mpsc::UnboundedReceiver<Streams>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let (stx, srx) = mpsc::unbounded_channel();
    (Arc::new(Recording(tx, stx)), rx, srx)
}

fn spawn_host(
    link: link::Link,
    features: u32,
    handler: Option<Arc<dyn StreamHandler>>,
) -> tokio::task::JoinHandle<Result<(), SessionError>> {
    let opts = HostOptions { features, handler, ..Default::default() };
    tokio::spawn(run_host_with(link, Box::new(IdleSource), Box::new(NullSink), CancellationToken::new(), opts))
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

async fn next_got(rx: &mut mpsc::UnboundedReceiver<Got>) -> Got {
    tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("handler got no stream")
        .expect("handler gone")
}

async fn read_msg(recv: &mut quinn::RecvStream) -> Control {
    tokio::time::timeout(Duration::from_secs(2), read_control(recv))
        .await
        .expect("no control message")
        .unwrap()
        .expect("control stream ended")
}

// ------------------------------------------------------------------ tests

#[tokio::test(flavor = "multi_thread")]
async fn features_exchanged_on_rmt2() {
    let (host, viewer_link) = link::testutil::linked_pair().await;
    let (handler, mut got) = recording();
    let task = spawn_host(host, features::ALL, Some(handler));
    let viewer = ViewerSession::start_with(viewer_link, features::PUSH, None).await.unwrap();
    assert!(
        wait_until(Duration::from_secs(2), || viewer.peer_features() == Some(features::ALL)).await,
        "viewer never learned the host's features"
    );
    assert!(!viewer.peer_features_pending());
    let (mut send, _recv) = viewer.streams().open(StreamKind::Push).await.unwrap();
    send.write_all(b"x").await.unwrap();
    send.finish().unwrap();
    let (kind, _, host_streams) = next_got(&mut got).await;
    assert_eq!(kind, StreamKind::Push);
    assert!(
        wait_until(Duration::from_secs(2), || host_streams.peer_features() == Some(features::PUSH)).await,
        "host never learned the viewer's features"
    );
    assert!(!task.is_finished());
}

#[tokio::test(flavor = "multi_thread")]
async fn no_features_on_rmt1() {
    let (host, viewer_link) = link::testutil::linked_pair_offering(&[link::quic::ALPN_V1]).await;
    let (handler, mut got) = recording();
    let task = spawn_host(host, features::ALL, Some(handler));
    let viewer = ViewerSession::start_with(viewer_link, features::ALL, None).await.unwrap();
    assert!(wait_until(Duration::from_secs(2), || viewer.video_size() == Some((1, 1))).await);
    assert!(wait_until(Duration::from_secs(2), || viewer.stats().rtt_ms > 0.0).await, "no pongs");
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(viewer.peer_features(), None);
    assert!(!viewer.peer_features_pending(), "rmt/1: settled as never");
    assert!(viewer.streams().open(StreamKind::Push).await.is_err());
    assert!(got.try_recv().is_err());
    assert!(!task.is_finished());
    assert_eq!(viewer.end_reason(), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn handler_gets_kind_and_bytes() {
    let (host, viewer_link) = link::testutil::linked_pair().await;
    let (host_handler, mut host_got) = recording();
    let (viewer_handler, mut viewer_got) = recording();
    let _task = spawn_host(host, features::ALL, Some(host_handler));
    let viewer = ViewerSession::start_with(viewer_link, features::ALL, Some(viewer_handler)).await.unwrap();
    assert!(wait_until(Duration::from_secs(2), || viewer.peer_features().is_some()).await);

    let (mut send, _recv) = viewer.streams().open(StreamKind::Push).await.unwrap();
    send.write_all(b"hi").await.unwrap();
    send.finish().unwrap();
    let (kind, bytes, host_streams) = next_got(&mut host_got).await;
    assert_eq!((kind, bytes.as_slice()), (StreamKind::Push, &b"hi"[..]));

    assert!(wait_until(Duration::from_secs(2), || host_streams.peer_features() == Some(features::ALL)).await);
    let (mut send, _recv) = host_streams.open(StreamKind::Fetch).await.unwrap();
    send.write_all(b"yo").await.unwrap();
    send.finish().unwrap();
    let (kind, bytes, _) = next_got(&mut viewer_got).await;
    assert_eq!((kind, bytes.as_slice()), (StreamKind::Fetch, &b"yo"[..]));
}

#[tokio::test(flavor = "multi_thread")]
async fn unknown_tag_is_stopped() {
    let (host, viewer) = link::testutil::linked_pair().await;
    let (handler, mut got) = recording();
    let task = spawn_host(host, features::ALL, Some(handler));
    let (mut ctl, mut ctl_recv) = viewer.conn.open_bi().await.unwrap();
    write_control(&mut ctl, &Control::Hello { device_id: uuid::Uuid::nil(), name: String::new() })
        .await
        .unwrap();
    assert!(matches!(read_msg(&mut ctl_recv).await, Control::VideoConfig { .. }));
    assert_eq!(read_msg(&mut ctl_recv).await, Control::HostCaps { sas: false });
    assert_eq!(read_msg(&mut ctl_recv).await, Control::Features { bits: features::ALL });

    let (mut send, _recv) = viewer.conn.open_bi().await.unwrap();
    send.write_all(&[0x7f]).await.unwrap();
    let stopped = tokio::time::timeout(Duration::from_secs(2), send.stopped()).await.unwrap();
    assert_eq!(stopped, Ok(Some(STREAM_UNKNOWN.into())));
    assert!(got.try_recv().is_err(), "handler must not see an unknown tag");

    write_control(&mut ctl, &Control::Ping { t_us: 5 }).await.unwrap();
    assert_eq!(read_msg(&mut ctl_recv).await, Control::Pong { t_us: 5 });
    assert!(!task.is_finished());
}

#[tokio::test(flavor = "multi_thread")]
async fn open_refused_without_peer_feature() {
    let (host, viewer_link) = link::testutil::linked_pair().await;
    let (handler, mut got) = recording();
    let _task = spawn_host(host, features::CLIP_TEXT, Some(handler));
    let viewer = ViewerSession::start(viewer_link).await.unwrap();
    assert!(wait_until(Duration::from_secs(2), || viewer.peer_features() == Some(features::CLIP_TEXT)).await);
    match viewer.streams().open(StreamKind::Push).await {
        Err(SessionError::Protocol(m)) => assert_eq!(m, "상대가 지원하지 않는 기능"),
        other => panic!("expected a refusal, got {:?}", other.map(|_| ())),
    }
    assert!(viewer.streams().open(StreamKind::Fetch).await.is_err());
    let (mut send, _recv) = viewer.streams().open(StreamKind::Clip).await.unwrap();
    send.finish().unwrap();
    assert_eq!(next_got(&mut got).await.0, StreamKind::Clip);
}

/// An rmt/2 host from before this change (phase 3) cannot decode `Features`
/// (variant 12) and skips it; the viewer's next messages still arrive in step.
#[tokio::test(flavor = "multi_thread")]
async fn old_rmt2_host_skips_viewer_features() {
    let (host, viewer_link) = link::testutil::linked_pair().await;
    let viewer = ViewerSession::start_with(viewer_link, features::PUSH, None).await.unwrap();
    let (mut send, mut recv) = host.conn.accept_bi().await.unwrap();
    assert!(matches!(read_msg(&mut recv).await, Control::Hello { .. }));
    write_control(&mut send, &Control::VideoConfig { width: 1, height: 1 }).await.unwrap();
    write_control(&mut send, &Control::HostCaps { sas: false }).await.unwrap();

    // The frame right after `Hello`: what the old host's `forward_controls` skips.
    let mut len = [0u8; 4];
    recv.read_exact(&mut len).await.unwrap();
    let mut body = vec![0u8; u32::from_le_bytes(len) as usize];
    recv.read_exact(&mut body).await.unwrap();
    assert_eq!(body[0], 12, "Features right after Hello");
    assert!(body[0] > 9, "a phase-3 host knows variants 0..=9 only");

    // ...and the stream is still in step: the next frames decode (pings come).
    let ping = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match read_frame(&mut recv).await.unwrap() {
                Some(Ok(Control::Ping { t_us })) => break t_us,
                Some(_) => continue,
                None => panic!("control stream ended"),
            }
        }
    })
    .await
    .expect("no ping after Features");
    write_control(&mut send, &Control::Pong { t_us: ping }).await.unwrap();
    assert!(wait_until(Duration::from_secs(1), || viewer.stats().rtt_ms > 0.0).await);
    assert_eq!(viewer.peer_features(), None, "the old host announced nothing");
    assert_eq!(viewer.end_reason(), None);
}

/// A kind this side did not offer is stopped like an unknown tag, even with a
/// handler (the peer ignored our `Features`).
#[tokio::test(flavor = "multi_thread")]
async fn kind_not_offered_is_stopped() {
    let (host, viewer) = link::testutil::linked_pair().await;
    let (handler, mut got) = recording();
    let task = spawn_host(host, features::CLIP_TEXT, Some(handler));
    let (mut ctl, mut ctl_recv) = viewer.conn.open_bi().await.unwrap();
    write_control(&mut ctl, &Control::Hello { device_id: uuid::Uuid::nil(), name: String::new() })
        .await
        .unwrap();
    assert!(matches!(read_msg(&mut ctl_recv).await, Control::VideoConfig { .. }));
    assert_eq!(read_msg(&mut ctl_recv).await, Control::HostCaps { sas: false });
    assert_eq!(read_msg(&mut ctl_recv).await, Control::Features { bits: features::CLIP_TEXT });

    let (mut send, _recv) = viewer.conn.open_bi().await.unwrap();
    send.write_all(&[StreamKind::Push.tag()]).await.unwrap();
    let stopped = tokio::time::timeout(Duration::from_secs(2), send.stopped()).await.unwrap();
    assert_eq!(stopped, Ok(Some(STREAM_UNKNOWN.into())));

    // An offered kind still gets through.
    let (mut send, _recv) = viewer.conn.open_bi().await.unwrap();
    send.write_all(&[StreamKind::Clip.tag()]).await.unwrap();
    send.finish().unwrap();
    assert_eq!(next_got(&mut got).await.0, StreamKind::Clip);
    assert!(got.try_recv().is_err(), "the Push stream must not reach the handler");
    assert!(!task.is_finished());
}

/// Each side gets its `Streams` from `on_session` and can open a stream before
/// the peer opened any (e.g. the host announcing a clipboard change).
#[tokio::test(flavor = "multi_thread")]
async fn on_session_lets_host_open_first() {
    let (host, viewer_link) = link::testutil::linked_pair().await;
    let (host_handler, _host_got, mut host_sessions) = recording_sessions();
    let (viewer_handler, mut viewer_got, mut viewer_sessions) = recording_sessions();
    let _task = spawn_host(host, features::ALL, Some(host_handler));
    let _viewer = ViewerSession::start_with(viewer_link, features::CLIP_TEXT, Some(viewer_handler)).await.unwrap();
    let viewer_streams = viewer_sessions.try_recv().expect("viewer on_session not called in start_with");
    assert!(viewer_sessions.try_recv().is_err(), "on_session once");

    let host_streams = tokio::time::timeout(Duration::from_secs(2), host_sessions.recv())
        .await
        .expect("host on_session not called")
        .unwrap();
    assert!(wait_until(Duration::from_secs(2), || host_streams.peer_features() == Some(features::CLIP_TEXT)).await);
    let (mut send, _recv) = host_streams.open(StreamKind::Clip).await.unwrap();
    send.write_all(b"copy").await.unwrap();
    send.finish().unwrap();
    let (kind, bytes, _) = next_got(&mut viewer_got).await;
    assert_eq!((kind, bytes.as_slice()), (StreamKind::Clip, &b"copy"[..]));
    assert!(host_streams.open(StreamKind::Push).await.is_err(), "viewer offered only CLIP_TEXT");
    assert!(host_sessions.try_recv().is_err(), "on_session once");
    assert!(wait_until(Duration::from_secs(2), || viewer_streams.peer_features() == Some(features::ALL)).await);
}

type Opened = (Result<(), String>, Duration);

/// Opens a `kind` stream from `on_session` at once (no waiting for features)
/// and reports how that went and how long it took.
struct OpensAtStart(StreamKind, mpsc::UnboundedSender<Opened>);

impl StreamHandler for OpensAtStart {
    fn on_session(&self, streams: Streams) {
        let (kind, tx) = (self.0, self.1.clone());
        tokio::spawn(async move {
            let t0 = Instant::now();
            let r = match streams.open(kind).await {
                Ok((mut send, _recv)) => {
                    send.write_all(b"early").await.unwrap();
                    send.finish().unwrap();
                    // Keep the stream until the peer has read it.
                    _ = send.stopped().await;
                    Ok(())
                }
                Err(e) => Err(e.to_string()),
            };
            _ = tx.send((r, t0.elapsed()));
        });
    }
    fn on_stream(&self, _kind: StreamKind, _send: quinn::SendStream, _recv: quinn::RecvStream, _streams: Streams) {}
}

async fn next_opened(rx: &mut mpsc::UnboundedReceiver<Opened>) -> Opened {
    tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("open never finished")
        .unwrap()
}

/// `open` right from `on_session` waits for the viewer's `Features` instead of
/// being refused because they have not arrived yet.
#[tokio::test(flavor = "multi_thread")]
async fn open_from_on_session_waits_for_peer_features() {
    let (host, viewer_link) = link::testutil::linked_pair().await;
    let (tx, mut opened) = mpsc::unbounded_channel();
    let _task = spawn_host(host, features::ALL, Some(Arc::new(OpensAtStart(StreamKind::Clip, tx))));
    let (viewer_handler, mut viewer_got) = recording();
    let _viewer = ViewerSession::start_with(viewer_link, features::CLIP_TEXT, Some(viewer_handler)).await.unwrap();
    let (kind, bytes, _) = next_got(&mut viewer_got).await;
    assert_eq!((kind, bytes.as_slice()), (StreamKind::Clip, &b"early"[..]));
    let (r, _) = next_opened(&mut opened).await;
    assert_eq!(r, Ok(()));
}

/// A peer that will never announce features: `open` fails, promptly on rmt/1
/// (known at once), and on rmt/2 once the peer's setup shows none is coming
/// (well before the wait bound).
#[tokio::test(flavor = "multi_thread")]
async fn open_without_peer_features_fails_promptly() {
    // rmt/2, the viewer offers nothing: the host learns it from the next control message.
    let (host, viewer_link) = link::testutil::linked_pair().await;
    let (tx, mut opened) = mpsc::unbounded_channel();
    let _task = spawn_host(host, features::ALL, Some(Arc::new(OpensAtStart(StreamKind::Clip, tx))));
    let viewer = ViewerSession::start(viewer_link).await.unwrap();
    let (r, took) = next_opened(&mut opened).await;
    assert!(r.is_err());
    assert!(took < session::streams::PEER_FEATURES_WAIT, "took {took:?}");

    // rmt/2, the host offers nothing: the viewer learns it after HostCaps.
    let (host, viewer_link) = link::testutil::linked_pair().await;
    let _task2 = spawn_host(host, 0, None);
    let viewer2 = ViewerSession::start_with(viewer_link, features::ALL, None).await.unwrap();
    let t0 = Instant::now();
    assert!(viewer2.streams().open(StreamKind::Push).await.is_err());
    assert!(t0.elapsed() < session::streams::PEER_FEATURES_WAIT, "took {:?}", t0.elapsed());
    assert!(!viewer2.peer_features_pending(), "settled as never");

    // rmt/1: known at once, both ways.
    let (host, viewer_link) = link::testutil::linked_pair_offering(&[link::quic::ALPN_V1]).await;
    let (tx, mut opened) = mpsc::unbounded_channel();
    let _task3 = spawn_host(host, features::ALL, Some(Arc::new(OpensAtStart(StreamKind::Clip, tx))));
    let viewer3 = ViewerSession::start_with(viewer_link, features::ALL, None).await.unwrap();
    let t0 = Instant::now();
    assert!(viewer3.streams().open(StreamKind::Push).await.is_err());
    assert!(t0.elapsed() < Duration::from_millis(200), "took {:?}", t0.elapsed());
    let (r, took) = next_opened(&mut opened).await;
    assert!(r.is_err());
    assert!(took < Duration::from_millis(200), "took {took:?}");
    drop((viewer, viewer2, viewer3));
}
