//! Wire types of the side streams that carry files and clipboard contents
//! (separate QUIC bidirectional streams, never the control stream).
//!
//! A side stream starts with one [`StreamKind`] tag byte written by the side
//! that opened it. A side opens a stream of a kind only after the peer listed
//! [`StreamKind::required_feature`] in its `Control::Features`. Every enum here
//! is encoded by variant index (postcard): new variants go at the end only.
use serde::{Deserialize, Serialize};

/// Feature bits of `Control::Features`.
pub mod features {
    /// Receives pushed files and folders (`StreamKind::Push`).
    pub const PUSH: u32 = 1;
    /// Clipboard text sync (`StreamKind::Clip`).
    pub const CLIP_TEXT: u32 = 2;
    /// Clipboard files, fetched on paste (`StreamKind::Fetch`).
    pub const CLIP_FILES: u32 = 4;
    /// Plays the peer's sound (`StreamKind::Audio`).
    pub const AUDIO: u32 = 8;
    /// Takes `Control::SetFps` (not a side stream: a host announcing it may be
    /// sent that message; older hosts could not decode it).
    pub const SET_FPS: u32 = 16;
    /// Takes `ClipMsg::Image` on its `Clip` stream (older builds could not
    /// decode it and would end the stream).
    pub const CLIP_IMAGE: u32 = 32;
    /// Everything this build knows.
    /// The host types `InputEvent::Text` (as Unicode keystrokes).
    pub const TEXT_INPUT: u32 = 64;
    pub const ALL: u32 = PUSH | CLIP_TEXT | CLIP_FILES | AUDIO | SET_FPS | CLIP_IMAGE | TEXT_INPUT;
}

/// What a side stream carries: its first byte.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StreamKind {
    /// Files/folders sent to the peer ([`PushMsg`]).
    Push = 1,
    /// Clipboard files read from the peer on paste ([`FetchMsg`]).
    Fetch = 2,
    /// Clipboard announcements ([`ClipMsg`]).
    Clip = 3,
    /// The host's sound, host -> viewer ([`AudioMsg`]).
    Audio = 4,
}

impl StreamKind {
    pub fn from_tag(tag: u8) -> Option<StreamKind> {
        match tag {
            1 => Some(StreamKind::Push),
            2 => Some(StreamKind::Fetch),
            3 => Some(StreamKind::Clip),
            4 => Some(StreamKind::Audio),
            _ => None,
        }
    }

    pub fn tag(self) -> u8 {
        self as u8
    }

    /// The feature bit the peer must have announced before this kind is opened.
    pub fn required_feature(self) -> u32 {
        match self {
            StreamKind::Push => features::PUSH,
            StreamKind::Clip => features::CLIP_TEXT,
            StreamKind::Fetch => features::CLIP_FILES,
            StreamKind::Audio => features::AUDIO,
        }
    }
}

/// One file or folder of a transfer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntryHeader {
    /// Relative path, components separated by '/'. Untrusted: checked with
    /// `xfer::safe_rel_path` before use.
    pub path: String,
    pub dir: bool,
    /// Byte count (0 for folders); the file's bytes follow its header.
    pub size: u64,
    /// Last write time, ms since the Unix epoch.
    pub mtime_ms: i64,
}

/// Why a transfer was turned down or failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Refusal {
    /// No user is signed in on the host (nobody to save for).
    NoUser,
    /// Too many transfers at once.
    Busy,
    DiskFull,
    /// A name the receiver will not create.
    BadName,
    /// Too many entries.
    TooMany,
    SaveFailed,
}

/// Messages of a `Push` stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PushMsg {
    /// Sender -> receiver, first.
    Begin { entries: u32, total_bytes: u64 },
    /// Receiver -> sender: go ahead.
    Accept,
    /// Receiver -> sender: not taking it.
    Reject(Refusal),
    /// Sender -> receiver: next entry (a file's bytes follow).
    Entry(EntryHeader),
    /// Sender -> receiver: all entries sent.
    End,
    /// Receiver -> sender: saved under these top-level names.
    Done { saved: Vec<String> },
    /// Receiver -> sender: saving failed. Before `End` nothing was kept; when
    /// giving final names after `End` failed, top-level items moved before the
    /// failure may already be in the destination (they are kept).
    Failed(Refusal),
}

/// Messages of a `Fetch` stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FetchMsg {
    /// Asker -> owner: the entry list of clipboard offer `offer`.
    Manifest { offer: u64 },
    /// Asker -> owner: the bytes of entry `index` of offer `offer`.
    File { offer: u64, index: u32 },
    /// Owner -> asker: the entry list.
    ManifestIs(Vec<EntryHeader>),
    /// Owner -> asker: `size` bytes follow.
    FileIs { size: u64 },
    /// Owner -> asker: the offer is no longer on the clipboard.
    Gone,
}

