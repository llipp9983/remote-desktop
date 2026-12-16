//! Viewer side: receives datagrams, reassembles and decodes frames (decoding on a
//! dedicated thread), and sends input, keyframe requests and pings upstream.
use crate::streams::{accept_loop, AbortOnDrop, StreamHandler, Streams};
use crate::{write_control, Result, SessionError, CLOSE_NORMAL, CLOSE_NOT_TRUSTED};
use link::Link;
use media::{Decoder, Nv12Frame};
use proto::{ByeReason, Control, InputEvent, MonitorInfo, Reassembler};
use std::collections::VecDeque;
use std::sync::mpsc::{sync_channel, Receiver, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

/// Keyframe requests are sent at most this often.
pub const KEYFRAME_REQUEST_INTERVAL: Duration = Duration::from_millis(200);
/// Ping cadence for the RTT estimate.
pub const PING_INTERVAL: Duration = Duration::from_millis(500);
/// Width of the fps/kbps window.
const STATS_WINDOW: Duration = Duration::from_secs(1);
/// Complete frames waiting for the decoder. If it falls this far behind, frames
/// are dropped until a keyframe (requested at once) instead of queueing.
const DECODE_QUEUE: usize = 2;
/// After this many decode errors in a row the decoder is recreated (and a keyframe
/// requested): a wedged MF decoder does not recover on its own.
pub const DECODER_REBUILD_AFTER: u32 = 5;
/// How long `close` waits for the `Bye` to be delivered before closing.
const BYE_LINGER: Duration = Duration::from_millis(200);

/// Why the session ended (for the message the UI shows).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndReason {
    /// The host ended the session normally.
    HostClosed,
    /// The host ended the session because of an error.
    HostError,
    /// The connection was lost without a `Bye` (network, host crash, timeout).
    NetworkLost,
    /// The host removed this device's registration (reconnecting needs the code).
    Revoked,
}

/// `bye`: the host's `Bye`, if one arrived; `close`: how the connection closed.
/// The host's close code backs up a `Bye` that was not read before the close.
fn classify(bye: Option<ByeReason>, close: Option<&quinn::ConnectionError>) -> EndReason {
    use quinn::ConnectionError as E;
    match (bye, close) {
        (Some(ByeReason::Error), _) => EndReason::HostError,
        (Some(ByeReason::NotTrusted), _) => EndReason::Revoked,
        (Some(ByeReason::User), _) => EndReason::HostClosed,
        (None, Some(E::ApplicationClosed(c))) if c.error_code == CLOSE_NOT_TRUSTED.into() => {
            EndReason::Revoked
        }
        (None, Some(E::ApplicationClosed(c))) if c.error_code == CLOSE_NORMAL.into() => {
            EndReason::HostClosed
        }
        (None, Some(E::ApplicationClosed(_))) => EndReason::HostError,
        (None, _) => EndReason::NetworkLost,
    }
}

/// Session figures. `fps`/`kbps` cover the last second (decoded frames / received
/// datagram bytes); `rtt_ms` is a smoothed ping round trip (0 until the first pong).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Stats {
    pub rtt_ms: f32,
    pub fps: f32,
    pub kbps: f32,
}

struct StatsState {
    start: Instant,
    rtt_ms: f32,
    frames: VecDeque<Instant>,
    bytes: VecDeque<(Instant, usize)>,
    bytes_sum: usize,
}

impl StatsState {
    fn prune(&mut self, now: Instant) {
        while self.frames.front().is_some_and(|t| now - *t > STATS_WINDOW) {
            self.frames.pop_front();
        }
        while let Some(&(t, n)) = self.bytes.front() {
            if now - t <= STATS_WINDOW {
                break;
            }
            self.bytes.pop_front();
            self.bytes_sum -= n;
        }
    }
    fn add_bytes(&mut self, n: usize) {
        let now = Instant::now();
        self.bytes.push_back((now, n));
        self.bytes_sum += n;
        self.prune(now);
    }
    fn add_frame(&mut self) {
        let now = Instant::now();
        self.frames.push_back(now);
        self.prune(now);
    }
    fn now_us(&self) -> u64 {
        self.start.elapsed().as_micros() as u64
    }
    fn pong(&mut self, t_us: u64) {
        let sample = self.now_us().saturating_sub(t_us) as f32 / 1000.0;
        self.rtt_ms = if self.rtt_ms == 0.0 { sample } else { self.rtt_ms * 0.8 + sample * 0.2 };
    }
}

type FrameCallback = Arc<dyn Fn() + Send + Sync>;

