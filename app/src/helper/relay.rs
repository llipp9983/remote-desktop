//! The agent's side of the user helper (service mode): starts
//! `remote.exe --user-helper` as the signed-in user once per host session,
//! serves it a private pipe, and relays side streams between the viewer's QUIC
//! connection and that pipe.
//!
//! The pipe is locked to the helper: a fresh random name, a DACL granting only
//! SYSTEM and the helper's user ([`helper_sddl`]), `FILE_FLAG_FIRST_PIPE_INSTANCE`
//! (created before the helper starts, so nobody squats the name), remote
//! clients rejected, and every connection whose client process is not the
//! helper we started is closed before anything is read from or written to it.
//! The helper in turn talks only to a pipe whose server is its parent (us).
use super::wire::{FromHelper, HelperHello, ToHelper, MAX_HELLO, MAX_MAIN};
use crate::log;
use crate::service::spawn::{self, HelperSpawnError, Job};
use proto::{ClipMsg, FetchMsg, Refusal, StreamKind};
use session::{StreamHandler, Streams};
use std::collections::HashMap;
use std::ffi::c_void;
use std::io;
use std::os::windows::io::AsRawHandle;
use std::sync::atomic::{AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use tokio::runtime::Handle;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinSet;
use windows::core::HSTRING;
use windows::Win32::Foundation::{CloseHandle, LocalFree, HANDLE, HLOCAL, WAIT_OBJECT_0};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::System::Pipes::GetNamedPipeClientProcessId;
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::Win32::System::Threading::{GetCurrentProcessId, GetProcessId, WaitForSingleObject};
use xfer::{read_msg, write_msg, CancellationToken, Duplex};

/// Pause before the helper is started again (not running, died, nobody signed in).
pub const HELPER_RETRY: Duration = Duration::from_secs(5);
/// How long a side stream waits for the helper's `Stream { token }` connection.
pub const PAIR_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a new pipe connection may take to say its `HelperHello`.
pub const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
/// How often the agent looks whether the helper process is still running.
const EXIT_POLL: Duration = Duration::from_millis(200);
/// Pause after a failed pipe `connect` / instance creation.
const PIPE_RETRY: Duration = Duration::from_millis(200);
/// How long a side stream waits for a helper that is starting, restarting or
/// not connected yet (the user is signed in) before it is refused.
const HELPER_CONNECT_WAIT: Duration = Duration::from_secs(3);
/// When the session ends: how long the helper gets to cancel its receives,
/// delete their staging folders and exit after its pipe closed, before its job
/// is closed (killing it).
const HELPER_EXIT_WAIT: Duration = Duration::from_secs(3);
/// How much longer the viewer's `Features` are waited for when they were not
/// settled within `PEER_FEATURES_WAIT`.
const LATE_FEATURES_WAIT: Duration = Duration::from_secs(30);
/// Messages queued towards the helper / the viewer's clip stream; beyond that,
/// clipboard messages are dropped (a stream's `Connect` waits).
const QUEUE: usize = 16;

/// `Relay::state`: nobody signed in (or no helper wanted): refuse at once.
const NO_USER: u8 = 0;
/// A helper process runs (it may not have connected yet).
const RUNNING: u8 = 1;
/// The user is signed in; the helper is being started (again).
const EXPECTED: u8 = 2;

/// Helper processes running in this agent. Only a helper started while no
/// other runs may sweep stale staging folders (another one's receive could
/// be writing into one).
static LIVE_HELPERS: AtomicUsize = AtomicUsize::new(0);

/// Counts one live helper until dropped.
struct LiveHelper;

impl LiveHelper {
    /// Registers a helper; `true` if no other helper is running.
    fn new() -> (LiveHelper, bool) {
        let alone = LIVE_HELPERS.fetch_add(1, Ordering::SeqCst) == 0;
        (LiveHelper, alone)
    }
}

impl Drop for LiveHelper {
    fn drop(&mut self) {
        LIVE_HELPERS.fetch_sub(1, Ordering::SeqCst);
    }
}
/// Copy buffer of a relayed stream.
const PUMP_BUF: usize = 64 * 1024;

/// The helper pipe's DACL: SYSTEM (the agent, which also creates further
/// instances) everything; the helper's user read, write data and attributes
/// (`0x0012018b`, what `control::open_client` asks for) but not
/// FILE_APPEND_DATA = FILE_CREATE_PIPE_INSTANCE (no squatting instances);
/// nobody else.
pub fn helper_sddl(sid: &str) -> String {
    format!("D:P(A;;GA;;;SY)(A;;0x0012018b;;;{sid})")
}

/// Development and tests: the agent runs as `sid` itself and must create the
/// further instances, so that user gets everything.
#[cfg(any(debug_assertions, test))]
fn self_sddl(sid: &str) -> String {
    format!("D:P(A;;GA;;;SY)(A;;GA;;;{sid})")
}

/// Clears a `(id, writer)` slot when dropped, unless someone else took it over.
struct ClearOnDrop<'a, T> {
    slot: &'a Mutex<Option<(u64, T)>>,
    id: u64,
}

impl<T> Drop for ClearOnDrop<'_, T> {
    fn drop(&mut self) {
        let mut g = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        if g.as_ref().map(|(id, _)| *id) == Some(self.id) {
            *g = None;
        }
    }
}

/// The pipe-independent part: pairs side streams with helper connections and
/// relays clipboard messages. Helper connections arrive here only after the
/// pipe layer checked that the client is the helper process.
#[derive(Default)]
struct Relay {
    /// The session's side streams (from `on_session`).
    streams: Mutex<Option<Streams>>,
    /// The helper's `Main` connection: (connection id, writer).
    main: Mutex<Option<(u64, mpsc::Sender<ToHelper>)>>,
    /// Side streams waiting for the helper's `Stream { token }` connection.
    pending: Mutex<HashMap<u64, oneshot::Sender<Duplex>>>,
    /// The viewer's `Clip` stream: (stream id, writer).
    clip: Mutex<Option<(u64, mpsc::Sender<ClipMsg>)>>,
    /// Tokens and connection ids.
    next: AtomicU64,
    /// Clipboard messages dropped because there was no helper / no clip stream.
    dropped_clips: AtomicU64,
    /// [`NO_USER`], [`RUNNING`] or [`EXPECTED`].
    state: AtomicU8,
    /// The viewer's `Features` bits once settled (passed on to the helper:
    /// a `Clip` stream alone does not mean the viewer takes clipboard files).
    peer_bits: watch::Sender<Option<u32>>,
}

impl Relay {
    fn next_id(&self) -> u64 {
        self.next.fetch_add(1, Ordering::Relaxed) + 1
    }

    #[cfg(test)]
    fn has_helper(&self) -> bool {
        self.main.lock().unwrap().is_some()
    }

    fn main_writer(&self) -> Option<mpsc::Sender<ToHelper>> {
        self.main.lock().unwrap().as_ref().map(|(_, tx)| tx.clone())
    }

