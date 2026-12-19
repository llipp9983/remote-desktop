//! The host role shared by the portable app and the `--agent`: signaling with
//! retries, accepting connections (admission, one session per device) and the
//! host session itself (capture the primary display, switchable from the viewer;
//! inject the viewer's input).
use crate::hosts::{Admit, HostRegistry};
use crate::log;
use control::{HostStatus, NetState, SessionView, TrustedView};
use link::{Link, LinkConfig};
use pairing::Store;
use proto::ByeReason;
use session::{DesktopSource, FrameSource, HostStop};
use signal::{default_brokers, MqttSignal, Signal};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

const SIGNAL_RETRY: Duration = Duration::from_secs(5);
/// Host capture settings (60 fps, 20 Mbps = "자동"); sessions start on the primary display.
const HOST_FPS: u32 = 60;
const HOST_KBPS: u32 = 20_000;

/// What the host side shares with its owner (UI state or agent).
#[derive(Clone)]
pub struct HostSide {
    pub store: Arc<Mutex<Store>>,
    pub hosts: Arc<Mutex<HostRegistry>>,
    /// A host session started or ended.
    pub on_change: Arc<dyn Fn() + Send + Sync>,
    /// Ctrl+Alt+Del can be sent (the agent runs as LocalSystem).
    pub sas: bool,
    /// Who saves files the viewer sends.
    pub files: FilesMode,
    /// [`FilesMode::Local`]: this process's clipboard (`None` = no clipboard
    /// sync). Unused with [`FilesMode::Helper`] (the helper has its own).
    pub clip: Option<clip::Clipboard>,
}

/// Who does the host's user-side work (saving pushed files, the clipboard).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilesMode {
    /// This process runs as the signed-in user (portable): it saves itself.
    Local,
    /// The agent (SYSTEM) hands the work to a user helper process started as
    /// the signed-in user for each session (`helper::relay::HelperSide`).
    Helper,
}

impl HostSide {
    /// [`status_of`] for this side (lock order: hosts, then store).
    pub fn status(&self, net: &NetState) -> HostStatus {
        let hosts = self.hosts.lock().unwrap();
        let store = self.store.lock().unwrap();
        status_of(&store, &hosts, net, self.sas)
    }
}

/// Connects to the MQTT brokers, retrying every 5 s until it works. Every failure
/// is reported as `Offline(e)`, success as `Ready`.
pub async fn connect_signal(report: impl Fn(NetState)) -> Arc<dyn Signal> {
    loop {
        match MqttSignal::connect(&default_brokers()).await {
            Ok(s) => {
                report(NetState::Ready);
                return s;
            }
            Err(e) => {
                report(NetState::Offline(e.to_string()));
                tokio::time::sleep(SIGNAL_RETRY).await;
            }
        }
    }
}

/// Connection settings for this host: defaults, plus the port settings the
/// owner may put in `settings.json` (`upnp`, `fixed_port`).
pub fn link_config(store: &Store) -> LinkConfig {
    LinkConfig {
        upnp: store.upnp(),
        fixed_port: store.fixed_port(),
        ..LinkConfig::default()
    }
}

/// Listens for viewers until the signaling side ends (or `code_rx` closes): every
/// admitted connection becomes a host session; `code_rx` says the code was
/// regenerated. Borrowed so the agent can listen again after a reconnect.
pub async fn serve(
    side: HostSide,
    signal: Arc<dyn Signal>,
    approver: Arc<dyn link::Approver>,
    cfg: LinkConfig,
    code_rx: &mut mpsc::UnboundedReceiver<()>,
) {
    let mut host = link::host_listen(side.store.clone(), signal, approver, cfg).await;
    log!("host: listening");
    loop {
        tokio::select! {
            l = host.incoming().recv() => match l {
                Some(l) => admit_host_session(l, &side),
                None => return,
            },
            c = code_rx.recv() => match c {
                Some(()) => host.code_changed(),
                None => return,
            },
        }
    }
}

fn new_devices_note(auto_accept: bool) -> &'static str {
    if auto_accept {
        "connect by code alone"
    } else {
        "need approval"
    }
}

/// After opening the store: a settings file that was ignored, and the setting.
pub fn log_settings(store: &mut Store) {
    if let Some(w) = store.take_settings_warning() {
        log!("store: {w}");
    }
    log!(
        "host: new devices {}",
        new_devices_note(store.auto_accept_code())
    );
}