struct Shared {
    latest: Mutex<Option<Arc<Nv12Frame>>>,
    on_frame: Mutex<Option<FrameCallback>>,
    stats: Mutex<StatsState>,
    /// The host's `Bye`, recorded by the control reader as soon as it is read.
    bye: Mutex<Option<ByeReason>>,
    end: Mutex<Option<EndReason>>,
    /// `HostCaps.sas`, once the host sent it (older hosts never do).
    host_caps: Mutex<Option<bool>>,
    /// The last `Monitors` (list, current device); older hosts never send one.
    monitors: Mutex<Option<(Vec<MonitorInfo>, String)>>,
    /// Size from the last `VideoConfig`.
    video_size: Mutex<Option<(u32, u32)>>,
}

enum Out {
    Msg(Control),
    Close,
}

/// A running viewer session. Dropping it (or [`close`](Self::close)) says `Bye`
/// and closes the connection.
pub struct ViewerSession {
    out: mpsc::UnboundedSender<Out>,
    shared: Arc<Shared>,
    conn: quinn::Connection,
    streams: Streams,
    /// Accepts the host's side streams; stops with the session.
    _side_streams: AbortOnDrop,
}

impl ViewerSession {
    /// Opens the control stream, says `Hello` and starts receiving. The link is
    /// already authenticated, so `Hello` carries a nil id and an empty name. No
    /// side streams: [`start_with`](Self::start_with)`(link, 0, None)`.
    pub async fn start(link: Link) -> Result<ViewerSession> {
        ViewerSession::start_with(link, 0, None).await
    }

    /// [`start`](Self::start), accepting the side streams in `features`
    /// ([`proto::features`] bits; told to rmt/2 hosts in `Control::Features`
    /// right after `Hello`, not sent when 0) and handing the ones the host opens
    /// to `handler` (`None` = they are stopped).
    pub async fn start_with(
        link: Link,
        features: u32,
        handler: Option<Arc<dyn StreamHandler>>,
    ) -> Result<ViewerSession> {
        let conn = link.conn;
        let lost = |e: &dyn std::fmt::Display| SessionError::Connection(e.to_string());
        let (mut send, recv) = conn.open_bi().await.map_err(|e| lost(&e))?;
        write_control(&mut send, &Control::Hello { device_id: Uuid::nil(), name: String::new() })
            .await
            .map_err(|e| lost(&e))?;
        // rmt/1 hosts cannot decode `Features` (it would end their session).
        let own = if link::protocol_version(&conn) >= 2 { features } else { 0 };
        if own != 0 {
            write_control(&mut send, &Control::Features { bits: features })
                .await
                .map_err(|e| lost(&e))?;
        }

        let shared = Arc::new(Shared {
            latest: Mutex::new(None),
            on_frame: Mutex::new(None),
            stats: Mutex::new(StatsState {
                start: Instant::now(),
                rtt_ms: 0.0,
                frames: VecDeque::new(),
                bytes: VecDeque::new(),
                bytes_sum: 0,
            }),
            bye: Mutex::new(None),
            end: Mutex::new(None),
            host_caps: Mutex::new(None),
            monitors: Mutex::new(None),
            video_size: Mutex::new(None),
        });
        let (out_tx, out_rx) = mpsc::unbounded_channel();

        // Decoder thread (MF is initialized on it); fail `start` if it cannot decode.
        let (frame_tx, frame_rx) = sync_channel::<Vec<u8>>(DECODE_QUEUE);
        let (ready_tx, ready_rx) = oneshot::channel();
        let (dec_shared, dec_out) = (shared.clone(), out_tx.clone());
        std::thread::Builder::new()
            .name("session-decode".into())
            .spawn(move || match Decoder::new() {
                Ok(dec) => {
                    _ = ready_tx.send(Ok(()));
                    decode_loop(dec, frame_rx, dec_shared, dec_out);
                }
                Err(e) => _ = ready_tx.send(Err(e)),
            })
            .map_err(|e| SessionError::Protocol(format!("spawn decode thread: {e}")))?;
        match ready_rx.await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(e.into()),
            Err(_) => return Err(SessionError::Protocol("decode thread died".into())),
        }

