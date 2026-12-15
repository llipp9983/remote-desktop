//! Framing: `u32` little-endian length + postcard body.

use crate::MAX_FRAME;
use serde::{de::DeserializeOwned, Serialize};
use std::io;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

fn invalid<E: std::fmt::Display>(e: E) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e.to_string())
}

pub async fn write_msg<W: AsyncWrite + Unpin, T: Serialize>(w: &mut W, m: &T) -> io::Result<()> {
    let body = postcard::to_allocvec(m).map_err(invalid)?;
    if body.len() > MAX_FRAME {
        return Err(invalid("frame too large"));
    }
    let mut buf = Vec::with_capacity(4 + body.len());
    buf.extend_from_slice(&(body.len() as u32).to_le_bytes());
    buf.extend_from_slice(&body);
    w.write_all(&buf).await?;
    w.flush().await
}

/// `Ok(None)` on a clean EOF before a frame starts.
pub async fn read_msg<R: AsyncRead + Unpin, T: DeserializeOwned>(r: &mut R) -> io::Result<Option<T>> {
    let mut len = [0u8; 4];
    let mut got = 0;
    while got < 4 {
        let n = match r.read(&mut len[got..]).await {
            Ok(n) => n,
            // A named pipe whose other end closed reports ERROR_BROKEN_PIPE instead of 0.
            Err(e) if e.kind() == io::ErrorKind::BrokenPipe && got == 0 => return Ok(None),
            Err(e) => return Err(e),
        };
        if n == 0 {
            if got == 0 {
                return Ok(None);
            }
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        got += n;
    }
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_FRAME {
        return Err(invalid("frame too large"));
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body).await?;
    postcard::from_bytes(&body).map(Some).map_err(invalid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::msg::ClientMsg;
    use crate::MAX_FRAME;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn frames_roundtrip_back_to_back() {
        let (mut a, mut b) = tokio::io::duplex(1 << 16);
        write_msg(&mut a, &ClientMsg::RegenerateCode).await.unwrap();
        write_msg(&mut a, &ClientMsg::Answer { approval: 7, allow: true }).await.unwrap();
        drop(a);
        assert_eq!(read_msg::<_, ClientMsg>(&mut b).await.unwrap(), Some(ClientMsg::RegenerateCode));
        assert_eq!(
            read_msg::<_, ClientMsg>(&mut b).await.unwrap(),
            Some(ClientMsg::Answer { approval: 7, allow: true })
        );
        assert_eq!(read_msg::<_, ClientMsg>(&mut b).await.unwrap(), None);
    }

    #[tokio::test]
    async fn oversized_frame_is_invalid_data() {
        let (mut a, mut b) = tokio::io::duplex(64);
        a.write_all(&((MAX_FRAME as u32 + 1).to_le_bytes())).await.unwrap();
        assert_eq!(
            read_msg::<_, ClientMsg>(&mut b).await.unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }
}
