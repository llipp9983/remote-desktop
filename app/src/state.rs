//! App state and the background network runtime. The UI thread never awaits:
//! it spawns work on the tokio runtime and receives results as [`AppEvent`]s
//! (drained once per UI pass in [`AppState::poll`]).
use crate::approve::UiApprover;
use crate::clipsync::{ClipBridge, ClipOffers, FetchHandler};
use crate::hosts::HostRegistry;
use crate::hostside::{self, HostSide};
use crate::log;
use crate::mode::HostMode;
use control::{ClientMsg, ControlClient, HostStatus, NetState};
use eframe::egui;
use link::{ConnectError, Link, LinkConfig};
use pairing::{Peer, Store};
use proto::DeviceCode;
use session::ViewerSession;
use signal::Signal;
use std::collections::{HashMap, VecDeque};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot, Notify};
use tokio::task::JoinHandle;
use uuid::Uuid;

/// Online check cadence and per-probe limit.
const PROBE_INTERVAL: Duration = Duration::from_secs(10);
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// A first-registration request waiting for the user's answer.
pub struct ApprovalRequest {
    pub name: String,
    pub peer_id: Uuid,
    /// The device id is already registered (approving replaces that entry).
    pub replaces: bool,
    pub deadline: Instant,
    pub reply: oneshot::Sender<bool>,
}

/// A connection attempt in progress (code or saved peer).
pub struct Connecting {
    pub attempt: u64,
    /// `Some(name)` for a saved peer, `None` for a code.
    pub peer_name: Option<String>,
    pub waiting_approval: bool,
    task: JoinHandle<()>,
}

/// A viewer session that just connected; the UI opens a window for it.
pub struct NewSession {
    /// The connect attempt that produced it.
    pub attempt: u64,
    pub session: ViewerSession,
    pub peer_id: Uuid,
    pub name: String,
    /// The session's clipboard sync (the window keeps it; `None` = no
    /// clipboard here).
    pub clip: Option<ClipBridge>,
    /// The host's sound in this session (the window sets its volume).
    pub sound: Arc<crate::sound::Sound>,
}

/// Hidden command-line options for smoke tests (`--connect <CODE>`, `--connect-saved`).
/// Debug builds only: release never constructs one.
#[cfg_attr(not(debug_assertions), allow(dead_code))]
pub enum AutoConnect {
    Code(DeviceCode),
    /// The first saved peer.
    Saved,
}

