//! `remote.exe --service`: the `RemoteDesktopHost` service (LocalSystem). Its only
//! job is to keep one `remote.exe --agent` running in the console session:
//! started at boot, moved on console session changes, restarted with backoff
//! after a crash, stopped with the service. Decisions: [`policy::Supervisor`];
//! process work: [`spawn`].
pub mod policy;
pub mod spawn;

use crate::agent::datadir;
use crate::log;
use policy::{Cmd, Supervisor};
use spawn::Agent;
use std::ffi::OsString;
use std::sync::mpsc;
use std::time::{Duration, Instant};
use windows_service::service::{
    ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::{define_windows_service, service_dispatcher};

/// Periodic check (missed session notifications, due restarts).
const TICK: Duration = Duration::from_secs(1);
/// How long the agent gets to exit after its stop event, on service stop.
const STOP_GRACE: Duration = Duration::from_secs(5);
/// Shorter grace at system shutdown: Windows allows services only ~5 s in all.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(3);
/// `ERROR_FAILED_SERVICE_CONTROLLER_CONNECT`: not started by the SCM.
const ERROR_FAILED_SERVICE_CONTROLLER_CONNECT: i32 = 1063;
/// Service-specific exit code: the machine data folder could not be secured.
const EXIT_DATA_DIR: u32 = 1;
/// Service-specific exit code: the job object for the agent could not be made.
const EXIT_JOB: u32 = 2;

define_windows_service!(ffi_service_main, service_main);

/// Hands the main thread to the SCM dispatcher until the service has stopped.
/// Started by hand (not by the SCM) it fails at once: exit code 1.
pub fn run() -> i32 {
    let (dir, overridden) = datadir::machine_data_dir();
    if overridden {
        // Development only. The real machine folder is secured and opened in
        // `service_main`, i.e. only when really running as the service: a user
        // starting `--service` by hand must not create or touch it.
        crate::logfile::init(&dir, "service.log");
    }
    match service_dispatcher::start(control::SERVICE_NAME, ffi_service_main) {
        Ok(()) => 0,
        Err(windows_service::Error::Winapi(e))
            if e.raw_os_error() == Some(ERROR_FAILED_SERVICE_CONTROLLER_CONNECT) =>
        {
            log!("service: must be started by the Service Control Manager");
            1
        }
        Err(e) => {
            log!("service: dispatcher: {e}");
            1
        }
    }
}

/// Opens `service.log` in the machine data folder. The folder is secured first
/// with the agent's own [`datadir::secure_dir`] (idempotent): the service runs
/// before the agent, and a folder it merely created would carry `%ProgramData%`'s
/// inherited ACL (Users may write) until the agent fixes it; a folder planted by
/// a user would be moved aside only after the service had logged into it. The
/// agent's later `secure_dir` then finds a trusted owner and trusted (SYSTEM- or
/// installer-owned) files, and only reapplies the same owner and DACL, so
/// nothing is moved while `service.log` is open.
///
/// A folder that cannot be secured is fatal: the agent would refuse it too
/// (`agent::run` exits 1), and nothing could be logged there. The service then
/// stops at once with [`EXIT_DATA_DIR`] as its service-specific exit code, which
/// the SCM records in the System event log (event 7024) — the one persistent
/// place left, since logging anywhere else would mean a folder without the
/// machine ACL.
fn init_log() -> Result<(), String> {
    let (dir, overridden) = datadir::machine_data_dir();
    if overridden {
        return Ok(()); // opened in `run`
    }
    match datadir::secure_dir(&dir) {
        Ok(moved) => {
            crate::logfile::init(&dir, "service.log");
            for aside in moved {
                log!(
                    "service: data folder was not trusted (owner or planted files); moved aside to {}",
                    aside.display()
                );
            }
            Ok(())
        }
        Err(e) => Err(format!("cannot secure {}: {e}", dir.display())),
    }
}

fn service_main(_args: Vec<OsString>) {
    let setup = init_log();
    log!("service: started");
    if let Err(e) = serve(setup) {
        log!("service: {e}");
    }
    log!("service: stopped");
}

enum Event {
    /// Stop or shutdown from the SCM (`true` = system shutdown).
    Stop(bool),
    SessionChange,
    /// The agent of this generation exited, with its exit code.
    Exited(u64, Option<u32>),
}

fn status(state: ServiceState, wait_hint: Duration) -> ServiceStatus {
    ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: state,
        controls_accepted: if state == ServiceState::Running {
            ServiceControlAccept::STOP
                | ServiceControlAccept::SHUTDOWN
                | ServiceControlAccept::SESSION_CHANGE
        } else {
            ServiceControlAccept::empty()
        },
        exit_code: ServiceExitCode::Win32(0),
        checkpoint: if state == ServiceState::StopPending {
            1
        } else {
            0
        },
        wait_hint,
        process_id: None,
    }
}

fn console() -> Option<u32> {
    use windows::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId;
    policy::console_session(unsafe { WTSGetActiveConsoleSessionId() })
}

/// The running agent and its generation (to drop exit notices of older ones).
struct Running {
    agent: Agent,
    generation: u64,
}

