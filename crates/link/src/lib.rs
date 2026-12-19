//! Connection establishment: signaling (SPAKE2 / sealed offers), STUN, hole
//! punching and fingerprint-pinned QUIC.
pub mod punch;
pub mod quic;
pub mod stun;
pub mod upnp;

pub use punch::{local_candidates, punch};
pub use quic::DATAGRAM_BUFFER;
pub use stun::stun_public_addr;

use async_trait::async_trait;
use pairing::{
    key_from_pair_secret, open_ad, seal_ad, Identity, Peer, RateLimiter, SessionKeys, Spake, Store,
    TrustedDevice,
};
use proto::{decode, device_topic, encode, DeviceCode, RejectReason, SealedBody, SignalMsg};
use signal::{Signal, Subscription};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use uuid::Uuid;

/// Public STUN servers used by `LinkConfig::default()` (resolved per session).
pub const DEFAULT_STUN_SERVERS: &[&str] = &["stun.l.google.com:19302", "stun.cloudflare.com:3478"];
/// How long the host waits for the user's answer; no answer = deny.
pub const APPROVAL_TIMEOUT: Duration = Duration::from_secs(60);
/// Viewer's wait limit once the host reported `PendingApproval`.
pub const APPROVAL_WAIT: Duration = Duration::from_secs(70);
/// Direct (QUIC over punched UDP) connection limit; beyond it => `NoRoute`.
pub const QUIC_TIMEOUT: Duration = Duration::from_secs(5);
const STUN_TIMEOUT: Duration = Duration::from_millis(1500);
const REPLY_PREFIX: &str = "rmt/v1/r/";
const PENDING_TTL: Duration = Duration::from_secs(30);
const MAX_PENDING: usize = 64;
/// Authenticated (sender, session) pairs are remembered this long; replays inside
/// the window are dropped. Longer than any session can live (pending TTL, approval).
const REPLAY_TTL: Duration = Duration::from_secs(4 * 30);
const MAX_SAVED_PER_DEVICE: usize = 2;
const MAX_SAVED_TOTAL: usize = 8;
const RATE_MAX_FAILURES: u32 = 5;
const RATE_WINDOW: Duration = Duration::from_secs(60);
/// Peer names (chosen by the other side) are cut to this many characters.
pub const MAX_NAME_CHARS: usize = 40;
/// Shown for a peer whose name is empty after sanitizing.
pub const UNNAMED_DEVICE: &str = "이름 없는 기기";
/// QUIC application close code for a connection the host gives up on because of a
/// local error (same value as `session::CLOSE_ERROR`).
pub const CLOSE_ERROR: u32 = 1;

#[derive(Debug, Clone)]
pub struct Link {
    pub conn: quinn::Connection,
    pub peer_id: Uuid,
    pub peer_name: String,
}

/// Session protocol version of a link connection (see [`quic::ALPN_V2`]): 2 when
/// both sides speak `rmt/2`, 1 with an older peer.
pub fn protocol_version(conn: &quinn::Connection) -> u32 {
    quic::protocol_version(quic::negotiated_alpn(conn).as_deref())
}

#[async_trait]
pub trait Approver: Send + Sync {
    async fn approve(&self, peer_name: &str, peer_id: Uuid) -> bool;
    /// A new device was let in by its code alone (the host's
    /// [`Store::auto_accept_code`] is on); [`Approver::approve`] is not called.
    /// `replaces`: that device id was already trusted (its entry is replaced).
    fn auto_accepted(&self, _peer_name: &str, _peer_id: Uuid, _replaces: bool) {}
}

/// `connect_timeout` bounds the signaling phase of every connect, measured from the
/// call (so an offline peer is reported within it); STUN uses part of it.
/// `stun_servers` are `host:port` strings (or literal `ip:port`), resolved for every
/// session within its STUN budget, so DNS changes after startup are picked up and an
/// unresolvable name is just skipped. Tests pass an empty list so only local
/// candidates (incl. 127.0.0.1) are offered.
#[derive(Debug, Clone)]
pub struct LinkConfig {
    pub stun_servers: Vec<String>,
    pub connect_timeout: Duration,
    /// Host: ask the router to forward each session's port (UPnP), so phones
    /// on LTE/5G can dial in.
    pub upnp: bool,
    /// Host: sessions use this port (and the next ones, see
    /// [`MAX_FIXED_SESSIONS`]) instead of a random one, for a port forwarded
    /// by hand when the router has no UPnP.
    pub fixed_port: Option<u16>,
}

impl Default for LinkConfig {
    /// [`DEFAULT_STUN_SERVERS`] and a 10 s connect timeout. Does no I/O.
    fn default() -> Self {
        LinkConfig {
            stun_servers: DEFAULT_STUN_SERVERS.iter().map(|s| s.to_string()).collect(),
            connect_timeout: Duration::from_secs(10),
            upnp: true,
            fixed_port: None,
        }
    }
}

