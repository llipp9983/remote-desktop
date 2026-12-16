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
    TOKEN_DUPLICATE, TOKEN_IMPERSONATE, TOKEN_QUERY,
};
use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows::Win32::System::JobObjects::{
    CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows::Win32::System::Threading::{
    CreateEventW, CreateProcessAsUserW, CreateProcessW, DeleteProcThreadAttributeList,
    GetCurrentProcess, GetExitCodeProcess, InitializeProcThreadAttributeList, OpenProcessToken,
    SetEvent, TerminateProcess, UpdateProcThreadAttribute, WaitForMultipleObjects, WaitForSingleObject, CREATE_NO_WINDOW,
    CREATE_UNICODE_ENVIRONMENT, EXTENDED_STARTUPINFO_PRESENT, INFINITE,
    LPPROC_THREAD_ATTRIBUTE_LIST, PROCESS_INFORMATION, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
    PROC_THREAD_ATTRIBUTE_JOB_LIST, STARTUPINFOEXW,
};

/// Exit code given to an agent that ignored the stop event.
const KILLED_EXIT_CODE: u32 = 1;
/// Wait for the process to go away after `TerminateProcess`.
const AFTER_KILL: Duration = Duration::from_secs(1);

/// A running agent. Dropping it closes both handles (the process keeps running).
pub struct Agent {
    pub process: HANDLE,
    pub stop_event: HANDLE,
    /// Auto-reset event the agent sets to ask for Ctrl+Alt+Del: `SendSAS` works
    /// from the service, not from a LocalSystem process in a user session.
    pub sas_event: HANDLE,
    pub session: u32,
    /// This agent's own job (dropped last, after the handles above): Windows
    /// keeps every process of a job in one session, so a job shared across
    /// agents would refuse the agent of the next session (access denied).
    _job: Job,
}

impl Drop for Agent {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.process);
            let _ = CloseHandle(self.stop_event);
            let _ = CloseHandle(self.sas_event);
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

/// A job object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` (not inheritable).
/// Each agent gets a new one ([`start_agent`]): all processes of a job must be
/// in one session, and the next agent may run in another (sign-out makes a new
/// sign-in session). The service holds the only handle (in [`Agent`]), so when
/// the service process dies for any reason (crash, `taskkill /F`,
/// failure-recovery restart) the system closes it and kills the agent: no
/// orphan keeps holding the pipe while every UI refuses it (its parent would be
/// a dead service). A normal stop never closes the job before [`stop_agent`]
/// has returned.
pub struct Job(HANDLE);

// SAFETY: a job object handle is a kernel handle, usable from any thread; it
// is only closed in `Drop`.
unsafe impl Send for Job {}
unsafe impl Sync for Job {}

impl Job {
    pub fn new() -> windows::core::Result<Job> {
        unsafe {
            let job = Job(CreateJobObjectW(None, None)?);
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            SetInformationJobObject(
                job.0,
                JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )?;
            Ok(job)
        }
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// One process start: [`start_agent`] (with the session token) and the tests
/// (without one) share this path.
struct Launch<'a> {
    /// `None`: `CreateProcessW` with the caller's own token.
    token: Option<HANDLE>,
    exe: &'a std::path::Path,
    /// Appended to the quoted exe path.
    args: &'a str,
    /// The only handles the child inherits (`PROC_THREAD_ATTRIBUTE_HANDLE_LIST`).
    inherit: &'a [HANDLE],
    env: Option<*const core::ffi::c_void>,
    desktop: Option<&'a str>,
    /// Joined at creation (`PROC_THREAD_ATTRIBUTE_JOB_LIST`), so the child never
    /// runs outside it.
    job: &'a Job,
}

/// Creates the process; returns its handle (the thread handle is closed).
fn launch(l: &Launch) -> windows::core::Result<HANDLE> {
    unsafe {
        let mut attrs = AttrList::new(if l.inherit.is_empty() { 1 } else { 2 })?;
        let jobs = [l.job.0];
        UpdateProcThreadAttribute(
            attrs.ptr(),
            0,
            PROC_THREAD_ATTRIBUTE_JOB_LIST as usize,
            Some(jobs.as_ptr().cast()),
            std::mem::size_of_val(&jobs),
            None,
            None,
        )?;
        if !l.inherit.is_empty() {
            UpdateProcThreadAttribute(
                attrs.ptr(),
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                Some(l.inherit.as_ptr().cast()),
                std::mem::size_of_val(l.inherit),
                None,
                None,
            )?;
        }
        let app = HSTRING::from(l.exe.as_os_str());
        let mut cmd = wide(&format!("\"{}\" {}", l.exe.display(), l.args));
        let mut desktop = l.desktop.map(wide);
        let mut si = STARTUPINFOEXW::default();
        si.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
        if let Some(d) = desktop.as_mut() {
            si.StartupInfo.lpDesktop = PWSTR(d.as_mut_ptr());
        }
        si.lpAttributeList = attrs.ptr();
        let mut flags = CREATE_NO_WINDOW | EXTENDED_STARTUPINFO_PRESENT;
        if l.env.is_some() {
            flags |= CREATE_UNICODE_ENVIRONMENT;
        }
        let inherit = !l.inherit.is_empty();
        let mut pi = PROCESS_INFORMATION::default();
        match l.token {
            // The service process is the agent's parent: see the module doc (trust model).
            Some(token) => CreateProcessAsUserW(
                Some(token),
                &app,
                Some(PWSTR(cmd.as_mut_ptr())),
                None,
                None,
                inherit,
                flags,
                l.env,
                None,
                &si.StartupInfo,
                &mut pi,
            )?,
            None => CreateProcessW(
                &app,
                Some(PWSTR(cmd.as_mut_ptr())),
                None,
                None,
                inherit,
                flags,
                l.env,
                None,
                &si.StartupInfo,
                &mut pi,
            )?,
        }
        let _ = CloseHandle(pi.hThread);
        Ok(pi.hProcess)
    }
}

/// Starts `"<this exe>" --agent --stop-handle <n> --sas-handle <m>` in `session` as LocalSystem on
/// `winsta0\default`, inside a new job of its own. `<n>` is an unnamed manual-reset event (stop),
/// `<m>` an auto-reset one (Ctrl+Alt+Del, see [`on_sas`]); both inherited by the agent only (`PROC_THREAD_ATTRIBUTE_HANDLE_LIST`): no other
/// inheritable handle of the service leaks into it.
pub fn start_agent(session: u32) -> windows::core::Result<Agent> {
    let exe = std::env::current_exe().map_err(windows::core::Error::from)?;
    let job = Job::new()?;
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
        // Auto-reset: one Ctrl+Alt+Del request per set (see `on_sas`).
        let sas = Owned(CreateEventW(Some(&inherit), false, false, None)?);

        let mut env = std::ptr::null_mut();
        CreateEnvironmentBlock(&mut env, Some(token.0), false)?;
        let env = EnvBlock(env);

        let args = format!(
            "--agent --stop-handle {} --sas-handle {}",
            event.0 .0 as isize, sas.0 .0 as isize
        );
        let process = launch(&Launch {
            token: Some(token.0),
            exe: &exe,
            args: &args,
            inherit: &[event.0, sas.0],
            env: Some(env.0),
            desktop: Some("winsta0\\default"),
            job: &job,
        })?;
        Ok(Agent {
            process,
            stop_event: event.release(),
            sas_event: sas.release(),
            session,
            _job: job,
        })
    }
}

/// Why the user helper could not be started.
#[derive(Debug)]
pub enum HelperSpawnError {
    /// Nobody is signed in on the session (`WTSQueryUserToken`: `ERROR_NO_TOKEN`,
    /// or no console session at all).
    NoUser,
    Failed(windows::core::Error),
}

impl std::fmt::Display for HelperSpawnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HelperSpawnError::NoUser => f.write_str("no signed-in user"),
            HelperSpawnError::Failed(e) => write!(f, "{e}"),
        }
    }
}

