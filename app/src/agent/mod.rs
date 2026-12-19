//! `remote.exe --agent`: the host role without a window. Started by the service
//! in the console session (SYSTEM), or by hand for development. Uses the machine
//! store, serves the control pipe, and routes approvals to the UI clients on it.
pub mod datadir;

use crate::hosts::{self, HostRegistry};
use crate::hostside::{self, FilesMode, HostSide};
use crate::log;
use async_trait::async_trait;
use control::{pipe_name, ControlServer, HostCommand, NetState};
use pairing::Store;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

/// How long sessions get to say `Bye` when the agent is told to stop.
const STOP_GRACE: Duration = Duration::from_millis(1500);
/// Pause before signaling is reconnected after the listener ended.
const RELISTEN_DELAY: Duration = Duration::from_secs(5);

/// Runs the agent until `stop_handle` (an event inherited from the service) is
/// signaled; without one, until the process is killed. Returns the exit code.
pub fn run(stop_handle: Option<isize>) -> i32 {
    let (dir, overridden) = datadir::machine_data_dir();
    let moved = if overridden {
        Vec::new()
    } else {
        match datadir::secure_dir(&dir) {
            Ok(moved) => moved,
            Err(e) => {
                // Never log into a folder that is not secured (a user may control
                // it): no log file yet, so this goes to stderr only. Under the
                // service, its own secure_dir fails first and stops it (exit
                // code 1, event 7024).
                log!("agent: cannot secure {}: {e}", dir.display());
                return 1;
            }
        }
    };
    crate::logfile::init(&dir, "agent.log");
    for aside in moved {
        log!(
            "agent: data folder was not trusted (owner or planted files); moved aside to {}",
            aside.display()
        );
    }
    log!(
        "agent: started, data dir {}{}",
        dir.display(),
        if overridden { " (REMOTE_DATA_DIR)" } else { "" }
    );
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("agent-net")
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            log!("agent: tokio runtime: {e}");
            return 1;
        }
    };
    let code = rt.block_on(agent_main(&dir, stop_handle));
    rt.shutdown_timeout(Duration::from_millis(500));
    log!("agent: exit {code}");
    code
}

/// `WTSGetActiveConsoleSessionId`, `None` while no session is attached.
fn console_session() -> Option<u32> {
    use windows::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId;
    match unsafe { WTSGetActiveConsoleSessionId() } {
        0xFFFF_FFFF => None,
        s => Some(s),
    }
}

async fn agent_main(dir: &std::path::Path, stop_handle: Option<isize>) -> i32 {
    let (pipe, dev_pipe) = pipe_name();
    let (server, mut cmds) = match ControlServer::bind(&pipe, Arc::new(console_session)) {
        Ok(x) => x,
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
            log!("agent: already running");
            return 0;
        }
        Err(e) => {
            log!("agent: cannot serve {pipe}: {e}");
            return 1;
        }
    };
    log!(
        "agent: serving {pipe}{}",
        if dev_pipe { " (REMOTE_PIPE_NAME)" } else { "" }
    );
    // Opened only after the pipe guard: a second agent never touches the store.
    let mut store = match Store::open(dir) {
        Ok(s) => s,
        Err(e) => {
            log!("agent: cannot open store {}: {e}", dir.display());
            return 1;
        }
    };
    hostside::log_settings(&mut store);
    let server = Arc::new(server);
    let store = Arc::new(Mutex::new(store));
    let hosts = Arc::new(Mutex::new(HostRegistry::default()));
    let net = Arc::new(Mutex::new(NetState::Starting));
    // Ctrl+Alt+Del needs LocalSystem; an unelevated dev agent is not.
    let sas = crate::sas::is_local_system();
    let sas_note = if sas {
        "available"
    } else {
        "unavailable (not LocalSystem)"
    };
    log!("agent: Ctrl+Alt+Del {sas_note}");

    let base = HostSide {
        store: store.clone(),
        hosts: hosts.clone(),
        on_change: Arc::new(|| {}),
        sas,
        files: FilesMode::Helper,
        // The agent never touches the clipboard: the user helper does.
        clip: None,
    };
    let publish: Arc<dyn Fn() + Send + Sync> = {
        let (server, base, net) = (server.clone(), base.clone(), net.clone());
        Arc::new(move || {
            let net = net.lock().unwrap().clone();
            server.set_status(base.status(&net));
        })
    };
    publish();
    let side = HostSide {
        on_change: publish.clone(),
        ..base
    };

    let (code_tx, mut code_rx) = mpsc::unbounded_channel();
    let approver = Arc::new(PipeApprover {
        server: server.clone(),
        store: store.clone(),
    });
    let net_task = {
        let (side, publish, net) = (side.clone(), publish.clone(), net.clone());
        tokio::spawn(async move {
            loop {
                let signal = hostside::connect_signal(|state| {
                    match &state {
                        NetState::Ready => log!("net: signaling ready"),
                        NetState::Offline(e) => log!("net: signaling unavailable: {e}"),
                        NetState::Starting => {}
                    }
                    *net.lock().unwrap() = state;
                    publish();
                })
                .await;
                let approver = approver.clone();
                let cfg = hostside::link_config(&side.store.lock().unwrap());
                hostside::serve(
                    side.clone(),
                    signal,
                    approver,
                    cfg,
                    &mut code_rx,
                )
                .await;
                log!("host: stopped listening (signaling ended); reconnecting");
                *net.lock().unwrap() = NetState::Starting;
                publish();
                tokio::time::sleep(RELISTEN_DELAY).await;
            }
        })
    };

    let mut stop = stop_signal(stop_handle);
    loop {
        tokio::select! {
            c = cmds.recv() => match c {
                Some(cmd) => {
                    apply(cmd, &side, &code_tx);
                    publish();
                }
                None => break,
            },
            _ = &mut stop => {
                log!("agent: stop requested");
                break;
            }
        }
    }

    server.shutdown();
    net_task.abort();
    hosts.lock().unwrap().close();
    let until = Instant::now() + STOP_GRACE;
    while !hosts.lock().unwrap().is_empty() && Instant::now() < until {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    0
}

