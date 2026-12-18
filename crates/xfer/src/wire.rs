//! Messages on transfer streams: a u32 little-endian length, then postcard.

use std::io;

use serde::de::DeserializeOwned;
use serde::Serialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::{BoxRead, BoxWrite};

/// Most bytes in one ordinary message.
pub const MAX_MSG: usize = 64 * 1024;
/// Most bytes in one entry list (`FetchMsg::ManifestIs`).
pub const MAX_MANIFEST: usize = 16 * 1024 * 1024;
/// Most bytes in one clipboard text message.
pub const MAX_TEXT: usize = 1024 * 1024;
/// Largest clipboard picture sent, in bytes of PNG (a 4K screenshot is a few MB).
pub const MAX_IMAGE: usize = 16 * 1024 * 1024;

/// Writes one length-prefixed message.
pub async fn write_msg<T: Serialize>(w: &mut BoxWrite, m: &T) -> io::Result<()> {
    let body = proto::encode(m);
    let len = u32::try_from(body.len()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "message too big"))?;
    let mut buf = Vec::with_capacity(4 + body.len());
    buf.extend_from_slice(&len.to_le_bytes());
    buf.extend_from_slice(&body);
    w.write_all(&buf).await
}

/// Reads one length-prefixed message of at most `max` bytes. `Ok(None)` = the
/// stream ended cleanly before a message began; ending inside one is
/// `UnexpectedEof`; too long or undecodable is `InvalidData`.
pub async fn read_msg<T: DeserializeOwned>(r: &mut BoxRead, max: usize) -> io::Result<Option<T>> {
    let mut len = [0u8; 4];
    let first = r.read(&mut len).await?;
    if first == 0 {
        return Ok(None);
    }
    r.read_exact(&mut len[first..]).await?;
    let len = u32::from_le_bytes(len) as usize;
    if len > max {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("message of {len} bytes (max {max})")));
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body).await?;
    proto::decode(&body).map(Some).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proto::PushMsg;

    fn pipe() -> (BoxWrite, BoxRead) {
        let (a, b) = tokio::io::duplex(1 << 16);
        (Box::new(a), Box::new(b))
    }

    #[tokio::test]
    async fn roundtrip_eof_and_limits() {
        let (mut w, mut r) = pipe();
        write_msg(&mut w, &PushMsg::Begin { entries: 2, total_bytes: 7 }).await.unwrap();
        write_msg(&mut w, &PushMsg::End).await.unwrap();
        drop(w);
        assert_eq!(read_msg::<PushMsg>(&mut r, MAX_MSG).await.unwrap(), Some(PushMsg::Begin { entries: 2, total_bytes: 7 }));
        assert_eq!(read_msg::<PushMsg>(&mut r, MAX_MSG).await.unwrap(), Some(PushMsg::End));
        assert_eq!(read_msg::<PushMsg>(&mut r, MAX_MSG).await.unwrap(), None);

        let (mut w, mut r) = pipe();
        write_msg(&mut w, &PushMsg::Done { saved: vec!["x".repeat(100)] }).await.unwrap();
        let e = read_msg::<PushMsg>(&mut r, 10).await.unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);

        let (mut w, mut r) = pipe();
        w.write_all(&[3, 0, 0, 0, 0xff, 0xff, 0xff]).await.unwrap();
        let e = read_msg::<PushMsg>(&mut r, MAX_MSG).await.unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);

        let (mut w, mut r) = pipe();
        w.write_all(&[9, 0]).await.unwrap();
        drop(w);
        let e = read_msg::<PushMsg>(&mut r, MAX_MSG).await.unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof);
    }
}