pub enum AppEvent {
    Ready {
        signal: Arc<dyn Signal>,
        cfg: LinkConfig,
    },
    SignalError(String),
    Approval(ApprovalRequest),
    /// A host session started or ended (the banner reads [`AppState::hosts`]).
    HostsChanged,
    WaitingApproval {
        attempt: u64,
    },
    Connected {
        attempt: u64,
        new: NewSession,
    },
    ConnectFailed {
        attempt: u64,
        msg: String,
    },
    Online(HashMap<Uuid, bool>),
    /// Service mode: connected to the agent's control pipe.
    ServiceUp(Arc<ControlClient>),
    /// Service mode: the agent's latest status.
    ServiceStatus(HostStatus),
    /// Service mode: the pipe closed (agent stopped, restarted or crashed).
    ServiceDown,
    /// Service mode: the agent speaks another protocol version; retrying stopped.
    ServiceVersionMismatch,
    /// Service mode, not connected for a while: why (`None` = nothing to say).
    ServiceHint(Option<&'static str>),
}

/// Shown where the network error goes when the agent is a different version.
pub const SERVICE_VERSION_MISMATCH: &str =
    "ONVIA 서비스와 버전이 다릅니다. 설치 파일을 다시 실행하세요";

/// Who runs the host side.
pub enum HostLink {
    /// Portable: this process hosts (store + registry here).
    Local {
        hosts: Arc<Mutex<HostRegistry>>,
        code_changed: mpsc::UnboundedSender<()>,
    },
    /// Service mode: the agent hosts; `tx` while the pipe is up.
    Service {
        tx: Option<Arc<ControlClient>>,
        status: Option<HostStatus>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceState {
    Connecting,
    Connected,
}

/// What the home screen shows for this PC's host side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostView {
    /// `None` while the agent is not connected (or has not reported yet).
    pub code: Option<String>,
    pub trusted: Vec<(Uuid, String)>,
    /// (session id, viewer name) of everyone controlling this PC.
    pub sessions: Vec<(u64, String)>,
    /// `None` in portable mode.
    pub service: Option<ServiceState>,
    /// New devices connect by code alone (no approval prompt).
    pub auto_accept_code: bool,
}

/// Service mode view: the last status, but only while the pipe is up, so nothing
/// stale (a [끊기] on a gone session id) shows while reconnecting.
fn host_view_from_status(s: Option<&HostStatus>, connected: bool) -> HostView {
    match s.filter(|_| connected) {
        Some(s) => HostView {
            code: Some(s.code.clone()),
            trusted: s
                .trusted
                .iter()
                .map(|t| (t.device_id, t.name.clone()))
                .collect(),
            sessions: s.sessions.iter().map(|v| (v.id, v.name.clone())).collect(),
            service: Some(ServiceState::Connected),
            auto_accept_code: s.auto_accept_code,
        },
        None => HostView {
            code: None,
            trusted: Vec::new(),
            sessions: Vec::new(),
            service: Some(ServiceState::Connecting),
            // Unknown until the agent reports; the setting is not shown meanwhile.
            auto_accept_code: true,
        },
    }
}

pub struct AppState {
    rt: tokio::runtime::Runtime,
    pub store: Arc<Mutex<Store>>,
    ctx: egui::Context,
    tx: Sender<AppEvent>,
    rx: Receiver<AppEvent>,
    net: Option<(Arc<dyn Signal>, LinkConfig)>,
    pub net_error: Option<String>,
    /// Service mode: why the agent cannot be used (shown instead of "연결하는 중").
    pub service_error: Option<String>,
    probe_now: Arc<Notify>,
    pub approvals: VecDeque<ApprovalRequest>,
    host: HostLink,
    pub connecting: Option<Connecting>,
    pub connect_error: Option<String>,
    pub online: HashMap<Uuid, bool>,
    pub new_sessions: Vec<NewSession>,
    /// Smoke-test hook: connect as soon as the network is ready.
    #[cfg_attr(not(debug_assertions), allow(dead_code))]
    auto_connect: Option<AutoConnect>,
    next_id: u64,
    /// This process's clipboard thread (viewer sessions, and the portable
    /// host's sessions); `None` = no clipboard sync.
    clip: Option<clip::Clipboard>,
}

fn send(tx: &Sender<AppEvent>, ctx: &egui::Context, ev: AppEvent) {
    if tx.send(ev).is_ok() {
        ctx.request_repaint();
    }
}

impl AppState {
    /// `pipe` = control pipe name and whether it is a development override.
    pub fn new(
        store: Store,
        ctx: egui::Context,
        auto_connect: Option<AutoConnect>,
        mode: HostMode,
        pipe: (String, bool),
    ) -> AppState {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_name("remote-net")
            .build()
            .expect("tokio runtime");
        let store = Arc::new(Mutex::new(store));
        let clip = crate::clipsync::start_clipboard("app");
        let (tx, rx) = std::sync::mpsc::channel();
        let probe_now = Arc::new(Notify::new());
        let (host, local) = match mode {
            HostMode::Portable => {
                let (code_changed, code_rx) = mpsc::unbounded_channel();
                let hosts = Arc::new(Mutex::new(HostRegistry::default()));
                let local = Some((hosts.clone(), code_rx));
                (
                    HostLink::Local {
                        hosts,
                        code_changed,
                    },
                    local,
                )
            }
            HostMode::Service => {
                let (name, dev) = pipe;
                rt.spawn(crate::approve::service_link(
                    name,
                    dev,
                    tx.clone(),
                    ctx.clone(),
                ));
                (
                    HostLink::Service {
                        tx: None,
                        status: None,
                    },
                    None,
                )
            }
        };
        rt.spawn(net_main(
            store.clone(),
            local,
            tx.clone(),
            ctx.clone(),
            probe_now.clone(),
            clip.clone(),
        ));
        AppState {
            rt,
            store,
            ctx,
            tx,
            rx,
            net: None,
            net_error: None,
            service_error: None,
            probe_now,
            approvals: VecDeque::new(),
            host,
            connecting: None,
            connect_error: None,
            online: HashMap::new(),
            new_sessions: Vec::new(),
            auto_connect,
            next_id: 1,
            clip,
        }
    }

