//! Ctrl+Alt+Del (secure attention sequence) for the agent.
//!
//! `SendSAS` (sas.dll) only works from a process running as LocalSystem (or a
//! service), and only when the `SoftwareSASGeneration` policy allows it (the
//! installer sets it). It returns nothing, so success can only be checked by eye.
//!
//! Called from the agent (LocalSystem, but in the user's session) it did
//! nothing: under the service the agent instead sets the service's request
//! event ([`set_request_event`]) and the service calls `SendSAS` itself.
use windows::core::{s, w, BOOL};
use windows::Win32::Foundation::{CloseHandle, FreeLibrary, HANDLE};
use windows::Win32::Security::{
    CreateWellKnownSid, EqualSid, GetTokenInformation, TokenUser, WinLocalSystemSid, PSID,
    TOKEN_QUERY, TOKEN_USER,
};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

/// The service's Ctrl+Alt+Del request event (`--sas-handle`), if any.
static REQUEST_EVENT: std::sync::OnceLock<isize> = std::sync::OnceLock::new();

/// Under the service: Ctrl+Alt+Del is asked of the service through `handle`.
pub fn set_request_event(handle: isize) {
    let _ = REQUEST_EVENT.set(handle);
}

/// Ctrl+Alt+Del on this PC: through the service when the agent runs under it,
/// else `SendSAS` here. `Ok` says what was done, for the log.
pub fn request_sas() -> Result<&'static str, String> {
    match REQUEST_EVENT.get() {
        Some(&h) => unsafe {
            windows::Win32::System::Threading::SetEvent(HANDLE(h as *mut _))
                .map(|_| "asked the service")
                .map_err(|e| format!("signal the service: {e}"))
        },
        None => send_sas().map(|_| "sent"),
    }
}

/// Large enough for any SID (SECURITY_MAX_SID_SIZE = 68).
const MAX_SID: usize = 68;

/// The process token's user is LocalSystem (`WinLocalSystemSid`).
pub fn is_local_system() -> bool {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        // TOKEN_USER plus the SID it points into; u64 storage for alignment.
        let mut buf = [0u64; 32];
        let mut len = 0u32;
        let got = GetTokenInformation(
            token,
            TokenUser,
            Some(buf.as_mut_ptr().cast()),
            std::mem::size_of_val(&buf) as u32,
            &mut len,
        );
        let _ = CloseHandle(token);
        if got.is_err() {
            return false;
        }
        let user = &*(buf.as_ptr() as *const TOKEN_USER);
        let mut sys = [0u8; MAX_SID];
        let mut size = MAX_SID as u32;
        if CreateWellKnownSid(
            WinLocalSystemSid,
            None,
            Some(PSID(sys.as_mut_ptr().cast())),
            &mut size,
        )
        .is_err()
        {
            return false;
        }
        EqualSid(user.User.Sid, PSID(sys.as_mut_ptr().cast())).is_ok()
    }
}

/// Calls `SendSAS(FALSE)` from sas.dll, loaded on demand and only from
/// System32 (it is not a KnownDLL; this runs as SYSTEM).
pub fn send_sas() -> Result<(), String> {
    type SendSas = unsafe extern "system" fn(BOOL);
    unsafe {
        let lib = LoadLibraryExW(w!("sas.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)
            .map_err(|e| format!("sas.dll: {e}"))?;
        let r = match GetProcAddress(lib, s!("SendSAS")) {
            Some(f) => {
                let f: SendSas = std::mem::transmute(f);
                f(BOOL(0));
                Ok(())
            }
            None => Err("SendSAS not found in sas.dll".to_string()),
        };
        let _ = FreeLibrary(lib);
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dev_shell_is_not_system() {
        assert!(!is_local_system());
    }
}