/// The primary token of the user signed in on a session.
pub struct UserToken(Owned);

// SAFETY: a token handle is a kernel handle, usable from any thread; it is only
// closed in `Drop` (of `Owned`).
unsafe impl Send for UserToken {}
unsafe impl Sync for UserToken {}

impl UserToken {
    /// The user's SID as a string (`S-1-5-21-...`).
    pub fn sid(&self) -> windows::core::Result<String> {
        token_sid(self.0 .0)
    }
}

/// `WTSQueryUserToken(session)` (needs SeTcbPrivilege: LocalSystem), then a
/// primary duplicate of it. `ERROR_NO_TOKEN` = nobody signed in = `NoUser`.
pub fn query_user_token(session: u32) -> Result<UserToken, HelperSpawnError> {
    use windows::Win32::Foundation::ERROR_NO_TOKEN;
    use windows::Win32::System::RemoteDesktop::WTSQueryUserToken;
    unsafe {
        let mut raw = HANDLE::default();
        if let Err(e) = WTSQueryUserToken(session, &mut raw) {
            return Err(if e.code() == ERROR_NO_TOKEN.to_hresult() {
                HelperSpawnError::NoUser
            } else {
                HelperSpawnError::Failed(e)
            });
        }
        let raw = Owned(raw);
        let mut token = HANDLE::default();
        DuplicateTokenEx(
            raw.0,
            // CreateProcessAsUserW: query, duplicate, assign primary;
            // CreateEnvironmentBlock: query, duplicate, impersonate.
            TOKEN_DUPLICATE | TOKEN_QUERY | TOKEN_ASSIGN_PRIMARY | TOKEN_IMPERSONATE,
            None,
            SecurityIdentification,
            TokenPrimary,
            &mut token,
        )
        .map_err(HelperSpawnError::Failed)?;
        Ok(UserToken(Owned(token)))
    }
}

