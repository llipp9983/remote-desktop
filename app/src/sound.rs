//! The host's sound on the viewer: the host side records what its speakers
//! play ([`send`]) and writes it to an `Audio` side stream; the viewer side
//! ([`Sound`]) plays what arrives, at the volume the session window sets.
use crate::log;
use audio::{Chunk, Loopback, Player};
use proto::AudioMsg;
use std::future::Future;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Mutex;
use tokio::sync::mpsc;
use xfer::{read_msg, write_msg, CancellationToken, Duplex};

/// Captured chunks (10 ms each) waiting for the stream; beyond that the
/// newest are dropped (the network is behind; the viewer would cut them anyway).
const QUEUE: usize = 32;
/// Most bytes in one `AudioMsg` (a 10 ms chunk is under 4 KiB).
pub const MAX_MSG: usize = 64 * 1024;

/// Host: opens the stream with `open`, then sends this PC's sound on it until
/// the viewer goes or `stop` is cancelled. Must be called inside the tokio runtime.
pub fn send<F>(open: F, stop: CancellationToken)
where
    F: Future<Output = io::Result<Duplex>> + Send + 'static,
{
    tokio::spawn(async move {
        let mut d = match open.await {
            Ok(d) => d,
            Err(e) => return log!("host: sound: no stream ({e})"),
        };
        let (tx, mut rx) = mpsc::channel::<Chunk>(QUEUE);
        let cap = match Loopback::start(move |c| !matches!(tx.try_send(c), Err(mpsc::error::TrySendError::Closed(_)))) {
            Ok(c) => c,
            Err(e) => return log!("host: sound: cannot start capture: {e}"),
        };
        log!("host: sound: sending");
        loop {
            let c = tokio::select! {
                _ = stop.cancelled() => break,
                c = rx.recv() => match c {
                    Some(c) => c,
                    None => break,
                },
            };
            if write_msg(&mut d.send, &to_msg(c)).await.is_err() {
                break;
            }
        }
        drop(rx);
        // Joins the capture thread: off the async workers.
        _ = tokio::task::spawn_blocking(move || drop(cap)).await;
        log!("host: sound: stopped");
    });
}

fn to_msg(c: Chunk) -> AudioMsg {
    match c {
        Chunk::Format { rate, channels } => AudioMsg::Format { rate, channels },
        Chunk::Pcm(p) => AudioMsg::Pcm(p.iter().flat_map(|s| s.to_le_bytes()).collect()),
    }
}

/// 16-bit little-endian bytes -> samples (a trailing odd byte is ignored).
pub fn samples(b: &[u8]) -> Vec<i16> {
    b.as_chunks::<2>().0.iter().map(|c| i16::from_le_bytes(*c)).collect()
}

/// Volume steps of the session window (percent).
pub const DEFAULT_VOLUME: u32 = 100;

/// Viewer: one session's sound. The player starts with the first `Format`.
#[derive(Default)]
pub struct Sound {
    player: Mutex<Option<Player>>,
    /// Percent, 0-200.
    volume: AtomicU32,
    muted: AtomicBool,
    /// Sound has arrived in this session.
    heard: AtomicBool,
    /// Stereo frames received.
    frames: std::sync::atomic::AtomicU64,
}

impl Sound {
    pub fn new() -> Sound {
        Sound { volume: AtomicU32::new(DEFAULT_VOLUME), ..Default::default() }
    }

    pub fn volume(&self) -> u32 {
        self.volume.load(Ordering::Relaxed)
    }

    pub fn muted(&self) -> bool {
        self.muted.load(Ordering::Relaxed)
    }

    /// The host sends sound (its stream has started).
    pub fn active(&self) -> bool {
        self.heard.load(Ordering::Relaxed)
    }

    /// Stereo frames received so far.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn frames(&self) -> u64 {
        self.frames.load(Ordering::Relaxed)
    }

    pub fn set_volume(&self, percent: u32) {
        self.volume.store(percent.min(200), Ordering::Relaxed);
        self.apply();
    }

    pub fn set_muted(&self, m: bool) {
        self.muted.store(m, Ordering::Relaxed);
        self.apply();
    }

    fn gain(&self) -> f32 {
        if self.muted() {
            0.0
        } else {
            self.volume() as f32 / 100.0
        }
    }

    fn apply(&self) {
        if let Some(p) = self.player.lock().unwrap().as_ref() {
            p.set_volume(self.gain());
        }
    }

    /// Plays one message of the host's `Audio` stream.
    pub fn on_msg(&self, m: AudioMsg) {
        let mut p = self.player.lock().unwrap();
        match m {
            AudioMsg::Format { rate, channels } => {
                if channels != audio::CHANNELS || rate == 0 {
                    return log!("viewer: sound: format {rate} Hz x{channels} not played");
                }
                if p.is_none() {
                    match Player::start() {
                        Ok(n) => {
                            n.set_volume(self.gain());
                            *p = Some(n);
                        }
                        Err(e) => return log!("viewer: sound: cannot start playback: {e}"),
                    }
                }
                self.heard.store(true, Ordering::Relaxed);
                log!("viewer: sound: {rate} Hz");
                p.as_ref().expect("started").set_format(rate, channels);
            }
            AudioMsg::Pcm(b) => {
                self.frames.fetch_add(b.len() as u64 / 4, Ordering::Relaxed);
                if let Some(p) = p.as_ref() {
                    p.push(&samples(&b));
                }
            }
        }
    }

    /// Reads the host's `Audio` stream until it ends. Must be called inside
    /// the tokio runtime.
    pub fn serve(self: &std::sync::Arc<Self>, d: Duplex) {
        let me = self.clone();
        let Duplex { mut send, mut recv } = d;
        tokio::spawn(async move {
            // Nothing goes back: end our half cleanly. Dropped instead, it
            // would reset it, and the service host's relay (which copies both
            // ways) would end the whole stream.
            use tokio::io::AsyncWriteExt;
            _ = send.shutdown().await;
            loop {
                match read_msg::<AudioMsg>(&mut recv, MAX_MSG).await {
                    Ok(Some(m)) => me.on_msg(m),
                    Ok(None) => break,
                    Err(e) => {
                        log!("viewer: sound stream: {e}");
                        break;
                    }
                }
            }
        });
    }
}