        tokio::spawn(write_loop(send, out_rx, conn.clone()));
        let (ctrl_tx, ctrl_rx) = mpsc::channel::<Control>(64);
        let reader_shared = shared.clone();
        let (raw_tx, mut raw_rx) = mpsc::channel::<Control>(64);
        tokio::spawn(crate::forward_controls(recv, raw_tx, "viewer"));
        tokio::spawn(async move {
            while let Some(m) = raw_rx.recv().await {
                if let Control::Bye { reason } = m {
                    *reader_shared.bye.lock().unwrap() = Some(reason);
                }
                if ctrl_tx.send(m).await.is_err() {
                    break;
                }
            }
        });
        let streams = Streams::new(conn.clone(), link::protocol_version(&conn) >= 2);
        tokio::spawn(recv_loop(
            conn.clone(),
            ctrl_rx,
            frame_tx,
            out_tx.clone(),
            shared.clone(),
            streams.clone(),
        ));
        if let Some(h) = &handler {
            h.on_session(streams.clone());
        }
        let side = AbortOnDrop(tokio::spawn(accept_loop(streams.clone(), own, handler)));

        Ok(ViewerSession { out: out_tx, shared, conn, streams, _side_streams: side })
    }

    /// Opens side streams towards the host (see [`Streams::open`]).
    pub fn streams(&self) -> Streams {
        self.streams.clone()
    }

    /// The host's `Features` bits; `None` = nothing announced (yet): an rmt/1 or
    /// older rmt/2 host, or a current host that accepts no side streams.
    pub fn peer_features(&self) -> Option<u32> {
        self.streams.peer_features()
    }

    /// The host's `Features` may still arrive (see
    /// [`Streams::peer_features_pending`]).
    pub fn peer_features_pending(&self) -> bool {
        self.streams.peer_features_pending()
    }

    /// The newest decoded frame (only the newest is kept).
    pub fn latest_frame(&self) -> Option<Arc<Nv12Frame>> {
        self.shared.latest.lock().unwrap().clone()
    }

    pub fn send_input(&self, ev: InputEvent) {
        _ = self.out.send(Out::Msg(Control::Input(ev)));
    }

    /// Whether the host can send Ctrl+Alt+Del; `None` until its `HostCaps`
    /// arrived (and forever from hosts too old to send one).
    pub fn host_caps(&self) -> Option<bool> {
        *self.shared.host_caps.lock().unwrap()
    }

    /// Asks the host to send Ctrl+Alt+Del (it takes at most one per second). Sent
    /// only if the host said it can: older hosts would not understand it.
    pub fn send_secure_attention(&self) {
        if self.host_caps() == Some(true) {
            _ = self.out.send(Out::Msg(Control::SecureAttention));
        }
    }

    /// The host's monitors in screen order and the device being shown; `None`
    /// until the host sent its list (and forever from hosts too old to).
    pub fn monitors(&self) -> Option<(Vec<MonitorInfo>, String)> {
        self.shared.monitors.lock().unwrap().clone()
    }

    /// Asks the host to show monitor `device`. Sent only once the host's list
    /// arrived and only for a device in it (older hosts would not understand it).
    pub fn select_monitor(&self, device: &str) {
        let known = self
            .shared
            .monitors
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|(list, _)| list.iter().any(|m| m.device == device));
        if known {
            _ = self.out.send(Out::Msg(Control::SelectMonitor { device: device.to_string() }));
        }
    }

    /// Video size from the host's last `VideoConfig` (`None` before the first).
    pub fn video_size(&self) -> Option<(u32, u32)> {
        *self.shared.video_size.lock().unwrap()
    }

    /// Asks the host for a full picture (when none arrived: a lost first one).
    pub fn request_keyframe(&self) {
        _ = self.out.send(Out::Msg(Control::RequestKeyframe));
    }

    /// Asks the host for at most `fps` frames a second; `false` (nothing sent)
    /// when the host did not announce `features::SET_FPS`.
    pub fn set_fps(&self, fps: u32) -> bool {
        let ok = self.peer_features().is_some_and(|b| b & proto::features::SET_FPS != 0);
        if ok {
            _ = self.out.send(Out::Msg(Control::SetFps { fps }));
        }
        ok
    }

    pub fn set_bitrate(&self, kbps: u32) {
        _ = self.out.send(Out::Msg(Control::SetBitrate { kbps }));
    }

    pub fn stats(&self) -> Stats {
        let mut s = self.shared.stats.lock().unwrap();
        s.prune(Instant::now());
        let secs = STATS_WINDOW.as_secs_f32();
        Stats {
            rtt_ms: s.rtt_ms,
            fps: s.frames.len() as f32 / secs,
            kbps: s.bytes_sum as f32 * 8.0 / 1000.0 / secs,
        }
    }

    /// Called (from the decode thread) after every new frame, e.g. to request a
    /// repaint. Replaces any earlier callback.
    pub fn on_frame(&self, cb: Box<dyn Fn() + Send + Sync>) {
        *self.shared.on_frame.lock().unwrap() = Some(Arc::from(cb));
    }

    /// The connection is gone (host left, network lost, or closed here).
    pub fn is_closed(&self) -> bool {
        self.conn.close_reason().is_some()
    }

    /// Why the session ended; `None` while it is running.
    pub fn end_reason(&self) -> Option<EndReason> {
        *self.shared.end.lock().unwrap()
    }

    /// Says `Bye` and closes the connection.
    pub fn close(self) {
        drop(self);
    }
}

