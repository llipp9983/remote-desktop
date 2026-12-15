//! `remote.exe --user-helper <pipe>`: the service mode's user-side process.
//! Started by the agent (SYSTEM) with the signed-in user's token, once per
//! host session; saves pushed files to that user's Desktop (and, from Task 7,
//! owns the clipboard). Talks only to a pipe whose server is its parent
//! process (the agent that started it), and exits when the agent's `Main`
//! connection goes away.
pub mod relay;
pub mod wire;

use crate::log;
use crate::userside::{desktop_dir, UserSide};
use proto::StreamKind;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use windows::Win32::Foundation::ERROR_PIPE_BUSY;
use wire::{HelperHello, ToHelper, MAX_MAIN};
use xfer::{read_msg, write_msg, Duplex};

/// Opening the pipe while every instance is busy: tries, and the pause between.
const BUSY_TRIES: u32 = 100;
const BUSY_PAUSE: Duration = Duration::from_millis(20);

/// When the agent goes away: how long running receives get to cancel and
/// delete their staging folders (the agent kills the helper after 3 s).
const FINISH_WAIT: Duration = Duration::from_millis(1500);

/// Runs the helper until the agent goes away. Returns the exit code.
/// `sweep`: first delete stale staging folders on the Desktop (the agent asks
/// for it only when no other helper of it runs).
pub fn run(pipe: &str, sweep: bool) -> i32 {
    if let Some(base) = std::env::var_os("LOCALAPPDATA") {
        crate::logfile::init(&std::path::PathBuf::from(base).join("Remote"), "helper.log");
    }
    log!("helper: started (pid {})", std::process::id());
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .thread_name("helper")
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            log!("helper: tokio runtime: {e}");
            return 1;
        }
    };
    let code = rt.block_on(helper_main(pipe, sweep));
    rt.shutdown_timeout(Duration::from_millis(500));
    log!("helper: exit {code}");
    code
}

async fn helper_main(pipe: &str, sweep: bool) -> i32 {
    let Some(agent) = control::client::parent_pid(std::process::id()) else {
        log!("helper: parent process unknown; exiting");
        return 1;
    };
    let mut main = match connect(pipe, agent, &HelperHello::Main).await {
        Ok(d) => d,
        Err(e) => {
            log!("helper: cannot use {pipe}: {e}");
            return 1;
        }
    };
    let dest = match desktop_dir() {
        Ok(d) => d,
        Err(e) => {
            log!("helper: no Desktop folder ({e}); exiting");
            return 1;
        }
    };
    log!("helper: connected; saving to {}", dest.display());
    if sweep {
        for gone in xfer::sweep_stale(&dest) {
            log!("helper: removed stale {}", gone.display());
        }
    }
    let side = UserSide::new(dest);
    loop {
        match read_msg::<ToHelper>(&mut main.recv, MAX_MAIN).await {
            Ok(Some(ToHelper::Connect { token, kind })) => {
                let (pipe, side) = (pipe.to_string(), side.clone());
                tokio::spawn(async move {
                    let d = match connect(&pipe, agent, &HelperHello::Stream { token }).await {
                        Ok(d) => d,
                        Err(e) => return log!("helper: stream {token}: {e}"),
                    };
                    match StreamKind::from_tag(kind) {
                        Some(StreamKind::Push) => side.on_push(d),
                        // Fetch: Task 9. Dropping the connection ends the stream.
                        other => log!("helper: stream kind {other:?} not handled; closed"),
                    }
                });
            }
            // Task 7 brings the clipboard.
            Ok(Some(ToHelper::Clip(_))) => {}
            Ok(None) => {
                log!("helper: the agent closed the pipe");
                break;
            }
            Err(e) => {
                log!("helper: pipe: {e}");
                break;
            }
        }
    }
    // Receives still running are cancelled and delete their staging folders
    // before the process ends (the runtime would otherwise drop them midway).
    if !side.finish(FINISH_WAIT).await {
        log!("helper: receives did not finish in time");
    }
    0
}

/// Opens one connection to the agent's pipe, makes sure its server is
/// `agent` (our parent) before sending anything, and says `hello`.
async fn connect(pipe: &str, agent: u32, hello: &HelperHello) -> io::Result<Duplex> {
    let mut tries = 0;
    let client = loop {
        match control::open_client(pipe) {
            Ok(c) => break c,
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY.0 as i32) && tries < BUSY_TRIES => {
                tries += 1;
                tokio::time::sleep(BUSY_PAUSE).await;
            }
            Err(e) => return Err(e),
        }
    };
    let server = control::client::pipe_server_pid(&client)?;
    if server != agent {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("pipe server (pid {server}) is not the agent that started us (pid {agent})"),
        ));
    }
    let mut d = pipe_duplex(client);
    write_msg(&mut d.send, hello).await?;
    Ok(d)
}

/// A pipe connection as a transfer [`Duplex`]. The other end closing reads as
/// a clean end (named pipes report `ERROR_BROKEN_PIPE` instead of EOF); the
/// transfer protocols tell a cut-short stream from a finished one.
pub(crate) fn pipe_duplex<P: AsyncRead + AsyncWrite + Send + 'static>(pipe: P) -> Duplex {
    let (r, w) = tokio::io::split(pipe);
    Duplex {
        send: Box::new(w),
        recv: Box::new(EofOnBrokenPipe(r)),
    }
}

struct EofOnBrokenPipe<R>(R);

impl<R: AsyncRead + Unpin> AsyncRead for EofOnBrokenPipe<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match Pin::new(&mut self.0).poll_read(cx, buf) {
            Poll::Ready(Err(e)) if e.kind() == io::ErrorKind::BrokenPipe => Poll::Ready(Ok(())),
            other => other,
        }
    }
}
