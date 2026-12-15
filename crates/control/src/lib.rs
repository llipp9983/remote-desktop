//! Control pipe between the per-user UI app and the SYSTEM agent that hosts.
//! Only status, commands and approvals flow here; video never does.

pub mod client;
pub mod frame;
pub mod msg;
pub mod route;
pub mod server;

pub use client::{probe, server_trusted, service_installed, ControlClient, PipeProbe};
pub use frame::{read_msg, write_msg};
pub use msg::*;
pub use route::{approval_targets, Approvals, ClientInfo, Resolved};
pub use server::{ControlServer, HostCommand};

/// Windows service that launches the agent; the client trusts only its children.
pub const SERVICE_NAME: &str = "RemoteDesktopHost";
pub const DEFAULT_PIPE: &str = r"\\.\pipe\remote-desktop-control";
pub const PIPE_SDDL: &str = "D:P(A;;GA;;;SY)(A;;GRGW;;;IU)";
pub const PROTOCOL_VERSION: u32 = 1;
pub const MAX_FRAME: usize = 64 * 1024;
pub const APPROVAL_TIMEOUT_MS: u32 = 60_000;

/// `REMOTE_PIPE_NAME` if set (`true` = development override), else the default pipe.
pub fn pipe_name() -> (String, bool) {
    match std::env::var("REMOTE_PIPE_NAME") {
        Ok(n) if !n.is_empty() => (n, true),
        _ => (DEFAULT_PIPE.to_string(), false),
    }
}
