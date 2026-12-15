//! UI side of the control pipe.

use crate::frame::{read_msg, write_msg};
use crate::msg::{ClientMsg, ServerMsg};
use crate::PROTOCOL_VERSION;
use std::ffi::c_void;
use std::io;
use std::os::windows::io::AsRawHandle;
use std::time::Duration;
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use windows::Win32::Foundation::{CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_PIPE_BUSY, HANDLE};
use windows::Win32::Security::{
    CreateWellKnownSid, EqualSid, GetTokenInformation, TokenUser, WinLocalSystemSid, PSID, SECURITY_MAX_SID_SIZE,
    TOKEN_QUERY, TOKEN_USER,
};
use windows::Win32::System::Pipes::GetNamedPipeServerProcessId;
use windows::Win32::System::Threading::{OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION};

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

/// Talk to the server only if it runs as SYSTEM, or the pipe name was overridden for development.
pub fn server_trusted(server_is_system: bool, dev_override: bool) -> bool {
    server_is_system || dev_override
}

pub struct ControlClient {
    out: mpsc::UnboundedSender<ClientMsg>,
    reader: JoinHandle<()>,
    writer: JoinHandle<()>,
}

impl ControlClient {
    /// Connects, checks that the server runs as SYSTEM (unless `dev_override`)
    /// and says `Hello`. The receiver closes when the server goes away.
    pub async fn connect(
        name: &str,
        dev_override: bool,
    ) -> io::Result<(ControlClient, mpsc::UnboundedReceiver<ServerMsg>)> {
        let pipe = open_pipe(name).await?;
        let is_system = server_pid(&pipe).and_then(process_is_system).unwrap_or(false);
        if !server_trusted(is_system, dev_override) {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "control pipe server is not SYSTEM"));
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

/// Opens the pipe, waiting briefly while every instance is busy.
async fn open_pipe(name: &str) -> io::Result<NamedPipeClient> {
    let mut tries = 0;
    loop {
        match ClientOptions::new().open(name) {
            Ok(p) => return Ok(p),
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY.0 as i32) && tries < 100 => {
                tries += 1;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(e) => return Err(e),
        }
    }
}

fn server_pid(pipe: &NamedPipeClient) -> io::Result<u32> {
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

/// Whether the process's token user is LocalSystem.
fn process_is_system(pid: u32) -> io::Result<bool> {
    unsafe {
        let process = Owned(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).map_err(io::Error::other)?);
        let mut token = HANDLE::default();
        OpenProcessToken(process.0, TOKEN_QUERY, &mut token).map_err(io::Error::other)?;
        let token = Owned(token);

        let mut len = 0u32;
        let _ = GetTokenInformation(token.0, TokenUser, None, 0, &mut len);
        if len == 0 {
            return Err(io::Error::other("GetTokenInformation returned no size"));
        }
        // u64 storage keeps TOKEN_USER aligned.
        let mut buf = vec![0u64; (len as usize).div_ceil(8)];
        GetTokenInformation(token.0, TokenUser, Some(buf.as_mut_ptr() as *mut c_void), len, &mut len)
            .map_err(io::Error::other)?;
        let user = &*(buf.as_ptr() as *const TOKEN_USER);

        let mut sys = [0u64; (SECURITY_MAX_SID_SIZE as usize).div_ceil(8)];
        let mut sys_len = SECURITY_MAX_SID_SIZE;
        let sys_sid = PSID(sys.as_mut_ptr() as *mut c_void);
        CreateWellKnownSid(WinLocalSystemSid, None, Some(sys_sid), &mut sys_len).map_err(io::Error::other)?;
        Ok(EqualSid(user.User.Sid, sys_sid).is_ok())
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
}
