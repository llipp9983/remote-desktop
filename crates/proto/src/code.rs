use rand::rngs::OsRng;
use rand::Rng;
use sha2::{Digest, Sha256};
use thiserror::Error;
use uuid::Uuid;

pub const ALPHABET: &str = "23456789ABCDEFGHJKLMNPQRSTUVWXYZ";
const CODE_LEN: usize = 12;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceCode(String);

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CodeError {
    #[error("코드에 쓸 수 없는 문자입니다: {0}")]
    InvalidChar(char),
    #[error("코드는 12자여야 합니다 (입력: {0}자)")]
    WrongLength(usize),
}

impl DeviceCode {
    pub fn generate() -> DeviceCode {
        let alphabet: Vec<char> = ALPHABET.chars().collect();
        let s: String = (0..CODE_LEN)
            .map(|_| alphabet[OsRng.gen_range(0..alphabet.len())])
            .collect();
        DeviceCode(s)
    }

    pub fn parse(input: &str) -> Result<DeviceCode, CodeError> {
        let s: String = input
            .chars()
            .filter(|c| !c.is_whitespace() && *c != '-' && *c != '_')
            .flat_map(|c| c.to_uppercase())
            .collect();
        if let Some(c) = s.chars().find(|c| !ALPHABET.contains(*c)) {
            return Err(CodeError::InvalidChar(c));
        }
        let n = s.chars().count();
        if n != CODE_LEN {
            return Err(CodeError::WrongLength(n));
        }
        Ok(DeviceCode(s))
    }

    pub fn display(&self) -> String {
        format!("{}-{}-{}", &self.0[0..4], &self.0[4..8], &self.0[8..12])
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn topic(&self) -> String {
        topic_for("code:", self.as_str(), "rmt/v1/c/")
    }
}

pub fn device_topic(device_id: &Uuid) -> String {
    topic_for("dev:", &device_id.to_string(), "rmt/v1/d/")
}

fn topic_for(salt: &str, value: &str, prefix: &str) -> String {
    let digest = Sha256::digest(format!("{salt}{value}").as_bytes());
    format!("{prefix}{}", &hex::encode(digest)[..32])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generate_is_12_chars_from_alphabet() {
        let c = DeviceCode::generate();
        assert_eq!(c.as_str().len(), 12);
        assert!(c.as_str().chars().all(|ch| ALPHABET.contains(ch)));
    }
    #[test]
    fn display_has_dashes() {
        let c = DeviceCode::parse("K7M29QXP4HTD").unwrap();
        assert_eq!(c.display(), "K7M2-9QXP-4HTD");
    }
    #[test]
    fn parse_normalizes_sloppy_input() {
        let want = DeviceCode::parse("K7M2-9QXP-4HTD").unwrap();
        for s in ["k7m2 9qxp 4htd", " K7M2-9QXP-4HTD ", "k7m29qxp4htd"] {
            assert_eq!(DeviceCode::parse(s).unwrap(), want);
        }
    }
    #[test]
    fn parse_rejects_lookalikes() {
        assert_eq!(DeviceCode::parse("K7M2-9QXP-4HTO").unwrap_err(), CodeError::InvalidChar('O'));
        assert_eq!(DeviceCode::parse("K7M2-9QXP-4HT1").unwrap_err(), CodeError::InvalidChar('1'));
    }
    #[test]
    fn parse_rejects_wrong_length() {
        assert_eq!(DeviceCode::parse("K7M2-9QXP").unwrap_err(), CodeError::WrongLength(8));
    }
    #[test]
    fn topic_is_stable() {
        let c = DeviceCode::parse("K7M29QXP4HTD").unwrap();
        assert_eq!(c.topic(), c.clone().topic());
        assert!(c.topic().starts_with("rmt/v1/c/"));
        assert_eq!(c.topic().len(), 9 + 32);
    }
    #[test]
    fn device_topic_shape() {
        let t = device_topic(&Uuid::nil());
        assert!(t.starts_with("rmt/v1/d/"));
        assert_eq!(t.len(), 9 + 32);
    }
}
