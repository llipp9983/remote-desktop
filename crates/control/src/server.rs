//! Agent side of the control pipe: many UI clients, status fan-out, command
//! forwarding and approval routing.

use crate::frame::{read_msg, write_msg};
use crate::msg::{ApprovalPrompt, ClientMsg, HostStatus, ServerMsg};
use crate::route::{approval_targets, Approvals, ClientInfo, Resolved};
use crate::{APPROVAL_TIMEOUT_MS, PIPE_SDDL, PROTOCOL_VERSION};
use std::collections::HashMap;
use std::ffi::c_void;
use std::io;
use std::os::windows::io::AsRawHandle;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use tokio::sync::{mpsc, oneshot};
use tokio::task::{JoinHandle, JoinSet};
use uuid::Uuid;
use windows::core::HSTRING;
use windows::Win32::Foundation::{LocalFree, HANDLE, HLOCAL};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::System::Pipes::GetNamedPipeClientSessionId;

/// What a UI client asked the host to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostCommand {
    RegenerateCode,
    RemoveTrusted(Uuid),
    Disconnect(u64),
    /// `session`: the requesting client's Windows session, for the log.
    SetAutoAcceptCode { on: bool, session: u32 },
}

type Console = Arc<dyn Fn() -> Option<u32> + Send + Sync>;

#[derive(Default)]
struct Inner {
    next_client: u64,
    clients: HashMap<u64, (u32, mpsc::UnboundedSender<ServerMsg>)>,
    approvals: Approvals,
    waiters: HashMap<u64, oneshot::Sender<bool>>,
    status: Option<HostStatus>,
    closed: bool,
}

impl Inner {
    fn send_to(&self, client: u64, m: ServerMsg) {
        if let Some((_, tx)) = self.clients.get(&client) {
            let _ = tx.send(m);
        }
    }

    fn resolve(&mut self, r: Resolved) {
        if let Some(w) = self.waiters.remove(&r.approval) {
            let _ = w.send(r.allow);
        }
        for c in r.close_for {
            self.send_to(c, ServerMsg::ApprovalClosed { approval: r.approval });
        }
    }
}

type Shared = Arc<Mutex<Inner>>;

fn lock(s: &Shared) -> std::sync::MutexGuard<'_, Inner> {
    s.lock().unwrap_or_else(|e| e.into_inner())
}

pub struct ControlServer {
    shared: Shared,
    console: Console,
    accept: JoinHandle<()>,
}

impl ControlServer {
    /// Creates the first pipe instance (fails with `AddrInUse` if another server
    /// owns the name) and starts accepting clients. Must run inside a tokio runtime.
    pub fn bind(
        name: &str,
        console: Arc<dyn Fn() -> Option<u32> + Send + Sync>,
    ) -> io::Result<(ControlServer, mpsc::UnboundedReceiver<HostCommand>)> {
        let first = create_instance(name, true).map_err(|e| {
            // A pipe that already exists answers ERROR_ACCESS_DENIED to FILE_FLAG_FIRST_PIPE_INSTANCE.
            if e.kind() == io::ErrorKind::PermissionDenied {
                io::Error::new(io::ErrorKind::AddrInUse, format!("pipe {name} is already served"))
            } else {
                e
            }
        })?;
        let shared: Shared = Arc::default();
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let accept = tokio::spawn(accept_loop(name.to_string(), first, shared.clone(), cmd_tx, console.clone()));
        Ok((ControlServer { shared, console, accept }, cmd_rx))
    }

    /// Stores the status and pushes it to every client.
    pub fn set_status(&self, s: HostStatus) {
        let mut g = lock(&self.shared);
        for (_, tx) in g.clients.values() {
            let _ = tx.send(ServerMsg::Status(s.clone()));
        }
        g.status = Some(s);
    }

    /// Asks the UI in the console session only. No UI there → `false` at once;
    /// no answer within `APPROVAL_TIMEOUT_MS` → `false`.
    pub async fn ask_approval(&self, name: &str, peer_id: Uuid, replaces: bool) -> bool {
        let console = (self.console)();
        let (id, mut rx) = {
            let mut g = lock(&self.shared);
            if g.closed {
                return false;
            }
            let infos: Vec<ClientInfo> =
                g.clients.iter().map(|(&id, &(session, _))| ClientInfo { id, session }).collect();
            let mut targets = approval_targets(&infos, console);
            targets.sort_unstable();
            let Some(id) = g.approvals.open(targets.clone()) else {
                return false;
            };
            let (tx, rx) = oneshot::channel();
            g.waiters.insert(id, tx);
            let prompt = ApprovalPrompt {
                approval: id,
                name: name.to_string(),
                peer_id,
                replaces,
                timeout_ms: APPROVAL_TIMEOUT_MS,
            };
            for t in targets {
                g.send_to(t, ServerMsg::Approval(prompt.clone()));
            }
            (id, rx)
        };
        // Closes the approval if this future is dropped before it resolves.
        let guard = CancelOnDrop { shared: &self.shared, id };
        let res = tokio::time::timeout(Duration::from_millis(APPROVAL_TIMEOUT_MS as u64), &mut rx).await;
        let allow = match res {
            Ok(r) => r.unwrap_or(false),
            Err(_) => {
                guard.cancel();
                rx.try_recv().unwrap_or(false)
            }
        };
        std::mem::forget(guard);
        allow
    }
}

impl std::fmt::Debug for ControlServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let clients = lock(&self.shared).clients.len();
        f.debug_struct("ControlServer").field("clients", &clients).finish_non_exhaustive()
    }
}

