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
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Send priority of side streams (the control stream has quinn's default, 0).
pub const FILE_STREAM_PRIORITY: i32 = -10;
/// How long a peer-opened stream may take to send its tag byte.
pub const TAG_TIMEOUT: Duration = Duration::from_secs(5);
/// `STOP_SENDING` code for a stream with an unknown tag (or none in time, or no
/// handler here).
pub const STREAM_UNKNOWN: u32 = 1;

/// Handles side streams the peer opened. Called on the receive loop's task right
/// after the tag was read: spawn the work, do not block.
pub trait StreamHandler: Send + Sync + 'static {
    /// Called once per session, as soon as its [`Streams`] exists (host: after
    /// `Hello`; viewer: in `start_with`), so this side can open streams before
    /// the peer opens any. The peer's features may not have arrived yet.
    fn on_session(&self, _streams: Streams) {}
    fn on_stream(&self, kind: StreamKind, send: quinn::SendStream, recv: quinn::RecvStream, streams: Streams);
}

/// Opens side streams on a session's connection; knows what the peer accepts.
/// Clones share the state.
#[derive(Clone)]
pub struct Streams {
    conn: quinn::Connection,
    peer: Arc<Mutex<Option<u32>>>,
}

impl Streams {
    pub(crate) fn new(conn: quinn::Connection) -> Streams {
        Streams { conn, peer: Arc::default() }
    }

    /// The peer's `Features` bits; `None` = nothing announced (yet): an rmt/1 or
    /// older rmt/2 peer, or a current peer that accepts no side streams (it sends
    /// no `Features` for 0).
    pub fn peer_features(&self) -> Option<u32> {
        *self.peer.lock().unwrap()
    }

    pub(crate) fn set_peer_features(&self, bits: u32) {
        *self.peer.lock().unwrap() = Some(bits);
    }

    /// Opens a side stream of `kind` and writes its tag. Refused (no stream
    /// opened) unless the peer announced `kind.required_feature()`.
    pub async fn open(&self, kind: StreamKind) -> Result<(quinn::SendStream, quinn::RecvStream)> {
        if self.peer_features().unwrap_or(0) & kind.required_feature() == 0 {
            return Err(SessionError::Protocol("상대가 지원하지 않는 기능".into()));
        }
        let lost = |e: &dyn std::fmt::Display| SessionError::Connection(e.to_string());
        let (mut send, recv) = self.conn.open_bi().await.map_err(|e| lost(&e))?;
        send.set_priority(FILE_STREAM_PRIORITY).map_err(|e| lost(&e))?;
        send.write_all(&[kind.tag()]).await.map_err(|e| lost(&e))?;
        Ok((send, recv))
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