/// Changes and saves the host's "connect by code alone" setting. `by`: who
/// asked, for the log (e.g. "the UI in session 1"); a failed save keeps the old value.
pub fn set_auto_accept(store: &Mutex<Store>, on: bool, by: &str) {
    match store.lock().unwrap().set_auto_accept_code(on) {
        Ok(()) => log!("host: new devices {} (set by {by})", new_devices_note(on)),
        Err(e) => log!("store: save settings: {e}; setting unchanged"),
    }
}

pub fn auto_accepted_line(peer_name: &str, peer_id: uuid::Uuid, replaces: bool) -> String {
    format!(
        "host: auto-accepted new device '{peer_name}' ({peer_id}) by code{}",
        if replaces {
            " (replaced an existing trusted device)"
        } else {
            ""
        }
    )
}

pub fn log_auto_accepted(peer_name: &str, peer_id: uuid::Uuid, replaces: bool) {
    log!("{}", auto_accepted_line(peer_name, peer_id, replaces));
}

/// What the UI shows for this PC's host side.
pub fn status_of(store: &Store, hosts: &HostRegistry, net: &NetState, sas: bool) -> HostStatus {
    HostStatus {
        code: store.identity().code.display(),
        trusted: store
            .trusted()
            .iter()
            .map(|t| TrustedView {
                device_id: t.device_id,
                name: t.name.clone(),
            })
            .collect(),
        sessions: hosts
            .list()
            .into_iter()
            .map(|(id, name)| SessionView { id, name })
            .collect(),
        net: net.clone(),
        sas,
        auto_accept_code: store.auto_accept_code(),
    }
}