/// The SID of this process's own user, as a string.
pub fn own_sid() -> windows::core::Result<String> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)?;
        let token = Owned(token);
        token_sid(token.0)
    }
}

/// `TokenUser` of `token` as a string SID.
fn token_sid(token: HANDLE) -> windows::core::Result<String> {
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows::Win32::Security::{GetTokenInformation, TokenUser, TOKEN_USER};
    unsafe {
        // TOKEN_USER plus the SID it points into; u64 storage for alignment.
        let mut buf = [0u64; 32];
        let mut len = 0u32;
        GetTokenInformation(
            token,
            TokenUser,
            Some(buf.as_mut_ptr().cast()),
            std::mem::size_of_val(&buf) as u32,
            &mut len,
        )?;
        let user = &*(buf.as_ptr() as *const TOKEN_USER);
        let mut text = PWSTR::null();
        ConvertSidToStringSidW(user.User.Sid, &mut text)?;
        let s = text.to_string();
        let _ = LocalFree(Some(HLOCAL(text.0.cast())));
        s.map_err(|_| windows::core::Error::from(windows::Win32::Foundation::E_UNEXPECTED))
    }
}

/// Starts `"<this exe>" --user-helper <pipe>` as `user` (with the user's own
/// environment block) on `winsta0\default`, inside `job`; inherits no handle.
/// This process is the helper's parent: the helper trusts the pipe only if its
/// server is its parent.
pub fn start_user_helper(
    user: &UserToken,
    pipe: &str,
    sweep: bool,
    job: &Job,
) -> Result<HANDLE, HelperSpawnError> {
    let exe = std::env::current_exe().map_err(|e| HelperSpawnError::Failed(e.into()))?;
    unsafe {
        let mut env = std::ptr::null_mut();
        CreateEnvironmentBlock(&mut env, Some(user.0 .0), false)
            .map_err(HelperSpawnError::Failed)?;
        let env = EnvBlock(env);
        launch(&Launch {
            token: Some(user.0 .0),
            exe: &exe,
            args: &helper_args(pipe, sweep),
            inherit: &[],
            env: Some(env.0),
            desktop: Some("winsta0\\default"),
            job,
        })
        .map_err(HelperSpawnError::Failed)
    }
}

/// Development only (`REMOTE_HELPER_SELF=1`): the helper with this process's
/// own token and environment (an unelevated agent has no `WTSQueryUserToken`).
#[cfg(debug_assertions)]
pub fn start_self_helper(pipe: &str, sweep: bool, job: &Job) -> windows::core::Result<HANDLE> {
    let exe = std::env::current_exe().map_err(windows::core::Error::from)?;
    launch(&Launch {
        token: None,
        exe: &exe,
        args: &helper_args(pipe, sweep),
        inherit: &[],
        env: None,
        desktop: None,
        job,
    })
}

