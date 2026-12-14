//! Input: coordinate mapping, SendInput injector, low-level keyboard hook.

pub mod hook;
pub mod inject;
pub mod map;

pub use hook::{should_forward, Decision, KeyState, KeyboardHook, Mods};
pub use inject::Injector;
pub use map::{abs_to_sendinput, view_to_abs, Rect};

#[derive(Debug, thiserror::Error)]
pub enum InputError {
    #[error("SendInput injected {0} of {1} events")]
    SendInput(u32, u32),
    #[error("hook install failed: {0}")]
    Hook(String),
}
