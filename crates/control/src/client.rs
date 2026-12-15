//! UI side of the control pipe.
//!
//! Trust model: a standard user cannot read a SYSTEM process's token, so the
//! client trusts a pipe server only if its parent process is the running
//! `RemoteDesktopHost` service (SCM-launched; nobody else can make it a parent).
//! Task 5 must therefore spawn the agent directly from the service process.
//! The check runs before the client writes anything, so a rogue pipe instance learns nothing.

use crate::frame::{read_msg, write_msg};
use crate::msg::{ClientMsg, ServerMsg};
use crate::PROTOCOL_VERSION;
use std::io;
use std::os::windows::io::{AsRawHandle, RawHandle};
use std::time::Duration;
use tokio::net::windows::named_pipe::NamedPipeClient;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use windows::core::HSTRING;
use windows::Win32::Foundation::{
    CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_PIPE_BUSY, GENERIC_READ, HANDLE,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_NONE, FILE_WRITE_ATTRIBUTES,
    FILE_WRITE_DATA, OPEN_EXISTING, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Pipes::GetNamedPipeServerProcessId;
use windows::Win32::System::Services::{
    CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatusEx, SC_HANDLE, SC_MANAGER_CONNECT,
    SC_STATUS_PROCESS_INFO, SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_STATUS_PROCESS,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PipeProbe {
    Present,
    Absent,
}

/// Whether a control server is listening on `name`. A busy pipe still exists.
pub fn probe(name: &str) -> PipeProbe {
    match std::fs::OpenOptions::new().read(true).write(true).open(name) {
        Ok(_) => PipeProbe::Present,
        Err(e) => match e.raw_os_error() {
            Some(c) if c == ERROR_FILE_NOT_FOUND.0 as i32 || c == ERROR_PATH_NOT_FOUND.0 as i32 => {
                PipeProbe::Absent
            }
            // ERROR_PIPE_BUSY, access denied, ...: something is there.
            _ => PipeProbe::Present,
        },
    }
}

/// Talk to the server only if its parent is the host service, or the pipe name
/// was overridden for development.
pub fn server_trusted(server_parent_is_service: bool, dev_override: bool) -> bool {
    server_parent_is_service || dev_override
}

pub struct ControlClient {
    out: mpsc::UnboundedSender<ClientMsg>,
    reader: JoinHandle<()>,
    writer: JoinHandle<()>,
}

impl ControlClient {
    /// Connects, checks that the server is a child of the host service (unless
    /// `dev_override`) and says `Hello`. The receiver closes when the server goes away.
    pub async fn connect(
        name: &str,
        dev_override: bool,
    ) -> io::Result<(ControlClient, mpsc::UnboundedReceiver<ServerMsg>)> {
        let pipe = open_pipe(name).await?;
        let from_service = match (pipe_server_pid(&pipe).ok().and_then(parent_pid), service_pid(crate::SERVICE_NAME)) {
            (Some(parent), Some(service)) => parent == service,
            _ => false,
        };
        if !server_trusted(from_service, dev_override) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "control pipe server was not started by the host service",
            ));
        }
        let (mut rd, mut wr) = tokio::io::split(pipe);
        write_msg(&mut wr, &ClientMsg::Hello { version: PROTOCOL_VERSION }).await?;

        let (in_tx, in_rx) = mpsc::unbounded_channel();
        let reader = tokio::spawn(async move {
            while let Ok(Some(m)) = read_msg::<_, ServerMsg>(&mut rd).await {
                if in_tx.send(m).is_err() {
                    break;
                }
            }
        });
        let (out, mut out_rx) = mpsc::unbounded_channel::<ClientMsg>();
        let writer = tokio::spawn(async move {
            while let Some(m) = out_rx.recv().await {
                if write_msg(&mut wr, &m).await.is_err() {
                    break;
                }
            }
        });
        Ok((ControlClient { out, reader, writer }, in_rx))
    }

    pub fn send(&self, m: ClientMsg) {
        let _ = self.out.send(m);
    }
}

impl Drop for ControlClient {
    /// Closes the pipe: both halves live in these tasks.
    fn drop(&mut self) {
        self.reader.abort();
        self.writer.abort();
    }
}

/// What a client asks for when it opens the pipe: read, write data, write
/// attributes; never GENERIC_WRITE, whose FILE_APPEND_DATA (= create a pipe
/// instance) [`crate::PIPE_SDDL`] does not grant to interactive users.
pub const PIPE_CLIENT_ACCESS: u32 = GENERIC_READ.0 | PIPE_CLIENT_ACCESS_SPECIFIC;
/// The specific (non-generic) rights in [`PIPE_CLIENT_ACCESS`].
pub const PIPE_CLIENT_ACCESS_SPECIFIC: u32 = FILE_WRITE_DATA.0 | FILE_WRITE_ATTRIBUTES.0;

