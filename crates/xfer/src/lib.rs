//! File transfer, independent of the transport: name safety, unique naming,
//! the staging folder received files are written into, the local tree walk a
//! push is planned from, and the push protocol itself. Transfer code only sees
//! [`BoxRead`] / [`BoxWrite`]; [`quic::duplex_of`] adapts a QUIC stream.

mod fetch;
mod progress;
mod push;
pub mod quic;
mod safe;
mod staging;
mod unique;
mod walk;
pub mod wire;

pub use fetch::{fetch_file, fetch_manifest, serve_fetch, with_idle_timeout, Offer};
pub use progress::{fmt_bytes, Progress, SpeedMeter};
pub use push::{plan_push, receive_push, refuse_push, send_push, PushError, PushPlan};
pub use safe::{safe_rel_path, NameError};
pub use staging::{is_staging_name, sweep_stale, FinishError, Staging};
pub use tokio_util::sync::CancellationToken;
pub use unique::{move_no_replace, unique_name};
pub use walk::{walk, LocalEntry};
pub use wire::{read_msg, write_msg, MAX_MANIFEST, MAX_IMAGE, MAX_MSG, MAX_TEXT};

use tokio::io::{AsyncRead, AsyncWrite};

/// The reading half of a transfer stream (any transport).
pub type BoxRead = Box<dyn AsyncRead + Send + Unpin>;
/// The writing half of a transfer stream. Dropped without `shutdown`, the
/// transfer counts as cancelled (see [`quic::duplex_of`]).
pub type BoxWrite = Box<dyn AsyncWrite + Send + Unpin>;

/// Both halves of one transfer stream.
pub struct Duplex {
    pub send: BoxWrite,
    pub recv: BoxRead,
}

/// Limits applied to what a peer may send (and to what we walk locally).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Limits {
    /// Most entries (files and folders) in one transfer.
    pub max_entries: u32,
    /// Most path components in one entry's path.
    pub max_depth: usize,
    /// Most characters in one entry's whole relative path.
    pub max_path_chars: usize,
    /// Free space that must remain on the destination drive after saving.
    pub reserve_bytes: u64,
    /// Tests only: pretend the destination drive has this much free space.
    #[doc(hidden)]
    pub free_bytes_override: Option<u64>,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_entries: 100_000,
            max_depth: 64,
            max_path_chars: 1024,
            reserve_bytes: 64 * 1024 * 1024,
            free_bytes_override: None,
        }
    }
}
