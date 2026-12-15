//! Remote session over an established [`link::Link`]: the host loop (capture ->
//! encode -> QUIC datagrams, input injection) and the viewer session (datagrams ->
//! reassembly -> decode, input/keyframe/ping upstream).
//!
//! # Wire format
//! * **Control stream** = bidirectional stream 0, opened by the viewer, which sends
//!   [`Control::Hello`] first. Every message is a `u32` little-endian byte length
//!   followed by that many bytes of postcard-encoded [`Control`] (see
//!   [`write_control`] / [`read_control`]; at most [`MAX_CONTROL_LEN`] bytes).
//! * **Video** = QUIC datagrams, each one fragment from [`proto::fragment`]. Frame
//!   ids count up from 0 per session. After every [`Control::VideoConfig`] the
//!   first frame sent is a keyframe (the viewer's `Reassembler` relies on it).
//! * **Side streams** = every other bidirectional stream (either side opens them,
//!   after the peer's [`Control::Features`] listed the kind): one
//!   [`proto::StreamKind`] tag byte, then that kind's messages. See [`streams`].
//! * **End**: whoever ends the session says `Bye`, finishes its send stream, waits
//!   briefly for it to be acknowledged, then closes the connection with
//!   [`CLOSE_NORMAL`] (or [`CLOSE_ERROR`] when the host failed, or
//!   [`CLOSE_NOT_TRUSTED`] when the host removed the viewer's registration).
pub mod host;
pub mod monitors;
pub mod streams;
pub mod viewer;

pub use host::{
    reject, run_host, run_host_filtered, run_host_with, send_budget, DatagramFilter,
    DesktopSource, HostOptions, HostStop, MonitorList, SAS_INTERVAL,
};
pub use streams::{StreamHandler, Streams, FILE_STREAM_PRIORITY, STREAM_UNKNOWN, TAG_TIMEOUT};
pub use tokio_util::sync::CancellationToken;
pub use viewer::{EndReason, Stats, ViewerSession};

use input::Rect;
use media::{EncodedFrame, MediaError};
use proto::{Control, InputEvent};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// QUIC application close code: normal end.
pub const CLOSE_NORMAL: u32 = 0;
/// QUIC application close code: the host ended because of an error.
pub const CLOSE_ERROR: u32 = link::CLOSE_ERROR;
/// QUIC application close code: the host removed the viewer's registration.
pub const CLOSE_NOT_TRUSTED: u32 = 2;

/// Largest control message accepted on the stream.
pub const MAX_CONTROL_LEN: usize = 64 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error("화면 처리 오류: {0}")]
    Media(#[from] MediaError),
    #[error("연결이 끊어졌습니다: {0}")]
    Connection(String),
    #[error("잘못된 메시지: {0}")]
    Protocol(String),
}

pub type Result<T, E = SessionError> = std::result::Result<T, E>;

/// What a [`FrameSource`] produced in one `next` call.
pub enum SourceEvent {
    Encoded(EncodedFrame),
    /// Nothing to send right now.
    Idle,
    /// The source switched to a new size; the frames that follow have it. The host
    /// sends a new `VideoConfig` and requires a keyframe next.
    Resized { width: u32, height: u32 },
}

/// Produces encoded video. Runs on the host's dedicated encoding thread.
pub trait FrameSource: Send {
    fn size(&self) -> (u32, u32);
    /// Returns the next event. When nothing is ready it should block briefly
    /// (about 10 ms) and return `Idle`, not spin. `force_key` asks that the next
    /// frame encoded be a keyframe. The host passes it once per need (and again
    /// every 100 ms while no keyframe has come out), so a source with nothing to
    /// encode right now must remember it until it encodes a frame.
    fn next(&mut self, force_key: bool) -> Result<SourceEvent>;
    fn set_bitrate(&mut self, kbps: u32);
    /// Capture and encode at most `fps` frames a second (a viewer's choice).
    fn set_fps(&mut self, _fps: u32) {}
    /// Position of the captured screen on the host's virtual desktop, if known; the
    /// host hands it to the [`InputSink`] at start and after every `Resized`.
    fn desktop_rect(&self) -> Option<Rect> {
        None
    }
    /// Current target bitrate, for the host's send budget (default assumed if `None`).
    fn bitrate_kbps(&self) -> Option<u32> {
        None
    }
    /// Switch to the display named `device` (e.g. `\\.\DISPLAY2`): the next
    /// `next` call rebuilds onto it and returns `Resized`. The display already
    /// shown, or one that does not exist, changes nothing / falls back as the
    /// source sees fit. Default: sources with one picture ignore it.
    fn select_display(&mut self, _device: &str) {}
    /// Device name of the display being captured, if the source knows it (told to
    /// the viewer as `Monitors.current`).
    fn current_display(&self) -> Option<String> {
        None
    }
}