/// Opens one client end of the pipe with [`PIPE_CLIENT_ACCESS`] (overlapped,
/// identification-level impersonation only, like tokio's `ClientOptions`).
/// Needs a tokio runtime. `ERROR_PIPE_BUSY` while every instance is in use.
pub fn open_client(name: &str) -> io::Result<NamedPipeClient> {
    let h = unsafe {
        CreateFileW(
            &HSTRING::from(name),
            PIPE_CLIENT_ACCESS,
            FILE_SHARE_NONE,
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(FILE_FLAG_OVERLAPPED.0 | SECURITY_SQOS_PRESENT.0 | SECURITY_IDENTIFICATION.0),
            None,
        )
    }
    .map_err(win32_io)?;
    // SAFETY: a fresh handle owned by nobody else; ownership moves to the
    // client (which closes it, also when registering with the runtime fails).
    unsafe { NamedPipeClient::from_raw_handle(h.0 as RawHandle) }
}

/// A Win32 error as an `io::Error` with its OS code (so `kind()` works).
fn win32_io(e: windows::core::Error) -> io::Error {
    let hr = e.code().0 as u32;
    if hr & 0xFFFF_0000 == 0x8007_0000 {
        io::Error::from_raw_os_error((hr & 0xFFFF) as i32)
    } else {
        io::Error::other(e)
    }
}

/// Opens the pipe, waiting briefly while every instance is busy.
async fn open_pipe(name: &str) -> io::Result<NamedPipeClient> {
    let mut tries = 0;
    loop {
        match open_client(name) {
            Ok(p) => return Ok(p),
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY.0 as i32) && tries < 100 => {
                tries += 1;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(e) => return Err(e),
        }
    }
}

/// Process id of the server end of a connected pipe client.
pub fn pipe_server_pid(pipe: &NamedPipeClient) -> io::Result<u32> {
    let mut pid = 0;
    let h = HANDLE(pipe.as_raw_handle());
    unsafe { GetNamedPipeServerProcessId(h, &mut pid) }.map_err(io::Error::other)?;
    Ok(pid)
}

struct Owned(HANDLE);

impl Drop for Owned {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Parent of `pid` from a process snapshot (works unelevated).
///
/// A standard user cannot open a SYSTEM process's token, so "who is the pipe
/// server" is answered by process ids: the user helper trusts its pipe only if
/// [`pipe_server_pid`] is its own parent (the agent that created it).
pub fn parent_pid(pid: u32) -> Option<u32> {
    unsafe {
        let snap = Owned(CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).ok()?);
        let mut e = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        Process32FirstW(snap.0, &mut e).ok()?;
        loop {
            if e.th32ProcessID == pid {
                return Some(e.th32ParentProcessID);
            }
            Process32NextW(snap.0, &mut e).ok()?;
        }
    }
}

struct Sc(SC_HANDLE);

impl Drop for Sc {
    fn drop(&mut self) {
        let _ = unsafe { CloseServiceHandle(self.0) };
    }
}

/// Whether the service `name` is installed (running or not). Works unelevated.
pub fn service_installed(name: &str) -> bool {
    unsafe {
        let Ok(scm) = OpenSCManagerW(None, None, SC_MANAGER_CONNECT) else {
            return false;
        };
        let scm = Sc(scm);
        OpenServiceW(scm.0, &HSTRING::from(name), SERVICE_QUERY_STATUS).map(Sc).is_ok()
    }
}

/// Whether the service `name` is running (its process is up). Works unelevated.
pub fn service_running(name: &str) -> bool {
    service_pid(name).is_some()
}

/// Process id of the service `name` while it is running.
fn service_pid(name: &str) -> Option<u32> {
    unsafe {
        let scm = Sc(OpenSCManagerW(None, None, SC_MANAGER_CONNECT).ok()?);
        let svc = Sc(OpenServiceW(scm.0, &HSTRING::from(name), SERVICE_QUERY_STATUS).ok()?);
        let mut buf = [0u8; std::mem::size_of::<SERVICE_STATUS_PROCESS>()];
        let mut needed = 0u32;
        QueryServiceStatusEx(svc.0, SC_STATUS_PROCESS_INFO, Some(&mut buf), &mut needed).ok()?;
        let st = std::ptr::read_unaligned(buf.as_ptr() as *const SERVICE_STATUS_PROCESS);
        (st.dwCurrentState == SERVICE_RUNNING && st.dwProcessId != 0).then_some(st.dwProcessId)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_trust_rule() {
        assert!(server_trusted(true, false));
        assert!(server_trusted(false, true));
        assert!(!server_trusted(false, false));
    }

    #[test]
    fn parent_pid_of_spawned_child_is_us() {
        let mut child = std::process::Command::new("cmd")
            .args(["/c", "ping -n 3 127.0.0.1 >nul"])
            .spawn()
            .unwrap();
        let parent = parent_pid(child.id());
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(parent, Some(std::process::id()));
    }

    #[test]
    fn installed_service_is_seen_unelevated() {
        assert!(service_installed("Schedule"));
        assert!(!service_installed("RemoteDesktopHost-does-not-exist"));
    }

    #[test]
    fn running_service_is_seen_unelevated() {
        assert!(service_running("Schedule"));
        assert!(!service_running("RemoteDesktopHost-does-not-exist"));
    }

    #[test]
    fn service_pid_of_running_service() {
        assert!(matches!(service_pid("Schedule"), Some(p) if p != 0));
        assert_eq!(service_pid("RemoteDesktopHost-does-not-exist"), None);
    }
}
