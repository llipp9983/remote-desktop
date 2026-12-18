//! Messages on the agent <-> user helper pipe. Every pipe connection is opened
//! by the helper and starts with a [`HelperHello`]; framing is `xfer::wire`
//! (u32 LE length + postcard), whose explicit size limit fits clipboard text
//! (`control::frame` caps frames at 64 KiB, below [`xfer::MAX_TEXT`]). All enums
//! are encoded by variant index: new variants go at the end only.
use proto::ClipMsg;
use serde::{Deserialize, Serialize};

/// Most bytes in a [`HelperHello`].
pub const MAX_HELLO: usize = 1024;
/// Most bytes in a [`ToHelper`] / [`FromHelper`] (a clipboard message plus framing).
pub const MAX_MAIN: usize = crate::clipsync::MAX_CLIP_MSG + 1024;

/// First message of every pipe connection, helper -> agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HelperHello {
    /// The helper's one message connection ([`ToHelper`] / [`FromHelper`]).
    Main,
    /// Answer to `ToHelper::Connect { token }`: from here on the bytes of the
    /// viewer's side stream (after its tag byte), both ways.
    Stream { token: u64 },
    /// The helper wants a side stream of `kind` (a `StreamKind` tag) towards
    /// the viewer: bytes after the tag, both ways.
    Open { kind: u8 },
}

/// Agent -> helper, on the `Main` connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToHelper {
    /// A clipboard message from the viewer.
    Clip(ClipMsg),
    /// The viewer opened a side stream of `kind`: open a new connection and say
    /// `HelperHello::Stream { token }`.
    Connect { token: u64, kind: u8 },
    /// The viewer's `Features` bits (sent once known, again if they change):
    /// clipboard files are offered to the viewer only with `CLIP_FILES`.
    PeerFeatures(u32),
}

/// Helper -> agent, on the `Main` connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FromHelper {
    /// A clipboard message for the viewer.
    Clip(ClipMsg),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_numbers_fixed() {
        assert_eq!(proto::encode(&HelperHello::Main), [0]);
        assert_eq!(proto::encode(&HelperHello::Stream { token: 7 }), [1, 7]);
        assert_eq!(proto::encode(&HelperHello::Open { kind: 3 }), [2, 3]);
        assert_eq!(
            proto::encode(&ToHelper::Connect { token: 1, kind: 1 }),
            [1, 1, 1]
        );
        assert_eq!(
            proto::encode(&ToHelper::Clip(ClipMsg::Text("a".into())))[..2],
            [0, 0]
        );
        assert_eq!(
            proto::encode(&FromHelper::Clip(ClipMsg::Files { offer: 2, count: 3 })),
            [0, 1, 2, 3]
        );
        assert_eq!(proto::encode(&ToHelper::PeerFeatures(7)), [2, 7]);
        let back: ToHelper = proto::decode(&[1, 9, 2]).unwrap();
        assert_eq!(back, ToHelper::Connect { token: 9, kind: 2 });
    }
}