/// Resolves STUN `host:port` names (IPv4 only, the session socket is IPv4) within
/// `budget`, concurrently; names that fail or time out are skipped. Order is kept.
pub async fn resolve_stun(servers: &[String], budget: Duration) -> Vec<SocketAddr> {
    let deadline = Instant::now() + budget;
    let mut set = tokio::task::JoinSet::new();
    for (i, s) in servers.iter().enumerate() {
        let s = s.clone();
        set.spawn(async move {
            let found = tokio::time::timeout_at(deadline, tokio::net::lookup_host(s)).await;
            let v4 = match found {
                Ok(Ok(mut addrs)) => addrs.find(SocketAddr::is_ipv4),
                _ => None,
            };
            (i, v4)
        });
    }
    let mut got: Vec<(usize, SocketAddr)> = Vec::new();
    while let Some(r) = set.join_next().await {
        if let Ok((i, Some(a))) = r {
            got.push((i, a));
        }
    }
    got.sort_by_key(|(i, _)| *i);
    got.into_iter().map(|(_, a)| a).collect()
}

/// A peer-chosen name made safe to show: control and bidi-override characters
/// removed, trimmed, at most [`MAX_NAME_CHARS`] characters.
pub fn sanitize_name(name: &str) -> String {
    let bidi = |c: char| matches!(c, '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{FEFF}');
    let clean: String = name
        .chars()
        .filter(|&c| !c.is_control() && !bidi(c))
        .collect();
    let clean: String = clean.trim().chars().take(MAX_NAME_CHARS).collect();
    let clean = clean.trim_end().to_string();
    if clean.is_empty() {
        UNNAMED_DEVICE.to_string()
    } else {
        clean
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConnectError {
    #[error("코드가 맞지 않습니다")]
    WrongCode,
    /// Nobody answered on the code's topic: a mistyped code and an offline host look
    /// the same (topics are hashes of the code, so they cannot be told apart).
    #[error("코드가 맞지 않거나 컴퓨터가 꺼져 있습니다")]
    CodeNotFound,
    #[error("컴퓨터가 꺼져 있거나 연결할 수 없습니다")]
    Offline,
    #[error("이 컴퓨터에서 등록이 해제되었습니다. 코드로 다시 연결하세요")]
    NotTrusted,
    #[error("잠시 후 다시 시도하세요")]
    RateLimited,
    #[error("상대 컴퓨터에서 접속을 허용하지 않았습니다")]
    Denied,
    #[error("이 네트워크에선 직접 연결이 막혀 있습니다. 중계 서버를 설정하세요")]
    NoRoute,
    #[error("상대 컴퓨터에 지금 접속할 자리가 없습니다. 잠시 후 다시 시도하세요")]
    Busy,
    #[error("{0}")]
    Other(String),
}

impl From<RejectReason> for ConnectError {
    fn from(r: RejectReason) -> Self {
        match r {
            RejectReason::NotTrusted => ConnectError::NotTrusted,
            RejectReason::Denied => ConnectError::Denied,
            RejectReason::Busy => ConnectError::Busy,
        }
    }
}

fn other<E: std::fmt::Display>(e: E) -> ConnectError {
    ConnectError::Other(e.to_string())
}

// ---------------------------------------------------------------- shared helpers

fn new_reply_topic() -> String {
    format!("{REPLY_PREFIX}{:016x}", rand::random::<u64>())
}

async fn send(signal: &dyn Signal, topic: &str, msg: &SignalMsg) -> Result<(), ConnectError> {
    signal.publish(topic, encode(msg)).await.map_err(other)
}

fn sealed(
    key: &[u8; 32],
    session: u64,
    from: Option<Uuid>,
    reply_topic: Option<String>,
    body: &SealedBody,
) -> SignalMsg {
    SignalMsg::Sealed {
        session,
        body: seal_ad(
            key,
            &encode(body),
            &envelope_ad(session, from, reply_topic.as_deref()),
        ),
        from,
        reply_topic,
    }
}

/// Associated data binding a sealed body to its plaintext envelope, so a captured
/// body cannot be re-sent under another session, sender or reply topic.
fn envelope_ad(session: u64, from: Option<Uuid>, reply_topic: Option<&str>) -> Vec<u8> {
    encode(&("rmt/v1/sealed", session, from, reply_topic))
}

fn open_body(
    key: &[u8; 32],
    session: u64,
    from: Option<Uuid>,
    reply_topic: Option<&str>,
    body: &[u8],
) -> Option<SealedBody> {
    let ad = envelope_ad(session, from, reply_topic);
    decode(&open_ad(key, body, &ad).ok()?).ok()
}

/// Next decodable signal message, or `None` once `deadline` passes (or the
/// subscription ends).
async fn recv_until(rx: &mut Subscription, deadline: Instant) -> Option<SignalMsg> {
    loop {
        let bytes = tokio::time::timeout_at(deadline, rx.recv()).await.ok()??;
        if let Ok(m) = decode::<SignalMsg>(&bytes) {
            return Some(m);
        }
    }
}

/// A fresh UDP socket for one session plus the candidates the peer should try:
/// the STUN-mapped public address (if any) and the local candidates. Resolving the
/// STUN names and querying them share `stun_budget`.
/// Ports a fixed-port host uses: the app's `MAX_HOST_SESSIONS` (2) plus one
/// spare, so a viewer can reconnect while its old session is still timing
/// out. A hand-made forward covers this many ports.
pub const MAX_FIXED_SESSIONS: u16 = 3;

/// A session socket: on any free port, or with `fixed = Some(p)` on the first
/// free one of `p..p + MAX_FIXED_SESSIONS` (an error if all are taken).
fn bind_session(fixed: Option<u16>) -> std::io::Result<UdpSocket> {
    let Some(p) = fixed else { return punch::bind_dual_stack(0) };
    let mut last = None;
    for port in (p..p.saturating_add(MAX_FIXED_SESSIONS)).filter(|&port| port != 0) {
        match punch::bind_dual_stack(port) {
            Ok(s) => return Ok(s),
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap_or_else(|| std::io::Error::other("no fixed port")))
}

async fn session_socket(
    stun: &[String],
    stun_budget: Duration,
    fixed: Option<u16>,
) -> Result<(UdpSocket, Vec<SocketAddr>), ConnectError> {
    let sock = bind_session(fixed).map_err(other)?;
    let local = sock.local_addr().map_err(other)?;
    let (port, dual) = (local.port(), local.is_ipv6());
    let mut cands = Vec::new();
    if !stun.is_empty() {
        let deadline = Instant::now() + stun_budget;
        let servers = resolve_stun(stun, stun_budget).await;
        let left = deadline.saturating_duration_since(Instant::now());
        if !servers.is_empty() && !left.is_zero() {
            if let Some(public) = stun_public_addr(&sock, &servers, left).await {
                cands.push(public);
            }
        }
    }
    for c in local_candidates(port, dual) {
        if !cands.contains(&c) {
            cands.push(c);
        }
    }
    Ok((sock, cands))
}

fn stun_budget(deadline: Instant) -> Duration {
    STUN_TIMEOUT.min(deadline.saturating_duration_since(Instant::now()) / 2)
}

/// Viewer half of the direct connection: punch, then dial every host candidate.
async fn viewer_quic(
    sock: UdpSocket,
    me: &Identity,
    host_fp: [u8; 32],
    targets: &[SocketAddr],
) -> Result<quinn::Connection, ConnectError> {
    punch(&sock, targets).await;
    let ep = quic::client_endpoint(sock, quic::client_config(me, host_fp).map_err(other)?)
        .map_err(other)?;
    quic::connect_any(&ep, targets, QUIC_TIMEOUT)
        .await
        .ok_or(ConnectError::NoRoute)
}

// ---------------------------------------------------------------- host

/// Running host listener. Dropping it stops listening (sessions already being
/// set up finish on their own; established connections are unaffected).
pub struct HostHandle {
    incoming: mpsc::Receiver<Link>,
    code_changed: mpsc::UnboundedSender<()>,
    task: JoinHandle<()>,
}

impl HostHandle {
    /// Connections that completed (code registration or saved device).
    pub fn incoming(&mut self) -> &mut mpsc::Receiver<Link> {
        &mut self.incoming
    }

    /// Call after `identity_mut().regenerate_code()`: the listener drops the old code
    /// topic and subscribes to the new one (asynchronously, shortly after this returns).
    pub fn code_changed(&self) {
        let _ = self.code_changed.send(());
    }
}

impl Drop for HostHandle {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Host {
    /// The router for port mapping (none until found, or with `cfg.upnp` off).
    upnp: Mutex<upnp::Upnp>,
    store: Arc<Mutex<Store>>,
    signal: Arc<dyn Signal>,
    approver: Arc<dyn Approver>,
    cfg: LinkConfig,
    incoming: mpsc::Sender<Link>,
    limiter: Mutex<RateLimiter>,
    /// (sender, session) of every authenticated device-topic message, for replay checks.
    seen: Mutex<HashMap<(Uuid, u64), Instant>>,
    /// Saved-device sessions in flight, per device.
    active: Mutex<HashMap<Uuid, usize>>,
}

/// Where and how a host session answers: the viewer's session id, the session's
/// seal key and the viewer's reply topic.
struct ReplyTo {
    session: u64,
    key: [u8; 32],
    topic: String,
}

/// Holds one saved-session slot; released on drop.
struct SessionGuard {
    host: Arc<Host>,
    device: Uuid,
}

impl SessionGuard {
    /// `None` if the device already has 2 sessions in flight or the host has 8.
    fn acquire(host: &Arc<Host>, device: Uuid) -> Option<SessionGuard> {
        let mut active = host.active.lock().unwrap();
        let total: usize = active.values().sum();
        let mine = active.get(&device).copied().unwrap_or(0);
        if mine >= MAX_SAVED_PER_DEVICE || total >= MAX_SAVED_TOTAL {
            return None;
        }
        active.insert(device, mine + 1);
        Some(SessionGuard {
            host: host.clone(),
            device,
        })
    }
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        let mut active = self.host.active.lock().unwrap();
        if let Some(n) = active.get_mut(&self.device) {
            *n -= 1;
            if *n == 0 {
                active.remove(&self.device);
            }
        }
    }
}

/// A code session between `SpakeReply` and the viewer's sealed `Offer`.
struct Pending {
    keys: SessionKeys,
    reply_topic: String,
    born: Instant,
    /// A sealed message for this session already failed to open (counted once).
    failed: bool,
}

/// Starts listening on both the code topic and the device topic. Async so both
/// subscriptions are active when it returns. The store lock (std `Mutex`) is only
/// ever held briefly and never across an `.await`.
pub async fn host_listen(
    store: Arc<Mutex<Store>>,
    signal: Arc<dyn Signal>,
    approver: Arc<dyn Approver>,
    cfg: LinkConfig,
) -> HostHandle {
    let (code_topic, dev_topic) = {
        let s = store.lock().unwrap();
        (
            s.identity().code.topic(),
            device_topic(&s.identity().device_id),
        )
    };
    let code_rx = signal.subscribe(&code_topic).await.ok();
    let dev_rx = signal.subscribe(&dev_topic).await.ok();
    let (tx, incoming) = mpsc::channel(8);
    let (code_changed, cmd_rx) = mpsc::unbounded_channel();
    let host = Arc::new(Host {
        upnp: Mutex::new(upnp::Upnp::none()),
        store,
        signal,
        approver,
        cfg,
        incoming: tx,
        limiter: Mutex::new(RateLimiter::new(RATE_MAX_FAILURES, RATE_WINDOW)),
        seen: Mutex::new(HashMap::new()),
        active: Mutex::new(HashMap::new()),
    });
    if host.cfg.upnp {
        tokio::spawn(upnp_loop(Arc::downgrade(&host)));
    }
    let task = tokio::spawn(host.run(code_rx, dev_rx, cmd_rx));
    HostHandle {
        incoming,
        code_changed,
        task,
    }
}

/// Router search budget, and how often the router is looked for again (it may
/// restart, or the PC may move to another network).
const UPNP_SEARCH: Duration = Duration::from_secs(3);
const UPNP_REFRESH: Duration = Duration::from_secs(600);
/// Longest a session's answer waits for its port mapping.
const UPNP_MAP_BUDGET: Duration = Duration::from_secs(1);

/// Keeps `Host::upnp` current while the host lives.
async fn upnp_loop(host: std::sync::Weak<Host>) {
    loop {
        let found = upnp::discover(UPNP_SEARCH).await;
        let Some(h) = host.upgrade() else { return };
        let was = h.upnp.lock().unwrap().found();
        if found.found() != was {
            log(if found.found() { "upnp: router found" } else { "upnp: no router answers" });
        }
        *h.upnp.lock().unwrap() = found;
        drop(h);
        tokio::time::sleep(UPNP_REFRESH).await;
    }
}

static LOG: std::sync::OnceLock<fn(&str)> = std::sync::OnceLock::new();

/// Where connection notes are written (default: nowhere). The first call wins.
pub fn set_log(f: fn(&str)) {
    let _ = LOG.set(f);
}

fn log(line: &str) {
    if let Some(f) = LOG.get() {
        f(line);
    }
}

/// Next message of an optional subscription; pends forever if absent or closed.
async fn recv_opt(rx: &mut Option<Subscription>) -> Vec<u8> {
    if let Some(r) = rx.as_mut() {
        if let Some(m) = r.recv().await {
            return m;
        }
    }
    *rx = None;
    std::future::pending().await
}

impl Host {
    async fn run(
        self: Arc<Self>,
        mut code_rx: Option<Subscription>,
        mut dev_rx: Option<Subscription>,
        mut cmd_rx: mpsc::UnboundedReceiver<()>,
    ) {
        let mut pending: HashMap<u64, Pending> = HashMap::new();
        loop {
            tokio::select! {
                m = recv_opt(&mut code_rx) => self.on_code_msg(&m, &mut pending).await,
                m = recv_opt(&mut dev_rx) => self.on_device_msg(&m).await,
                cmd = cmd_rx.recv() => {
                    if cmd.is_none() {
                        return;
                    }
                    let topic = self.store.lock().unwrap().identity().code.topic();
                    drop(code_rx.take()); // unsubscribe the old code first
                    pending.clear();
                    code_rx = self.signal.subscribe(&topic).await.ok();
                }
            }
        }
    }

    fn identity(&self) -> Identity {
        self.store.lock().unwrap().identity().clone()
    }

    /// `true` the first time an authenticated (sender, session) is seen within
    /// [`REPLAY_TTL`]. Only called after the seal opened, so strangers cannot fill it.
    fn first_sighting(&self, from: Uuid, session: u64) -> bool {
        let mut seen = self.seen.lock().unwrap();
        seen.retain(|_, t| t.elapsed() < REPLAY_TTL);
        seen.insert((from, session), Instant::now()).is_none()
    }

    fn record_failure(&self) {
        self.limiter
            .lock()
            .unwrap()
            .record_failure(std::time::Instant::now());
    }

    async fn reply(&self, topic: &str, msg: &SignalMsg) {
        let _ = send(&*self.signal, topic, msg).await;
    }

    async fn on_code_msg(self: &Arc<Self>, bytes: &[u8], pending: &mut HashMap<u64, Pending>) {
        match decode::<SignalMsg>(bytes) {
            Ok(SignalMsg::SpakeHello {
                session,
                reply_topic,
                msg,
            }) => {
                if !reply_topic.starts_with(REPLY_PREFIX) {
                    return; // never publish to arbitrary topics on a stranger's behalf
                }
                if pending
                    .get(&session)
                    .is_some_and(|p| p.born.elapsed() < PENDING_TTL)
                {
                    return; // duplicate hello: keep the keys already agreed
                }
                if self
                    .limiter
                    .lock()
                    .unwrap()
                    .check(std::time::Instant::now())
                    .is_err()
                {
                    self.reply(&reply_topic, &SignalMsg::RateLimited { session })
                        .await;
                    return;
                }
                let code = self.identity().code;
                let (spake, mine) = Spake::start(&code);
                match spake.finish(&msg) {
                    Ok(keys) => {
                        pending.retain(|_, p| p.born.elapsed() < PENDING_TTL);
                        if pending.len() >= MAX_PENDING {
                            if let Some(oldest) =
                                pending.iter().min_by_key(|(_, p)| p.born).map(|(k, _)| *k)
                            {
                                pending.remove(&oldest);
                            }
                        }
                        pending.insert(
                            session,
                            Pending {
                                keys,
                                reply_topic: reply_topic.clone(),
                                born: Instant::now(),
                                failed: false,
                            },
                        );
                        self.reply(&reply_topic, &SignalMsg::SpakeReply { session, msg: mine })
                            .await;
                    }
                    Err(_) => {
                        self.record_failure();
                        self.reply(&reply_topic, &SignalMsg::WrongCode { session })
                            .await;
                    }
                }
            }
            Ok(SignalMsg::Sealed {
                session,
                from,
                reply_topic,
                body,
            }) => {
                let Some(p) = pending.get_mut(&session) else {
                    return;
                };
                if p.born.elapsed() >= PENDING_TTL {
                    pending.remove(&session);
                    return;
                }
                match open_body(
                    &p.keys.seal_key,
                    session,
                    from,
                    reply_topic.as_deref(),
                    &body,
                ) {
                    Some(SealedBody::Offer {
                        device_id,
                        name,
                        fingerprint,
                        candidates,
                    }) => {
                        // Only an authenticated offer consumes the pending session.
                        let p = pending.remove(&session).expect("present");
                        let viewer = TrustedDevice {
                            device_id,
                            name: sanitize_name(&name),
                            fingerprint,
                            pair_secret: p.keys.pair_secret,
                        };
                        tokio::spawn(
                            self.clone()
                                .approve_and_connect(session, p, viewer, candidates),
                        );
                    }
                    _ => {
                        // Wrong code (or junk injected under this session id): keep
                        // the keys until the TTL so the real offer can still arrive;
                        // count and report it once.
                        if !p.failed {
                            p.failed = true;
                            let rt = p.reply_topic.clone();
                            self.record_failure();
                            self.reply(&rt, &SignalMsg::WrongCode { session }).await;
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// First registration: with the host's `auto_accept_code` on, the right code
    /// alone is enough (no `PendingApproval`, no prompt); otherwise the user
    /// approves once (60 s, silence = deny).
    async fn approve_and_connect(
        self: Arc<Self>,
        session: u64,
        p: Pending,
        viewer: TrustedDevice,
        cands: Vec<SocketAddr>,
    ) {
        let key = p.keys.seal_key;
        let rt = p.reply_topic;
        let (auto, replaces) = {
            let s = self.store.lock().unwrap();
            (s.auto_accept_code(), s.find_trusted(&viewer.device_id).is_some())
        };
        let approved = if auto {
            self.approver
                .auto_accepted(&viewer.name, viewer.device_id, replaces);
            true
        } else {
            self.reply(
                &rt,
                &sealed(&key, session, None, None, &SealedBody::PendingApproval),
            )
            .await;
            tokio::time::timeout(
                APPROVAL_TIMEOUT,
                self.approver.approve(&viewer.name, viewer.device_id),
            )
            .await
            .unwrap_or(false)
        };
        if !approved {
            let reject = SealedBody::Reject {
                reason: RejectReason::Denied,
            };
            self.reply(&rt, &sealed(&key, session, None, None, &reject))
                .await;
            return;
        }
        self.answer_and_accept(
            ReplyTo {
                session,
                key,
                topic: rt,
            },
            viewer,
            cands,
            true,
            None,
        )
        .await;
    }

    async fn on_device_msg(self: &Arc<Self>, bytes: &[u8]) {
        let Ok(SignalMsg::Sealed {
            session,
            from: Some(from),
            reply_topic: Some(rt),
            body,
        }) = decode::<SignalMsg>(bytes)
        else {
            return;
        };
        if !rt.starts_with(REPLY_PREFIX) {
            return;
        }
        let trusted = self.store.lock().unwrap().find_trusted(&from).cloned();
        let Some(t) = trusted else {
            // Removed (or never registered): plaintext, carries no information.
            self.reply(&rt, &SignalMsg::Rejected { session }).await;
            return;
        };
        let key = key_from_pair_secret(&t.pair_secret, session);
        let Some(opened) = open_body(&key, session, Some(from), Some(&rt), &body) else {
            self.reply(&rt, &SignalMsg::Rejected { session }).await;
            return;
        };
        if !self.first_sighting(from, session) {
            return; // replayed (Offer or Ping): ignore silently
        }
        match opened {
            SealedBody::Offer {
                device_id,
                fingerprint,
                candidates,
                ..
            } if device_id == from && fingerprint == t.fingerprint => {
                let Some(guard) = SessionGuard::acquire(self, from) else {
                    return; // too many saved sessions in flight: drop
                };
                // Saved device: never asks the approver.
                tokio::spawn(self.clone().answer_and_accept(
                    ReplyTo {
                        session,
                        key,
                        topic: rt,
                    },
                    t,
                    candidates,
                    false,
                    Some(guard),
                ));
            }
            SealedBody::Ping { nonce } => {
                self.reply(
                    &rt,
                    &sealed(&key, session, None, None, &SealedBody::Pong { nonce }),
                )
                .await;
            }
            _ => self.reply(&rt, &SignalMsg::Rejected { session }).await,
        }
    }

    /// Forwards the session socket's port on the router, if one was found.
    async fn map_port(&self, sock: &UdpSocket) -> Option<upnp::Mapping> {
        let gw = self.upnp.lock().unwrap().clone();
        if !gw.found() {
            return None;
        }
        let port = sock.local_addr().ok()?.port();
        let lan = punch::default_route_ipv4().filter(|ip| ip.is_private())?;
        let lan = std::net::SocketAddrV4::new(lan, port);
        let m = gw.map(lan, UPNP_MAP_BUDGET).await;
        match &m {
            Some(m) => log(&format!("upnp: mapped {} -> {lan}", m.public)),
            None => log(&format!("upnp: could not map {lan}")),
        }
        m
    }

    /// Opens the session socket, answers with our candidates, punches and accepts the
    /// viewer's pinned QUIC connection. A new registration is stored only once the
    /// connection is up.
    async fn answer_and_accept(
        self: Arc<Self>,
        to: ReplyTo,
        viewer: TrustedDevice,
        viewer_cands: Vec<SocketAddr>,
        register: bool,
        _guard: Option<SessionGuard>,
    ) {
        let ReplyTo {
            session,
            key,
            topic: reply_topic,
        } = to;
        let me = self.identity();
        let (sock, mut cands) = match session_socket(&self.cfg.stun_servers, STUN_TIMEOUT, self.cfg.fixed_port).await {
            Ok(s) => s,
            Err(e) => {
                log(&format!("host: no session socket (fixed_port={:?}): {e}", self.cfg.fixed_port));
                let busy = SealedBody::Reject { reason: RejectReason::Busy };
                self.reply(&reply_topic, &sealed(&key, session, None, None, &busy)).await;
                return;
            }
        };
        let mapping = self.map_port(&sock).await;
        if let Some(m) = &mapping {
            cands.retain(|c| *c != m.public);
            cands.insert(0, m.public);
        }
        let answer = SealedBody::Answer {
            device_id: me.device_id,
            name: me.name.clone(),
            fingerprint: me.fingerprint(),
            candidates: cands,
        };
        self.reply(&reply_topic, &sealed(&key, session, None, None, &answer))
            .await;
        punch(&sock, &viewer_cands).await;
        let Ok(cfg) = quic::server_config(&me, viewer.fingerprint) else {
            return;
        };
        let Ok(ep) = quic::server_endpoint(sock, cfg) else {
            return;
        };
        // The viewer starts dialing after its own punch; give it its full window.
        let Some(conn) = quic::accept_chosen(&ep, QUIC_TIMEOUT + Duration::from_secs(2)).await
        else {
            if let Some(m) = mapping {
                m.remove().await;
            }
            return;
        };
        if let Some(m) = mapping {
            // The forward is needed while the connection lives. (On the early
            // returns above, dropping the mapping removes it.)
            let c = conn.clone();
            tokio::spawn(m.hold_until(async move {
                c.closed().await;
            }));
        }
        if register
            && self
                .store
                .lock()
                .unwrap()
                .add_trusted(viewer.clone())
                .is_err()
        {
            conn.close(CLOSE_ERROR.into(), b"store failed");
            return;
        }
        let _ = self
            .incoming
            .send(Link {
                conn,
                peer_id: viewer.device_id,
                peer_name: viewer.name,
            })
            .await;
    }
}

// ---------------------------------------------------------------- viewer

/// First connection with the host's code: SPAKE2 over the code topic, sealed offer,
/// the host's one-time approval, then the direct connection. Stores the `Peer` on
/// success. `on_waiting_approval` fires when the host starts asking its user.
pub async fn viewer_connect_code(
    store: &Mutex<Store>,
    signal: Arc<dyn Signal>,
    code: &DeviceCode,
    on_waiting_approval: Box<dyn Fn() + Send + Sync>,
    cfg: LinkConfig,
) -> Result<Link, ConnectError> {
    let mut deadline = Instant::now() + cfg.connect_timeout;
    let me = store.lock().unwrap().identity().clone();
    let reply_topic = new_reply_topic();
    // STUN and the reply-topic subscribe both wait on the network: run them together.
    let (sock, rx) = tokio::join!(
        session_socket(&cfg.stun_servers, stun_budget(deadline), None),
        signal.subscribe(&reply_topic)
    );
    let (sock, cands) = sock?;
    let mut rx = rx.map_err(other)?;
    let session: u64 = rand::random();
    let (spake, hello) = Spake::start(code);
    let topic = code.topic();
    send(
        &*signal,
        &topic,
        &SignalMsg::SpakeHello {
            session,
            reply_topic,
            msg: hello,
        },
    )
    .await?;

    let keys = loop {
        match recv_until(&mut rx, deadline)
            .await
            .ok_or(ConnectError::CodeNotFound)?
        {
            SignalMsg::SpakeReply { session: s, msg } if s == session => {
                break spake.finish(&msg).map_err(|_| ConnectError::WrongCode)?;
            }
            SignalMsg::RateLimited { session: s } if s == session => {
                return Err(ConnectError::RateLimited)
            }
            SignalMsg::WrongCode { session: s } if s == session => {
                return Err(ConnectError::WrongCode)
            }
            _ => {}
        }
    };

    let offer = SealedBody::Offer {
        device_id: me.device_id,
        name: me.name.clone(),
        fingerprint: me.fingerprint(),
        candidates: cands,
    };
    send(
        &*signal,
        &topic,
        &sealed(&keys.seal_key, session, None, None, &offer),
    )
    .await?;

    let (host_id, host_name, host_fp, host_cands) = loop {
        match recv_until(&mut rx, deadline)
            .await
            .ok_or(ConnectError::Offline)?
        {
            SignalMsg::WrongCode { session: s } if s == session => {
                return Err(ConnectError::WrongCode)
            }
            SignalMsg::RateLimited { session: s } if s == session => {
                return Err(ConnectError::RateLimited)
            }
            SignalMsg::Sealed {
                session: s,
                from,
                reply_topic,
                body,
            } if s == session => {
                match open_body(&keys.seal_key, s, from, reply_topic.as_deref(), &body) {
                    Some(SealedBody::PendingApproval) => {
                        on_waiting_approval();
                        deadline = Instant::now() + APPROVAL_WAIT;
                    }
                    Some(SealedBody::Reject { reason }) => return Err(reason.into()),
                    Some(SealedBody::Answer {
                        device_id,
                        name,
                        fingerprint,
                        candidates,
                    }) => {
                        break (device_id, sanitize_name(&name), fingerprint, candidates);
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    };

    let conn = viewer_quic(sock, &me, host_fp, &host_cands).await?;
    let peer = Peer {
        device_id: host_id,
        name: host_name.clone(),
        alias: None,
        fingerprint: host_fp,
        pair_secret: keys.pair_secret,
    };
    store.lock().unwrap().upsert_peer(peer).map_err(other)?;
    Ok(Link {
        conn,
        peer_id: host_id,
        peer_name: host_name,
    })
}

/// Reconnect to a registered host via its device topic; no code, no approval.
/// `cfg.connect_timeout` bounds the signaling phase.
pub async fn viewer_connect_saved(
    store: &Mutex<Store>,
    signal: Arc<dyn Signal>,
    peer: &Peer,
    cfg: LinkConfig,
) -> Result<Link, ConnectError> {
    let deadline = Instant::now() + cfg.connect_timeout;
    let me = store.lock().unwrap().identity().clone();
    let reply_topic = new_reply_topic();
    // STUN and the reply-topic subscribe both wait on the network: run them together.
    let (sock, rx) = tokio::join!(
        session_socket(&cfg.stun_servers, stun_budget(deadline), None),
        signal.subscribe(&reply_topic)
    );
    let (sock, cands) = sock?;
    let mut rx = rx.map_err(other)?;
    let session: u64 = rand::random();
    let key = key_from_pair_secret(&peer.pair_secret, session);
    let offer = SealedBody::Offer {
        device_id: me.device_id,
        name: me.name.clone(),
        fingerprint: me.fingerprint(),
        candidates: cands,
    };
    let msg = sealed(&key, session, Some(me.device_id), Some(reply_topic), &offer);
    send(&*signal, &device_topic(&peer.device_id), &msg).await?;

    let host_cands = loop {
        match recv_until(&mut rx, deadline)
            .await
            .ok_or(ConnectError::Offline)?
        {
            SignalMsg::Rejected { session: s } if s == session => {
                return Err(ConnectError::NotTrusted)
            }
            SignalMsg::Sealed {
                session: s,
                from,
                reply_topic,
                body,
            } if s == session => match open_body(&key, s, from, reply_topic.as_deref(), &body) {
                Some(SealedBody::Answer {
                    device_id,
                    fingerprint,
                    candidates,
                    ..
                }) if device_id == peer.device_id && fingerprint == peer.fingerprint => {
                    break candidates;
                }
                Some(SealedBody::Reject { reason }) => return Err(reason.into()),
                _ => {}
            },
            _ => {}
        }
    };

    let conn = viewer_quic(sock, &me, peer.fingerprint, &host_cands).await?;
    Ok(Link {
        conn,
        peer_id: peer.device_id,
        peer_name: peer.name.clone(),
    })
}

/// Sealed Ping/Pong over the host's device topic. `true` if the host answers within
/// `timeout` — including a plaintext `Rejected` (reachable, but the registration was
/// removed; connecting will then report `NotTrusted`).
pub async fn probe_online(
    signal: Arc<dyn Signal>,
    me: &Identity,
    peer: &Peer,
    timeout: Duration,
) -> bool {
    let reply_topic = new_reply_topic();
    let Ok(mut rx) = signal.subscribe(&reply_topic).await else {
        return false;
    };
    // The answer window starts once we can hear the answer.
    let deadline = Instant::now() + timeout;
    let session: u64 = rand::random();
    let nonce: u64 = rand::random();
    let key = key_from_pair_secret(&peer.pair_secret, session);
    let ping = sealed(
        &key,
        session,
        Some(me.device_id),
        Some(reply_topic),
        &SealedBody::Ping { nonce },
    );
    if send(&*signal, &device_topic(&peer.device_id), &ping)
        .await
        .is_err()
    {
        return false;
    }
    while let Some(m) = recv_until(&mut rx, deadline).await {
        match m {
            SignalMsg::Sealed {
                session: s,
                from,
                reply_topic,
                body,
            } if s == session => {
                let pong = open_body(&key, s, from, reply_topic.as_deref(), &body);
                if pong == Some(SealedBody::Pong { nonce }) {
                    return true;
                }
            }
            SignalMsg::Rejected { session: s } if s == session => return true,
            _ => {}
        }
    }
    false
}

#[cfg(test)]
mod tests;

#[cfg(feature = "testutil")]
#[doc(hidden)]
pub mod testutil;