    fn set_state(&self, state: u8) {
        self.state.store(state, Ordering::SeqCst);
    }

    /// Why a stream is turned down right now: nobody signed in, or (signed
    /// in, helper not there) saving failed.
    fn refusal(&self) -> Refusal {
        match self.state.load(Ordering::SeqCst) {
            NO_USER => Refusal::NoUser,
            _ => Refusal::SaveFailed,
        }
    }

    /// The helper's `Main` writer; while the user is signed in but the helper
    /// has not connected (yet / again), waits for it up to [`HELPER_CONNECT_WAIT`].
    async fn wait_main(&self) -> Option<mpsc::Sender<ToHelper>> {
        let started = tokio::time::Instant::now();
        loop {
            if let Some(main) = self.main_writer() {
                return Some(main);
            }
            if self.state.load(Ordering::SeqCst) == NO_USER
                || started.elapsed() >= HELPER_CONNECT_WAIT
            {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// A `Push` / `Fetch` stream from the viewer: handed to the helper on a
    /// connection of its own, or refused without one ([`Relay::refusal`]).
    async fn relay_stream(self: Arc<Self>, kind: StreamKind, quic: Duplex) {
        let Some(main) = self.wait_main().await else {
            return refuse(kind, quic, self.refusal()).await;
        };
        let token = self.next_id();
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(token, tx);
        let connect = ToHelper::Connect {
            token,
            kind: kind.tag(),
        };
        let sent = tokio::time::timeout(PAIR_TIMEOUT, main.send(connect)).await;
        if !matches!(sent, Ok(Ok(()))) {
            self.pending.lock().unwrap().remove(&token);
            return refuse(kind, quic, self.refusal()).await;
        }
        let paired = tokio::time::timeout(PAIR_TIMEOUT, rx).await;
        self.pending.lock().unwrap().remove(&token);
        match paired {
            Ok(Ok(pipe)) => pump(quic, pipe).await,
            // Dropping the QUIC side without a clean end resets it.
            _ => log!("host: the user helper did not take the {kind:?} stream; reset"),
        }
    }

    /// The viewer's `Clip` stream: each message goes to the helper (dropped
    /// without one); the helper's messages come back on it.
    async fn relay_clip(self: Arc<Self>, quic: Duplex) {
        let id = self.next_id();
        let (tx, mut rx) = mpsc::channel::<ClipMsg>(QUEUE);
        *self.clip.lock().unwrap() = Some((id, tx));
        let _clear = ClearOnDrop {
            slot: &self.clip,
            id,
        };
        let Duplex { mut send, mut recv } = quic;
        let writer = async {
            while let Some(m) = rx.recv().await {
                if write_msg(&mut send, &m).await.is_err() {
                    break;
                }
            }
        };
        let reader = async {
            loop {
                match read_msg::<ClipMsg>(&mut recv, crate::clipsync::MAX_CLIP_MSG).await {
                    Ok(Some(m)) => match self.main_writer() {
                        Some(main) if main.try_send(ToHelper::Clip(m)).is_ok() => {}
                        _ => {
                            self.dropped_clips.fetch_add(1, Ordering::Relaxed);
                        }
                    },
                    Ok(None) => break,
                    Err(e) => {
                        log!("host: clipboard stream: {e}");
                        break;
                    }
                }
            }
        };
        tokio::select! {
            _ = writer => {}
            _ = reader => {}
        }
    }

    fn clip_to_viewer(&self, m: ClipMsg) {
        let tx = self.clip.lock().unwrap().as_ref().map(|(_, tx)| tx.clone());
        if !matches!(tx, Some(tx) if tx.try_send(m).is_ok()) {
            self.dropped_clips.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// A new connection from the helper process (already checked to be it).
    async fn on_helper_conn(self: Arc<Self>, mut conn: Duplex) {
        let hello = tokio::time::timeout(
            HELLO_TIMEOUT,
            read_msg::<HelperHello>(&mut conn.recv, MAX_HELLO),
        )
        .await;
        let hello = match hello {
            Ok(Ok(Some(h))) => h,
            Ok(Ok(None)) => return,
            Ok(Err(e)) => return log!("host: helper pipe: bad hello ({e}); closed"),
            Err(_) => return log!("host: helper pipe: no hello in time; closed"),
        };
        match hello {
            HelperHello::Main => self.serve_main(conn).await,
            HelperHello::Stream { token } => {
                let waiting = self.pending.lock().unwrap().remove(&token);
                match waiting {
                    // A receiver that just timed out drops the connection.
                    Some(tx) => _ = tx.send(conn),
                    None => log!("host: helper pipe: unknown token {token}; closed"),
                }
            }
            HelperHello::Open { kind } => self.serve_open(kind, conn).await,
        }
    }

    async fn serve_main(&self, conn: Duplex) {
        let id = self.next_id();
        let (tx, mut rx) = mpsc::channel::<ToHelper>(QUEUE);
        *self.main.lock().unwrap() = Some((id, tx));
        let _clear = ClearOnDrop {
            slot: &self.main,
            id,
        };
        log!("host: user helper connected");
        let Duplex { mut send, mut recv } = conn;
        let mut bits = self.peer_bits.subscribe();
        bits.mark_changed();
        let writer = async {
            loop {
                let m = tokio::select! {
                    m = rx.recv() => match m {
                        Some(m) => m,
                        None => break,
                    },
                    // The sender lives in `self`: never closed here.
                    _ = bits.changed() => match *bits.borrow_and_update() {
                        Some(b) => ToHelper::PeerFeatures(b),
                        None => continue,
                    },
                };
                if write_msg(&mut send, &m).await.is_err() {
                    break;
                }
            }
        };
        let reader = async {
            loop {
                match read_msg::<FromHelper>(&mut recv, MAX_MAIN).await {
                    Ok(Some(FromHelper::Clip(m))) => self.clip_to_viewer(m),
                    Ok(None) => break,
                    Err(e) => {
                        log!("host: helper pipe: {e}");
                        break;
                    }
                }
            }
        };
        tokio::select! {
            _ = writer => {}
            _ = reader => {}
        }
        log!("host: user helper disconnected");
    }

    /// The helper wants a side stream towards the viewer.
    async fn serve_open(&self, kind: u8, conn: Duplex) {
        let Some(kind) = StreamKind::from_tag(kind) else {
            return log!("host: helper asked for unknown stream kind {kind}; closed");
        };
        let streams = self.streams.lock().unwrap().clone();
        let Some(streams) = streams else {
            return log!("host: helper asked for a {kind:?} stream before the session; closed");
        };
        match streams.open(kind).await {
            Ok((send, recv)) => pump(xfer::quic::duplex_of(send, recv), conn).await,
            Err(e) => log!("host: helper asked for a {kind:?} stream: {e}; closed"),
        }
    }
}

/// Answers a side stream when there is no helper (`why` for a push).
async fn refuse(kind: StreamKind, mut quic: Duplex, why: Refusal) {
    match kind {
        StreamKind::Push => {
            log!("host: push refused: no user helper ({why:?})");
            xfer::refuse_push(quic, why).await;
        }
        StreamKind::Fetch => {
            if write_msg(&mut quic.send, &FetchMsg::Gone).await.is_ok() {
                _ = quic.send.shutdown().await;
            }
        }
        StreamKind::Clip | StreamKind::Audio => {}
    }
}

/// Copies both ways until both directions ended. A clean end on one side is
/// passed on as a clean end (`shutdown`); an error on either stops both at
/// once, and dropping the halves without shutdown resets a QUIC side.
async fn pump(a: Duplex, b: Duplex) {
    let Duplex {
        send: mut a_w,
        recv: a_r,
    } = a;
    let Duplex {
        send: mut b_w,
        recv: b_r,
    } = b;
    let mut a_r = BufReader::with_capacity(PUMP_BUF, a_r);
    let mut b_r = BufReader::with_capacity(PUMP_BUF, b_r);
    let ab = async {
        tokio::io::copy_buf(&mut a_r, &mut b_w).await?;
        b_w.shutdown().await
    };
    let ba = async {
        tokio::io::copy_buf(&mut b_r, &mut a_w).await?;
        a_w.shutdown().await
    };
    if let Err(e) = tokio::try_join!(ab, ba) {
        log!("host: relayed stream ended: {e}");
    }
}

/// Who the helper runs as.
enum HelperUser {
    /// The user signed in on the console session.
    Session(spawn::UserToken),
    /// Development (`REMOTE_HELPER_SELF=1`): this process's own user.
    #[cfg(debug_assertions)]
    Me,
    /// Tests: the built `remote.exe` as this process's user, with extra
    /// environment variables.
    #[cfg(test)]
    Exe {
        exe: std::path::PathBuf,
        env: Vec<(&'static str, std::path::PathBuf)>,
    },
}

impl HelperUser {
    fn current() -> Result<HelperUser, HelperSpawnError> {
        #[cfg(debug_assertions)]
        if std::env::var("REMOTE_HELPER_SELF").as_deref() == Ok("1") {
            return Ok(HelperUser::Me);
        }
        // The agent's own session (the console session it was started in),
        // not whatever session is on the console right now.
        let mut session = 0u32;
        unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) }
            .map_err(HelperSpawnError::Failed)?;
        spawn::query_user_token(session).map(HelperUser::Session)
    }

    /// The pipe's DACL for this helper's user.
    fn sddl(&self) -> windows::core::Result<String> {
        match self {
            HelperUser::Session(t) => Ok(helper_sddl(&t.sid()?)),
            #[cfg(debug_assertions)]
            HelperUser::Me => Ok(self_sddl(&spawn::own_sid()?)),
            #[cfg(test)]
            HelperUser::Exe { .. } => Ok(self_sddl(&spawn::own_sid()?)),
        }
    }

    fn launch(&self, pipe: &str, sweep: bool, job: &Job) -> Result<Process, HelperSpawnError> {
        let h = match self {
            HelperUser::Session(t) => spawn::start_user_helper(t, pipe, sweep, job)?,
            #[cfg(debug_assertions)]
            HelperUser::Me => {
                spawn::start_self_helper(pipe, sweep, job).map_err(HelperSpawnError::Failed)?
            }
            #[cfg(test)]
            HelperUser::Exe { exe, env } => {
                let env: Vec<(&str, &std::path::Path)> =
                    env.iter().map(|(k, v)| (*k, v.as_path())).collect();
                spawn::start_exe_helper(exe, &env, pipe, sweep, job)
                    .map_err(HelperSpawnError::Failed)?
            }
        };
        Ok(Process(h))
    }
}

/// The helper's process handle, closed when dropped.
struct Process(HANDLE);

// SAFETY: a process handle is a kernel handle, usable from any thread; it is
// only closed in `Drop`.
unsafe impl Send for Process {}
unsafe impl Sync for Process {}

impl Process {
    fn pid(&self) -> u32 {
        unsafe { GetProcessId(self.0) }
    }

    fn exited(&self) -> bool {
        unsafe { WaitForSingleObject(self.0, 0) == WAIT_OBJECT_0 }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

async fn wait_exit(p: &Process) {
    while !p.exited() {
        tokio::time::sleep(EXIT_POLL).await;
    }
}

/// One instance of the helper pipe `name` with DACL `sddl`, remote clients
/// rejected; `first` = `FILE_FLAG_FIRST_PIPE_INSTANCE` (fails if the name exists).
fn create_instance(name: &str, sddl: &str, first: bool) -> io::Result<NamedPipeServer> {
    let mut sd = PSECURITY_DESCRIPTOR::default();
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            &HSTRING::from(sddl),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )
    }
    .map_err(io::Error::other)?;
    let mut sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0,
        bInheritHandle: false.into(),
    };
    // SAFETY: `sa` and the descriptor it points to outlive the call; the
    // descriptor is freed right after (the pipe keeps its own copy).
    let res = unsafe {
        ServerOptions::new()
            .first_pipe_instance(first)
            .reject_remote_clients(true)
            .create_with_security_attributes_raw(
                name,
                &mut sa as *mut SECURITY_ATTRIBUTES as *mut c_void,
            )
    };
    unsafe { LocalFree(Some(HLOCAL(sd.0))) };
    res
}

fn client_pid(pipe: &NamedPipeServer) -> io::Result<u32> {
    let mut pid = 0;
    unsafe { GetNamedPipeClientProcessId(HANDLE(pipe.as_raw_handle()), &mut pid) }
        .map_err(io::Error::other)?;
    Ok(pid)
}

/// Accepts connections on the helper pipe until an instance cannot be created
/// (or the future is dropped, which closes every connection it accepted). Only
/// a client whose process id is `helper_pid` reaches the relay.
async fn accept_loop(
    name: &str,
    mut listening: NamedPipeServer,
    sddl: &str,
    helper_pid: u32,
    relay: &Arc<Relay>,
) {
    let mut conns = JoinSet::new();
    loop {
        let connected = match listening.connect().await {
            Ok(()) => true,
            Err(e) => {
                log!("host: helper pipe connect failed: {e}");
                false
            }
        };
        let next = match create_instance(name, sddl, false) {
            Ok(p) => p,
            Err(e) => return log!("host: helper pipe instance failed: {e}"),
        };
        let conn = std::mem::replace(&mut listening, next);
        while conns.try_join_next().is_some() {}
        if !connected {
            tokio::time::sleep(PIPE_RETRY).await;
            continue;
        }
        match client_pid(&conn) {
            Ok(pid) if pid == helper_pid => {
                conns.spawn(relay.clone().on_helper_conn(super::pipe_duplex(conn)));
            }
            // Dropping the instance disconnects it; nothing was read or written.
            other => log!(
                "host: helper pipe: client {other:?} is not the helper (pid {helper_pid}); closed"
            ),
        }
    }
}

/// Picks who the next helper runs as (normally [`HelperUser::current`]).
type PickUser = Arc<dyn Fn() -> Result<HelperUser, HelperSpawnError> + Send + Sync>;
/// The running helper's job (closing it kills the helper) and process id.
type JobSlot = Mutex<Option<(Job, u32)>>;

/// Starts the helper and serves it until it exits or `stop`. Then its pipe is
/// closed first, so it cancels its receives, deletes their staging folders and
/// exits by itself; only after [`HELPER_EXIT_WAIT`] is it killed (job closed).
async fn run_helper_once(
    relay: &Arc<Relay>,
    job_slot: &JobSlot,
    stop: &CancellationToken,
    pick: &PickUser,
) -> Result<(), HelperSpawnError> {
    let user = pick()?;
    // Signed in: from now on a stream waits for this helper instead of "nobody signed in".
    relay.set_state(EXPECTED);
    let sddl = user.sddl().map_err(HelperSpawnError::Failed)?;
    let name = format!(r"\\.\pipe\remote-helper-{}", uuid::Uuid::new_v4().simple());
    let first =
        create_instance(&name, &sddl, true).map_err(|e| HelperSpawnError::Failed(e.into()))?;
    let job = Job::new().map_err(HelperSpawnError::Failed)?;
    let (_live, sweep) = LiveHelper::new();
    let process = user.launch(&name, sweep, &job)?;
    let pid = process.pid();
    {
        let mut slot = job_slot.lock().unwrap();
        if stop.is_cancelled() {
            return Ok(()); // `job` drops here: the helper is killed
        }
        *slot = Some((job, pid));
    }
    log!("host: user helper started (pid {pid})");
    relay.set_state(RUNNING);
    let exited = tokio::select! {
        _ = accept_loop(&name, first, &sddl, pid, relay) => false,
        _ = wait_exit(&process) => {
            log!("host: user helper (pid {pid}) exited");
            true
        }
        _ = stop.cancelled() => false,
    };
    // The accept loop is gone, and with it every pipe connection it accepted
    // (Main included): the helper sees the agent leave and winds down.
    relay.set_state(EXPECTED);
    if !exited
        && tokio::time::timeout(HELPER_EXIT_WAIT, wait_exit(&process))
            .await
            .is_err()
    {
        log!("host: user helper (pid {pid}) did not exit in time; ended");
    }
    // Closing the job ends the helper if it still runs.
    job_slot.lock().unwrap().take();
    Ok(())
}

/// Keeps a helper running until `stop`: started again [`HELPER_RETRY`] after it
/// ends or could not be started. A failure ("nobody signed in" included) is
/// logged once per run of identical failures.
async fn supervise(
    relay: Arc<Relay>,
    job_slot: Arc<JobSlot>,
    stop: CancellationToken,
    pick: PickUser,
) {
    // The last failure logged; the same one again is not logged until a helper ran.
    let mut told: Option<String> = None;
    while !stop.is_cancelled() {
        let line = match run_helper_once(&relay, &job_slot, &stop, &pick).await {
            Ok(()) => None,
            Err(HelperSpawnError::NoUser) => {
                relay.set_state(NO_USER);
                Some("host: no signed-in user; files and clipboard unavailable".to_string())
            }
            Err(HelperSpawnError::Failed(e)) => {
                relay.set_state(EXPECTED);
                Some(format!("host: cannot start the user helper: {e}"))
            }
        };
        if line.is_some() && line != told {
            log!("{}", line.as_deref().unwrap_or_default());
        }
        told = line;
        tokio::select! {
            _ = stop.cancelled() => {}
            _ = tokio::time::sleep(HELPER_RETRY) => {}
        }
    }
}

/// One host session's user helper. Dropping it (or [`shutdown`](Self::shutdown))
/// closes the pipe and ends the helper.
pub struct HelperSide {
    relay: Arc<Relay>,
    stop: CancellationToken,
    job: Arc<JobSlot>,
}

impl HelperSide {
    /// Starts keeping a helper running (on `rt`) for one host session.
    pub fn start(rt: Handle) -> Arc<HelperSide> {
        Self::start_as(rt, Arc::new(HelperUser::current))
    }

    fn start_as(rt: Handle, pick: PickUser) -> Arc<HelperSide> {
        let side = Arc::new(HelperSide {
            relay: Arc::default(),
            stop: CancellationToken::new(),
            job: Arc::default(),
        });
        // Until the first start says otherwise, a stream waits for the helper.
        side.relay.set_state(EXPECTED);
        rt.spawn(supervise(
            side.relay.clone(),
            side.job.clone(),
            side.stop.clone(),
            pick,
        ));
        side
    }

    /// No helper is ever started (tests: "nobody signed in").
    #[cfg(test)]
    fn without_helper() -> Arc<HelperSide> {
        Arc::new(HelperSide {
            relay: Arc::default(),
            stop: CancellationToken::new(),
            job: Arc::default(),
        })
    }

    /// Ends the helper without blocking: the supervisor closes the pipe, gives
    /// the helper [`HELPER_EXIT_WAIT`] to clean up and exit, then closes its
    /// job. (If the runtime goes away first, dropping the job kills it.)
    pub fn shutdown(&self) {
        self.stop.cancel();
    }
}

impl Drop for HelperSide {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl StreamHandler for HelperSide {
    fn on_session(&self, streams: Streams) {
        *self.relay.streams.lock().unwrap() = Some(streams.clone());
        let relay = self.relay.clone();
        tokio::spawn(async move {
            let bits = streams.wait_peer_features(session::streams::PEER_FEATURES_WAIT).await;
            relay.peer_bits.send_replace(Some(bits));
            if streams.peer_features_pending() {
                // Not settled in time: tell the helper again once it is.
                let bits = streams.wait_peer_features(LATE_FEATURES_WAIT).await;
                relay.peer_bits.send_replace(Some(bits));
            }
        });
    }

    fn on_stream(
        &self,
        kind: StreamKind,
        send: quinn::SendStream,
        recv: quinn::RecvStream,
        _streams: Streams,
    ) {
        let quic = xfer::quic::duplex_of(send, recv);
        let relay = self.relay.clone();
        match kind {
            StreamKind::Push | StreamKind::Fetch => tokio::spawn(relay.relay_stream(kind, quic)),
            StreamKind::Clip => tokio::spawn(relay.relay_clip(quic)),
            // Sound goes host -> viewer only: dropping the stream ends it.
            StreamKind::Audio => return,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proto::{InputEvent, Refusal};
    use session::{FrameSource, HostOptions, InputSink, SessionError, SourceEvent, ViewerSession};
    use std::time::Instant;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use xfer::{plan_push, send_push, Limits, Progress, PushError};

    /// Two `Duplex`es wired to each other.
    fn pair() -> (Duplex, Duplex) {
        let (a_w, b_r) = tokio::io::duplex(64 * 1024);
        let (b_w, a_r) = tokio::io::duplex(64 * 1024);
        (
            Duplex {
                send: Box::new(a_w),
                recv: Box::new(a_r),
            },
            Duplex {
                send: Box::new(b_w),
                recv: Box::new(b_r),
            },
        )
    }

    /// A pretend helper connection saying `hello`; returns the helper's end.
    async fn helper_conn(relay: &Arc<Relay>, hello: HelperHello) -> Duplex {
        let (mut helper, agent) = pair();
        tokio::spawn(relay.clone().on_helper_conn(agent));
        write_msg(&mut helper.send, &hello).await.unwrap();
        helper
    }

    async fn main_conn(relay: &Arc<Relay>) -> Duplex {
        let main = helper_conn(relay, HelperHello::Main).await;
        for _ in 0..200 {
            if relay.has_helper() {
                return main;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("Main connection never registered");
    }

    async fn next_to_helper(main: &mut Duplex) -> ToHelper {
        tokio::time::timeout(
            Duration::from_secs(2),
            read_msg::<ToHelper>(&mut main.recv, MAX_MAIN),
        )
        .await
        .expect("nothing sent to the helper")
        .unwrap()
        .expect("Main connection ended")
    }

    /// Reads until EOF or error; `true` if the stream ended within 2 s.
    async fn ends(d: &mut Duplex) -> bool {
        let mut buf = [0u8; 64];
        let end = async {
            loop {
                match d.recv.read(&mut buf).await {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {}
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(2), end)
            .await
            .is_ok()
    }

    #[tokio::test]
    async fn connect_token_pairs_stream() {
        let relay = Arc::new(Relay::default());
        let mut main = main_conn(&relay).await;
        let (mut viewer, quic) = pair();
        tokio::spawn(relay.clone().relay_stream(StreamKind::Push, quic));
        let ToHelper::Connect { token, kind } = next_to_helper(&mut main).await else {
            panic!("expected Connect");
        };
        assert_eq!(kind, StreamKind::Push.tag());

        // A connection naming a token nobody issued is closed.
        let mut stranger = helper_conn(
            &relay,
            HelperHello::Stream {
                token: token + 1000,
            },
        )
        .await;
        assert!(ends(&mut stranger).await, "unknown token was not closed");

        let mut helper = helper_conn(&relay, HelperHello::Stream { token }).await;
        viewer.send.write_all(b"ping").await.unwrap();
        let mut got = [0u8; 4];
        helper.recv.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"ping");
        helper.send.write_all(b"pong").await.unwrap();
        viewer.recv.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"pong");

        // The helper closing its end ends the viewer's stream too.
        drop(helper);
        assert!(ends(&mut viewer).await);
    }

    #[tokio::test(start_paused = true)]
    async fn unpaired_stream_times_out() {
        let relay = Arc::new(Relay::default());
        let mut main = main_conn(&relay).await;
        let (mut viewer, quic) = pair();
        let started = tokio::time::Instant::now();
        tokio::spawn(relay.clone().relay_stream(StreamKind::Push, quic));
        let ToHelper::Connect { token, .. } = next_to_helper(&mut main).await else {
            panic!("expected Connect");
        };
        let mut buf = [0u8; 8];
        let n = viewer.recv.read(&mut buf).await.unwrap_or(0);
        assert_eq!(n, 0, "the stream should just end");
        assert!(
            started.elapsed() >= PAIR_TIMEOUT,
            "ended after {:?}",
            started.elapsed()
        );
        // A late answer finds nothing to pair with.
        assert!(relay.pending.lock().unwrap().get(&token).is_none());
    }

    #[tokio::test]
    async fn clip_messages_dropped_without_helper() {
        let relay = Arc::new(Relay::default());
        let (mut viewer, quic) = pair();
        tokio::spawn(relay.clone().relay_clip(quic));
        write_msg(&mut viewer.send, &ClipMsg::Text("a".into()))
            .await
            .unwrap();
        let t = Instant::now();
        while relay.dropped_clips.load(Ordering::SeqCst) == 0 {
            assert!(
                t.elapsed() < Duration::from_secs(2),
                "Text(a) was not dropped"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        let mut main = main_conn(&relay).await;
        write_msg(&mut viewer.send, &ClipMsg::Text("b".into()))
            .await
            .unwrap();
        assert_eq!(
            next_to_helper(&mut main).await,
            ToHelper::Clip(ClipMsg::Text("b".into()))
        );

        // And the other way: the helper's clipboard goes to the viewer's stream.
        write_msg(&mut main.send, &FromHelper::Clip(ClipMsg::Text("c".into())))
            .await
            .unwrap();
        let got = tokio::time::timeout(
            Duration::from_secs(2),
            read_msg::<ClipMsg>(&mut viewer.recv, xfer::MAX_TEXT),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(got, Some(ClipMsg::Text("c".into())));
    }

    #[tokio::test]
    async fn helper_clip_dropped_without_clip_stream() {
        let relay = Arc::new(Relay::default());
        let mut main = main_conn(&relay).await;
        write_msg(&mut main.send, &FromHelper::Clip(ClipMsg::Text("x".into())))
            .await
            .unwrap();
        let t = Instant::now();
        while relay.dropped_clips.load(Ordering::SeqCst) == 0 {
            assert!(
                t.elapsed() < Duration::from_secs(2),
                "helper clip was not dropped"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(relay.has_helper(), "a dropped message does not end Main");
    }

    #[tokio::test]
    async fn main_gone_means_no_helper() {
        let relay = Arc::new(Relay::default());
        let main = main_conn(&relay).await;
        drop(main);
        let t = Instant::now();
        while relay.has_helper() {
            assert!(
                t.elapsed() < Duration::from_secs(2),
                "Main still registered"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // A push now is refused at once.
        let (mut viewer, quic) = pair();
        tokio::spawn(relay.clone().relay_stream(StreamKind::Push, quic));
        let m = read_msg::<proto::PushMsg>(&mut viewer.recv, xfer::MAX_MSG)
            .await
            .unwrap();
        assert_eq!(m, Some(proto::PushMsg::Reject(Refusal::NoUser)));
    }

    #[tokio::test]
    async fn push_waits_for_a_starting_helper() {
        let relay = Arc::new(Relay::default());
        relay.set_state(RUNNING);
        let (_viewer, quic) = pair();
        tokio::spawn(relay.clone().relay_stream(StreamKind::Push, quic));
        tokio::time::sleep(Duration::from_millis(300)).await;
        let mut main = main_conn(&relay).await;
        assert!(matches!(
            next_to_helper(&mut main).await,
            ToHelper::Connect { kind: 1, .. }
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn push_during_a_restart_that_never_comes_is_save_failed() {
        // The user is signed in (restart gap after a crash): not "nobody signed in".
        let relay = Arc::new(Relay::default());
        relay.set_state(EXPECTED);
        let (mut viewer, quic) = pair();
        let started = tokio::time::Instant::now();
        tokio::spawn(relay.clone().relay_stream(StreamKind::Push, quic));
        let m = read_msg::<proto::PushMsg>(&mut viewer.recv, xfer::MAX_MSG)
            .await
            .unwrap();
        assert_eq!(m, Some(proto::PushMsg::Reject(Refusal::SaveFailed)));
        assert!(started.elapsed() >= HELPER_CONNECT_WAIT);
    }

    #[tokio::test(start_paused = true)]
    async fn push_waits_for_a_restarting_helper() {
        let relay = Arc::new(Relay::default());
        relay.set_state(EXPECTED);
        let (_viewer, quic) = pair();
        tokio::spawn(relay.clone().relay_stream(StreamKind::Push, quic));
        tokio::time::sleep(Duration::from_secs(2)).await;
        let mut main = main_conn(&relay).await;
        assert!(matches!(
            next_to_helper(&mut main).await,
            ToHelper::Connect { kind: 1, .. }
        ));
    }

    #[tokio::test]
    async fn full_clip_queue_drops_instead_of_blocking() {
        let relay = Arc::new(Relay::default());
        let main = main_conn(&relay).await; // never read: its queue fills up
        let (mut viewer, quic) = pair();
        tokio::spawn(relay.clone().relay_clip(quic));
        for i in 0..(QUEUE + 40) {
            write_msg(&mut viewer.send, &ClipMsg::Text(format!("{i}")))
                .await
                .unwrap();
        }
        let t = Instant::now();
        while relay.dropped_clips.load(Ordering::SeqCst) == 0 {
            assert!(t.elapsed() < Duration::from_secs(2), "nothing dropped");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        drop(main);
    }

    #[tokio::test]
    async fn viewer_features_reach_the_helper() {
        let relay = Arc::new(Relay::default());
        // Known before the helper connects: told right after it does.
        relay.peer_bits.send_replace(Some(proto::features::CLIP_TEXT));
        let mut main = main_conn(&relay).await;
        assert_eq!(
            next_to_helper(&mut main).await,
            ToHelper::PeerFeatures(proto::features::CLIP_TEXT)
        );
        // Settled later (or changed): told again.
        relay.peer_bits.send_replace(Some(proto::features::ALL));
        assert_eq!(
            next_to_helper(&mut main).await,
            ToHelper::PeerFeatures(proto::features::ALL)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn helper_opens_fetch_only_to_a_viewer_with_clip_files() {
        // A viewer announcing PUSH | CLIP_TEXT (no CLIP_FILES): the agent
        // tells the helper so, and a helper's `Open { Fetch }` is refused by
        // `Streams::open` (closed, nothing reaches the viewer).
        let (host, viewer_link) = link::testutil::linked_pair().await;
        let side = HelperSide::without_helper();
        let opts = HostOptions {
            features: proto::features::ALL,
            handler: Some(side.clone()),
            ..Default::default()
        };
        let task = tokio::spawn(session::run_host_with(
            host,
            Box::new(IdleSource),
            Box::new(NullSink),
            CancellationToken::new(),
            opts,
        ));
        let _viewer = ViewerSession::start_with(
            viewer_link,
            proto::features::PUSH | proto::features::CLIP_TEXT,
            None,
        )
        .await
        .unwrap();
        let t = Instant::now();
        while side.relay.peer_bits.borrow().is_none() {
            assert!(t.elapsed() < Duration::from_secs(5), "viewer features never settled");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            *side.relay.peer_bits.borrow(),
            Some(proto::features::PUSH | proto::features::CLIP_TEXT)
        );
        let mut main = main_conn(&side.relay).await;
        assert_eq!(
            next_to_helper(&mut main).await,
            ToHelper::PeerFeatures(proto::features::PUSH | proto::features::CLIP_TEXT)
        );
        let mut conn = helper_conn(
            &side.relay,
            HelperHello::Open {
                kind: StreamKind::Fetch.tag(),
            },
        )
        .await;
        assert!(ends(&mut conn).await);
        assert!(!task.is_finished());
        task.abort();
    }

    #[tokio::test]
    async fn fetch_without_helper_is_gone() {
        let relay = Arc::new(Relay::default());
        let (mut viewer, quic) = pair();
        tokio::spawn(relay.clone().relay_stream(StreamKind::Fetch, quic));
        let m = read_msg::<proto::FetchMsg>(&mut viewer.recv, xfer::MAX_MSG)
            .await
            .unwrap();
        assert_eq!(m, Some(proto::FetchMsg::Gone));
        assert!(ends(&mut viewer).await);
    }

    #[tokio::test]
    async fn bad_hello_is_closed() {
        let relay = Arc::new(Relay::default());
        let (mut helper, agent) = pair();
        tokio::spawn(relay.clone().on_helper_conn(agent));
        helper.send.write_all(&[0xff, 0xff, 0, 0]).await.unwrap(); // longer than MAX_HELLO
        assert!(ends(&mut helper).await);
        assert!(!relay.has_helper());
    }

    /// A 1x1 static screen.
    struct IdleSource;

    impl FrameSource for IdleSource {
        fn size(&self) -> (u32, u32) {
            (1, 1)
        }
        fn next(&mut self, _force_key: bool) -> Result<SourceEvent, SessionError> {
            std::thread::sleep(Duration::from_millis(10));
            Ok(SourceEvent::Idle)
        }
        fn set_bitrate(&mut self, _kbps: u32) {}
    }

    struct NullSink;

    impl InputSink for NullSink {
        fn inject(&mut self, _ev: &InputEvent) {}
        fn release_all(&mut self) {}
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn push_without_helper_is_refused_no_user() {
        let (host, viewer_link) = link::testutil::linked_pair().await;
        let side = HelperSide::without_helper();
        let opts = HostOptions {
            features: proto::features::PUSH,
            handler: Some(side.clone()),
            ..Default::default()
        };
        let task = tokio::spawn(session::run_host_with(
            host,
            Box::new(IdleSource),
            Box::new(NullSink),
            CancellationToken::new(),
            opts,
        ));
        let viewer = ViewerSession::start_with(viewer_link, 0, None)
            .await
            .unwrap();
        let src = tempfile::tempdir().unwrap();
        let file = src.path().join("a.txt");
        std::fs::write(&file, "hello").unwrap();
        let plan = plan_push(&[file], &Limits::default()).unwrap();
        let (send, recv) = viewer.streams().open(StreamKind::Push).await.unwrap();
        let r = send_push(
            &plan,
            xfer::quic::duplex_of(send, recv),
            &Progress::default(),
            &CancellationToken::new(),
        )
        .await;
        assert_eq!(r, Err(PushError::Refused(Refusal::NoUser)));
        assert_eq!(
            r.unwrap_err().to_string(),
            "상대 컴퓨터에 로그인한 사용자가 없어 파일을 받을 수 없습니다"
        );
        assert!(!task.is_finished());
    }

    fn test_pipe() -> (String, String) {
        let name = format!(
            r"\\.\pipe\remote-helper-test-{}",
            uuid::Uuid::new_v4().simple()
        );
        // The test process creates the further instances itself.
        (name, self_sddl(&spawn::own_sid().unwrap()))
    }

    #[tokio::test]
    async fn helper_dacl_lets_the_user_connect_but_not_add_instances() {
        let name = format!(
            r"\\.\pipe\remote-helper-test-{}",
            uuid::Uuid::new_v4().simple()
        );
        let sddl = helper_sddl(&spawn::own_sid().unwrap());
        let first = create_instance(&name, &sddl, true).unwrap();
        let client = control::open_client(&name).expect("the user may open the pipe");
        first.connect().await.unwrap();
        drop(client);
        let err = create_instance(&name, &sddl, false).expect_err("the user created an instance");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{err}");
    }

    /// A real pipe client (this process) saying `Main` (the write fails if the
    /// server already closed the connection).
    async fn pipe_client_main(name: &str) -> Duplex {
        let mut d = crate::helper::pipe_duplex(control::open_client(name).unwrap());
        _ = write_msg(&mut d.send, &HelperHello::Main).await;
        d
    }

    #[tokio::test]
    async fn pipe_client_that_is_not_the_helper_is_closed() {
        let (name, sddl) = test_pipe();
        let first = create_instance(&name, &sddl, true).unwrap();
        let relay = Arc::new(Relay::default());
        let not_us = std::process::id().wrapping_add(4);
        let r = relay.clone();
        let (n, s) = (name.clone(), sddl.clone());
        let task = tokio::spawn(async move { accept_loop(&n, first, &s, not_us, &r).await });
        let mut client = pipe_client_main(&name).await;
        assert!(
            ends(&mut client).await,
            "a stranger's connection stayed open"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!relay.has_helper());
        task.abort();
    }

    #[tokio::test]
    async fn pipe_client_that_is_the_helper_reaches_the_relay() {
        let (name, sddl) = test_pipe();
        let first = create_instance(&name, &sddl, true).unwrap();
        let relay = Arc::new(Relay::default());
        let r = relay.clone();
        let (n, s) = (name.clone(), sddl.clone());
        let task =
            tokio::spawn(async move { accept_loop(&n, first, &s, std::process::id(), &r).await });
        let mut main = pipe_client_main(&name).await;
        let t = Instant::now();
        while !relay.has_helper() {
            assert!(
                t.elapsed() < Duration::from_secs(2),
                "Main never registered"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // A push now goes out as Connect on the real pipe.
        let (_viewer, quic) = pair();
        tokio::spawn(relay.clone().relay_stream(StreamKind::Push, quic));
        assert!(matches!(
            next_to_helper(&mut main).await,
            ToHelper::Connect { kind: 1, .. }
        ));
        // Stopping the accept loop closes the connections it accepted.
        task.abort();
        assert!(ends(&mut main).await);
        let t = Instant::now();
        while relay.has_helper() {
            assert!(
                t.elapsed() < Duration::from_secs(2),
                "Main still registered after the pipe closed"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[tokio::test]
    async fn helper_pipe_name_cannot_be_taken_twice() {
        let (name, sddl) = test_pipe();
        let _first = create_instance(&name, &sddl, true).unwrap();
        assert!(create_instance(&name, &sddl, true).is_err());
    }

    /// The built `remote.exe` (`target/<profile>/`, an ancestor folder of this
    /// test binary's).
    fn built_helper_exe() -> std::path::PathBuf {
        let me = std::env::current_exe().unwrap();
        me.ancestors()
            .skip(1)
            .map(|d| d.join("remote.exe"))
            .find(|p| p.is_file())
            .unwrap_or_else(|| {
                panic!(
                    "no remote.exe above {}: build the app first (cargo test --workspace does)",
                    me.display()
                )
            })
    }

    fn process(pid: u32) -> Option<Process> {
        use windows::Win32::System::Threading::{
            OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
        };
        unsafe {
            OpenProcess(
                PROCESS_SYNCHRONIZE | PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION,
                false,
                pid,
            )
        }
        .ok()
        .map(Process)
    }

    async fn wait_for(limit: Duration, mut cond: impl FnMut() -> bool) -> bool {
        let t = Instant::now();
        while t.elapsed() < limit {
            if cond() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        cond()
    }

    /// The whole agent side with the real helper process: start, a push over a
    /// real session saved by the helper, restart after the helper is killed,
    /// and `shutdown` ending it.
    #[tokio::test(flavor = "multi_thread")]
    async fn helper_side_runs_restarts_and_ends_the_real_helper() {
        let desk = tempfile::tempdir().unwrap();
        let local = tempfile::tempdir().unwrap();
        let exe = built_helper_exe();
        let env = vec![
            ("REMOTE_DESKTOP_DIR", desk.path().to_path_buf()),
            ("LOCALAPPDATA", local.path().to_path_buf()),
        ];
        let pick: PickUser = Arc::new(move || {
            Ok(HelperUser::Exe {
                exe: exe.clone(),
                env: env.clone(),
            })
        });
        let side = HelperSide::start_as(Handle::current(), pick);
        let pid = |side: &HelperSide| side.job.lock().unwrap().as_ref().map(|(_, pid)| *pid);
        assert!(
            wait_for(Duration::from_secs(10), || side.relay.has_helper()).await,
            "helper never connected"
        );
        let first = pid(&side).unwrap();

        let (host, viewer_link) = link::testutil::linked_pair().await;
        let opts = HostOptions {
            features: proto::features::PUSH,
            handler: Some(side.clone()),
            ..Default::default()
        };
        tokio::spawn(session::run_host_with(
            host,
            Box::new(IdleSource),
            Box::new(NullSink),
            CancellationToken::new(),
            opts,
        ));
        let viewer = ViewerSession::start_with(viewer_link, 0, None)
            .await
            .unwrap();
        let src = tempfile::tempdir().unwrap();
        let file = src.path().join("a.txt");
        std::fs::write(&file, "hello").unwrap();
        let plan = plan_push(&[file], &Limits::default()).unwrap();
        let (send, recv) = viewer.streams().open(StreamKind::Push).await.unwrap();
        let r = send_push(
            &plan,
            xfer::quic::duplex_of(send, recv),
            &Progress::default(),
            &CancellationToken::new(),
        )
        .await;
        assert_eq!(r, Ok(vec!["a.txt".to_string()]));
        assert_eq!(
            std::fs::read_to_string(desk.path().join("a.txt")).unwrap(),
            "hello"
        );

        // Killed (task manager): started again within HELPER_RETRY (+ slack).
        let p = process(first).expect("helper process");
        unsafe { windows::Win32::System::Threading::TerminateProcess(p.0, 1) }.unwrap();
        assert!(wait_for(Duration::from_secs(3), || p.exited()).await);
        let back = wait_for(HELPER_RETRY + Duration::from_secs(5), || {
            side.relay.has_helper() && pid(&side).is_some_and(|p| p != first)
        });
        assert!(back.await, "helper not restarted");
        let second = process(pid(&side).unwrap()).expect("restarted helper");

        // Session over: the helper goes away.
        side.shutdown();
        assert!(
            wait_for(Duration::from_secs(3), || second.exited()).await,
            "helper outlived shutdown"
        );
        assert!(wait_for(Duration::from_secs(2), || !side.relay.has_helper()).await);
    }

    /// Service mode sound: the real helper records this PC's sound and it
    /// reaches a viewer through the agent's relay. Ignored (needs an output
    /// device; makes a faint beep).
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn the_real_helper_sends_sound_to_the_viewer() {
        let desk = tempfile::tempdir().unwrap();
        let local = tempfile::tempdir().unwrap();
        let roaming = tempfile::tempdir().unwrap();
        let exe = built_helper_exe();
        let env = vec![
            ("REMOTE_DESKTOP_DIR", desk.path().to_path_buf()),
            ("LOCALAPPDATA", local.path().to_path_buf()),
            ("APPDATA", roaming.path().to_path_buf()),
        ];
        let pick: PickUser = Arc::new(move || {
            Ok(HelperUser::Exe {
                exe: exe.clone(),
                env: env.clone(),
            })
        });
        let side = HelperSide::start_as(Handle::current(), pick);
        assert!(wait_for(Duration::from_secs(10), || side.relay.has_helper()).await);
        let (host, viewer_link) = link::testutil::linked_pair().await;
        let opts = HostOptions {
            features: proto::features::ALL,
            handler: Some(side.clone()),
            ..Default::default()
        };
        tokio::spawn(session::run_host_with(
            host,
            Box::new(IdleSource),
            Box::new(NullSink),
            CancellationToken::new(),
            opts,
        ));
        let sound = Arc::new(crate::sound::Sound::new());
        sound.set_volume(0);
        let handler = Arc::new(crate::sound::ViewerHandler { fetch: None, sound: sound.clone() });
        let _viewer = ViewerSession::start_with(viewer_link, proto::features::AUDIO, Some(handler))
            .await
            .unwrap();
        let tone = audio::Player::start().unwrap();
        tone.set_format(48_000, 2);
        let t0 = Instant::now();
        let mut n = 0u64;
        while t0.elapsed() < Duration::from_secs(5) && sound.frames() < 24_000 {
            let mut s = Vec::new();
            for _ in 0..480 {
                let v = ((n as f64 * 440.0 * std::f64::consts::TAU / 48_000.0).sin() * 600.0) as i16;
                s.extend([v, v]);
                n += 1;
            }
            tone.push(&s);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        drop(tone);
        side.shutdown();
        let log = std::fs::read_to_string(roaming.path().join("Remote").join("remote.log")).unwrap_or_default();
        println!("helper log:\n{log}");
        println!("viewer got {} frames", sound.frames());
        assert!(sound.frames() >= 24_000, "only {} frames arrived", sound.frames());
    }

    fn exit_code(p: &Process) -> u32 {
        let mut code = 0;
        unsafe { windows::Win32::System::Threading::GetExitCodeProcess(p.0, &mut code) }.unwrap();
        code
    }

    /// Session end while a receive runs: the helper is not killed outright; it
    /// sees the pipe close, cancels, deletes the staging folder and exits 0.
    #[tokio::test(flavor = "multi_thread")]
    async fn shutdown_lets_the_helper_clean_up_a_running_receive() {
        let desk = tempfile::tempdir().unwrap();
        let local = tempfile::tempdir().unwrap();
        let exe = built_helper_exe();
        let env = vec![
            ("REMOTE_DESKTOP_DIR", desk.path().to_path_buf()),
            ("LOCALAPPDATA", local.path().to_path_buf()),
        ];
        let pick: PickUser = Arc::new(move || {
            Ok(HelperUser::Exe {
                exe: exe.clone(),
                env: env.clone(),
            })
        });
        let side = HelperSide::start_as(Handle::current(), pick);
        assert!(wait_for(Duration::from_secs(10), || side.relay.has_helper()).await);
        let pid = side
            .job
            .lock()
            .unwrap()
            .as_ref()
            .map(|(_, pid)| *pid)
            .unwrap();
        let helper = process(pid).expect("helper process");

        let (host, viewer_link) = link::testutil::linked_pair().await;
        let opts = HostOptions {
            features: proto::features::PUSH,
            handler: Some(side.clone()),
            ..Default::default()
        };
        tokio::spawn(session::run_host_with(
            host,
            Box::new(IdleSource),
            Box::new(NullSink),
            CancellationToken::new(),
            opts,
        ));
        let viewer = ViewerSession::start_with(viewer_link, 0, None)
            .await
            .unwrap();
        let (send, recv) = viewer.streams().open(StreamKind::Push).await.unwrap();
        let mut d = xfer::quic::duplex_of(send, recv);
        let begin = proto::PushMsg::Begin {
            entries: 1,
            total_bytes: 1000,
        };
        write_msg(&mut d.send, &begin).await.unwrap();
        let m = read_msg::<proto::PushMsg>(&mut d.recv, xfer::MAX_MSG)
            .await
            .unwrap();
        assert_eq!(m, Some(proto::PushMsg::Accept));
        let entry = proto::EntryHeader {
            path: "a.bin".into(),
            dir: false,
            size: 1000,
            mtime_ms: 0,
        };
        write_msg(&mut d.send, &proto::PushMsg::Entry(entry))
            .await
            .unwrap();
        d.send.write_all(&[7u8; 10]).await.unwrap();
        d.send.flush().await.unwrap();
        let staged = || std::fs::read_dir(desk.path()).unwrap().next().is_some();
        assert!(
            wait_for(Duration::from_secs(3), staged).await,
            "no staging folder"
        );

        side.shutdown(); // the viewer's stream stays open: only the helper's cancel ends it
        assert!(
            wait_for(Duration::from_secs(4), || helper.exited()).await,
            "helper still running"
        );
        assert_eq!(
            exit_code(&helper),
            0,
            "the helper was killed instead of exiting"
        );
        assert!(!staged(), "staging folder left on the Desktop");
        drop(d);
    }

    #[test]
    fn helper_pipe_sddl() {
        assert_eq!(
            helper_sddl("S-1-5-21-1-2-3-1001"),
            "D:P(A;;GA;;;SY)(A;;0x0012018b;;;S-1-5-21-1-2-3-1001)"
        );
    }
}