    /// The network runtime, for work a session window starts (file sends).
    pub fn rt_handle(&self) -> tokio::runtime::Handle {
        self.rt.handle().clone()
    }

    pub fn next_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    pub fn is_ready(&self) -> bool {
        self.net.is_some()
    }

    /// Drains background events. Returns `true` if a new approval request arrived
    /// (the caller brings the main window to the front).
    pub fn poll(&mut self) -> bool {
        let mut new_approval = false;
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                AppEvent::Ready { signal, cfg } => {
                    log!(
                        "net: signaling ready ({} STUN servers)",
                        cfg.stun_servers.len()
                    );
                    self.net = Some((signal, cfg));
                    self.net_error = None;
                    #[cfg(debug_assertions)]
                    match self.auto_connect.take() {
                        Some(AutoConnect::Code(code)) => {
                            log!("viewer: --connect (code given)");
                            self.connect_code(code);
                        }
                        Some(AutoConnect::Saved) => {
                            let first = self.store.lock().unwrap().peers().first().cloned();
                            match first {
                                Some(p) => {
                                    log!("viewer: --connect-saved '{}'", p.display_name());
                                    self.connect_saved(p);
                                }
                                None => log!("viewer: --connect-saved: no saved peers"),
                            }
                        }
                        None => {}
                    }
                }
                AppEvent::SignalError(e) => {
                    log!("net: signaling unavailable: {e}");
                    self.net_error = Some(e);
                }
                AppEvent::Approval(mut req) => {
                    // The agent computes `replaces` from its own store.
                    if matches!(self.host, HostLink::Local { .. }) {
                        req.replaces = self
                            .store
                            .lock()
                            .unwrap()
                            .find_trusted(&req.peer_id)
                            .is_some();
                    }
                    self.approvals.push_back(req);
                    new_approval = true;
                }
                AppEvent::HostsChanged => {}
                AppEvent::WaitingApproval { attempt } => {
                    if let Some(c) = self.connecting.as_mut().filter(|c| c.attempt == attempt) {
                        c.waiting_approval = true;
                    }
                }
                AppEvent::Connected { attempt, new } => {
                    if self
                        .connecting
                        .as_ref()
                        .is_some_and(|c| c.attempt == attempt)
                    {
                        self.connecting = None;
                        self.new_sessions.push(new);
                        self.probe_now.notify_one(); // a code connect adds a peer card
                    } else {
                        new.session.close(); // cancelled meanwhile
                    }
                }
                AppEvent::ConnectFailed { attempt, msg } => {
                    if self
                        .connecting
                        .as_ref()
                        .is_some_and(|c| c.attempt == attempt)
                    {
                        log!("viewer: connect failed: {msg}");
                        self.connecting = None;
                        self.connect_error = Some(msg);
                    }
                }
                AppEvent::Online(map) => self.online = map,
                AppEvent::ServiceUp(client) => {
                    if let HostLink::Service { tx, .. } = &mut self.host {
                        *tx = Some(client);
                    }
                    self.service_error = None;
                }
                AppEvent::ServiceStatus(s) => {
                    if let HostLink::Service { status, .. } = &mut self.host {
                        *status = Some(s);
                    }
                }
                AppEvent::ServiceDown => {
                    if let HostLink::Service { tx, status } = &mut self.host {
                        *tx = None;
                        *status = None;
                    }
                }
                AppEvent::ServiceVersionMismatch => {
                    self.service_error = Some(SERVICE_VERSION_MISMATCH.to_string());
                }
                AppEvent::ServiceHint(hint) => {
                    self.service_error = hint.map(str::to_string);
                }
            }
        }
        // Answered or expired requests leave the queue.
        self.approvals
            .retain(|a| !a.reply.is_closed() && Instant::now() < a.deadline);
        new_approval
    }

    pub fn answer_approval(&mut self, allow: bool) {
        if let Some(a) = self.approvals.pop_front() {
            let _ = a.reply.send(allow);
        }
    }

    /// Sends a command to the agent if the pipe is up (service mode only).
    fn send_service(&self, m: ClientMsg) {
        match &self.host {
            HostLink::Service { tx: Some(c), .. } => c.send(m),
            HostLink::Service { tx: None, .. } => log!("ui: service not connected; {m:?} dropped"),
            HostLink::Local { .. } => {}
        }
    }

