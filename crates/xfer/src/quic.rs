//! Transfer streams over QUIC: a [`Duplex`] from a quinn bidirectional stream.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::AsyncWrite;

use crate::Duplex;

/// `RESET_STREAM` code of a transfer abandoned without a clean end.
pub const CANCELLED: u32 = 0x43;

/// Wraps a QUIC stream pair. Shutting the send half down finishes the
/// stream; dropping it without shutdown resets it with [`CANCELLED`], so
/// the peer sees a cancel, never a short but "complete" stream. (Dropping
/// the receive half makes quinn send `STOP_SENDING`.)
pub fn duplex_of(send: quinn::SendStream, recv: quinn::RecvStream) -> Duplex {
    Duplex { send: Box::new(QuicSend { inner: send, finished: false }), recv: Box::new(recv) }
}

/// A quinn `SendStream` whose drop without shutdown is a reset (quinn's own
/// drop would finish it).
struct QuicSend {
    inner: quinn::SendStream,
    finished: bool,
}

impl AsyncWrite for QuicSend {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        AsyncWrite::poll_write(Pin::new(&mut self.inner), cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        AsyncWrite::poll_flush(Pin::new(&mut self.inner), cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let r = AsyncWrite::poll_shutdown(Pin::new(&mut self.inner), cx);
        if let Poll::Ready(Ok(())) = r {
            self.finished = true;
        }
        r
    }
}

impl Drop for QuicSend {
    fn drop(&mut self) {
        if !self.finished {
            // Already finished/reset or connection gone: nothing to do.
            _ = self.inner.reset(quinn::VarInt::from_u32(CANCELLED));
        }
    }
}
