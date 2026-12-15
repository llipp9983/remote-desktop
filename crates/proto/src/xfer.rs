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
    /// Everything this build knows.
    pub const ALL: u32 = PUSH | CLIP_TEXT | CLIP_FILES;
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
}

impl StreamKind {
    pub fn from_tag(tag: u8) -> Option<StreamKind> {
        match tag {
            1 => Some(StreamKind::Push),
            2 => Some(StreamKind::Fetch),
            3 => Some(StreamKind::Clip),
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
        assert_eq!(features::ALL, features::PUSH | features::CLIP_TEXT | features::CLIP_FILES);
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
    }
}
