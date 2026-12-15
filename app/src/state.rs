//! App state and the background network runtime. The UI thread never awaits:
//! it spawns work on the tokio runtime and receives results as [`AppEvent`]s
//! (drained once per UI pass in [`AppState::poll`]).
use crate::approve::UiApprover;
use crate::hosts::{Admit, HostRegistry};
use crate::log;
use eframe::egui;
use link::{ConnectError, Link, LinkConfig};
use pairing::{Peer, Store};
use proto::ByeReason;
use proto::DeviceCode;
use session::{DesktopSource, FrameSource, HostStop, ViewerSession};
use signal::{default_brokers, MqttSignal, Signal};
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
const SIGNAL_RETRY: Duration = Duration::from_secs(5);
/// Host capture settings (display 0, 60 fps, 20 Mbps = "자동").
const HOST_FPS: u32 = 60;
const HOST_KBPS: u32 = 20_000;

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
}

pub struct AppState {
    rt: tokio::runtime::Runtime,
    pub store: Arc<Mutex<Store>>,
    ctx: egui::Context,
    tx: Sender<AppEvent>,
    rx: Receiver<AppEvent>,
    net: Option<(Arc<dyn Signal>, LinkConfig)>,
    pub net_error: Option<String>,
    code_changed: mpsc::UnboundedSender<()>,
    probe_now: Arc<Notify>,
    pub approvals: VecDeque<ApprovalRequest>,
    /// Sessions in which someone controls this PC (shared with the network task).
    pub hosts: Arc<Mutex<HostRegistry>>,
    pub connecting: Option<Connecting>,
    pub connect_error: Option<String>,
    pub online: HashMap<Uuid, bool>,
    pub new_sessions: Vec<NewSession>,
    /// Smoke-test hook: connect as soon as the network is ready.
    #[cfg_attr(not(debug_assertions), allow(dead_code))]
    auto_connect: Option<AutoConnect>,
    next_id: u64,
}

fn send(tx: &Sender<AppEvent>, ctx: &egui::Context, ev: AppEvent) {
    if tx.send(ev).is_ok() {
        ctx.request_repaint();
    }
}