/// Reports `Stopped` with a service-specific exit code (start-up failure).
fn stop_failed(
    scm: &service_control_handler::ServiceStatusHandle,
    code: u32,
) -> windows_service::Result<()> {
    scm.set_service_status(ServiceStatus {
        exit_code: ServiceExitCode::ServiceSpecific(code),
        ..status(ServiceState::Stopped, Duration::ZERO)
    })
}

fn serve(setup: Result<(), String>) -> windows_service::Result<()> {
    let (tx, rx) = mpsc::channel::<Event>();
    let handler = {
        let tx = tx.clone();
        move |c: ServiceControl| match c {
            ServiceControl::Stop => {
                let _ = tx.send(Event::Stop(false));
                ServiceControlHandlerResult::NoError
            }
            ServiceControl::Shutdown => {
                let _ = tx.send(Event::Stop(true));
                ServiceControlHandlerResult::NoError
            }
            ServiceControl::SessionChange(_) => {
                let _ = tx.send(Event::SessionChange);
                ServiceControlHandlerResult::NoError
            }
            ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
            _ => ServiceControlHandlerResult::NotImplemented,
        }
    };
    let scm = service_control_handler::register(control::SERVICE_NAME, handler)?;
    if let Err(e) = setup {
        log!("service: {e}; stopping (exit code {EXIT_DATA_DIR})");
        return stop_failed(&scm, EXIT_DATA_DIR);
    }
    // Held until this function returns, i.e. after the last agent was stopped
    // (with its full grace); see `spawn::Job`.
    let job = match spawn::Job::new() {
        Ok(j) => j,
        Err(e) => {
            log!("service: job object: {e}; stopping (exit code {EXIT_JOB})");
            return stop_failed(&scm, EXIT_JOB);
        }
    };
    scm.set_service_status(status(ServiceState::Running, Duration::ZERO))?;

    let mut sup = Supervisor::new();
    let mut current: Option<Running> = None;
    let mut generation = 0u64;
    let mut grace = STOP_GRACE;
    loop {
        let event = rx.recv_timeout(TICK);
        let now = Instant::now();
        let console = console();
        let cmd = match event {
            Ok(Event::Stop(shutdown)) => {
                log!(
                    "service: {} requested",
                    if shutdown { "shutdown" } else { "stop" }
                );
                if shutdown {
                    grace = SHUTDOWN_GRACE;
                }
                // Agent grace + the kill wait + margin.
                let hint = grace + Duration::from_secs(3);
                if let Err(e) = scm.set_service_status(status(ServiceState::StopPending, hint)) {
                    log!("service: report stop pending: {e}");
                }
                sup.on_stop_requested()
            }
            Ok(Event::SessionChange) => sup.on_console(console, now),
            Ok(Event::Exited(g, code)) => {
                if current.as_ref().is_some_and(|r| r.generation == g) {
                    let r = current.take().expect("checked");
                    log!(
                        "service: agent in session {} exited ({code:?})",
                        r.agent.session
                    );
                    drop(r); // closes the handles
                    sup.on_exited(now);
                }
                sup.on_tick(console, now)
            }
            Err(mpsc::RecvTimeoutError::Timeout) => match sup.on_console(console, now) {
                Cmd::None => sup.on_tick(console, now),
                c => c,
            },
            Err(mpsc::RecvTimeoutError::Disconnected) => break, // never: `tx` is held here
        };
        match cmd {
            Cmd::Start(session) => {
                generation += 1;
                match spawn::start_agent(session, &job) {
                    Ok(agent) => {
                        log!("service: agent started in session {session}");
                        let tx = tx.clone();
                        let g = generation;
                        if let Err(e) = spawn::on_exit(&agent, move |code| {
                            let _ = tx.send(Event::Exited(g, code));
                        }) {
                            // Without a watcher a crash would go unnoticed.
                            log!("service: cannot watch the agent: {e}");
                            let _ = spawn::stop_agent(agent, grace);
                            sup.on_exited(now);
                        } else {
                            if let Err(e) = spawn::on_sas(&agent, || match crate::sas::send_sas() {
                                Ok(()) => log!("service: Ctrl+Alt+Del sent"),
                                Err(e) => log!("service: Ctrl+Alt+Del failed: {e}"),
                            }) {
                                log!("service: cannot watch for Ctrl+Alt+Del requests: {e}");
                            }
                            sup.on_started(session, now);
                            current = Some(Running {
                                agent,
                                generation: g,
                            });
                        }
                    }
                    Err(e) => {
                        log!("service: cannot start the agent in session {session}: {e}");
                        sup.on_exited(now);
                    }
                }
            }
            Cmd::Stop => {
                if let Some(r) = current.take() {
                    let session = r.agent.session;
                    let code = spawn::stop_agent(r.agent, grace);
                    log!("service: agent in session {session} stopped ({code:?})");
                }
                sup.on_exited(Instant::now());
            }
            Cmd::None => {}
        }
        if matches!(event, Ok(Event::Stop(_))) {
            break;
        }
    }
    // A stop that came while nothing ran, or after the loop broke otherwise.
    if let Some(r) = current.take() {
        let _ = spawn::stop_agent(r.agent, grace);
    }
    scm.set_service_status(status(ServiceState::Stopped, Duration::ZERO))?;
    drop(job);
    Ok(())
}