/// Receives the viewer's input on the host.
pub trait InputSink: Send {
    fn inject(&mut self, ev: &InputEvent);
    /// Release every key/button still held (session over).
    fn release_all(&mut self);
    /// The screen the absolute mouse coordinates refer to.
    fn set_monitor(&mut self, _rect: Rect) {}
    /// Whether [`secure_attention`](Self::secure_attention) can send Ctrl+Alt+Del
    /// (told to the viewer in `HostCaps`).
    fn supports_secure_attention(&self) -> bool {
        false
    }
    /// Sends Ctrl+Alt+Del. Only called when `supports_secure_attention()`.
    fn secure_attention(&mut self) {}
}

impl InputSink for input::Injector {
    fn inject(&mut self, ev: &InputEvent) {
        if let Err(e) = input::Injector::inject(self, ev) {
            eprintln!("session: inject {ev:?}: {e}");
        }
    }
    fn release_all(&mut self) {
        input::Injector::release_all(self);
    }
    fn set_monitor(&mut self, rect: Rect) {
        input::Injector::set_monitor(self, rect);
    }
}

impl InputSink for input::DesktopInjector {
    fn inject(&mut self, ev: &InputEvent) {
        // Errors are logged by the injector thread.
        input::DesktopInjector::inject(self, ev);
    }
    fn release_all(&mut self) {
        input::DesktopInjector::release_all(self);
    }
    fn set_monitor(&mut self, rect: Rect) {
        input::DesktopInjector::set_monitor(self, rect);
    }
}

/// Writes one length-prefixed control message (`u32` LE length + postcard).
pub async fn write_control<W: AsyncWrite + Unpin>(w: &mut W, msg: &Control) -> std::io::Result<()> {
    let body = proto::encode(msg);
    let mut buf = Vec::with_capacity(4 + body.len());
    buf.extend_from_slice(&(body.len() as u32).to_le_bytes());
    buf.extend_from_slice(&body);
    w.write_all(&buf).await
}

/// Reads one length-prefixed control message. `Ok(None)` = the stream ended cleanly
/// between messages. Not cancel-safe: run it in its own task, not in a `select!`.
pub async fn read_control<R: AsyncRead + Unpin>(r: &mut R) -> std::io::Result<Option<Control>> {
    use std::io::{Error, ErrorKind};
    match read_frame(r).await? {
        None => Ok(None),
        Some(Ok(m)) => Ok(Some(m)),
        Some(Err(e)) => Err(Error::new(ErrorKind::InvalidData, e)),
    }
}

/// Like [`read_control`], but a well-framed message that does not decode (e.g. a
/// variant added by a newer peer) is `Some(Err(_))`: the stream is still in step
/// and the caller may skip it.
pub async fn read_frame<R: AsyncRead + Unpin>(
    r: &mut R,
) -> std::io::Result<Option<Result<Control, proto::ProtoError>>> {
    use std::io::{Error, ErrorKind};
    let mut len = [0u8; 4];
    let mut got = 0;
    while got < 4 {
        let n = r.read(&mut len[got..]).await?;
        if n == 0 {
            return if got == 0 {
                Ok(None)
            } else {
                Err(ErrorKind::UnexpectedEof.into())
            };
        }
        got += n;
    }
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_CONTROL_LEN {
        return Err(Error::new(ErrorKind::InvalidData, format!("control message of {len} bytes")));
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body).await?;
    Ok(Some(proto::decode(&body)))
}

/// Reads control messages into `tx` until the stream ends, fails or `tx` closes.
/// Frames that do not decode are skipped (logged once): newer peers may send
/// messages this build does not know.
pub(crate) async fn forward_controls<R: AsyncRead + Unpin>(
    mut r: R,
    tx: tokio::sync::mpsc::Sender<Control>,
    side: &'static str,
) {
    let mut logged = false;
    loop {
        match read_frame(&mut r).await {
            Ok(Some(Ok(m))) => {
                if tx.send(m).await.is_err() {
                    return;
                }
            }
            Ok(Some(Err(e))) => {
                if !logged {
                    logged = true;
                    eprintln!("session ({side}): skipped a control message it cannot read: {e}");
                }
            }
            Ok(None) | Err(_) => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proto::ByeReason;

    #[tokio::test]
    async fn control_framing_roundtrip() {
        let (mut a, mut b) = tokio::io::duplex(1024);
        let msgs = [
            Control::VideoConfig { width: 1920, height: 1080 },
            Control::RequestKeyframe,
            Control::Ping { t_us: 99 },
            Control::Bye { reason: ByeReason::User },
        ];
        for m in &msgs {
            write_control(&mut a, m).await.unwrap();
        }
        drop(a);
        for m in &msgs {
            assert_eq!(read_control(&mut b).await.unwrap().as_ref(), Some(m));
        }
        assert_eq!(read_control(&mut b).await.unwrap(), None);
    }

    #[tokio::test]
    async fn control_framing_rejects_oversize_and_truncation() {
        let (mut a, mut b) = tokio::io::duplex(64);
        a.write_all(&(MAX_CONTROL_LEN as u32 + 1).to_le_bytes()).await.unwrap();
        assert!(read_control(&mut b).await.is_err());

        let (mut a, mut b) = tokio::io::duplex(64);
        a.write_all(&[5, 0]).await.unwrap();
        drop(a);
        assert!(read_control(&mut b).await.is_err());
    }
}
