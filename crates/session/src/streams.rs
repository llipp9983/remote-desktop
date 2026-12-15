//! Side streams: extra QUIC bidirectional streams for files and clipboard data,
//! next to the control stream.
//!
//! The side that opens one writes its [`StreamKind`] tag (one byte) first; the
//! other side's receive loop reads the tag and hands the stream to a
//! [`StreamHandler`]. A kind is opened only once the peer announced its
//! [`StreamKind::required_feature`] in `Control::Features` (rmt/2 only), and both
//! halves run at [`FILE_STREAM_PRIORITY`], below the control stream.
use crate::{Result, SessionError};
use proto::StreamKind;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

/// Send priority of side streams (the control stream has quinn's default, 0).
pub const FILE_STREAM_PRIORITY: i32 = -10;
/// How long a peer-opened stream may take to send its tag byte.
pub const TAG_TIMEOUT: Duration = Duration::from_secs(5);
/// `STOP_SENDING` code for a stream with an unknown tag (or none in time, or no
/// handler here).
pub const STREAM_UNKNOWN: u32 = 1;

/// Upper bound on how long [`Streams::open`] waits for the peer's `Features`
/// to be settled (see [`Streams::wait_peer_features`]).
pub const PEER_FEATURES_WAIT: Duration = Duration::from_secs(3);
/// Opening a side stream (stream credit + tag byte) gives up after this long,
/// e.g. while the peer's stream limit is used up: the link allows 16 concurrent
/// bidirectional streams per direction, and viewer -> host that includes the
/// control stream (15 usable for side streams).
pub const OPEN_TIMEOUT: Duration = Duration::from_secs(10);

/// Handles side streams the peer opened. Called on the receive loop's task right
/// after the tag was read: spawn the work, do not block.
pub trait StreamHandler: Send + Sync + 'static {
    /// Called once per session, as soon as its [`Streams`] exists (host: right
    /// after `Hello`; viewer: inside `start_with`), so this side can keep it and
    /// open streams before the peer opens any. The peer's `Features` may not
    /// have arrived yet: [`Streams::open`] waits for them (bounded).
    fn on_session(&self, _streams: Streams) {}
    fn on_stream(&self, kind: StreamKind, send: quinn::SendStream, recv: quinn::RecvStream, streams: Streams);
}

/// What is known about the peer's `Features`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Peer {
    /// Could still arrive.
    Pending,
    /// The peer announced these bits.
    Known(u32),
    /// Will not arrive (rmt/1, an older rmt/2 peer, or a peer offering 0).
    Never,
}

/// Opens side streams on a session's connection; knows what the peer accepts.
/// Clones share the state.
///
/// When the peer's `Features` is settled: rmt/1 = never, from the start. On
/// rmt/2 a peer that has `Features` sends it at a fixed point of its setup
/// (viewer: right after `Hello`; host: right after `VideoConfig` + `HostCaps`),
/// so the first control message past that point that is not `Features` means it
/// is not coming. Both sides send something soon (pings / pongs), so this
/// settles within about a ping interval; [`PEER_FEATURES_WAIT`] bounds waits
/// regardless.
#[derive(Clone)]
pub struct Streams {
    conn: quinn::Connection,
    peer: Arc<watch::Sender<Peer>>,
}

impl Streams {
    /// `v2` = the session negotiated rmt/2 (otherwise no `Features` will come).
    pub(crate) fn new(conn: quinn::Connection, v2: bool) -> Streams {
        let (tx, _) = watch::channel(if v2 { Peer::Pending } else { Peer::Never });
        Streams { conn, peer: Arc::new(tx) }
    }

    /// The peer's `Features` bits; `None` = nothing announced (yet): an rmt/1 or
    /// older rmt/2 peer, a current peer that accepts no side streams (it sends
    /// no `Features` for 0), or not arrived yet (see
    /// [`wait_peer_features`](Self::wait_peer_features)).
    pub fn peer_features(&self) -> Option<u32> {
        match *self.peer.borrow() {
            Peer::Known(bits) => Some(bits),
            Peer::Pending | Peer::Never => None,
        }
    }

    /// It is not settled yet whether the peer announces `Features` (session
    /// start); `false` once its bits are known or none is coming.
    pub fn peer_features_pending(&self) -> bool {
        *self.peer.borrow() == Peer::Pending
    }