/// Tests only: the helper from `exe` (the built `remote.exe`) with this
/// process's environment plus `extra`, and this process's token.
#[cfg(test)]
pub fn start_exe_helper(
    exe: &std::path::Path,
    extra: &[(&str, &std::path::Path)],
    pipe: &str,
    sweep: bool,
    job: &Job,
) -> windows::core::Result<HANDLE> {
    let mut vars: Vec<(String, String)> = std::env::vars_os()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.to_string_lossy().into_owned(),
            )
        })
        .filter(|(k, _)| !extra.iter().any(|(e, _)| e.eq_ignore_ascii_case(k)))
        .collect();
    vars.extend(
        extra
            .iter()
            .map(|(k, v)| (k.to_string(), v.display().to_string())),
    );
    vars.sort_by_key(|(k, _)| k.to_uppercase());
    let mut block: Vec<u16> = Vec::new();
    for (k, v) in vars {
        block.extend(format!("{k}={v}").encode_utf16());
        block.push(0);
    }
    block.push(0);
    launch(&Launch {
        token: None,
        exe,
        args: &helper_args(pipe, sweep),
        inherit: &[],
        env: Some(block.as_ptr().cast()),
        desktop: None,
        job,
    })
}

/// `--user-helper "<pipe>"`, plus `--sweep` (delete stale staging folders on
/// the Desktop first) when no other helper of this agent runs.
fn helper_args(pipe: &str, sweep: bool) -> String {
    let sweep = if sweep { " --sweep" } else { "" };
    format!("--user-helper \"{pipe}\"{sweep}")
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
/// Calls `on_sas` each time the agent sets its Ctrl+Alt+Del event, on a
/// thread of its own, until the agent exits.
pub fn on_sas(a: &Agent, on_sas: impl Fn() + Send + 'static) -> std::io::Result<()> {
    let dup = |h: HANDLE| -> std::io::Result<isize> {
        let mut d = HANDLE::default();
        unsafe {
            DuplicateHandle(GetCurrentProcess(), h, GetCurrentProcess(), &mut d, 0, false, DUPLICATE_SAME_ACCESS)
                .map_err(std::io::Error::other)?;
        }
        Ok(d.0 as isize)
    };
    let event = dup(a.sas_event)?;
    let process = match dup(a.process) {
        Ok(p) => p,
        Err(e) => {
            unsafe {
                let _ = CloseHandle(HANDLE(event as *mut _));
            }
            return Err(e);
        }
    };
    let spawned = std::thread::Builder::new().name("agent-sas".into()).spawn(move || {
        let (event, process) = (Owned(HANDLE(event as *mut _)), Owned(HANDLE(process as *mut _)));
        loop {
            let r = unsafe { WaitForMultipleObjects(&[event.0, process.0], false, INFINITE) };
            if r != WAIT_OBJECT_0 {
                break; // the agent exited (or the wait failed)
            }
            on_sas();
        }
    });
    if let Err(e) = spawned {
        unsafe {
            let _ = CloseHandle(HANDLE(event as *mut _));
            let _ = CloseHandle(HANDLE(process as *mut _));
        }
        return Err(e);
    }
    Ok(())
}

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
                sas_event: unsafe { CreateEventW(None, false, false, None).unwrap() },
                session: 1,
                _job: Job::new().unwrap(),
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

    /// `PING.EXE -n 30 127.0.0.1` started by [`launch`] into `job` (no token, no
    /// inherited handles): the same attribute-list path as the agent.
    fn ping_in(job: &Job) -> HANDLE {
        let sys = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        let exe = std::path::PathBuf::from(sys).join(r"System32\PING.EXE");
        launch(&Launch {
            token: None,
            exe: &exe,
            args: "-n 30 127.0.0.1",
            inherit: &[],
            env: None,
            desktop: None,
            job,
        })
        .unwrap()
    }

    #[test]
    fn closing_the_job_kills_its_processes() {
        let job = Job::new().unwrap();
        let process = Owned(ping_in(&job));
        assert_ne!(
            unsafe { WaitForSingleObject(process.0, 300) },
            WAIT_OBJECT_0,
            "ping ended on its own"
        );
        drop(job); // what the system does when the service process dies
        assert_eq!(
            unsafe { WaitForSingleObject(process.0, 2000) },
            WAIT_OBJECT_0
        );
    }

    #[test]
    fn each_sas_request_reaches_the_service_until_the_agent_exits() {
        let job = Job::new().unwrap();
        let process = ping_in(&job);
        let agent = Agent {
            process,
            stop_event: unsafe { CreateEventW(None, true, false, None).unwrap() },
            sas_event: unsafe { CreateEventW(None, false, false, None).unwrap() },
            session: 1,
            _job: job,
        };
        let (tx, rx) = std::sync::mpsc::channel();
        on_sas(&agent, move || tx.send(()).unwrap()).unwrap();
        for _ in 0..2 {
            unsafe { SetEvent(agent.sas_event).unwrap() };
            rx.recv_timeout(Duration::from_secs(5)).expect("request seen");
        }
        stop_agent(agent, Duration::from_millis(100));
        // The watcher ends with the agent (its sender is dropped).
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(5)),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
        ));
    }

    #[test]
    fn a_held_job_does_not_kill_during_the_grace() {
        let job = Job::new().unwrap();
        let process = ping_in(&job);
        let stop_event = unsafe { CreateEventW(None, true, false, None).unwrap() };
        let agent = Agent {
            process,
            stop_event,
            sas_event: unsafe { CreateEventW(None, false, false, None).unwrap() },
            session: 1,
            _job: job,
        };
        let started = std::time::Instant::now();
        // Ping ignores the event: it lives through the whole grace, then is killed.
        assert_eq!(
            stop_agent(agent, Duration::from_millis(500)),
            Some(KILLED_EXIT_CODE)
        );
        assert!(started.elapsed() >= Duration::from_millis(500));
    }

    /// Each agent owns its job (Windows keeps a job's processes in one session,
    /// so the next session's agent needs a new one): dropping the agent closes
    /// that job and ends the process, and another agent's job is untouched.
    #[test]
    fn each_agent_has_its_own_job_and_dropping_it_ends_the_process() {
        let agent_of = |job: Job| Agent {
            process: ping_in(&job),
            stop_event: unsafe { CreateEventW(None, true, false, None).unwrap() },
            sas_event: unsafe { CreateEventW(None, false, false, None).unwrap() },
            session: 1,
            _job: job,
        };
        let watch = |a: &Agent| {
            let mut d = HANDLE::default();
            unsafe {
                DuplicateHandle(GetCurrentProcess(), a.process, GetCurrentProcess(), &mut d, 0, false, DUPLICATE_SAME_ACCESS)
                    .unwrap();
            }
            Owned(d)
        };
        let first = agent_of(Job::new().unwrap());
        let second = agent_of(Job::new().unwrap());
        let (p1, p2) = (watch(&first), watch(&second));
        drop(first);
        assert_eq!(unsafe { WaitForSingleObject(p1.0, 5000) }, WAIT_OBJECT_0, "dropped agent ends");
        assert_ne!(unsafe { WaitForSingleObject(p2.0, 300) }, WAIT_OBJECT_0, "the other agent lives on");
        drop(second);
        assert_eq!(unsafe { WaitForSingleObject(p2.0, 5000) }, WAIT_OBJECT_0);
    }

    #[test]
    fn unprivileged_user_token_query_fails_not_as_no_user() {
        // Without SeTcbPrivilege WTSQueryUserToken is refused: an error, but not
        // "nobody signed in" (that would hide the real cause).
        assert!(matches!(
            query_user_token(1),
            Err(HelperSpawnError::Failed(_))
        ));
    }

    #[test]
    fn own_sid_is_a_user_sid() {
        let sid = own_sid().unwrap();
        assert!(sid.starts_with("S-1-5-"), "{sid}");
    }

    #[test]
    fn helper_args_quote_the_pipe() {
        assert_eq!(
            helper_args(r"\\.\pipe\remote-helper-1", false),
            r#"--user-helper "\\.\pipe\remote-helper-1""#
        );
        assert_eq!(
            helper_args(r"\\.\pipe\remote-helper-1", true),
            r#"--user-helper "\\.\pipe\remote-helper-1" --sweep"#
        );
    }

    #[test]
    fn unprivileged_start_fails_cleanly() {
        // Tests never run as LocalSystem: without SeTcbPrivilege, setting the
        // token's session fails, and every handle opened so far is closed.
        assert!(start_agent(1).is_err());
    }
}