impl Drop for ViewerSession {
    fn drop(&mut self) {
        _ = self.out.send(Out::Close);
    }
}

async fn write_loop(mut send: quinn::SendStream, mut rx: mpsc::UnboundedReceiver<Out>, conn: quinn::Connection) {
    while let Some(cmd) = rx.recv().await {
        match cmd {
            Out::Msg(m) => {
                if write_control(&mut send, &m).await.is_err() {
                    break;
                }
            }
            Out::Close => {
                _ = write_control(&mut send, &Control::Bye { reason: ByeReason::User }).await;
                _ = send.finish();
                _ = tokio::time::timeout(BYE_LINGER, send.stopped()).await;
                break;
            }
        }
    }
    conn.close(CLOSE_NORMAL.into(), b"bye");
}

async fn recv_loop(
    conn: quinn::Connection,
    mut ctrl: mpsc::Receiver<Control>,
    frames: std::sync::mpsc::SyncSender<Vec<u8>>,
    out: mpsc::UnboundedSender<Out>,
    shared: Arc<Shared>,
    streams: Streams,
) {
    let mut reasm = Reassembler::new();
    // The decode queue overflowed: drop frames until a keyframe.
    let mut skip_until_key = false;
    // Whether the host announces `Features` is settled by its first other
    // message.
    let mut features_settled = false;
    let mut last_request: Option<Instant> = None;
    let mut last_ping: Option<Instant> = None;
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            d = conn.read_datagram() => {
                let Ok(d) = d else { break };
                shared.stats.lock().unwrap().add_bytes(d.len());
                if let Some(f) = reasm.push(&d) {
                    if !skip_until_key || f.keyframe {
                        match frames.try_send(f.data) {
                            Ok(()) => skip_until_key = false,
                            Err(TrySendError::Full(_)) => skip_until_key = true,
                            Err(TrySendError::Disconnected(_)) => break,
                        }
                    }
                }
            }
            c = ctrl.recv() => {
                // The host sends `Features` (if at all) right after `VideoConfig`
                // and `HostCaps`: anything else first means none is coming.
                if !features_settled && !matches!(c, Some(Control::VideoConfig { .. } | Control::HostCaps { .. })) {
                    features_settled = true;
                    if !matches!(c, Some(Control::Features { .. })) {
                        streams.no_peer_features();
                    }
                }
                match c {
                    Some(Control::VideoConfig { width, height }) => {
                        *shared.video_size.lock().unwrap() = Some((width, height));
                        reasm.reset();
                        skip_until_key = false;
                    }
                    Some(Control::Pong { t_us }) => shared.stats.lock().unwrap().pong(t_us),
                    Some(Control::HostCaps { sas }) => *shared.host_caps.lock().unwrap() = Some(sas),
                    Some(Control::Monitors { list, current }) => {
                        *shared.monitors.lock().unwrap() = Some((list, current));
                    }
                    Some(Control::Features { bits }) => streams.set_peer_features(bits),
                    Some(Control::Bye { .. }) | None => break,
                    Some(_) => {}
                }
            }
            _ = tick.tick() => {
                if conn.close_reason().is_some() {
                    break;
                }
                if last_ping.is_none_or(|t| t.elapsed() >= PING_INTERVAL) {
                    last_ping = Some(Instant::now());
                    let t_us = shared.stats.lock().unwrap().now_us();
                    _ = out.send(Out::Msg(Control::Ping { t_us }));
                }
            }
        }
        if (reasm.needs_keyframe() || skip_until_key)
            && last_request.is_none_or(|t| t.elapsed() >= KEYFRAME_REQUEST_INTERVAL)
        {
            last_request = Some(Instant::now());
            _ = out.send(Out::Msg(Control::RequestKeyframe));
        }
    }
    let bye = *shared.bye.lock().unwrap();
    let reason = classify(bye, conn.close_reason().as_ref());
    shared.end.lock().unwrap().get_or_insert(reason);
    conn.close(CLOSE_NORMAL.into(), b"bye");
}

/// Counts decode errors in a row; says when to rebuild the decoder.
#[derive(Debug, Default)]
struct DecodeErrors {
    in_a_row: u32,
}

