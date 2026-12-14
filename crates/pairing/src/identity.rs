use proto::DeviceCode;
use sha2::{Digest, Sha256};
use uuid::Uuid;

#[derive(Debug, Clone)]
pub struct Identity {
    pub device_id: Uuid,
    pub name: String,
    pub code: DeviceCode,
    pub cert_der: Vec<u8>,
    pub key_der: Vec<u8>,
}

pub fn fingerprint_of(cert_der: &[u8]) -> [u8; 32] {
    Sha256::digest(cert_der).into()
}

impl Identity {
    pub fn create(name: &str) -> Identity {
        let device_id = Uuid::new_v4();
        let key = rcgen::KeyPair::generate().expect("keygen"); // ECDSA P-256
        let params = rcgen::CertificateParams::new(vec![format!("{device_id}.rmt.local")])
            .expect("cert params");
        let cert = params.self_signed(&key).expect("self-sign");
        Identity {
            device_id,
            name: name.to_string(),
            code: DeviceCode::generate(),
            cert_der: cert.der().to_vec(),
            key_der: key.serialize_der(),
        }
    }

    pub fn fingerprint(&self) -> [u8; 32] {
        fingerprint_of(&self.cert_der)
    }

    pub fn regenerate_code(&mut self) {
        self.code = DeviceCode::generate();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn create_and_fingerprint() {
        let i = Identity::create("PC");
        assert!(!i.cert_der.is_empty() && !i.key_der.is_empty());
        assert_eq!(i.fingerprint(), fingerprint_of(&i.cert_der));
        assert_ne!(i.fingerprint(), Identity::create("PC").fingerprint());
    }
    #[test]
    fn regenerate_changes_code() {
        let mut i = Identity::create("PC");
        let old = i.code.clone();
        i.regenerate_code();
        assert_ne!(old, i.code);
    }
}