    /// Waits (at most `timeout`, less if the connection closes) until it is
    /// settled whether the peer announces `Features`; returns its bits, 0 if it
    /// announces none or nothing was settled in time.
    pub async fn wait_peer_features(&self, timeout: Duration) -> u32 {
        let mut rx = self.peer.subscribe();
        let settled = async {
            match rx.wait_for(|p| *p != Peer::Pending).await {
                Ok(p) => *p,
                Err(_) => Peer::Never,
            }
        };
        let state = tokio::select! {
            r = tokio::time::timeout(timeout, settled) => r.unwrap_or(Peer::Pending),
            _ = self.conn.closed() => *self.peer.borrow(),
        };
        match state {
            Peer::Known(bits) => bits,
            Peer::Pending | Peer::Never => 0,
        }
    }

    pub(crate) fn set_peer_features(&self, bits: u32) {
        self.peer.send_replace(Peer::Known(bits));
    }

    /// The peer's setup is past the point where it would have sent `Features`
    /// and it did not: none is coming (no effect once known).
    pub(crate) fn no_peer_features(&self) {
        self.peer.send_if_modified(|p| {
            let pending = *p == Peer::Pending;
            if pending {
                *p = Peer::Never;
            }
            pending
        });
    }

    /// Opens a side stream of `kind` and writes its tag. First waits (at most
    /// [`PEER_FEATURES_WAIT`]) for the peer's `Features` to be settled; refused
    /// (no stream opened) unless the peer announced `kind.required_feature()`.
    /// Gives up with an error after [`OPEN_TIMEOUT`] if no stream can be opened.
    pub async fn open(&self, kind: StreamKind) -> Result<(quinn::SendStream, quinn::RecvStream)> {
        if self.wait_peer_features(PEER_FEATURES_WAIT).await & kind.required_feature() == 0 {
            return Err(SessionError::Protocol("상대가 지원하지 않는 기능".into()));
        }
        let lost = |e: &dyn std::fmt::Display| SessionError::Connection(e.to_string());
        let open = async {
            let (mut send, recv) = self.conn.open_bi().await.map_err(|e| lost(&e))?;
            send.set_priority(FILE_STREAM_PRIORITY).map_err(|e| lost(&e))?;
            send.write_all(&[kind.tag()]).await.map_err(|e| lost(&e))?;
            Ok((send, recv))
        };
        tokio::time::timeout(OPEN_TIMEOUT, open)
            .await
            .map_err(|_| SessionError::Connection("스트림을 열 수 없습니다(시간 초과)".into()))?
    }
}

/// Accepts the peer's side streams until the connection closes. Each stream's
/// tag is read on its own task (a slow peer cannot hold up the next stream).
/// `own` = the features this side announced (0 if it sent no `Features`). An
/// unknown tag, a kind outside `own`, a tag not sent within [`TAG_TIMEOUT`], or
/// no `handler` stops the stream with [`STREAM_UNKNOWN`].
pub(crate) async fn accept_loop(streams: Streams, own: u32, handler: Option<Arc<dyn StreamHandler>>) {
    let conn = streams.conn.clone();
    while let Ok((send, mut recv)) = conn.accept_bi().await {
        let (streams, handler) = (streams.clone(), handler.clone());
        tokio::spawn(async move {
            let mut tag = [0u8; 1];
            let kind = match tokio::time::timeout(TAG_TIMEOUT, recv.read_exact(&mut tag)).await {
                Ok(Ok(())) => match StreamKind::from_tag(tag[0]) {
                    Some(k) if k.required_feature() & own != 0 => Ok(k),
                    Some(k) => Err(format!("{k:?} was not offered")),
                    None => Err(format!("unknown tag {:#04x}", tag[0])),
                },
                Ok(Err(e)) => Err(format!("no tag: {e}")),
                Err(_) => Err("no tag in time".to_string()),
            };
            match (kind, handler) {
                (Ok(kind), Some(handler)) => {
                    _ = send.set_priority(FILE_STREAM_PRIORITY);
                    handler.on_stream(kind, send, recv, streams);
                }
                (Ok(kind), None) => {
                    eprintln!("session: side stream {kind:?} but nothing handles it here; stopped");
                    _ = recv.stop(STREAM_UNKNOWN.into());
                }
                (Err(why), _) => {
                    eprintln!("session: side stream refused ({why}); stopped");
                    _ = recv.stop(STREAM_UNKNOWN.into());
                }
            }
        });
    }
}

/// Aborts a spawned task when dropped.
pub(crate) struct AbortOnDrop(pub(crate) tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}
