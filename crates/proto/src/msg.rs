use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::net::SocketAddr;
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
    // New variants go at the end only (postcard variant index).
    /// Typed text (a phone's keyboard, Korean included), up to
    /// [`MAX_TEXT_INPUT`] chars; only to hosts with [`crate::features::TEXT_INPUT`].
    Text(String),
}

/// Most chars in one [`InputEvent::Text`]; a host ignores longer ones, a
/// viewer splits.
pub const MAX_TEXT_INPUT: usize = 1000;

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
    // New variants go at the end only: postcard encodes the variant index, so
    // older peers keep decoding everything above.
    /// Host -> viewer, right after the first `VideoConfig`: what the host can do.
    /// `sas` = it can send Ctrl+Alt+Del (its agent runs as LocalSystem).
    HostCaps { sas: bool },
    /// Viewer -> host: send Ctrl+Alt+Del (ignored by hosts that cannot).
    SecureAttention,
    /// Host -> viewer (rmt/2 only, after `HostCaps`; again whenever the list or the
    /// shown monitor changes): the host's monitors in screen order (left to right,
    /// then top to bottom) and the device name of the one being shown.
    Monitors { list: Vec<MonitorInfo>, current: String },
    /// Viewer -> host: show this monitor (a `device` from the last `Monitors`).
    SelectMonitor { device: String },
    /// Both ways (rmt/2 only; viewer: right after `Hello`, host: right after
    /// `HostCaps`): the side streams this side accepts ([`crate::features`] bits).
    /// The peer opens a kind only once its bit was announced here.
    Features { bits: u32 },
    /// Viewer -> host (only to a host that announced `features::SET_FPS`):
    /// capture at most this many frames a second.
    SetFps { fps: u32 },
}

/// One host monitor in [`Control::Monitors`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonitorInfo {
    /// Windows device name, e.g. `\\.\DISPLAY2` (stable across hot-plug, unlike
    /// the DXGI enumeration order).
    pub device: String,
    pub width: u32,
    pub height: u32,
    /// The primary monitor (its desktop rectangle starts at (0, 0)).
    pub primary: bool,
}

/// Messages exchanged over the rendezvous `Signal` (MQTT topics).
/// Only `SpakeHello`/`SpakeReply` carry key-exchange data in the clear; `Rejected`,
/// `RateLimited` and `WrongCode` carry nothing but the session id. Everything else
/// travels inside `Sealed.body` (an AEAD-sealed, postcard-encoded `SealedBody`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SignalMsg {
    SpakeHello { session: u64, reply_topic: String, msg: Vec<u8> },
    SpakeReply { session: u64, msg: Vec<u8> },
    Sealed { session: u64, from: Option<Uuid>, reply_topic: Option<String>, body: Vec<u8> },
    Rejected { session: u64 },
    RateLimited { session: u64 },
    WrongCode { session: u64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RejectReason {
    NotTrusted,
    Denied,
    // New variants go at the end only.
    /// The host has no free session port (its fixed ports are all taken).
    Busy,
}

/// Plaintext of `SignalMsg::Sealed.body`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SealedBody {
    Offer { device_id: Uuid, name: String, fingerprint: [u8; 32], candidates: Vec<SocketAddr> },
    Answer { device_id: Uuid, name: String, fingerprint: [u8; 32], candidates: Vec<SocketAddr> },
    PendingApproval,
    Reject { reason: RejectReason },
    Ping { nonce: u64 },
    Pong { nonce: u64 },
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
    fn text_input_on_the_wire() {
        let b = encode(&InputEvent::Text("가".into()));
        assert_eq!(&b[..2], [5, 3]);
        rt(InputEvent::Text("가".into()));
        assert_eq!(crate::MAX_TEXT_INPUT, 1000);
        assert_eq!(crate::xfer::features::TEXT_INPUT, 64);
        assert_ne!(crate::xfer::features::ALL & crate::xfer::features::TEXT_INPUT, 0);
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
        rt(Control::HostCaps { sas: true });
        rt(Control::SecureAttention);
    }

    #[test]
    fn old_variant_numbers_unchanged() {
        assert_eq!(encode(&Control::Hello { device_id: Uuid::nil(), name: String::new() })[0], 0);
        assert_eq!(encode(&Control::Bye { reason: ByeReason::User })[0], 7);
        assert_eq!(encode(&Control::HostCaps { sas: false })[0], 8);
        assert_eq!(encode(&Control::SecureAttention)[0], 9);
    }

    #[test]
    fn monitor_variants_numbered() {
        assert_eq!(encode(&Control::Monitors { list: vec![], current: String::new() })[0], 10);
        assert_eq!(encode(&Control::SelectMonitor { device: String::new() })[0], 11);
        rt(Control::Monitors {
            list: vec![MonitorInfo {
                device: r"\\.\DISPLAY1".into(),
                width: 2560,
                height: 1440,
                primary: true,
            }],
            current: r"\\.\DISPLAY1".into(),
        });
        rt(Control::SelectMonitor { device: r"\\.\DISPLAY2".into() });
    }

    #[test]
    fn features_is_variant_12() {
        assert_eq!(encode(&Control::Features { bits: 7 })[0], 12);
        rt(Control::Features { bits: crate::features::ALL });
    }

    #[test]
    fn signal_msgs_roundtrip() {
        rt(SignalMsg::SpakeHello { session: 1, reply_topic: "rmt/v1/r/ab".into(), msg: vec![1, 2] });
        rt(SignalMsg::SpakeReply { session: 2, msg: vec![3] });
        rt(SignalMsg::Sealed {
            session: 3,
            from: Some(Uuid::new_v4()),
            reply_topic: None,
            body: vec![9; 40],
        });
        rt(SignalMsg::Rejected { session: 4 });
        rt(SignalMsg::RateLimited { session: 5 });
        rt(SignalMsg::WrongCode { session: u64::MAX });
    }

    #[test]
    fn sealed_bodies_roundtrip() {
        let cands = vec!["192.168.0.5:5000".parse().unwrap(), "[::1]:7".parse().unwrap()];
        rt(SealedBody::Offer {
            device_id: Uuid::new_v4(),
            name: "뷰어".into(),
            fingerprint: [7; 32],
            candidates: cands.clone(),
        });
        rt(SealedBody::Answer { device_id: Uuid::nil(), name: "호스트".into(), fingerprint: [1; 32], candidates: cands });
        rt(SealedBody::PendingApproval);
        rt(SealedBody::Reject { reason: RejectReason::NotTrusted });
        rt(SealedBody::Reject { reason: RejectReason::Denied });
        rt(SealedBody::Ping { nonce: 42 });
        rt(SealedBody::Pong { nonce: 42 });
    }

    #[test]
    fn garbage_fails_to_decode() {
        assert!(decode::<Control>(&[0xff; 3]).is_err());
    }
}
