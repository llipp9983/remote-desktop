use chacha20poly1305::aead::{Aead, KeyInit};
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
    let cipher = ChaCha20Poly1305::new(Key::from_slice(key));
    let mut nonce = [0u8; NONCE_LEN];
    rand::rngs::OsRng.fill_bytes(&mut nonce);
    let ct = cipher
        .encrypt(Nonce::from_slice(&nonce), plaintext)
        .expect("encryption cannot fail");
    let mut out = nonce.to_vec();
    out.extend_from_slice(&ct);
    out
}

/// Open failure is reported as `WrongCode`: on first connect, a failed open means the code was wrong.
pub fn open(key: &[u8; 32], sealed: &[u8]) -> Result<Vec<u8>, PairError> {
    if sealed.len() < NONCE_LEN {
        return Err(PairError::WrongCode);
    }
    let (nonce, ct) = sealed.split_at(NONCE_LEN);
    ChaCha20Poly1305::new(Key::from_slice(key))
        .decrypt(Nonce::from_slice(nonce), ct)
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
}