    /// Regenerates this PC's code; old code stops working for new registrations.
    pub fn regenerate_code(&mut self) {
        let HostLink::Local { code_changed, .. } = &self.host else {
            self.send_service(ClientMsg::RegenerateCode);
            return;
        };
        let mut s = self.store.lock().unwrap();
        s.identity_mut().regenerate_code();
        if let Err(e) = s.save_identity() {
            log!("store: save identity: {e}");
        }
        let _ = code_changed.send(());
    }

    /// Host setting: `true` = a new device that knows the code connects without
    /// asking. Saved here (portable) or by the agent (service mode).
    pub fn set_auto_accept_code(&mut self, on: bool) {
        match &self.host {
            HostLink::Local { .. } => crate::hostside::set_auto_accept(&self.store, on, "this app"),
            HostLink::Service { .. } => self.send_service(ClientMsg::SetAutoAcceptCode { on }),
        }
    }

    pub fn connect_code(&mut self, code: DeviceCode) {
        self.start_connect(None, move |store, signal, cfg, waiting| {
            Box::pin(
                async move { link::viewer_connect_code(&store, signal, &code, waiting, cfg).await },
            )
        });
    }

    pub fn connect_saved(&mut self, peer: Peer) {
        let name = peer.display_name().to_string();
        self.start_connect(Some(name), move |store, signal, cfg, _waiting| {
            Box::pin(async move { link::viewer_connect_saved(&store, signal, &peer, cfg).await })
        });
    }

    fn start_connect<F>(&mut self, peer_name: Option<String>, f: F)
    where
        F: FnOnce(
                Arc<Mutex<Store>>,
                Arc<dyn Signal>,
                LinkConfig,
                Box<dyn Fn() + Send + Sync>,
            ) -> ConnectFuture
            + Send
            + 'static,
    {
        self.cancel_connect();
        self.connect_error = None;
        let Some((signal, cfg)) = self.net.clone() else {
            self.connect_error = Some(match &self.net_error {
                Some(_) => "인터넷에 연결할 수 없습니다. 잠시 후 다시 시도하세요".to_string(),
                None => "연결 준비 중입니다. 잠시 후 다시 시도하세요".to_string(),
            });
            return;
        };
        let attempt = self.next_id();
        let (tx, ctx, store) = (self.tx.clone(), self.ctx.clone(), self.store.clone());
        let store_names = store.clone();
        let clip = self.clip.clone();
        let task = self.rt.spawn(async move {
            let (wtx, wctx) = (tx.clone(), ctx.clone());
            let waiting: Box<dyn Fn() + Send + Sync> = Box::new(move || {
                log!("viewer: waiting for the host's approval");
                send(&wtx, &wctx, AppEvent::WaitingApproval { attempt });
            });
            let result: Result<Link, ConnectError> = f(store, signal, cfg, waiting).await;
            let ev = match result {
                Ok(link) => {
                    let peer_id = link.peer_id;
                    log!("viewer: connected to '{}' ({peer_id})", link.peer_name);
                    // Window title: the local alias if this user gave one.
                    let name = store_names
                        .lock()
                        .unwrap()
                        .peers()
                        .iter()
                        .find(|p| p.device_id == peer_id)
                        .map(|p| p.display_name().to_string())
                        .unwrap_or_else(|| link.peer_name.clone());
                    // With a clipboard: text and files both ways. The host
                    // opens `Fetch` streams to paste files copied here,
                    // served from this session's offers.
                    let offers = ClipOffers::default();
                    let sound = Arc::new(crate::sound::Sound::new());
                    use proto::features::{ALL, AUDIO, PUSH, SET_FPS};
                    let (features, fetch) = match clip.is_some() {
                        true => (ALL, Some(FetchHandler(offers.clone()))),
                        // No clipboard here, and the viewer never takes
                        // pushes either way; PUSH is announced anyway, as
                        // before sound and frame rates existed.
                        false => (PUSH | AUDIO | SET_FPS, None),
                    };
                    let handler = Some(Arc::new(crate::sound::ViewerHandler {
                        fetch,
                        sound: sound.clone(),
                    }) as Arc<dyn session::StreamHandler>);
                    match ViewerSession::start_with(link, features, handler).await {
                        Ok(session) => AppEvent::Connected {
                            attempt,
                            new: NewSession {
                                attempt,
                                clip: clip.map(|c| ClipBridge::for_viewer(c, session.streams(), offers)),
                                session,
                                peer_id,
                                name,
                                sound,
                            },
                        },
                        Err(e) => AppEvent::ConnectFailed {
                            attempt,
                            msg: e.to_string(),
                        },
                    }
                }
                Err(e) => AppEvent::ConnectFailed {
                    attempt,
                    msg: e.to_string(),
                },
            };
            send(&tx, &ctx, ev);
        });
        self.connecting = Some(Connecting {
            attempt,
            peer_name,
            waiting_approval: false,
            task,
        });
    }

