//! Starting and stopping `remote.exe --agent` in a session: the service's own
//! LocalSystem token, duplicated and moved to the target session.
//!
//! TRUST MODEL: the UI trusts the control pipe only if the pipe server's PARENT
//! process is the running `RemoteDesktopHost` service (control::client). So the
//! service process itself must call `CreateProcessAsUserW` for the agent: no
//! launcher in between (no cmd.exe, no helper exe), or every UI would refuse it.
use std::time::Duration;
use windows::core::{HSTRING, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, DuplicateHandle, DUPLICATE_SAME_ACCESS, HANDLE, WAIT_OBJECT_0,
};
use windows::Win32::Security::{
    DuplicateTokenEx, SecurityIdentification, SetTokenInformation, TokenPrimary, TokenSessionId,
    SECURITY_ATTRIBUTES, TOKEN_ADJUST_DEFAULT, TOKEN_ADJUST_SESSIONID, TOKEN_ASSIGN_PRIMARY,
    TOKEN_DUPLICATE, TOKEN_QUERY,
};
use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows::Win32::System::Threading::{
    CreateEventW, CreateProcessAsUserW, DeleteProcThreadAttributeList, GetCurrentProcess,
    GetExitCodeProcess, InitializeProcThreadAttributeList, OpenProcessToken, SetEvent,
    TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject, CREATE_NO_WINDOW,
    CREATE_UNICODE_ENVIRONMENT, EXTENDED_STARTUPINFO_PRESENT, INFINITE,
    LPPROC_THREAD_ATTRIBUTE_LIST, PROCESS_INFORMATION, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
    STARTUPINFOEXW,
};

/// Exit code given to an agent that ignored the stop event.
const KILLED_EXIT_CODE: u32 = 1;
/// Wait for the process to go away after `TerminateProcess`.
const AFTER_KILL: Duration = Duration::from_secs(1);

/// A running agent. Dropping it closes both handles (the process keeps running).
pub struct Agent {
    pub process: HANDLE,
    pub stop_event: HANDLE,
    pub session: u32,
}

impl Drop for Agent {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.process);
            let _ = CloseHandle(self.stop_event);
        }
    }
}

/// Closes the handle when dropped (every early return of [`start_agent`]).
struct Owned(HANDLE);

impl Drop for Owned {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

impl Owned {
    fn release(mut self) -> HANDLE {
        std::mem::take(&mut self.0)
    }
}

/// `CreateEnvironmentBlock` result, destroyed when dropped.
struct EnvBlock(*mut core::ffi::c_void);

impl Drop for EnvBlock {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyEnvironmentBlock(self.0);
        }
    }
}

/// Initialized `PROC_THREAD_ATTRIBUTE_LIST` (backing buffer included), deleted when
/// dropped.
struct AttrList {
    buf: Vec<usize>,
}

impl AttrList {
    fn new(count: u32) -> windows::core::Result<AttrList> {
        let mut size = 0usize;
        // The size query "fails" with ERROR_INSUFFICIENT_BUFFER by design.
        let _ = unsafe { InitializeProcThreadAttributeList(None, count, None, &mut size) };
        let mut buf = vec![0usize; size.div_ceil(std::mem::size_of::<usize>())];
        unsafe {
            InitializeProcThreadAttributeList(
                Some(LPPROC_THREAD_ATTRIBUTE_LIST(buf.as_mut_ptr().cast())),
                count,
                None,
                &mut size,
            )?;
        }
        Ok(AttrList { buf })
    }

    fn ptr(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        LPPROC_THREAD_ATTRIBUTE_LIST(self.buf.as_mut_ptr().cast())
    }
}

impl Drop for AttrList {
    fn drop(&mut self) {
        unsafe { DeleteProcThreadAttributeList(self.ptr()) }
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// Starts `"<this exe>" --agent --stop-handle <n>` in `session` as LocalSystem on
/// `winsta0\default`. `<n>` is an unnamed manual-reset event, inherited by the
/// agent only (`PROC_THREAD_ATTRIBUTE_HANDLE_LIST`): no other inheritable handle
/// of the service leaks into it.
pub fn start_agent(session: u32) -> windows::core::Result<Agent> {
    let exe = std::env::current_exe().map_err(windows::core::Error::from)?;
    unsafe {
        let mut own = HANDLE::default();
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_DUPLICATE
                | TOKEN_QUERY
                | TOKEN_ASSIGN_PRIMARY
                | TOKEN_ADJUST_SESSIONID
                | TOKEN_ADJUST_DEFAULT,
            &mut own,
        )?;
        let own = Owned(own);
        let mut token = HANDLE::default();
        DuplicateTokenEx(
            own.0,
            TOKEN_DUPLICATE
                | TOKEN_QUERY
                | TOKEN_ASSIGN_PRIMARY
                | TOKEN_ADJUST_SESSIONID
                | TOKEN_ADJUST_DEFAULT,
            None,
            SecurityIdentification,
            TokenPrimary,
            &mut token,
        )?;
        let token = Owned(token);
        drop(own);
        // Needs SeTcbPrivilege: LocalSystem has it enabled.
        SetTokenInformation(
            token.0,
            TokenSessionId,
            (&session as *const u32).cast(),
            std::mem::size_of::<u32>() as u32,
        )?;

        let inherit = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: std::ptr::null_mut(),
            bInheritHandle: true.into(),
        };
        let event = Owned(CreateEventW(Some(&inherit), true, false, None)?);

        let mut env = std::ptr::null_mut();
        CreateEnvironmentBlock(&mut env, Some(token.0), false)?;
        let env = EnvBlock(env);

        let mut attrs = AttrList::new(1)?;
        let inherited = [event.0];
        UpdateProcThreadAttribute(
            attrs.ptr(),
            0,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
            Some(inherited.as_ptr().cast()),
            std::mem::size_of_val(&inherited),
            None,
            None,
        )?;

        let app = HSTRING::from(exe.as_os_str());
        let mut cmd = wide(&format!(
            "\"{}\" --agent --stop-handle {}",
            exe.display(),
            event.0 .0 as isize
        ));
        let mut desktop = wide("winsta0\\default");
        let mut si = STARTUPINFOEXW::default();
        si.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
        si.StartupInfo.lpDesktop = PWSTR(desktop.as_mut_ptr());
        si.lpAttributeList = attrs.ptr();
        let mut pi = PROCESS_INFORMATION::default();
        // The service process is the agent's parent: see the module doc (trust model).
        CreateProcessAsUserW(
            Some(token.0),
            &app,
            Some(PWSTR(cmd.as_mut_ptr())),
            None,
            None,
            true,
            CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT | EXTENDED_STARTUPINFO_PRESENT,
            Some(env.0),
            None,
            &si.StartupInfo,
            &mut pi,
        )?;
        let _ = CloseHandle(pi.hThread);
        Ok(Agent {
            process: pi.hProcess,
            stop_event: event.release(),
            session,
        })
    }
}

