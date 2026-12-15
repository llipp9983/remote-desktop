//! Clipboard sync glue, the same on both ends: the local clipboard
//! ([`clip::Clipboard`]) <-> [`ClipMsg`]s <-> the peer. On the wire the
//! messages travel on the viewer-opened `Clip` stream (service mode: relayed
//! by the agent to the user helper's pipe one message at a time).
//!
//! No ping-pong: the clipboard thread does not report changes this process
//! made (what came from the peer), and [`TextEcho`] skips text the peer is
//! already known to have (two processes on one PC share one clipboard).
use crate::log;
use clip::{Clipboard, LocalClip};
use proto::{features, ClipMsg, StreamKind};
use session::Streams;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::sync::{broadcast, mpsc};
use xfer::{read_msg, write_msg, Duplex, MAX_TEXT};

// Nothing opens Fetch streams before clipboard files (Task 9).
#[allow(dead_code)]
pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;

/// Viewer: how long to wait for the host's `Features` before going without
/// clipboard sync for the session.
pub const VIEWER_FEATURES_WAIT: Duration = Duration::from_secs(2);
/// Largest clipboard message read from the peer (text plus framing).
pub const MAX_CLIP_MSG: usize = MAX_TEXT + 1024;
/// Messages queued each way.
const QUEUE: usize = 16;

/// Starts this process's clipboard thread, its failures going to our log;
/// `None` (logged, `who` = log prefix) if it cannot start: no clipboard sync.
pub fn start_clipboard(who: &str) -> Option<Clipboard> {
    clip::set_log(crate::logfile::write);
    match Clipboard::start() {
        Ok(c) => Some(c),
        Err(e) => {
            log!("{who}: {e}; clipboard sync off");
            None
        }
    }
}

/// Opens a `Fetch` stream to the peer (clipboard files, Task 9).
pub trait FetchOpener: Send + Sync + 'static {
    // Nothing opens Fetch streams before clipboard files (Task 9).
    #[allow(dead_code)]
    fn open_fetch(&self) -> BoxFuture<io::Result<Duplex>>;
}

/// [`FetchOpener`] over the session's QUIC connection.
#[allow(dead_code)]
pub struct QuicOpener(pub Streams);

impl FetchOpener for QuicOpener {
    fn open_fetch(&self) -> BoxFuture<io::Result<Duplex>> {
        let streams = self.0.clone();
        Box::pin(async move {
            let (send, recv) = streams
                .open(StreamKind::Fetch)
                .await
                .map_err(|e| io::Error::other(e.to_string()))?;
            Ok(xfer::quic::duplex_of(send, recv))
        })
    }
}

/// The message for local clipboard text, if it goes to the peer: the peer
/// announced [`features::CLIP_TEXT`] and the text is at most [`MAX_TEXT`] bytes.
/// (Plain text only; the bridge uses [`outgoing`].)
#[cfg(test)]
pub fn outgoing_text(s: String, peer_features: u32) -> Option<ClipMsg> {
    outgoing(s, false, peer_features)
}

/// [`outgoing_text`]; `private` text goes as `ClipMsg::PrivateText`.
pub fn outgoing(s: String, private: bool, peer_features: u32) -> Option<ClipMsg> {
    if peer_features & features::CLIP_TEXT == 0 || s.len() > MAX_TEXT {
        return None;
    }
    Some(match private {
        true => ClipMsg::PrivateText(s),
        false => ClipMsg::Text(s),
    })
}

/// Remembers the text both sides are known to have (the last sent or
/// received), so the same text is not sent again. Needed when both processes
/// share one clipboard (two portable apps on one PC): each one sees the
/// other's change as a change by another process. (Cost: copying the same
/// text again after the peer's clipboard changed to something that is not
/// synced, e.g. a picture, does not resend it.)
#[derive(Debug, Default)]
pub struct TextEcho {
    last: Option<String>,
}

impl TextEcho {
    /// Local text `s` should go to the peer (it does not have it yet).
    pub fn should_send(&self, s: &str) -> bool {
        self.last.as_deref() != Some(s)
    }

    /// `s` went to the peer or came from it.
    pub fn shared(&mut self, s: &str) {
        self.last = Some(s.to_string());
    }
}