    /// The attempt in progress, if any.
    pub fn connect_attempt(&self) -> Option<u64> {
        self.connecting.as_ref().map(|c| c.attempt)
    }

    pub fn cancel_connect(&mut self) {
        if let Some(c) = self.connecting.take() {
            c.task.abort();
        }
    }

    /// Peer by id (for [다시 연결]).
    pub fn peer(&self, id: &Uuid) -> Option<Peer> {
        self.store
            .lock()
            .unwrap()
            .peers()
            .iter()
            .find(|p| &p.device_id == id)
            .cloned()
    }

    pub fn rename_peer(&mut self, id: &Uuid, name: &str) {
        if let Err(e) = self.store.lock().unwrap().rename_peer(id, name) {
            log!("store: rename peer: {e}");
        }
    }

    pub fn remove_peer(&mut self, id: &Uuid) {
        if let Err(e) = self.store.lock().unwrap().remove_peer(id) {
            log!("store: remove peer: {e}");
        }
        self.online.remove(id);
    }

    /// The device can no longer connect, and its live sessions end at once.
    pub fn remove_trusted(&mut self, id: &Uuid) {
        let HostLink::Local { hosts, .. } = &self.host else {
            self.send_service(ClientMsg::RemoveTrusted { device_id: *id });
            return;
        };
        match crate::hosts::remove_trusted(&self.store, hosts, id) {
            Ok(0) => log!("host: removed trusted device {id}"),
            Ok(n) => log!("host: removed trusted device {id}; ended {n} live session(s)"),
            Err(e) => log!("store: remove trusted: {e}"),
        }
    }

    /// Code, trusted devices and live host sessions: from this process's store and
    /// registry (portable) or from the agent's last status (service mode).
    pub fn host_view(&self) -> HostView {
        match &self.host {
            HostLink::Local { hosts, .. } => {
                let sessions = hosts.lock().unwrap().list();
                let s = self.store.lock().unwrap();
                HostView {
                    code: Some(s.identity().code.display()),
                    trusted: s
                        .trusted()
                        .iter()
                        .map(|t| (t.device_id, t.name.clone()))
                        .collect(),
                    sessions,
                    service: None,
                    auto_accept_code: s.auto_accept_code(),
                }
            }
            HostLink::Service { tx, status } => {
                host_view_from_status(status.as_ref(), tx.is_some())
            }
        }
    }

    /// App exit: ends host sessions (they say `Bye`) and gives them, and any viewer
    /// sessions just closed, a moment to deliver it before the runtime is dropped.
    /// In service mode the agent's sessions are not this process's to end.
    pub fn shutdown(&mut self, viewers_closed: bool) {
        if let HostLink::Local { hosts, .. } = &self.host {
            let hosts = hosts.clone();
            hosts.lock().unwrap().close();
            let until = Instant::now() + Duration::from_millis(1500);
            while !hosts.lock().unwrap().is_empty() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(20));
                self.poll();
            }
        }
        if viewers_closed {
            std::thread::sleep(Duration::from_millis(300));
        }
    }

    pub fn disconnect_host(&mut self, id: u64) {
        match &self.host {
            HostLink::Local { hosts, .. } => hosts.lock().unwrap().stop(id),
            HostLink::Service { .. } => self.send_service(ClientMsg::Disconnect { session: id }),
        }
    }
}

type ConnectFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<Link, ConnectError>> + Send>>;

