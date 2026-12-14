use serde::{de::DeserializeOwned, Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MouseBtn {
    Left,
    Right,
    Middle,
    X1,
    X2,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum InputEvent {
    /// Remote-screen position normalized to 0..=65535.
    MouseAbs { x: u16, y: u16 },
    MouseRel { dx: i32, dy: i32 },
    MouseButton { button: MouseBtn, down: bool },
    Wheel { dx: i16, dy: i16 },
    Key { scancode: u16, extended: bool, down: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ByeReason {
    User,
    NotTrusted,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Control {
    Hello { device_id: Uuid, name: String },
    VideoConfig { width: u32, height: u32 },
    Input(InputEvent),
    RequestKeyframe,
    SetBitrate { kbps: u32 },
    Ping { t_us: u64 },
    Pong { t_us: u64 },
    Bye { reason: ByeReason },
}

#[derive(Debug, Error)]
pub enum ProtoError {
    #[error("메시지 해석 실패: {0}")]
    Decode(#[from] postcard::Error),
}

pub fn encode<T: Serialize>(value: &T) -> Vec<u8> {
    postcard::to_allocvec(value).expect("postcard serialization to Vec cannot fail")
}

pub fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, ProtoError> {
    Ok(postcard::from_bytes(bytes)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rt<T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug>(x: T) {
        assert_eq!(decode::<T>(&encode(&x)).unwrap(), x);
    }

    #[test]
    fn input_events_roundtrip() {
        for b in [MouseBtn::Left, MouseBtn::Right, MouseBtn::Middle, MouseBtn::X1, MouseBtn::X2] {
            rt(InputEvent::MouseButton { button: b, down: true });
        }
        rt(InputEvent::MouseAbs { x: 65535, y: 0 });
        rt(InputEvent::MouseRel { dx: -5, dy: 1_000_000 });
        rt(InputEvent::Wheel { dx: -120, dy: 120 });
        rt(InputEvent::Key { scancode: 0x1d, extended: true, down: false });
    }

    #[test]
    fn controls_roundtrip() {
        rt(Control::Hello { device_id: Uuid::new_v4(), name: "내 PC".into() });
        rt(Control::VideoConfig { width: 1920, height: 1080 });
        rt(Control::Input(InputEvent::MouseAbs { x: 1, y: 2 }));
        rt(Control::RequestKeyframe);
        rt(Control::SetBitrate { kbps: 30_000 });
        rt(Control::Ping { t_us: u64::MAX });
        rt(Control::Pong { t_us: 7 });
        for r in [ByeReason::User, ByeReason::NotTrusted, ByeReason::Error] {
            rt(Control::Bye { reason: r });
        }
    }

    #[test]
    fn garbage_fails_to_decode() {
        assert!(decode::<Control>(&[0xff; 3]).is_err());
    }
}