/// Decides whether an incoming connection gets a session: the device must still be
/// trusted (it may have been removed while connecting), one session per device (a
/// reconnect replaces the old one), at most [`crate::hosts::MAX_HOST_SESSIONS`].
fn admit_host_session(link: Link, side: &HostSide) {
    let (peer, name) = (link.peer_id, link.peer_name.clone());
    // Check trust while holding the registry: `remove_trusted` drops the store entry
    // before it revokes, so either we see the removal here or the revoke sees this
    // session. (Lock order: hosts, then store; nothing takes them the other way.)
    let admitted = {
        let mut reg = side.hosts.lock().unwrap();
        if side.store.lock().unwrap().find_trusted(&peer).is_none() {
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
            (side.on_change)();
            tokio::spawn(host_session(link, id, stop, side.clone()));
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

/// One admitted connection, until either side ends it.
async fn host_session(link: Link, id: u64, stop: HostStop, side: HostSide) {
    log!("host: '{}' ({}) connected", link.peer_name, link.peer_id);
    host_session_inner(link, stop, side.sas, side.files, side.clip.clone()).await;
    side.hosts.lock().unwrap().finish(id);
    (side.on_change)();
}

/// Builds the capture source on its own thread (not a tokio pool thread: capture
/// setup may attach the calling thread to the Winlogon desktop).
async fn open_capture() -> Result<DesktopSource, String> {
    let (tx, rx) = oneshot::channel();
    let spawned = std::thread::Builder::new()
        .name("capture-open".into())
        .spawn(move || {
            let _ = tx.send(DesktopSource::new_primary(HOST_FPS, HOST_KBPS));
        });
    if let Err(e) = spawned {
        return Err(format!("capture task failed: {e}"));
    }
    match rx.await {
        Ok(Ok(s)) => Ok(s),
        Ok(Err(e)) => Err(format!("capture failed: {e}")),
        Err(e) => Err(format!("capture task failed: {e}")),
    }
}

/// What a session offers the viewer for side streams: `Features` bits, their
/// handler, and the user helper to shut down when the session ends.
struct FileSide {
    features: u32,
    handler: Option<Arc<dyn session::StreamHandler>>,
    helper: Option<Arc<crate::helper::relay::HelperSide>>,
}

fn file_side(files: FilesMode, clip: Option<clip::Clipboard>) -> FileSide {
    use proto::features::{ALL, CLIP_FILES, CLIP_TEXT, PUSH, SET_FPS};
    match files {
        FilesMode::Local => match crate::userside::desktop_dir() {
            Ok(dir) => {
                let features = PUSH | SET_FPS | if clip.is_some() { CLIP_TEXT | CLIP_FILES } else { 0 };
                let side = crate::userside::UserSide::new(dir, clip);
                FileSide {
                    features,
                    handler: Some(Arc::new(crate::userside::LocalHandler(side))),
                    helper: None,
                }
            }
            Err(e) => {
                log!("host: no Desktop folder ({e}); receiving files is off");
                FileSide {
                    features: SET_FPS,
                    handler: None,
                    helper: None,
                }
            }
        },
        // Offered even while nobody is signed in: pushes are then refused
        // with `NoUser`, which the viewer explains; clipboard messages are
        // dropped and clipboard files are `Gone`.
        FilesMode::Helper => {
            let side = crate::helper::relay::HelperSide::start(tokio::runtime::Handle::current());
            FileSide {
                features: ALL,
                handler: Some(side.clone()),
                helper: Some(side),
            }
        }
    }
}

async fn host_session_inner(
    link: Link,
    stop: HostStop,
    sas: bool,
    files: FilesMode,
    clip: Option<clip::Clipboard>,
) {
    let src = match open_capture().await {
        Ok(s) => s,
        Err(e) => {
            log!("host: {e}");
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
    // Follows the input desktop when it may (agent as SYSTEM); otherwise stays put.
    let sink = HostSink {
        inj: input::DesktopInjector::new(rect),
        sas,
    };
    let name = link.peer_name.clone();
    let FileSide {
        features,
        handler,
        helper,
    } = file_side(files, clip);
    let opts = session::HostOptions {
        features,
        handler,
        monitors: Some(Arc::new(|| {
            media::list_displays()
                .map(|d| session::monitors::order(&d))
                .unwrap_or_default()
        })),
        ..Default::default()
    };
    let r = session::run_host_with(link, Box::new(src), Box::new(sink), stop.clone(), opts).await;
    if let Some(helper) = helper {
        helper.shutdown();
    }
    match r {
        Ok(()) if stop.reason() == Some(ByeReason::NotTrusted) => {
            log!("host: session with '{name}' ended (device removed)")
        }
        Ok(()) => log!("host: session with '{name}' ended"),
        Err(e) => log!("host: session with '{name}' failed: {e}"),
    }
}

/// The host's input sink: the desktop-following injector, plus Ctrl+Alt+Del
/// when this process may send it (`sas` = the agent runs as LocalSystem).
struct HostSink {
    inj: input::DesktopInjector,
    sas: bool,
}

impl session::InputSink for HostSink {
    fn inject(&mut self, ev: &proto::InputEvent) {
        session::InputSink::inject(&mut self.inj, ev);
    }
    fn release_all(&mut self) {
        session::InputSink::release_all(&mut self.inj);
    }
    fn set_monitor(&mut self, rect: input::Rect) {
        session::InputSink::set_monitor(&mut self.inj, rect);
    }
    fn supports_secure_attention(&self) -> bool {
        self.sas
    }
    fn secure_attention(&mut self) {
        match crate::sas::request_sas() {
            Ok(what) => log!("host: Ctrl+Alt+Del {what}"),
            Err(e) => log!("host: Ctrl+Alt+Del failed: {e}"),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use pairing::TrustedDevice;
    use uuid::Uuid;

    pub(crate) fn sample_trusted(name: &str) -> TrustedDevice {
        TrustedDevice {
            device_id: Uuid::new_v4(),
            name: name.into(),
            fingerprint: [1; 32],
            pair_secret: [2; 32],
        }
    }

    #[test]
    fn link_settings_come_from_the_settings_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("settings.json"), r#"{"upnp":false,"fixed_port":47000}"#).unwrap();
        let cfg = link_config(&Store::open(dir.path()).unwrap());
        assert!(!cfg.upnp);
        assert_eq!(cfg.fixed_port, Some(47000));
        assert!(!cfg.stun_servers.is_empty());
        // A hand-made forward covers every session the host takes, plus a reconnect.
        assert_eq!(link::MAX_FIXED_SESSIONS as usize, crate::hosts::MAX_HOST_SESSIONS + 1);
    }

    #[test]
    fn auto_accept_log_line_notes_replacement() {
        let id = Uuid::from_u128(1);
        assert_eq!(
            auto_accepted_line("노트북", id, false),
            format!("host: auto-accepted new device '노트북' ({id}) by code")
        );
        assert_eq!(
            auto_accepted_line("노트북", id, true),
            format!(
                "host: auto-accepted new device '노트북' ({id}) by code (replaced an existing trusted device)"
            )
        );
    }

    #[test]
    fn status_lists_code_trusted_and_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Store::open(dir.path()).unwrap();
        s.add_trusted(sample_trusted("노트북")).unwrap();
        let mut h = HostRegistry::default();
        let _ = h.admit(Uuid::new_v4(), "거실 PC");
        let st = status_of(&s, &h, &NetState::Ready, false);
        assert_eq!(st.code, s.identity().code.display());
        assert_eq!(
            st.trusted
                .iter()
                .map(|t| t.name.as_str())
                .collect::<Vec<_>>(),
            ["노트북"]
        );
        assert_eq!(st.sessions.len(), 1);
        assert_eq!(st.sessions[0].name, "거실 PC");
        assert_eq!((st.net, st.sas), (NetState::Ready, false));
    }
}
