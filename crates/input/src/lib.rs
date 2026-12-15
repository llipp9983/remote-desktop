//! Input: coordinate mapping, SendInput injector (plain and input-desktop
//! following), low-level keyboard hook.

pub mod follow;
pub mod hook;
pub mod inject;
pub mod map;

pub use follow::DesktopInjector;
pub use hook::{is_own_injection, should_forward, Decision, Hotkey, KeyState, KeyStats, KeyboardHook, Mods, INJECT_TAG};
pub use inject::Injector;
pub use map::{abs_to_sendinput, view_to_abs, Rect};

#[derive(Debug, thiserror::Error)]
pub enum InputError {
    #[error("SendInput injected {0} of {1} events")]
    SendInput(u32, u32),
    #[error("hook install failed: {0}")]
    Hook(String),
}