/// Frames <-> channels for a clipboard stream (or pipe): messages put on the
/// returned sender are written to `d`; messages read from `d` come out of the
/// receiver, which ends when the peer ends the stream (or on a bad frame).
/// Dropping both ends the stream cleanly. Must be called inside the runtime.
pub fn clip_channels(d: Duplex) -> (mpsc::Sender<ClipMsg>, mpsc::Receiver<ClipMsg>) {
    let Duplex { mut send, mut recv } = d;
    let (out_tx, mut out_rx) = mpsc::channel::<ClipMsg>(QUEUE);
    let (in_tx, in_rx) = mpsc::channel::<ClipMsg>(QUEUE);
    tokio::spawn(async move {
        while let Some(m) = out_rx.recv().await {
            if write_msg(&mut send, &m).await.is_err() {
                return;
            }
        }
        _ = send.shutdown().await;
    });
    tokio::spawn(async move {
        loop {
            let m = tokio::select! {
                m = read_msg::<ClipMsg>(&mut recv, MAX_CLIP_MSG) => m,
                _ = in_tx.closed() => return,
            };
            match m {
                Ok(Some(m)) => {
                    if in_tx.send(m).await.is_err() {
                        return;
                    }
                }
                Ok(None) => return,
                Err(e) => return log!("clipboard: stream: {e}"),
            }
        }
    });
    (out_tx, in_rx)
}

/// Syncs the local clipboard with one peer. Dropping it stops the sync.
pub struct ClipBridge {
    task: tokio::task::JoinHandle<()>,
}

impl ClipBridge {
    /// Local text goes to the peer as `ClipMsg::Text` (if [`outgoing_text`]
    /// allows it; too long is only logged); the peer's text goes on the local
    /// clipboard. Ends when `from_peer` ends. `opener`: for clipboard files
    /// (Task 9). Must be called inside the runtime.
    pub fn start(
        clip: Clipboard,
        to_peer: mpsc::Sender<ClipMsg>,
        from_peer: mpsc::Receiver<ClipMsg>,
        opener: Arc<dyn FetchOpener>,
        peer_features: u32,
    ) -> ClipBridge {
        let local = clip.subscribe();
        ClipBridge {
            task: tokio::spawn(run(clip, local, to_peer, from_peer, opener, peer_features)),
        }
    }

    /// The viewer's side: once the host's `Features` are known (at most
    /// [`VIEWER_FEATURES_WAIT`]) and include [`features::CLIP_TEXT`], opens the
    /// `Clip` stream and syncs over it until the session ends. Must be called
    /// inside the runtime.
    pub fn for_viewer(clip: Clipboard, streams: Streams) -> ClipBridge {
        let local = clip.subscribe();
        let task = tokio::spawn(async move {
            let bits = streams.wait_peer_features(VIEWER_FEATURES_WAIT).await;
            if bits & features::CLIP_TEXT == 0 {
                return;
            }
            let (send, recv) = match streams.open(StreamKind::Clip).await {
                Ok(s) => s,
                Err(e) => return log!("viewer: clipboard stream: {e}"),
            };
            log!("viewer: clipboard sync on");
            let (to_peer, from_peer) = clip_channels(xfer::quic::duplex_of(send, recv));
            let opener = Arc::new(QuicOpener(streams));
            run(clip, local, to_peer, from_peer, opener, bits).await;
        });
        ClipBridge { task }
    }
}