/// Messages of an `Audio` stream, host -> viewer: one `Format`, then `Pcm`
/// chunks in it (a new `Format` may follow when the host's output changes).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AudioMsg {
    /// Samples per second per channel, and channels (interleaved).
    Format { rate: u32, channels: u16 },
    /// Signed 16-bit little-endian samples, interleaved, whole frames.
    Pcm(Vec<u8>),
}

/// Messages of a `Clip` stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClipMsg {
    Text(String),
    /// Files were copied; fetched on paste with `FetchMsg` naming `offer`.
    Files { offer: u64, count: u32 },
    /// Text the source marked as private (e.g. copied from a password
    /// manager): the receiver keeps it out of clipboard history and the cloud
    /// clipboard.
    PrivateText(String),
    /// A picture, as PNG (only to a peer that announced
    /// [`features::CLIP_IMAGE`]).
    Image(Vec<u8>),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::msg::{decode, encode};
    use serde::{de::DeserializeOwned, Serialize};

    fn rt<T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug>(x: T) {
        assert_eq!(decode::<T>(&encode(&x)).unwrap(), x);
    }

    #[test]
    fn stream_tags_fixed() {
        assert_eq!((StreamKind::Push.tag(), StreamKind::Fetch.tag(), StreamKind::Clip.tag()), (1, 2, 3));
        assert_eq!(StreamKind::from_tag(3), Some(StreamKind::Clip));
        assert_eq!(StreamKind::from_tag(0), None);
        assert_eq!(StreamKind::Fetch.required_feature(), features::CLIP_FILES);
        assert_eq!(StreamKind::Push.required_feature(), features::PUSH);
        assert_eq!(StreamKind::Clip.required_feature(), features::CLIP_TEXT);
        assert_eq!(StreamKind::Audio.tag(), 4);
        assert_eq!(StreamKind::from_tag(4), Some(StreamKind::Audio));
        assert_eq!(StreamKind::Audio.required_feature(), features::AUDIO);
        assert_eq!((features::AUDIO, features::SET_FPS, features::CLIP_IMAGE), (8, 16, 32));
        assert_eq!(
            features::ALL,
            features::PUSH
                | features::CLIP_TEXT
                | features::CLIP_FILES
                | features::AUDIO
                | features::SET_FPS
                | features::CLIP_IMAGE
                | features::TEXT_INPUT
        );
    }

    #[test]
    fn audio_msgs_on_the_wire() {
        assert_eq!(encode(&AudioMsg::Format { rate: 48000, channels: 2 }), [0, 0x80, 0xF7, 0x02, 2]);
        assert_eq!(encode(&AudioMsg::Pcm(vec![1, 2])), [1, 2, 1, 2]);
        assert_eq!(encode(&crate::Control::SetFps { fps: 120 })[..1], [13]);
    }

    #[test]
    fn xfer_msgs_roundtrip() {
        let entry = EntryHeader { path: "사진/a b.jpg".into(), dir: false, size: u64::MAX, mtime_ms: -1 };
        let refusals = [
            Refusal::NoUser,
            Refusal::Busy,
            Refusal::DiskFull,
            Refusal::BadName,
            Refusal::TooMany,
            Refusal::SaveFailed,
        ];
        for r in refusals.clone() {
            rt(r);
        }
        rt(PushMsg::Begin { entries: 3, total_bytes: u64::MAX });
        rt(PushMsg::Accept);
        rt(PushMsg::Reject(Refusal::Busy));
        rt(PushMsg::Entry(entry.clone()));
        rt(PushMsg::End);
        rt(PushMsg::Done { saved: vec!["a (1).txt".into(), "사진".into()] });
        rt(PushMsg::Failed(Refusal::DiskFull));
        rt(FetchMsg::Manifest { offer: 9 });
        rt(FetchMsg::File { offer: u64::MAX, index: 2 });
        rt(FetchMsg::ManifestIs(vec![entry.clone(), EntryHeader { path: "d".into(), dir: true, size: 0, mtime_ms: 0 }]));
        rt(FetchMsg::FileIs { size: 12 });
        rt(FetchMsg::Gone);
        rt(ClipMsg::Text("안녕\r\nhi".into()));
        rt(ClipMsg::Files { offer: 1, count: 4 });
        rt(ClipMsg::PrivateText("pw".into()));
        rt(entry);
    }

    #[test]
    fn wire_numbers_fixed() {
        assert_eq!(encode(&Refusal::SaveFailed), [5]);
        assert_eq!(encode(&PushMsg::Failed(Refusal::NoUser))[0], 6);
        assert_eq!(encode(&FetchMsg::Gone), [4]);
        assert_eq!(encode(&ClipMsg::Files { offer: 0, count: 0 })[0], 1);
        assert_eq!(encode(&ClipMsg::PrivateText(String::new())), [2, 0]);
        assert_eq!(encode(&ClipMsg::Image(vec![7])), [3, 1, 7]);
    }
}
