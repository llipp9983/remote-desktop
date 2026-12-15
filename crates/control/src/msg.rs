//! Messages on the control pipe. App (client) <-> agent (server).

use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ClientMsg {
    Hello { version: u32 },
    RegenerateCode,
    RemoveTrusted { device_id: Uuid },
    Disconnect { session: u64 },
    Answer { approval: u64, allow: bool },
    /// Host setting: a new device that knows the code connects without asking.
    SetAutoAcceptCode { on: bool },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ServerMsg {
    Status(HostStatus),
    Approval(ApprovalPrompt),
    ApprovalClosed { approval: u64 },
    VersionMismatch { server: u32 },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostStatus {
    /// Display form `XXXX-XXXX-XXXX`.
    pub code: String,
    pub trusted: Vec<TrustedView>,
    pub sessions: Vec<SessionView>,
    pub net: NetState,
    pub sas: bool,
    /// New devices connect by code alone (no approval prompt).
    pub auto_accept_code: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrustedView {
    pub device_id: Uuid,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionView {
    pub id: u64,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum NetState {
    Starting,
    Ready,
    Offline(String),
}

/// Remaining time in ms rather than a deadline: processes cannot share an `Instant`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApprovalPrompt {
    pub approval: u64,
    pub name: String,
    pub peer_id: Uuid,
    pub replaces: bool,
    pub timeout_ms: u32,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::{de::DeserializeOwned, Serialize};
    use uuid::Uuid;

    fn rt<T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug>(x: T) {
        let bytes = postcard::to_allocvec(&x).unwrap();
        assert_eq!(postcard::from_bytes::<T>(&bytes).unwrap(), x);
    }

    #[test]
    fn client_and_server_msgs_roundtrip() {
        let id = Uuid::new_v4();
        rt(ClientMsg::Hello { version: crate::PROTOCOL_VERSION });
        rt(ClientMsg::RegenerateCode);
        rt(ClientMsg::RemoveTrusted { device_id: id });
        rt(ClientMsg::Disconnect { session: 9 });
        rt(ClientMsg::Answer { approval: 3, allow: true });
        rt(ClientMsg::SetAutoAcceptCode { on: false });
        for net in [NetState::Starting, NetState::Ready, NetState::Offline("브로커 없음".into())] {
            rt(net.clone());
            rt(ServerMsg::Status(HostStatus {
                code: "ABCD-EFGH-JKLM".into(),
                trusted: vec![TrustedView { device_id: id, name: "노트북".into() }],
                sessions: vec![SessionView { id: 4, name: "데스크톱".into() }],
                net,
                sas: true,
                auto_accept_code: false,
            }));
        }
        rt(ServerMsg::Approval(ApprovalPrompt {
            approval: 5,
            name: "노트북".into(),
            peer_id: id,
            replaces: true,
            timeout_ms: 60_000,
        }));
        rt(ServerMsg::ApprovalClosed { approval: 5 });
        rt(ServerMsg::VersionMismatch { server: crate::PROTOCOL_VERSION });
    }
}
