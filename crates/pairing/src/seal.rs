use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use rand::RngCore;
use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PairError {
    #[error("코드가 맞지 않습니다")]
    WrongCode,
    #[error("데이터가 손상되었습니다")]
    Corrupt,
    #[error("시도 횟수가 너무 많습니다")]
    RateLimited,
    #[error("입출력 오류: {0}")]
    Io(String),
}

const NONCE_LEN: usize = 12;

pub fn seal(key: &[u8; 32], plaintext: &[u8]) -> Vec<u8> {
    seal_ad(key, plaintext, &[])
}

/// Open failure is reported as `WrongCode`: on first connect, a failed open means the code was wrong.
pub fn open(key: &[u8; 32], sealed: &[u8]) -> Result<Vec<u8>, PairError> {
    open_ad(key, sealed, &[])
}

/// Like `seal`, but `ad` (associated data) is authenticated without being encrypted:
/// `open_ad` fails unless it is given exactly the same `ad`.
pub fn seal_ad(key: &[u8; 32], plaintext: &[u8], ad: &[u8]) -> Vec<u8> {
    let cipher = ChaCha20Poly1305::new(Key::from_slice(key));
    let mut nonce = [0u8; NONCE_LEN];
    rand::rngs::OsRng.fill_bytes(&mut nonce);
    let ct = cipher
        .encrypt(Nonce::from_slice(&nonce), Payload { msg: plaintext, aad: ad })
        .expect("encryption cannot fail");
    let mut out = nonce.to_vec();
    out.extend_from_slice(&ct);
    out
}

pub fn open_ad(key: &[u8; 32], sealed: &[u8], ad: &[u8]) -> Result<Vec<u8>, PairError> {
    if sealed.len() < NONCE_LEN {
        return Err(PairError::WrongCode);
    }
    let (nonce, ct) = sealed.split_at(NONCE_LEN);
    ChaCha20Poly1305::new(Key::from_slice(key))
        .decrypt(Nonce::from_slice(nonce), Payload { msg: ct, aad: ad })
        .map_err(|_| PairError::WrongCode)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn seal_roundtrip_and_tamper() {
        let k = [7u8; 32];
        let s = seal(&k, b"hello");
        assert_eq!(open(&k, &s).unwrap(), b"hello");
        let mut t = s.clone();
        *t.last_mut().unwrap() ^= 1;
        assert!(open(&k, &t).is_err());
        assert!(open(&[8u8; 32], &s).is_err());
        assert!(open(&k, &[1, 2]).is_err());
    }

    #[test]
    fn seal_ad_binds_associated_data() {
        let k = [7u8; 32];
        let s = seal_ad(&k, b"hello", b"session=1");
        assert_eq!(open_ad(&k, &s, b"session=1").unwrap(), b"hello");
        assert!(open_ad(&k, &s, b"session=2").is_err());
        assert!(open_ad(&k, &s, b"").is_err());
        assert!(open(&k, &s).is_err());
        assert!(open_ad(&[8u8; 32], &s, b"session=1").is_err());
        assert!(open_ad(&k, &[1, 2], b"session=1").is_err());
        // Empty AD is the same as plain seal/open.
        assert_eq!(open_ad(&k, &seal(&k, b"x"), b"").unwrap(), b"x");
    }
}