/// Resolves when the service's stop event is signaled; never without one.
fn stop_signal(stop_handle: Option<isize>) -> oneshot::Receiver<()> {
    let (tx, rx) = oneshot::channel();
    match stop_handle {
        Some(h) => {
            let spawned = std::thread::Builder::new()
                .name("agent-stop".into())
                .spawn(move || {
                    use windows::Win32::Foundation::HANDLE;
                    use windows::Win32::System::Threading::{WaitForSingleObject, INFINITE};
                    let r = unsafe { WaitForSingleObject(HANDLE(h as *mut _), INFINITE) };
                    log!("agent: stop event ({:?})", r);
                    let _ = tx.send(());
                });
            if let Err(e) = spawned {
                log!("agent: cannot watch the stop event: {e}");
            }
        }
        None => std::mem::forget(tx), // development: run until killed
    }
    rx
}

/// One command from a UI client.
fn apply(cmd: HostCommand, side: &HostSide, code_tx: &mpsc::UnboundedSender<()>) {
    match cmd {
        HostCommand::RegenerateCode => {
            {
                let mut s = side.store.lock().unwrap();
                s.identity_mut().regenerate_code();
                if let Err(e) = s.save_identity() {
                    log!("store: save identity: {e}");
                }
            }
            log!("host: code regenerated");
            let _ = code_tx.send(());
        }
        HostCommand::RemoveTrusted(id) => {
            match hosts::remove_trusted(&side.store, &side.hosts, &id) {
                Ok(0) => log!("host: removed trusted device {id}"),
                Ok(n) => log!("host: removed trusted device {id}; ended {n} live session(s)"),
                Err(e) => log!("store: remove trusted: {e}"),
            }
        }
        HostCommand::Disconnect(id) => {
            log!("host: disconnect session {id}");
            side.hosts.lock().unwrap().stop(id);
        }
        // Only ever from a UI in the console session: the control server
        // drops the request from any other session.
        HostCommand::SetAutoAcceptCode { on, session } => {
            hostside::set_auto_accept(&side.store, on, &format!("the UI in session {session}"))
        }
    }
}

/// First-registration approvals go to the UI clients on the pipe; with none
/// (sign-in screen, no UI running) the answer is an immediate "no".
pub struct PipeApprover {
    pub server: Arc<ControlServer>,
    pub store: Arc<Mutex<Store>>,
}

#[async_trait]
impl link::Approver for PipeApprover {
    async fn approve(&self, peer_name: &str, peer_id: Uuid) -> bool {
        #[cfg(debug_assertions)]
        if std::env::var("REMOTE_AUTO_APPROVE").as_deref() == Ok("1") {
            log!("host: auto-approved '{peer_name}' ({peer_id}) [REMOTE_AUTO_APPROVE]");
            return true;
        }
        let replaces = self.store.lock().unwrap().find_trusted(&peer_id).is_some();
        log!("host: asking the UI to approve '{peer_name}' ({peer_id})");
        let ok = self.server.ask_approval(peer_name, peer_id, replaces).await;
        log!(
            "host: '{peer_name}' {} (no UI or no answer also denies)",
            if ok { "approved" } else { "denied" }
        );
        ok
    }