/// Startup: connect to the MQTT brokers (retrying), probe peers every 10 s and,
/// in portable mode (`local` = registry + code-change receiver), host forever.
/// In service mode the agent hosts; this signaling is only for the viewer side.
/// STUN names are resolved per session by `link`.
async fn net_main(
    store: Arc<Mutex<Store>>,
    local: Option<(Arc<Mutex<HostRegistry>>, mpsc::UnboundedReceiver<()>)>,
    tx: Sender<AppEvent>,
    ctx: egui::Context,
    probe_now: Arc<Notify>,
    clip: Option<clip::Clipboard>,
) {
    let cfg = hostside::link_config(&store.lock().unwrap());
    let signal = hostside::connect_signal(|state| {
        if let NetState::Offline(e) = state {
            send(&tx, &ctx, AppEvent::SignalError(e));
        }
    })
    .await;
    send(
        &tx,
        &ctx,
        AppEvent::Ready {
            signal: signal.clone(),
            cfg: cfg.clone(),
        },
    );
    tokio::spawn(probe_loop(
        store.clone(),
        signal.clone(),
        tx.clone(),
        ctx.clone(),
        probe_now,
    ));

    let Some((hosts, mut code_rx)) = local else {
        return;
    };
    let approver = Arc::new(UiApprover {
        tx: tx.clone(),
        ctx: ctx.clone(),
    });
    let on_change: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        send(&tx, &ctx, AppEvent::HostsChanged);
    });
    let side = HostSide {
        store,
        hosts,
        on_change,
        sas: false,
        files: hostside::FilesMode::Local,
        clip,
    };
    hostside::serve(side, signal, approver, cfg, &mut code_rx).await;
}

async fn probe_loop(
    store: Arc<Mutex<Store>>,
    signal: Arc<dyn Signal>,
    tx: Sender<AppEvent>,
    ctx: egui::Context,
    probe_now: Arc<Notify>,
) {
    loop {
        let (me, peers) = {
            let s = store.lock().unwrap();
            (s.identity().clone(), s.peers().to_vec())
        };
        let mut set = tokio::task::JoinSet::new();
        for p in peers {
            let (signal, me) = (signal.clone(), me.clone());
            set.spawn(async move {
                (
                    p.device_id,
                    link::probe_online(signal, &me, &p, PROBE_TIMEOUT).await,
                )
            });
        }
        let mut map = HashMap::new();
        while let Some(r) = set.join_next().await {
            if let Ok((id, up)) = r {
                map.insert(id, up);
            }
        }
        send(&tx, &ctx, AppEvent::Online(map));
        tokio::select! {
            _ = tokio::time::sleep(PROBE_INTERVAL) => {}
            _ = probe_now.notified() => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use control::{SessionView, TrustedView};

    fn status() -> HostStatus {
        HostStatus {
            code: "ABCD-EFGH-JKLM".into(),
            trusted: vec![TrustedView {
                device_id: Uuid::from_u128(7),
                name: "노트북".into(),
            }],
            sessions: vec![SessionView {
                id: 4,
                name: "데스크톱".into(),
            }],
            net: NetState::Ready,
            sas: false,
            auto_accept_code: false,
        }
    }

    #[test]
    fn view_before_first_status_has_no_code() {
        let v = host_view_from_status(None, false);
        assert_eq!(v.code, None);
        assert!(matches!(v.service, Some(ServiceState::Connecting)));
        // Connected but no status yet: still nothing to show.
        let v = host_view_from_status(None, true);
        assert_eq!(v.code, None);
        assert!(matches!(v.service, Some(ServiceState::Connecting)));
    }

    #[test]
    fn view_mirrors_status() {
        let s = status();
        let v = host_view_from_status(Some(&s), true);
        assert_eq!(v.code.as_deref(), Some("ABCD-EFGH-JKLM"));
        assert_eq!(v.trusted, vec![(Uuid::from_u128(7), "노트북".to_string())]);
        assert_eq!(v.sessions, vec![(4, "데스크톱".to_string())]);
        assert_eq!(v.service, Some(ServiceState::Connected));
        assert!(!v.auto_accept_code);
        let on = HostStatus {
            auto_accept_code: true,
            ..s
        };
        assert!(host_view_from_status(Some(&on), true).auto_accept_code);
    }

    #[test]
    fn view_after_disconnect_keeps_nothing_stale() {
        let s = status();
        let v = host_view_from_status(Some(&s), false);
        assert_eq!(v.code, None);
        assert!(v.sessions.is_empty());
        assert!(v.trusted.is_empty());
        assert_eq!(v.service, Some(ServiceState::Connecting));
    }
}
