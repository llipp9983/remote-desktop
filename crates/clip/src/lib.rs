//! The Windows clipboard, for clipboard sync: a thread of its own (`"clip"`)
//! with a message-only window watches the clipboard and puts text on it.
//!
//! Changes made by this process (anything we put there) are not reported, so
//! what came from the peer never goes back to it (no ping-pong). The thread
//! owns a window, so it never switches desktops (`desktop::follow_input_desktop`
//! is for threads without windows); it stays on the desktop it started on.
mod hdrop;
mod image;
mod thread;
mod vfile;

pub use vfile::FileSource;

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use tokio::sync::broadcast;

/// Longest clipboard text read, in UTF-16 units of its memory block: bigger
/// copies are not read at all (equal to `xfer::MAX_TEXT`; UTF-8 is never
/// shorter than this unit count, so nothing sendable is skipped).
pub const MAX_TEXT_UNITS: usize = 1024 * 1024;

/// Largest picture taken or put, in bytes of PNG (equal to `xfer::MAX_IMAGE`).
pub const MAX_IMAGE_BYTES: usize = xfer::MAX_IMAGE;

/// What another program put on the clipboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalClip {
    Text(String),
    /// Files and folders copied in Explorer (`CF_HDROP`), full paths.
    Files(Vec<PathBuf>),
    /// Text the source marked private: the clipboard also had
    /// `ExcludeClipboardContentFromMonitorProcessing` or
    /// `CanIncludeInClipboardHistory` = 0 (password managers do this).
    PrivateText(String),
    /// A picture (a screenshot, an image copied in a browser), as PNG.
    Image(Vec<u8>),
}

#[derive(Debug, thiserror::Error)]
pub enum ClipError {
    #[error("clipboard thread could not start: {0}")]
    Start(String),
}

/// The clipboard thread. Clones share it; it ends when the last clone is
/// dropped.
#[derive(Clone)]
pub struct Clipboard {
    shared: Arc<thread::Shared>,
}

impl Clipboard {
    /// Starts the clipboard thread (`"clip"`): OLE, a message-only window,
    /// a clipboard format listener.
    pub fn start() -> Result<Clipboard, ClipError> {
        Ok(Clipboard {
            shared: Arc::new(thread::Shared::start()?),
        })
    }

    /// Clipboard changes made by other processes, from now on.
    pub fn subscribe(&self) -> broadcast::Receiver<LocalClip> {
        self.shared.events.subscribe()
    }

    /// Puts `s` on the clipboard as Unicode text, with our window as its owner
    /// (so the change is not reported back). Done on the clipboard thread;
    /// returns at once. A failure is logged (see [`set_log`]).
    /// Only the newest text not yet applied is kept: a burst of calls puts
    /// just the last one on the clipboard.
    pub fn set_text(&self, s: String) {
        self.shared.set_text(s, false);
    }

    /// [`set_text`](Self::set_text), with `CanIncludeInClipboardHistory` and
    /// `CanUploadToCloudClipboard` set to 0: the text stays out of Win+V
    /// history and the cloud clipboard.
    pub fn set_private_text(&self, s: String) {
        self.shared.set_text(s, true);
    }

    /// Puts the picture `png` on the clipboard (as `PNG` and `CF_DIB`), like
    /// [`set_text`](Self::set_text): on the clipboard thread, newest put only,
    /// not reported back.
    pub fn set_image(&self, png: Vec<u8>) {
        self.shared.put(thread::Put::Image(png));
    }

    /// Puts the files of `src` on the clipboard as delayed virtual files
    /// (`CFSTR_FILEDESCRIPTORW` + `CFSTR_FILECONTENTS`): nothing is asked of
    /// `src` until a program pastes (Explorer then asks for the list, and for
    /// each file's bytes as it copies). Done on the clipboard thread with
    /// `OleSetClipboard`; returns at once. Like [`set_text`](Self::set_text),
    /// only the newest pending put is applied, and the change is not
    /// reported back. The files leave the clipboard when the clipboard
    /// thread ends (the last [`Clipboard`] is dropped).
    pub fn set_virtual_files(&self, src: Arc<dyn FileSource>) {
        self.shared.put(thread::Put::Files(src));
    }
}

static LOG: OnceLock<fn(&str)> = OnceLock::new();

/// Where the clipboard thread's failures are written (default: stderr). The
/// first call wins.
pub fn set_log(f: fn(&str)) {
    _ = LOG.set(f);
}

fn log(line: &str) {
    match LOG.get() {
        Some(f) => f(line),
        None => eprintln!("{line}"),
    }
}