/// Signals the stop event, waits up to `grace` for the agent to exit, then
/// terminates it. Returns the exit code (if it could be read); the handles are
/// closed.
pub fn stop_agent(a: Agent, grace: Duration) -> Option<u32> {
    unsafe {
        let _ = SetEvent(a.stop_event);
        if WaitForSingleObject(a.process, millis(grace)) != WAIT_OBJECT_0 {
            let _ = TerminateProcess(a.process, KILLED_EXIT_CODE);
            let _ = WaitForSingleObject(a.process, millis(AFTER_KILL));
        }
        exit_code(a.process)
    }
}

/// Runs `on_exit(exit code)` on a new thread once the agent process ends. The
/// thread waits on its own duplicate of the process handle, so the [`Agent`] may
/// be stopped and dropped meanwhile.
pub fn on_exit(
    a: &Agent,
    on_exit: impl FnOnce(Option<u32>) + Send + 'static,
) -> std::io::Result<()> {
    let mut dup = HANDLE::default();
    unsafe {
        DuplicateHandle(
            GetCurrentProcess(),
            a.process,
            GetCurrentProcess(),
            &mut dup,
            0,
            false,
            DUPLICATE_SAME_ACCESS,
        )
        .map_err(std::io::Error::other)?;
    }
    let dup = Owned(dup);
    // HANDLE is not Send: carry the raw value.
    let raw = dup.release().0 as isize;
    let spawned = std::thread::Builder::new()
        .name("agent-wait".into())
        .spawn(move || {
            let h = Owned(HANDLE(raw as *mut _));
            let code = unsafe {
                WaitForSingleObject(h.0, INFINITE);
                exit_code(h.0)
            };
            drop(h);
            on_exit(code);
        });
    if let Err(e) = spawned {
        // The closure (and with it the handle value) was dropped unrun.
        unsafe {
            let _ = CloseHandle(HANDLE(raw as *mut _));
        }
        return Err(e);
    }
    Ok(())
}

unsafe fn exit_code(process: HANDLE) -> Option<u32> {
    let mut code = 0u32;
    unsafe { GetExitCodeProcess(process, &mut code) }
        .ok()
        .map(|_| code)
}

fn millis(d: Duration) -> u32 {
    u32::try_from(d.as_millis()).unwrap_or(u32::MAX - 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::io::AsRawHandle;
    use std::sync::mpsc;

    /// An ordinary child that ignores the stop event, wrapped as an [`Agent`].
    fn stubborn_agent() -> (Agent, std::process::Child) {
        let child = std::process::Command::new("ping")
            .args(["-n", "30", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let mut process = HANDLE::default();
        unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                HANDLE(child.as_raw_handle()),
                GetCurrentProcess(),
                &mut process,
                0,
                false,
                DUPLICATE_SAME_ACCESS,
            )
            .unwrap();
        }
        let stop_event = unsafe { CreateEventW(None, true, false, None).unwrap() };
        (
            Agent {
                process,
                stop_event,
                session: 1,
            },
            child,
        )
    }

    #[test]
    fn stubborn_agent_is_terminated_after_grace_and_watcher_fires() {
        let (agent, mut child) = stubborn_agent();
        let (tx, rx) = mpsc::channel();
        on_exit(&agent, move |code| tx.send(code).unwrap()).unwrap();
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
        let started = std::time::Instant::now();
        assert_eq!(
            stop_agent(agent, Duration::from_millis(200)),
            Some(KILLED_EXIT_CODE)
        );
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            Some(KILLED_EXIT_CODE)
        );
        let _ = child.wait();
    }

    #[test]
    fn unprivileged_start_fails_cleanly() {
        // Tests never run as LocalSystem: without SeTcbPrivilege, setting the
        // token's session fails, and every handle opened so far is closed.
        assert!(start_agent(1).is_err());
    }
}
