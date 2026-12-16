//! Approvals in the UI. Portable: `link::Approver` backed by the UI — the request
//! goes to the UI thread with a oneshot for the answer; `link` applies the 60 s
//! limit (silence = deny); if it gives up first, the dropped receiver makes the
//! dialog's answer a no-op. Service mode: [`service_link`] keeps the control-pipe
//! connection to the agent and turns its prompts into the same requests.
use crate::log;
use crate::state::{AppEvent, ApprovalRequest};
use async_trait::async_trait;
use control::{ClientMsg, ControlClient, ServerMsg, PROTOCOL_VERSION};
use eframe::egui;
use std::collections::HashMap;
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use uuid::Uuid;

/// How often service mode tries the control pipe again.
const SERVICE_RETRY: Duration = Duration::from_secs(1);
/// How long service mode waits quietly before explaining why it cannot connect.
const SERVICE_HINT_AFTER: Duration = Duration::from_secs(5);

/// Shown when the service is installed but not running (stopped, or given up by
/// the SCM after repeated failures).
pub const SERVICE_OFF: &str =
    "ONVIA 서비스가 꺼져 있습니다. 컴퓨터를 다시 시작하거나 설치 파일을 다시 실행하세요.";
/// Shown when the pipe's server is not the service's agent (trust check failed).
pub const SERVICE_UNTRUSTED: &str = "ONVIA 서비스를 확인할 수 없습니다. 설치 파일을 다시 실행해 주세요.";

/// What to tell the user while service mode is not connected: nothing until it
/// has `waited_long` (down for [`SERVICE_HINT_AFTER`]: the agent may just be
/// starting); then [`SERVICE_OFF`] if the service is not running,
/// [`SERVICE_UNTRUSTED`] if it runs but the last attempt failed the trust check
/// (`PermissionDenied`), and nothing while it runs and its agent is merely not
/// up yet.
pub fn service_hint(
    waited_long: bool,
    service_running: bool,
    last_error: Option<std::io::ErrorKind>,
) -> Option<&'static str> {
    if !waited_long {
        None
    } else if !service_running {
        Some(SERVICE_OFF)
    } else if last_error == Some(std::io::ErrorKind::PermissionDenied) {
        Some(SERVICE_UNTRUSTED)
    } else {
        None
    }
}

pub struct UiApprover {
    pub tx: Sender<AppEvent>,
    pub ctx: egui::Context,
}

#[async_trait]
impl link::Approver for UiApprover {
    async fn approve(&self, peer_name: &str, peer_id: Uuid) -> bool {
        #[cfg(debug_assertions)]
        if std::env::var("REMOTE_AUTO_APPROVE").as_deref() == Ok("1") {
            log!("host: auto-approved '{peer_name}' ({peer_id}) [REMOTE_AUTO_APPROVE]");
            return true;
        }
        log!("host: asking the user to approve '{peer_name}' ({peer_id})");
        let (reply, rx) = oneshot::channel();
        let req = ApprovalRequest {
            name: peer_name.to_string(),
            peer_id,
            replaces: false, // filled in by the UI thread from the store
            deadline: Instant::now() + link::APPROVAL_TIMEOUT,
            reply,
        };
        if self.tx.send(AppEvent::Approval(req)).is_err() {
            return false;
        }
        self.ctx.request_repaint();
        let ok = rx.await.unwrap_or(false);
        log!(
            "host: user {} '{peer_name}'",
            if ok { "approved" } else { "denied" }
        );
        ok
    }

    fn auto_accepted(&self, peer_name: &str, peer_id: Uuid, replaces: bool) {
        crate::hostside::log_auto_accepted(peer_name, peer_id, replaces);
    }
}

/// Service mode: connects to the agent's control pipe (retrying every second),
/// forwards status as [`AppEvent::ServiceStatus`] and approval prompts as
/// [`AppEvent::Approval`], and sends the dialog's answer back over the pipe.
/// A prompt the agent closes, or any prompt when the pipe goes away, drops its
/// reply receiver, so `AppState::poll` removes the dialog. While it cannot
/// connect it sends [`AppEvent::ServiceHint`] when [`service_hint`] changes.
pub async fn service_link(
    name: String,
    dev_override: bool,
    tx: Sender<AppEvent>,
    ctx: egui::Context,
) {
    // A development pipe has no service behind it: never "off".
    let running: Arc<dyn Fn() -> bool + Send + Sync> = if dev_override {
        Arc::new(|| true)
    } else {
        Arc::new(|| control::service_running(control::SERVICE_NAME))
    };
    service_link_with(name, dev_override, tx, ctx, SERVICE_HINT_AFTER, running).await
}