impl Drop for ClipBridge {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn run(
    clip: Clipboard,
    mut local: broadcast::Receiver<LocalClip>,
    to_peer: mpsc::Sender<ClipMsg>,
    mut from_peer: mpsc::Receiver<ClipMsg>,
    _opener: Arc<dyn FetchOpener>,
    peer_features: u32,
) {
    let mut echo = TextEcho::default();
    loop {
        tokio::select! {
            c = local.recv() => {
                let (s, private) = match c {
                    Ok(LocalClip::Text(s)) => (s, false),
                    Ok(LocalClip::PrivateText(s)) => (s, true),
                    // Clipboard files: Task 9.
                    Ok(LocalClip::Files(_)) => continue,
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                };
                if !echo.should_send(&s) {
                    continue;
                }
                let len = s.len();
                let Some(m) = outgoing(s, private, peer_features) else {
                    if len > MAX_TEXT {
                        log!("clipboard: text of {len} bytes not sent (max {MAX_TEXT})");
                    }
                    continue;
                };
                let sent = match &m {
                    ClipMsg::Text(t) | ClipMsg::PrivateText(t) => t.clone(),
                    ClipMsg::Files { .. } => String::new(),
                };
                // Never wait on the peer here: the peer's messages must keep
                // flowing. A full queue drops this text (newer content follows).
                match to_peer.try_send(m) {
                    Ok(()) => echo.shared(&sent),
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        log!("clipboard: peer is slow; text of {len} bytes dropped");
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => break,
                }
            }
            m = from_peer.recv() => match m {
                Some(ClipMsg::Text(s)) => {
                    echo.shared(&s);
                    clip.set_text(s);
                }
                Some(ClipMsg::PrivateText(s)) => {
                    echo.shared(&s);
                    clip.set_private_text(s);
                }
                // Clipboard files: Task 9.
                Some(ClipMsg::Files { .. }) => {}
                None => break,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two `Duplex`es wired to each other.
    fn pair() -> (Duplex, Duplex) {
        let (a_w, b_r) = tokio::io::duplex(64 * 1024);
        let (b_w, a_r) = tokio::io::duplex(64 * 1024);
        (
            Duplex {
                send: Box::new(a_w),
                recv: Box::new(a_r),
            },
            Duplex {
                send: Box::new(b_w),
                recv: Box::new(b_r),
            },
        )
    }

    #[test]
    fn outgoing_text_rule() {
        assert_eq!(
            outgoing_text("a".into(), features::ALL),
            Some(ClipMsg::Text("a".into()))
        );
        assert!(outgoing_text("a".repeat(MAX_TEXT), features::CLIP_TEXT).is_some());
        assert_eq!(outgoing_text("a".repeat(MAX_TEXT + 1), features::ALL), None);
        assert_eq!(outgoing_text("a".into(), features::PUSH), None);
        assert_eq!(outgoing_text("a".into(), 0), None);
    }

    #[test]
    fn private_text_goes_as_private() {
        assert_eq!(
            outgoing("pw".into(), true, features::CLIP_TEXT),
            Some(ClipMsg::PrivateText("pw".into()))
        );
        assert_eq!(outgoing("pw".into(), true, features::PUSH), None);
        assert_eq!(outgoing("a".repeat(MAX_TEXT + 1), true, features::ALL), None);
        // The clipboard thread reads no more than can be sent.
        assert_eq!(clip::MAX_TEXT_UNITS, MAX_TEXT);
    }

    #[test]
    fn text_the_peer_has_is_not_sent_again() {
        let mut echo = TextEcho::default();
        assert!(echo.should_send("x"));
        echo.shared("x");
        assert!(!echo.should_send("x"));
        assert!(echo.should_send("y"));
        // The peer sent "y": "x" goes again, "y" does not.
        echo.shared("y");
        assert!(echo.should_send("x"));
        assert!(!echo.should_send("y"));
    }

    #[tokio::test]
    async fn clip_channels_roundtrip() {
        let (a, b) = pair();
        let (a_tx, mut a_rx) = clip_channels(a);
        let (b_tx, mut b_rx) = clip_channels(b);
        a_tx.send(ClipMsg::Text("가".into())).await.unwrap();
        assert_eq!(b_rx.recv().await, Some(ClipMsg::Text("가".into())));
        // The largest text fits through.
        let big = "b".repeat(MAX_TEXT);
        b_tx.send(ClipMsg::Text(big.clone())).await.unwrap();
        assert_eq!(a_rx.recv().await, Some(ClipMsg::Text(big)));
        // The peer goes away: our receiver ends.
        drop((b_tx, b_rx));
        let end = tokio::time::timeout(Duration::from_secs(3), a_rx.recv()).await;
        assert_eq!(end.unwrap(), None);
    }

    #[tokio::test]
    async fn clip_channels_end_on_a_bad_frame() {
        let (a, mut b) = pair();
        let (_a_tx, mut a_rx) = clip_channels(a);
        let too_big = (MAX_CLIP_MSG as u32 + 1).to_le_bytes();
        b.send.write_all(&too_big).await.unwrap();
        let end = tokio::time::timeout(Duration::from_secs(3), a_rx.recv()).await;
        assert_eq!(end.unwrap(), None);
    }
}