/// The viewer's side streams: the host's sound, plus clipboard files when
/// this PC has a clipboard (`fetch`).
pub struct ViewerHandler {
    pub fetch: Option<crate::clipsync::FetchHandler>,
    pub sound: std::sync::Arc<Sound>,
}

impl session::StreamHandler for ViewerHandler {
    fn on_stream(
        &self,
        kind: proto::StreamKind,
        send: quinn::SendStream,
        mut recv: quinn::RecvStream,
        streams: session::Streams,
    ) {
        match (kind, &self.fetch) {
            (proto::StreamKind::Audio, _) => self.sound.serve(xfer::quic::duplex_of(send, recv)),
            (_, Some(f)) => f.on_stream(kind, send, recv, streams),
            (other, None) => {
                log!("viewer: side stream {other:?} not handled here; stopped");
                _ = recv.stop(session::streams::STREAM_UNKNOWN.into());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn samples_round_trip_through_messages() {
        let m = to_msg(Chunk::Pcm(vec![1, -2, 300, -32768]));
        let AudioMsg::Pcm(b) = m else { panic!() };
        assert_eq!(samples(&b), vec![1, -2, 300, -32768]);
        assert_eq!(samples(&[1, 0, 9]), vec![1]);
    }

    struct IdleSource;
    impl session::FrameSource for IdleSource {
        fn size(&self) -> (u32, u32) {
            (1, 1)
        }
        fn next(&mut self, _force_key: bool) -> session::Result<session::SourceEvent> {
            std::thread::sleep(std::time::Duration::from_millis(10));
            Ok(session::SourceEvent::Idle)
        }
        fn set_bitrate(&mut self, _kbps: u32) {}
    }
    struct NullSink;
    impl session::InputSink for NullSink {
        fn inject(&mut self, _ev: &proto::InputEvent) {}
        fn release_all(&mut self) {}
    }

    /// Portable host -> viewer over a real connection, with real devices: a
    /// quiet tone played here reaches the viewer's player. Ignored (needs an
    /// output device; makes a faint beep).
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn the_hosts_sound_reaches_the_viewer() {
        use std::sync::Arc;
        use std::time::{Duration, Instant};
        let (host, viewer_link) = link::testutil::linked_pair().await;
        let dir = tempfile::tempdir().unwrap();
        let side = crate::userside::UserSide::new(dir.path().to_path_buf(), None);
        let opts = session::HostOptions {
            features: proto::features::PUSH,
            handler: Some(Arc::new(crate::userside::LocalHandler(side))),
            ..Default::default()
        };
        let task = tokio::spawn(session::run_host_with(
            host,
            Box::new(IdleSource),
            Box::new(NullSink),
            CancellationToken::new(),
            opts,
        ));
        let sound = Arc::new(Sound::new());
        let handler = Arc::new(ViewerHandler { fetch: None, sound: sound.clone() });
        let _viewer = session::ViewerSession::start_with(viewer_link, proto::features::AUDIO, Some(handler))
            .await
            .unwrap();
        sound.set_volume(0); // the received sound is not played back into the capture
        let tone = Player::start().unwrap();
        tone.set_format(48_000, 2);
        let t0 = Instant::now();
        let mut n = 0u64;
        while t0.elapsed() < Duration::from_secs(4) && !(sound.active() && sound.frames() > 24_000) {
            let mut s = Vec::new();
            for _ in 0..480 {
                let v = ((n as f64 * 440.0 * std::f64::consts::TAU / 48_000.0).sin() * 600.0) as i16;
                s.extend([v, v]);
                n += 1;
            }
            tone.push(&s);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        drop(tone);
        println!("viewer got {} frames in {:?}", sound.frames(), t0.elapsed());
        assert!(sound.active(), "no Format arrived");
        assert!(sound.frames() > 24_000, "only {} frames arrived", sound.frames());
        task.abort();
    }

    #[test]
    fn volume_and_mute_set_the_gain() {
        let s = Sound::new();
        assert_eq!(s.gain(), 1.0);
        s.set_volume(50);
        assert_eq!(s.gain(), 0.5);
        s.set_volume(500);
        assert_eq!(s.volume(), 200);
        s.set_muted(true);
        assert_eq!(s.gain(), 0.0);
    }
}