/// [`service_link`] with the hint delay and the service check injected (tests).
async fn service_link_with(
    name: String,
    dev_override: bool,
    tx: Sender<AppEvent>,
    ctx: egui::Context,
    hint_after: Duration,
    running: Arc<dyn Fn() -> bool + Send + Sync>,
) {
    let send = |ev: AppEvent| {
        let ok = tx.send(ev).is_ok();
        ctx.request_repaint();
        ok
    };
    let mut last_error: Option<String> = None;
    // Since when the link is down, and the hint the UI shows now.
    let mut down_since = Instant::now();
    let mut shown: Option<&'static str> = None;
    loop {
        match ControlClient::connect(&name, dev_override).await {
            Ok((client, mut rx)) => {
                log!("ui: connected to the host service ({name})");
                last_error = None;
                shown = None; // ServiceUp clears it in the UI
                let client = Arc::new(client);
                if !send(AppEvent::ServiceUp(client.clone())) {
                    return; // the UI is gone
                }
                // Approval id -> task waiting for the dialog's answer (owns the reply receiver).
                let mut pending: HashMap<u64, JoinHandle<()>> = HashMap::new();
                let mut mismatch = false;
                while let Some(m) = rx.recv().await {
                    match m {
                        ServerMsg::Status(s) => {
                            send(AppEvent::ServiceStatus(s));
                        }
                        ServerMsg::Approval(p) => {
                            log!(
                                "host: the service asks to approve '{}' ({})",
                                p.name,
                                p.peer_id
                            );
                            let (reply, answer) = oneshot::channel();
                            let req = ApprovalRequest {
                                name: p.name,
                                peer_id: p.peer_id,
                                replaces: p.replaces,
                                deadline: Instant::now()
                                    + Duration::from_millis(p.timeout_ms as u64),
                                reply,
                            };
                            let (c, approval) = (client.clone(), p.approval);
                            pending.retain(|_, t| !t.is_finished());
                            pending.insert(
                                approval,
                                tokio::spawn(async move {
                                    if let Ok(allow) = answer.await {
                                        log!(
                                            "host: user {} (service)",
                                            if allow { "approved" } else { "denied" }
                                        );
                                        c.send(ClientMsg::Answer { approval, allow });
                                    }
                                }),
                            );
                            send(AppEvent::Approval(req));
                        }
                        ServerMsg::ApprovalClosed { approval } => {
                            // Answered elsewhere or timed out: dropping the receiver closes the dialog.
                            if let Some(t) = pending.remove(&approval) {
                                t.abort();
                            }
                        }
                        ServerMsg::VersionMismatch { server } => {
                            log!("ui: host service speaks protocol {server}, this app {PROTOCOL_VERSION}");
                            mismatch = true;
                        }
                    }
                }
                for (_, t) in pending.drain() {
                    t.abort();
                }
                drop(client);
                down_since = Instant::now();
                log!("ui: host service connection closed");
                if !send(AppEvent::ServiceDown) {
                    return;
                }
                if mismatch {
                    send(AppEvent::ServiceVersionMismatch);
                    return;
                }
            }
            Err(e) => {
                let kind = e.kind();
                let waited_long = down_since.elapsed() >= hint_after;
                let hint = if waited_long {
                    let running = running.clone();
                    let up = tokio::task::spawn_blocking(move || running())
                        .await
                        .unwrap_or(true);
                    service_hint(true, up, Some(kind))
                } else {
                    None
                };
                if hint != shown {
                    if let Some(h) = hint {
                        log!("ui: {h}");
                    }
                    shown = hint;
                    if !send(AppEvent::ServiceHint(hint)) {
                        return;
                    }
                }
                // Logged once per kind of failure, not every second.
                let e = e.to_string();
                if last_error.as_ref() != Some(&e) {
                    log!("ui: host service not reachable ({name}): {e}; retrying every second");
                    last_error = Some(e);
                }
            }
        }
        tokio::time::sleep(SERVICE_RETRY).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use control::{ControlServer, HostStatus, NetState};
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;
    use std::time::Duration;
    use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    use windows::Win32::System::Threading::GetCurrentProcessId;

    fn pipe() -> String {
        format!(r"\\.\pipe\remote-app-test-{}", Uuid::new_v4())
    }

    fn console() -> Arc<dyn Fn() -> Option<u32> + Send + Sync> {
        let mut s = 0;
        unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut s).unwrap() };
        let cell = Arc::new(AtomicU32::new(s));
        Arc::new(move || Some(cell.load(Ordering::SeqCst)))
    }

    fn status(code: &str) -> HostStatus {
        HostStatus {
            code: code.into(),
            trusted: vec![],
            sessions: vec![],
            net: NetState::Ready,
            sas: false,
            auto_accept_code: true,
        }
    }

    /// Next event within `within`, polling the std receiver without blocking the runtime.
    async fn next(rx: &std::sync::mpsc::Receiver<AppEvent>, within: Duration) -> AppEvent {
        let until = tokio::time::Instant::now() + within;
        loop {
            if let Ok(ev) = rx.try_recv() {
                return ev;
            }
            assert!(tokio::time::Instant::now() < until, "no event in time");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn kind(ev: &AppEvent) -> &'static str {
        match ev {
            AppEvent::ServiceUp(_) => "ServiceUp",
            AppEvent::ServiceStatus(_) => "ServiceStatus",
            AppEvent::ServiceDown => "ServiceDown",
            AppEvent::Approval(_) => "Approval",
            AppEvent::ServiceHint(_) => "ServiceHint",
            _ => "other",
        }
    }

    /// Binds a server with a status, starts `service_link` and waits for Up + Status.
    async fn start(
        name: &str,
        code: &str,
    ) -> (Arc<ControlServer>, std::sync::mpsc::Receiver<AppEvent>) {
        let (server, _cmds) = ControlServer::bind(name, console()).unwrap();
        server.set_status(status(code));
        let (tx, rx) = std::sync::mpsc::channel();
        tokio::spawn(service_link(
            name.to_string(),
            true,
            tx,
            egui::Context::default(),
        ));
        let ev = next(&rx, Duration::from_secs(3)).await;
        assert_eq!(kind(&ev), "ServiceUp");
        match next(&rx, Duration::from_secs(3)).await {
            AppEvent::ServiceStatus(s) => assert_eq!(s.code, code),
            ev => panic!("expected ServiceStatus, got {}", kind(&ev)),
        }
        (Arc::new(server), rx)
    }

    async fn approval(rx: &std::sync::mpsc::Receiver<AppEvent>) -> ApprovalRequest {
        match next(rx, Duration::from_secs(3)).await {
            AppEvent::Approval(r) => r,
            ev => panic!("expected Approval, got {}", kind(&ev)),
        }
    }

    #[test]
    fn service_hint_rules() {
        use std::io::ErrorKind::{NotFound, PermissionDenied};
        let (soon, late) = (false, true);
        // The first seconds: no hint whatever happens (the agent may be starting).
        assert_eq!(service_hint(soon, false, Some(NotFound)), None);
        assert_eq!(service_hint(soon, true, Some(PermissionDenied)), None);
        // Service not running: the "off" hint, whatever the last error was.
        assert_eq!(service_hint(late, false, Some(NotFound)), Some(SERVICE_OFF));
        assert_eq!(service_hint(late, false, None), Some(SERVICE_OFF));
        assert_eq!(service_hint(late, false, Some(PermissionDenied)), Some(SERVICE_OFF));
        // Running, but the pipe's server failed the trust check.
        assert_eq!(service_hint(late, true, Some(PermissionDenied)), Some(SERVICE_UNTRUSTED));
        // Running and the pipe not there yet (agent restarting): keep waiting quietly.
        assert_eq!(service_hint(late, true, Some(NotFound)), None);
        assert_eq!(service_hint(late, true, None), None);
    }

    #[tokio::test]
    async fn stopped_service_and_untrusted_server_are_reported() {
        let name = pipe();
        let (tx, rx) = std::sync::mpsc::channel();
        let running = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let r = running.clone();
        tokio::spawn(service_link_with(
            name.clone(),
            false,
            tx,
            egui::Context::default(),
            Duration::from_millis(300),
            Arc::new(move || r.load(Ordering::SeqCst)),
        ));
        match next(&rx, Duration::from_secs(3)).await {
            AppEvent::ServiceHint(Some(m)) => assert_eq!(m, SERVICE_OFF),
            ev => panic!("expected the off hint, got {}", kind(&ev)),
        }
        // Not sent again every second.
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(rx.try_recv().is_err(), "hint repeated");
        // The service runs again (its agent not up yet): the hint goes away.
        running.store(true, Ordering::SeqCst);
        match next(&rx, Duration::from_secs(3)).await {
            AppEvent::ServiceHint(None) => {}
            ev => panic!("expected the hint cleared, got {}", kind(&ev)),
        }
        // A pipe server that is not the service's agent: refused, and said so.
        let (_server, _cmds) = ControlServer::bind(&name, console()).unwrap();
        match next(&rx, Duration::from_secs(3)).await {
            AppEvent::ServiceHint(Some(m)) => assert_eq!(m, SERVICE_UNTRUSTED),
            ev => panic!("expected the untrusted hint, got {}", kind(&ev)),
        }
    }

    #[tokio::test]
    async fn approval_dialog_closes_when_agent_goes_away() {
        let name = pipe();
        let (server, rx) = start(&name, "AAAA-AAAA-AAAA").await;
        let s2 = server.clone();
        let peer = Uuid::new_v4();
        let ask = tokio::spawn(async move { s2.ask_approval("노트북", peer, true).await });
        let req = approval(&rx).await;
        assert_eq!(req.name, "노트북");
        assert_eq!(req.peer_id, peer);
        assert!(req.replaces, "replaces comes from the agent");
        let left = req.deadline.saturating_duration_since(Instant::now());
        assert!(left > Duration::from_secs(55) && left <= Duration::from_secs(60));
        assert!(!req.reply.is_closed());

        server.shutdown();
        drop(server);
        assert!(!ask.await.unwrap(), "the agent side denies");
        let until = Instant::now() + Duration::from_secs(1);
        while !req.reply.is_closed() {
            assert!(
                Instant::now() < until,
                "dialog still open 1 s after the agent left"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let ev = next(&rx, Duration::from_secs(1)).await;
        assert_eq!(kind(&ev), "ServiceDown");
    }

    #[tokio::test]
    async fn reconnects_after_agent_restart() {
        let name = pipe();
        let (server, rx) = start(&name, "AAAA-AAAA-AAAA").await;
        server.shutdown();
        drop(server);
        let ev = next(&rx, Duration::from_secs(2)).await;
        assert_eq!(kind(&ev), "ServiceDown");

        // The old instances close asynchronously: bind again as soon as the name is free.
        let until = Instant::now() + Duration::from_secs(2);
        let (server, _cmds) = loop {
            match ControlServer::bind(&name, console()) {
                Ok(s) => break s,
                Err(e) if Instant::now() < until => {
                    let _ = e;
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(e) => panic!("rebind: {e}"),
            }
        };
        server.set_status(status("BBBB-BBBB-BBBB"));
        let ev = next(&rx, Duration::from_secs(3)).await;
        assert_eq!(kind(&ev), "ServiceUp");
        match next(&rx, Duration::from_secs(3)).await {
            AppEvent::ServiceStatus(s) => assert_eq!(s.code, "BBBB-BBBB-BBBB"),
            ev => panic!("expected ServiceStatus, got {}", kind(&ev)),
        }
    }

    #[tokio::test]
    async fn answer_goes_back_over_the_pipe() {
        let name = pipe();
        let (server, rx) = start(&name, "AAAA-AAAA-AAAA").await;
        let s2 = server.clone();
        let ask =
            tokio::spawn(async move { s2.ask_approval("노트북", Uuid::new_v4(), false).await });
        let req = approval(&rx).await;
        assert!(!req.replaces);
        req.reply.send(true).unwrap();
        let allowed = tokio::time::timeout(Duration::from_secs(3), ask)
            .await
            .unwrap()
            .unwrap();
        assert!(allowed);
    }

    #[tokio::test]
    async fn version_mismatch_stops_retrying() {
        use tokio::net::windows::named_pipe::ServerOptions;
        let name = pipe();
        let mut server = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&name)
            .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        tokio::spawn(service_link(
            name.clone(),
            true,
            tx,
            egui::Context::default(),
        ));
        server.connect().await.unwrap();
        let hello: Option<ClientMsg> = control::read_msg(&mut server).await.unwrap();
        assert!(matches!(hello, Some(ClientMsg::Hello { .. })));
        control::write_msg(&mut server, &ServerMsg::VersionMismatch { server: 999 })
            .await
            .unwrap();
        // A second instance stays open: a retry would connect to it.
        let _next = ServerOptions::new().create(&name).unwrap();
        drop(server);
        assert_eq!(kind(&next(&rx, Duration::from_secs(3)).await), "ServiceUp");
        assert_eq!(
            kind(&next(&rx, Duration::from_secs(3)).await),
            "ServiceDown"
        );
        assert!(matches!(
            next(&rx, Duration::from_secs(3)).await,
            AppEvent::ServiceVersionMismatch
        ));
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(
            rx.try_recv().is_err(),
            "no reconnect after a version mismatch"
        );
    }
}