impl DecodeErrors {
    fn ok(&mut self) {
        self.in_a_row = 0;
    }
    /// Records a failure; `true` = recreate the decoder now (the count restarts).
    fn failed(&mut self) -> bool {
        self.in_a_row += 1;
        if self.in_a_row >= DECODER_REBUILD_AFTER {
            self.in_a_row = 0;
            return true;
        }
        false
    }
}

fn decode_loop(mut dec: Decoder, rx: Receiver<Vec<u8>>, shared: Arc<Shared>, out: mpsc::UnboundedSender<Out>) {
    let mut last_request: Option<Instant> = None;
    let mut errors = DecodeErrors::default();
    while let Ok(data) = rx.recv() {
        match dec.decode(&data) {
            Ok(Some(f)) => {
                errors.ok();
                *shared.latest.lock().unwrap() = Some(Arc::new(f));
                shared.stats.lock().unwrap().add_frame();
                let cb = shared.on_frame.lock().unwrap().clone();
                if let Some(cb) = cb {
                    cb();
                }
            }
            Ok(None) => errors.ok(),
            Err(e) => {
                eprintln!("session: decode failed: {e}");
                let rebuild = errors.failed();
                if rebuild {
                    match Decoder::new() {
                        Ok(d) => {
                            eprintln!("session: decoder recreated after {DECODER_REBUILD_AFTER} errors");
                            dec = d;
                        }
                        Err(e) => eprintln!("session: decoder rebuild failed: {e}"),
                    }
                }
                // A fresh decoder needs a keyframe at once; otherwise rate-limited.
                if rebuild || last_request.is_none_or(|t| t.elapsed() >= KEYFRAME_REQUEST_INTERVAL) {
                    last_request = Some(Instant::now());
                    _ = out.send(Out::Msg(Control::RequestKeyframe));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> StatsState {
        StatsState {
            start: Instant::now(),
            rtt_ms: 0.0,
            frames: VecDeque::new(),
            bytes: VecDeque::new(),
            bytes_sum: 0,
        }
    }

    #[test]
    fn end_reason_from_bye_or_close_code() {
        use quinn::{ApplicationClose, ConnectionError};
        let app = |code: u32| {
            ConnectionError::ApplicationClosed(ApplicationClose {
                error_code: code.into(),
                reason: bytes::Bytes::new(),
            })
        };
        assert_eq!(classify(Some(ByeReason::User), None), EndReason::HostClosed);
        assert_eq!(classify(Some(ByeReason::Error), Some(&app(0))), EndReason::HostError);
        assert_eq!(classify(None, Some(&app(crate::CLOSE_NORMAL))), EndReason::HostClosed);
        assert_eq!(classify(None, Some(&app(crate::CLOSE_ERROR))), EndReason::HostError);
        assert_eq!(classify(None, Some(&ConnectionError::TimedOut)), EndReason::NetworkLost);
        assert_eq!(classify(None, None), EndReason::NetworkLost);
        assert_eq!(classify(Some(ByeReason::NotTrusted), Some(&app(2))), EndReason::Revoked);
        assert_eq!(classify(None, Some(&app(crate::CLOSE_NOT_TRUSTED))), EndReason::Revoked);
    }

    #[test]
    fn decoder_rebuilt_after_five_errors_in_a_row() {
        let mut e = DecodeErrors::default();
        for _ in 0..4 {
            assert!(!e.failed());
        }
        e.ok(); // a good frame resets the run
        for _ in 0..4 {
            assert!(!e.failed());
        }
        assert!(e.failed(), "fifth error in a row rebuilds");
        for _ in 0..4 {
            assert!(!e.failed(), "count restarts after a rebuild");
        }
        assert!(e.failed());
    }

    #[test]
    fn window_drops_old_samples() {
        let mut s = state();
        let old = Instant::now() - Duration::from_millis(1500);
        s.frames.push_back(old);
        s.bytes.push_back((old, 1000));
        s.bytes_sum = 1000;
        s.add_frame();
        s.add_bytes(250);
        assert_eq!(s.frames.len(), 1);
        assert_eq!(s.bytes_sum, 250);
    }

    #[test]
    fn rtt_is_smoothed() {
        let mut s = state();
        s.start = Instant::now() - Duration::from_millis(100);
        let t = s.now_us() - 10_000;
        s.pong(t);
        assert!((s.rtt_ms - 10.0).abs() < 2.0, "{}", s.rtt_ms);
        s.pong(s.now_us() - 20_000);
        assert!(s.rtt_ms > 11.0 && s.rtt_ms < 14.0, "{}", s.rtt_ms);
    }
}