impl ControlServer {
    /// Stops serving: pending approvals resolve `false` now, every client is
    /// disconnected and the pipe goes away. Also done on drop.
    pub fn shutdown(&self) {
        {
            let mut g = lock(&self.shared);
            g.closed = true;
            for (_, w) in g.waiters.drain() {
                let _ = w.send(false);
            }
        }
        // The accept task owns every client task (JoinSet): aborting it aborts them all.
        self.accept.abort();
    }
}

impl Drop for ControlServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct CancelOnDrop<'a> {
    shared: &'a Shared,
    id: u64,
}

impl CancelOnDrop<'_> {
    fn cancel(&self) {
        let mut g = lock(self.shared);
        if let Some(r) = g.approvals.cancel(self.id) {
            g.resolve(r);
        }
    }
}

impl Drop for CancelOnDrop<'_> {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// One pipe instance with `PIPE_SDDL`, remote clients rejected.
fn create_instance(name: &str, first: bool) -> io::Result<NamedPipeServer> {
    let mut sd = PSECURITY_DESCRIPTOR::default();
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            &HSTRING::from(PIPE_SDDL),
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
    let res = unsafe {
        ServerOptions::new()
            .first_pipe_instance(first)
            .reject_remote_clients(true)
            .create_with_security_attributes_raw(name, &mut sa as *mut SECURITY_ATTRIBUTES as *mut c_void)
    };
    unsafe { LocalFree(Some(HLOCAL(sd.0))) };
    res
}

const RETRY: Duration = Duration::from_millis(200);
const HELLO_TIMEOUT: Duration = Duration::from_secs(5);

async fn accept_loop(
    name: String,
    mut listening: NamedPipeServer,
    shared: Shared,
    cmds: mpsc::UnboundedSender<HostCommand>,
    console: Console,
) {
    // Dropped (and so aborted) together with this task.
    let mut clients = JoinSet::new();
    loop {
        let connected = match listening.connect().await {
            Ok(()) => true,
            Err(e) => {
                eprintln!("control: pipe connect failed: {e}");
                false
            }
        };
        let next = loop {
            match create_instance(&name, false) {
                Ok(p) => break p,
                Err(e) => {
                    eprintln!("control: creating pipe instance failed: {e}");
                    tokio::time::sleep(RETRY).await;
                }
            }
        };
        let conn = std::mem::replace(&mut listening, next);
        while clients.try_join_next().is_some() {}
        if connected {
            clients.spawn(serve_client(conn, shared.clone(), cmds.clone(), console.clone()));
        } else {
            // The client left before we saw it; that instance is dropped.
            tokio::time::sleep(RETRY).await;
        }
    }
}

fn client_session(pipe: &NamedPipeServer) -> u32 {
    let mut s = u32::MAX;
    let h = HANDLE(pipe.as_raw_handle());
    if unsafe { GetNamedPipeClientSessionId(h, &mut s) }.is_err() {
        return u32::MAX;
    }
    s
}

/// Unregisters a client however its task ends (EOF, error or abort):
/// stops its writer and denies approvals it was the last target of.
struct ClientGuard {
    shared: Shared,
    id: u64,
    writer: JoinHandle<()>,
}

impl Drop for ClientGuard {
    fn drop(&mut self) {
        self.writer.abort();
        let mut g = lock(&self.shared);
        g.clients.remove(&self.id);
        for r in g.approvals.client_gone(self.id) {
            g.resolve(r);
        }
    }
}

async fn serve_client(
    pipe: NamedPipeServer,
    shared: Shared,
    cmds: mpsc::UnboundedSender<HostCommand>,
    console: Console,
) {
    let session = client_session(&pipe);
    let (mut rd, mut wr) = tokio::io::split(pipe);
    match tokio::time::timeout(HELLO_TIMEOUT, read_msg::<_, ClientMsg>(&mut rd)).await {
        Ok(Ok(Some(ClientMsg::Hello { version }))) if version == PROTOCOL_VERSION => {}
        Ok(Ok(Some(ClientMsg::Hello { .. }))) => {
            let _ = write_msg(&mut wr, &ServerMsg::VersionMismatch { server: PROTOCOL_VERSION }).await;
            return;
        }
        _ => return,
    }

    let (tx, mut out) = mpsc::unbounded_channel::<ServerMsg>();
    let id = {
        let mut g = lock(&shared);
        if g.closed {
            return;
        }
        g.next_client += 1;
        let id = g.next_client;
        if let Some(s) = &g.status {
            let _ = tx.send(ServerMsg::Status(s.clone()));
        }
        g.clients.insert(id, (session, tx));
        id
    };
    let writer = tokio::spawn(async move {
        while let Some(m) = out.recv().await {
            if write_msg(&mut wr, &m).await.is_err() {
                break;
            }
        }
    });
    let _guard = ClientGuard { shared: shared.clone(), id, writer };

    while let Ok(Some(m)) = read_msg::<_, ClientMsg>(&mut rd).await {
        let cmd = match m {
            ClientMsg::Hello { .. } => continue,
            ClientMsg::RegenerateCode => HostCommand::RegenerateCode,
            ClientMsg::RemoveTrusted { device_id } => HostCommand::RemoveTrusted(device_id),
            ClientMsg::Disconnect { session } => HostCommand::Disconnect(session),
            // Who may connect is decided by the person in front of the PC
            // (like approvals): a client in another session is ignored.
            ClientMsg::SetAutoAcceptCode { on } if console() == Some(session) => {
                HostCommand::SetAutoAcceptCode { on, session }
            }
            ClientMsg::SetAutoAcceptCode { on } => {
                eprintln!("control: auto-accept {on} from session {session} (not the console) ignored");
                continue;
            }
            ClientMsg::Answer { approval, allow } => {
                let mut g = lock(&shared);
                if let Some(r) = g.approvals.answer(approval, id, allow) {
                    g.resolve(r);
                }
                continue;
            }
        };
        let _ = cmds.send(cmd);
    }
}
