//! Control pipe between the per-user UI app and the SYSTEM agent that hosts.
//! Only status, commands and approvals flow here; video never does.

pub mod client;
pub mod frame;
pub mod msg;
pub mod route;
pub mod server;

pub use client::{open_client, probe, server_trusted, service_installed, service_running, ControlClient, PipeProbe};
pub use frame::{read_msg, write_msg};
pub use msg::*;
pub use route::{approval_targets, Approvals, ClientInfo, Resolved};
pub use server::{ControlServer, HostCommand};

/// Windows service that launches the agent; the client trusts only its children.
pub const SERVICE_NAME: &str = "RemoteDesktopHost";
pub const DEFAULT_PIPE: &str = r"\\.\pipe\remote-desktop-control";
/// SYSTEM and the pipe's owner (the creator: the SYSTEM agent in real use; it
/// needs FILE_CREATE_PIPE_INSTANCE for each further instance): everything.
/// Interactive users: read, write data and attributes
/// (`0x0012018B` = FILE_GENERIC_READ | FILE_WRITE_DATA | FILE_WRITE_ATTRIBUTES),
/// but not FILE_APPEND_DATA, which on a pipe is FILE_CREATE_PIPE_INSTANCE: they
/// cannot add (squat) instances of the agent's pipe. Clients must open with
/// [`client::PIPE_CLIENT_ACCESS`], not GENERIC_WRITE.
pub const PIPE_SDDL: &str = "D:P(A;;GA;;;SY)(A;;GA;;;OW)(A;;0x0012018b;;;IU)";
/// 2: `HostStatus::auto_accept_code`, `ClientMsg::SetAutoAcceptCode`.
pub const PROTOCOL_VERSION: u32 = 2;
pub const MAX_FRAME: usize = 64 * 1024;
pub const APPROVAL_TIMEOUT_MS: u32 = 60_000;

/// `REMOTE_PIPE_NAME` if set (`true` = development override), else the default pipe.
pub fn pipe_name() -> (String, bool) {
    match std::env::var("REMOTE_PIPE_NAME") {
        Ok(n) if !n.is_empty() => (n, true),
        _ => (DEFAULT_PIPE.to_string(), false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interactive_users_may_not_create_pipe_instances() {
        let ace = PIPE_SDDL.split('(').find(|a| a.ends_with(";;;IU)")).expect("IU ace");
        let mask = ace.split(';').nth(2).unwrap();
        let mask = u32::from_str_radix(mask.trim_start_matches("0x"), 16).expect("explicit mask");
        const FILE_APPEND_DATA: u32 = 0x4; // = FILE_CREATE_PIPE_INSTANCE on a pipe
        assert_eq!(mask & FILE_APPEND_DATA, 0);
        assert_eq!(mask & client::PIPE_CLIENT_ACCESS_SPECIFIC, client::PIPE_CLIENT_ACCESS_SPECIFIC);
        assert!(PIPE_SDDL.starts_with("D:P(A;;GA;;;SY)"));
    }
}
