//! The host PC's sound, captured and played elsewhere (Windows WASAPI):
//! [`Loopback`] records what the default output device plays, [`Player`]
//! plays it on this PC's default output device.
//!
//! Samples travel as signed 16-bit interleaved stereo at the capture device's
//! rate ([`to_s16_stereo`]); the player lets Windows resample to its device
//! (`AUTOCONVERTPCM`). The player keeps a small queue ([`Jitter`]) that is
//! trimmed when it grows, so the sound never falls behind the picture.
mod capture;
mod jitter;
mod play;
mod wave;

pub use capture::{Chunk, Loopback};
pub use jitter::Jitter;
pub use play::Player;
pub use wave::{to_s16_stereo, SampleFormat};

/// Channels of the samples that travel (stereo).
pub const CHANNELS: u16 = 2;
