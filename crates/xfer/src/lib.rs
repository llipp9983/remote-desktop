//! File transfer, independent of the transport: name safety, unique naming,
//! the staging folder received files are written into, and the local tree
//! walk a push is planned from.

mod safe;
mod staging;
mod unique;
mod walk;

pub use safe::{safe_rel_path, NameError};
pub use staging::{FinishError, Staging};
pub use unique::{move_no_replace, unique_name};
pub use walk::{walk, LocalEntry};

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
