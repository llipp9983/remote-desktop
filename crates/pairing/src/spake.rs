use crate::seal::PairError;
use hkdf::Hkdf;
use proto::DeviceCode;
use sha2::Sha256;
use spake2::{Ed25519Group, Identity, Password, Spake2};

const SALT: &[u8] = b"rmt-v1";

pub struct Spake {
    inner: Spake2<Ed25519Group>,
}

pub struct SessionKeys {
    pub seal_key: [u8; 32],
    pub pair_secret: [u8; 32],
}

impl Spake {
    pub fn start(code: &DeviceCode) -> (Spake, Vec<u8>) {
        let (inner, msg) = Spake2::<Ed25519Group>::start_symmetric(
            &Password::new(code.as_str().as_bytes()),
            &Identity::new(SALT),
        );
        (Spake { inner }, msg)
    }

    pub fn finish(self, inbound: &[u8]) -> Result<SessionKeys, PairError> {
        let shared = self.inner.finish(inbound).map_err(|_| PairError::Corrupt)?;
        let hk = Hkdf::<Sha256>::new(Some(SALT), &shared);
        let mut seal_key = [0u8; 32];
        let mut pair_secret = [0u8; 32];
        hk.expand(b"seal", &mut seal_key).expect("32 bytes ok");
        hk.expand(b"pair", &mut pair_secret).expect("32 bytes ok");
        Ok(SessionKeys { seal_key, pair_secret })
    }
}

pub fn key_from_pair_secret(pair_secret: &[u8; 32], session: u64) -> [u8; 32] {
    let hk = Hkdf::<Sha256>::new(Some(SALT), pair_secret);
    let mut info = b"saved".to_vec();
    info.extend_from_slice(&session.to_le_bytes());
    let mut out = [0u8; 32];
    hk.expand(&info, &mut out).expect("32 bytes ok");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::seal::{open, seal};

    #[test]
    fn same_code_gives_same_keys() {
        let c = DeviceCode::parse("K7M29QXP4HTD").unwrap();
        let (a, ma) = Spake::start(&c);
        let (b, mb) = Spake::start(&c);
        let ka = a.finish(&mb).unwrap();
        let kb = b.finish(&ma).unwrap();
        assert_eq!(ka.seal_key, kb.seal_key);
        assert_eq!(ka.pair_secret, kb.pair_secret);
        assert_ne!(ka.seal_key, ka.pair_secret);
    }
    #[test]
    fn wrong_code_cannot_open() {
        let (a, ma) = Spake::start(&DeviceCode::parse("K7M29QXP4HTD").unwrap());
        let (b, mb) = Spake::start(&DeviceCode::parse("K7M29QXP4HTE").unwrap());
        let ka = a.finish(&mb).unwrap();
        let kb = b.finish(&ma).unwrap();
        assert_eq!(open(&kb.seal_key, &seal(&ka.seal_key, b"hi")).unwrap_err(), PairError::WrongCode);
    }
    #[test]
    fn saved_key_differs_per_session() {
        assert_ne!(key_from_pair_secret(&[1; 32], 1), key_from_pair_secret(&[1; 32], 2));
        assert_eq!(key_from_pair_secret(&[1; 32], 1), key_from_pair_secret(&[1; 32], 1));
    }
}