    fn auto_accepted(&self, peer_name: &str, peer_id: Uuid, replaces: bool) {
        crate::hostside::log_auto_accepted(peer_name, peer_id, replaces);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hosts::Admit;
    use crate::hostside::tests::sample_trusted;
    use link::Approver;
    use proto::ByeReason;
    use session::HostStop;

    fn side(dir: &std::path::Path) -> HostSide {
        HostSide {
            store: Arc::new(Mutex::new(Store::open(dir).unwrap())),
            hosts: Arc::new(Mutex::new(HostRegistry::default())),
            on_change: Arc::new(|| {}),
            sas: false,
            files: FilesMode::Helper,
            clip: None,
        }
    }

    fn accepted(a: Admit) -> (u64, HostStop) {
        match a {
            Admit::Accepted { id, stop } => (id, stop),
            other => panic!("expected Accepted, got {other:?}"),
        }
    }

    #[test]
    fn regenerate_saves_new_code_and_signals() {
        let dir = tempfile::tempdir().unwrap();
        let side = side(dir.path());
        let before = side.store.lock().unwrap().identity().code.display();
        let (tx, mut rx) = mpsc::unbounded_channel();
        apply(HostCommand::RegenerateCode, &side, &tx);
        let after = side.store.lock().unwrap().identity().code.display();
        assert_ne!(before, after);
        assert_eq!(
            Store::open(dir.path()).unwrap().identity().code.display(),
            after
        );
        assert_eq!(rx.try_recv(), Ok(()));
    }

    #[test]
    fn set_auto_accept_persists_and_shows_in_status() {
        let dir = tempfile::tempdir().unwrap();
        let side = side(dir.path());
        assert!(side.status(&NetState::Ready).auto_accept_code);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let off = HostCommand::SetAutoAcceptCode { on: false, session: 1 };
        apply(off, &side, &tx);
        assert!(!side.status(&NetState::Ready).auto_accept_code);
        assert!(!Store::open(dir.path()).unwrap().auto_accept_code());
        let on = HostCommand::SetAutoAcceptCode { on: true, session: 1 };
        apply(on, &side, &tx);
        assert!(side.status(&NetState::Ready).auto_accept_code);
        assert!(Store::open(dir.path()).unwrap().auto_accept_code());
        // Not a code change: the listener keeps its code subscription.
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn remove_trusted_revokes_live_session() {
        let dir = tempfile::tempdir().unwrap();
        let side = side(dir.path());
        let dev = sample_trusted("노트북");
        side.store.lock().unwrap().add_trusted(dev.clone()).unwrap();
        let (_, stop) = accepted(side.hosts.lock().unwrap().admit(dev.device_id, "노트북"));
        let (tx, _rx) = mpsc::unbounded_channel();
        apply(HostCommand::RemoveTrusted(dev.device_id), &side, &tx);
        assert_eq!(stop.reason(), Some(ByeReason::NotTrusted));
        assert!(side
            .store
            .lock()
            .unwrap()
            .find_trusted(&dev.device_id)
            .is_none());
    }

    #[test]
    fn disconnect_stops_that_session_only() {
        let dir = tempfile::tempdir().unwrap();
        let side = side(dir.path());
        let (id1, s1) = accepted(side.hosts.lock().unwrap().admit(Uuid::new_v4(), "a"));
        let (_, s2) = accepted(side.hosts.lock().unwrap().admit(Uuid::new_v4(), "b"));
        let (tx, _rx) = mpsc::unbounded_channel();
        apply(HostCommand::Disconnect(id1), &side, &tx);
        assert!(s1.is_cancelled());
        assert!(!s2.is_cancelled());
    }

    #[tokio::test]
    async fn approver_with_no_ui_denies_fast() {
        let dir = tempfile::tempdir().unwrap();
        let name = format!(r"\\.\pipe\remote-agent-test-{}", Uuid::new_v4());
        let (server, _cmds) = ControlServer::bind(&name, Arc::new(|| Some(1))).unwrap();
        let approver = PipeApprover {
            server: Arc::new(server),
            store: Arc::new(Mutex::new(Store::open(dir.path()).unwrap())),
        };
        let t = Instant::now();
        assert!(!approver.approve("노트북", Uuid::new_v4()).await);
        assert!(t.elapsed() < Duration::from_secs(1));
    }
}