impl AppState {
    pub fn new(store: Store, ctx: egui::Context, auto_connect: Option<AutoConnect>) -> AppState {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_name("remote-net")
            .build()
            .expect("tokio runtime");
        let store = Arc::new(Mutex::new(store));
        let (tx, rx) = std::sync::mpsc::channel();
        let (code_changed, code_rx) = mpsc::unbounded_channel();
        let probe_now = Arc::new(Notify::new());
        let hosts = Arc::new(Mutex::new(HostRegistry::default()));
        rt.spawn(net_main(
            store.clone(),
            hosts.clone(),
            tx.clone(),
            ctx.clone(),
            code_rx,
            probe_now.clone(),
        ));
        AppState {
            rt,
            store,
            ctx,
            tx,
            rx,
            net: None,
            net_error: None,
            code_changed,
            probe_now,
            approvals: VecDeque::new(),
            hosts,
            connecting: None,
            connect_error: None,
            online: HashMap::new(),
            new_sessions: Vec::new(),
            auto_connect,
            next_id: 1,
        }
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
                    req.replaces = self
                        .store
                        .lock()
                        .unwrap()
                        .find_trusted(&req.peer_id)
                        .is_some();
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

    /// Regenerates this PC's code; old code stops working for new registrations.
    pub fn regenerate_code(&mut self) {
        let mut s = self.store.lock().unwrap();
        s.identity_mut().regenerate_code();
        if let Err(e) = s.save_identity() {
            log!("store: save identity: {e}");
        }
        let _ = self.code_changed.send(());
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
                    match ViewerSession::start(link).await {
                        Ok(session) => AppEvent::Connected {
                            attempt,
                            new: NewSession {
                                attempt,
                                session,
                                peer_id,
                                name,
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
        match crate::hosts::remove_trusted(&self.store, &self.hosts, id) {
            Ok(0) => log!("host: removed trusted device {id}"),
            Ok(n) => log!("host: removed trusted device {id}; ended {n} live session(s)"),
            Err(e) => log!("store: remove trusted: {e}"),
        }
    }

    /// (id, viewer name) of every session controlling this PC.
    pub fn host_sessions(&self) -> Vec<(u64, String)> {
        self.hosts.lock().unwrap().list()
    }

    /// App exit: ends host sessions (they say `Bye`) and gives them, and any viewer
    /// sessions just closed, a moment to deliver it before the runtime is dropped.
    pub fn shutdown(&mut self, viewers_closed: bool) {
        self.hosts.lock().unwrap().close();
        let until = Instant::now() + Duration::from_millis(1500);
        while !self.hosts.lock().unwrap().is_empty() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
            self.poll();
        }
        if viewers_closed {
            std::thread::sleep(Duration::from_millis(300));
        }
    }

    pub fn disconnect_host(&mut self, id: u64) {
        self.hosts.lock().unwrap().stop(id);
    }
}

type ConnectFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<Link, ConnectError>> + Send>>;

/// Startup: connect to the MQTT brokers (retrying), then host forever and probe
/// peers every 10 s. STUN names are resolved per session by `link`.
async fn net_main(
    store: Arc<Mutex<Store>>,
    hosts: Arc<Mutex<HostRegistry>>,
    tx: Sender<AppEvent>,
    ctx: egui::Context,
    mut code_rx: mpsc::UnboundedReceiver<()>,
    probe_now: Arc<Notify>,
) {
    let cfg = LinkConfig::default();
    let signal: Arc<dyn Signal> = loop {
        match MqttSignal::connect(&default_brokers()).await {
            Ok(s) => break s,
            Err(e) => {
                send(&tx, &ctx, AppEvent::SignalError(e.to_string()));
                tokio::time::sleep(SIGNAL_RETRY).await;
            }
        }
    };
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

    let approver = Arc::new(UiApprover {
        tx: tx.clone(),
        ctx: ctx.clone(),
    });
    let mut host = link::host_listen(store.clone(), signal, approver, cfg).await;
    log!("host: listening");
    loop {
        tokio::select! {
            l = host.incoming().recv() => match l {
                Some(l) => admit_host_session(l, &store, &hosts, &tx, &ctx),
                None => return,
            },
            c = code_rx.recv() => match c {
                Some(()) => host.code_changed(),
                None => return,
            },
        }
    }
}

/// Decides whether an incoming connection gets a session: the device must still be
/// trusted (it may have been removed while connecting), one session per device (a
/// reconnect replaces the old one), at most [`crate::hosts::MAX_HOST_SESSIONS`].
fn admit_host_session(
    link: Link,
    store: &Mutex<Store>,
    hosts: &Arc<Mutex<HostRegistry>>,
    tx: &Sender<AppEvent>,
    ctx: &egui::Context,
) {
    let (peer, name) = (link.peer_id, link.peer_name.clone());
    // Check trust while holding the registry: `remove_trusted` drops the store entry
    // before it revokes, so either we see the removal here or the revoke sees this
    // session. (Lock order: hosts, then store; nothing takes them the other way.)
    let admitted = {
        let mut reg = hosts.lock().unwrap();
        if store.lock().unwrap().find_trusted(&peer).is_none() {
            None
        } else {
            Some(reg.admit(peer, &name))
        }
    };
    let Some(admitted) = admitted else {
        log!("host: '{name}' ({peer}) is no longer trusted; refused");
        tokio::spawn(session::reject(link, ByeReason::NotTrusted));
        return;
    };
    match admitted {
        Admit::Accepted { id, stop } => {
            send(tx, ctx, AppEvent::HostsChanged);
            tokio::spawn(host_session(
                link,
                id,
                stop,
                hosts.clone(),
                tx.clone(),
                ctx.clone(),
            ));
        }
        Admit::Full => {
            log!(
                "host: '{name}' ({peer}) refused: already {} viewers",
                crate::hosts::MAX_HOST_SESSIONS
            );
            tokio::spawn(session::reject(link, ByeReason::Error));
        }
        Admit::Closed => {
            tokio::spawn(session::reject(link, ByeReason::User));
        }
    }
}

/// One admitted connection: capture display 0 and inject the viewer's input
/// until either side ends it.
async fn host_session(
    link: Link,
    id: u64,
    stop: HostStop,
    hosts: Arc<Mutex<HostRegistry>>,
    tx: Sender<AppEvent>,
    ctx: egui::Context,
) {
    log!("host: '{}' ({}) connected", link.peer_name, link.peer_id);
    host_session_inner(link, stop).await;
    hosts.lock().unwrap().finish(id);
    send(&tx, &ctx, AppEvent::HostsChanged);
}

async fn host_session_inner(link: Link, stop: HostStop) {
    let src = tokio::task::spawn_blocking(|| DesktopSource::new(0, HOST_FPS, HOST_KBPS)).await;
    let src = match src {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            log!("host: capture failed: {e}");
            link.conn
                .close(session::CLOSE_ERROR.into(), b"capture failed");
            return;
        }
        Err(e) => {
            log!("host: capture task failed: {e}");
            link.conn
                .close(session::CLOSE_ERROR.into(), b"capture failed");
            return;
        }
    };
    let rect = src.desktop_rect().unwrap_or(input::Rect {
        x: 0,
        y: 0,
        w: src.size().0 as i32,
        h: src.size().1 as i32,
    });
    let injector = input::Injector::new(rect);
    let name = link.peer_name.clone();
    let r = session::run_host(link, Box::new(src), Box::new(injector), stop.clone()).await;
    match r {
        Ok(()) if stop.reason() == Some(ByeReason::NotTrusted) => {
            log!("host: session with '{name}' ended (device removed)")
        }
        Ok(()) => log!("host: session with '{name}' ended"),
        Err(e) => log!("host: session with '{name}' failed: {e}"),
    }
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
