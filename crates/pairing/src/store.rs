use crate::identity::Identity;
use crate::seal::PairError;
use proto::DeviceCode;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::path::{Path, PathBuf};
use uuid::Uuid;

type Result<T> = std::result::Result<T, PairError>;

fn io<E: std::fmt::Display>(e: E) -> PairError {
    PairError::Io(e.to_string())
}

mod hex32 {
    use serde::{de::Error, Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(v: &[u8; 32], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&hex::encode(v))
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<[u8; 32], D::Error> {
        let s = String::deserialize(d)?;
        hex::decode(&s)
            .map_err(D::Error::custom)?
            .try_into()
            .map_err(|_| D::Error::custom("expected 32 bytes"))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrustedDevice {
    pub device_id: Uuid,
    pub name: String,
    #[serde(with = "hex32")]
    pub fingerprint: [u8; 32],
    #[serde(with = "hex32")]
    pub pair_secret: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Peer {
    pub device_id: Uuid,
    /// The name the PC reported about itself when it was registered.
    pub name: String,
    /// A name chosen on this PC only (never sent anywhere). Shown instead of `name`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    #[serde(with = "hex32")]
    pub fingerprint: [u8; 32],
    #[serde(with = "hex32")]
    pub pair_secret: [u8; 32],
}

impl Peer {
    /// The name to show in this program: the local alias if set, else the PC's own name.
    pub fn display_name(&self) -> &str {
        self.alias.as_deref().unwrap_or(&self.name)
    }
}

#[derive(Serialize, Deserialize)]
struct IdentityFile {
    device_id: Uuid,
    name: String,
    code: String,
    cert_der: String,
    key_der: String,
}

/// Host settings (`settings.json`). Missing fields take their defaults.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Settings {
    /// A new device that knows the code connects without asking the user.
    #[serde(default = "default_true")]
    auto_accept_code: bool,
    /// Host: forward session ports on the router with UPnP.
    #[serde(default = "default_true")]
    upnp: bool,
    /// Host: a hand-forwarded port for sessions (see `link::LinkConfig`).
    #[serde(default)]
    fixed_port: Option<u16>,
}

fn default_true() -> bool {
    true
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            auto_accept_code: true,
            upnp: true,
            fixed_port: None,
        }
    }
}

pub struct Store {
    dir: PathBuf,
    identity: Identity,
    trusted: Vec<TrustedDevice>,
    peers: Vec<Peer>,
    settings: Settings,
    /// Why the settings file was ignored, for the owner's log.
    settings_warning: Option<String>,
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, bytes).map_err(io)?;
    std::fs::rename(&tmp, path).map_err(io)
}

fn save_json<T: Serialize>(path: &Path, v: &T) -> Result<()> {
    write_atomic(path, &serde_json::to_vec_pretty(v).map_err(io)?)
}

fn load_json<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match std::fs::read(path) {
        Ok(b) => serde_json::from_slice(&b)
            .map(Some)
            .map_err(|_| PairError::Corrupt),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io(e)),
    }
}

impl Store {
    pub fn open(dir: &Path) -> Result<Store> {
        std::fs::create_dir_all(dir).map_err(io)?;
        let identity = match load_json::<IdentityFile>(&dir.join("identity.json"))? {
            Some(f) => Identity {
                device_id: f.device_id,
                name: f.name,
                code: DeviceCode::parse(&f.code).map_err(|_| PairError::Corrupt)?,
                cert_der: hex::decode(f.cert_der).map_err(|_| PairError::Corrupt)?,
                key_der: hex::decode(f.key_der).map_err(|_| PairError::Corrupt)?,
            },
            None => {
                let name = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "PC".to_string());
                Identity::create(&name)
            }
        };
        let trusted = load_json(&dir.join("trusted.json"))?.unwrap_or_default();
        let peers = load_json(&dir.join("peers.json"))?.unwrap_or_default();
        // Settings never stop the store from opening: unreadable means defaults.
        let (settings, settings_warning) = match load_json::<Settings>(&dir.join("settings.json")) {
            Ok(s) => (s.unwrap_or_default(), None),
            Err(e) => (
                Settings::default(),
                Some(format!("settings.json ignored ({e}); using defaults")),
            ),
        };
        let s = Store {
            dir: dir.to_path_buf(),
            identity,
            trusted,
            peers,
            settings,
            settings_warning,
        };
        s.save_identity()?; // persist a freshly created identity
        Ok(s)
    }

    pub fn identity(&self) -> &Identity {
        &self.identity
    }

    pub fn identity_mut(&mut self) -> &mut Identity {
        &mut self.identity
    }

    pub fn save_identity(&self) -> Result<()> {
        let i = &self.identity;
        save_json(
            &self.dir.join("identity.json"),
            &IdentityFile {
                device_id: i.device_id,
                name: i.name.clone(),
                code: i.code.as_str().to_string(),
                cert_der: hex::encode(&i.cert_der),
                key_der: hex::encode(&i.key_der),
            },
        )
    }

    fn save_trusted(&self) -> Result<()> {
        save_json(&self.dir.join("trusted.json"), &self.trusted)
    }

    fn save_peers(&self) -> Result<()> {
        save_json(&self.dir.join("peers.json"), &self.peers)
    }

    /// A new device that pairs with the right code connects without asking
    /// (default on). Off: the user approves each new device once.
    pub fn auto_accept_code(&self) -> bool {
        self.settings.auto_accept_code
    }

    /// Host: forward session ports on the router with UPnP (default on; set
    /// by editing `settings.json`).
    pub fn upnp(&self) -> bool {
        self.settings.upnp
    }

    /// Host: the hand-forwarded port for sessions, if `settings.json` names one.
    /// Ignored when 0 or too high to leave room for the sessions' ports
    /// (`link::MAX_FIXED_SESSIONS`, 3).
    pub fn fixed_port(&self) -> Option<u16> {
        self.settings.fixed_port.filter(|&p| p != 0 && p <= u16::MAX - 2)
    }

    /// Saved first: if the write fails the setting keeps its old value.
    pub fn set_auto_accept_code(&mut self, on: bool) -> Result<()> {
        let next = Settings {
            auto_accept_code: on,
            ..self.settings.clone()
        };
        save_json(&self.dir.join("settings.json"), &next)?;
        self.settings = next;
        Ok(())
    }

    /// Once: why the settings file could not be used (corrupt or unreadable).
    pub fn take_settings_warning(&mut self) -> Option<String> {
        self.settings_warning.take()
    }

    pub fn trusted(&self) -> &[TrustedDevice] {
        &self.trusted
    }

    pub fn add_trusted(&mut self, d: TrustedDevice) -> Result<()> {
        self.trusted.retain(|t| t.device_id != d.device_id);
        self.trusted.push(d);
        self.save_trusted()
    }

    pub fn remove_trusted(&mut self, id: &Uuid) -> Result<()> {
        self.trusted.retain(|t| &t.device_id != id);
        self.save_trusted()
    }

    pub fn find_trusted(&self, id: &Uuid) -> Option<&TrustedDevice> {
        self.trusted.iter().find(|t| &t.device_id == id)
    }

    pub fn peers(&self) -> &[Peer] {
        &self.peers
    }

    pub fn upsert_peer(&mut self, p: Peer) -> Result<()> {
        match self.peers.iter_mut().find(|x| x.device_id == p.device_id) {
            Some(x) => {
                // Re-registering keeps the alias this user gave the PC.
                let alias = p.alias.clone().or_else(|| x.alias.take());
                *x = Peer { alias, ..p };
            }
            None => self.peers.push(p),
        }
        self.save_peers()
    }

    pub fn rename_peer(&mut self, id: &Uuid, name: &str) -> Result<()> {
        if let Some(p) = self.peers.iter_mut().find(|p| &p.device_id == id) {
            let name = name.trim();
            p.alias = if name.is_empty() || name == p.name {
                None
            } else {
                Some(name.chars().take(40).collect())
            };
        }
        self.save_peers()
    }

    pub fn remove_peer(&mut self, id: &Uuid) -> Result<()> {
        self.peers.retain(|p| &p.device_id != id);
        self.save_peers()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_trusted() -> TrustedDevice {
        TrustedDevice {
            device_id: Uuid::new_v4(),
            name: "viewer".into(),
            fingerprint: [3; 32],
            pair_secret: [4; 32],
        }
    }

    #[test]
    fn store_persists_and_removes_trusted() {
        let dir = tempfile::tempdir().unwrap();
        let id = {
            let mut s = Store::open(dir.path()).unwrap();
            let d = sample_trusted();
            s.add_trusted(d.clone()).unwrap();
            d.device_id
        };
        let mut s = Store::open(dir.path()).unwrap();
        assert!(s.find_trusted(&id).is_some());
        s.remove_trusted(&id).unwrap();
        assert!(Store::open(dir.path()).unwrap().find_trusted(&id).is_none());
    }

    #[test]
    fn identity_is_stable_across_opens() {
        let dir = tempfile::tempdir().unwrap();
        let a = Store::open(dir.path()).unwrap().identity().clone();
        let b = Store::open(dir.path()).unwrap().identity().clone();
        assert_eq!(a.device_id, b.device_id);
        assert_eq!(a.code, b.code);
        assert_eq!(a.fingerprint(), b.fingerprint());
        assert_eq!(a.key_der, b.key_der);
    }

    #[test]
    fn regenerate_code_keeps_trusted() {
        let dir = tempfile::tempdir().unwrap();
        let (old, id) = {
            let mut s = Store::open(dir.path()).unwrap();
            let d = sample_trusted();
            s.add_trusted(d.clone()).unwrap();
            let old = s.identity().code.clone();
            s.identity_mut().regenerate_code();
            s.save_identity().unwrap();
            (old, d.device_id)
        };
        let s = Store::open(dir.path()).unwrap();
        assert_ne!(s.identity().code, old);
        assert!(s.find_trusted(&id).is_some());
    }

    #[test]
    fn peers_upsert_rename_remove() {
        let dir = tempfile::tempdir().unwrap();
        let id = Uuid::new_v4();
        let p = Peer {
            device_id: id,
            name: "A".into(),
            alias: None,
            fingerprint: [1; 32],
            pair_secret: [2; 32],
        };
        {
            let mut s = Store::open(dir.path()).unwrap();
            s.upsert_peer(p.clone()).unwrap();
            s.upsert_peer(p.clone()).unwrap();
            assert_eq!(s.peers().len(), 1);
            s.rename_peer(&id, "B").unwrap();
        }
        let mut s = Store::open(dir.path()).unwrap();
        assert_eq!(s.peers()[0].display_name(), "B");
        assert_eq!(s.peers()[0].pair_secret, [2; 32]);
        s.remove_peer(&id).unwrap();
        assert!(Store::open(dir.path()).unwrap().peers().is_empty());
    }

    #[test]
    fn alias_is_local_and_survives_re_pairing() {
        let dir = tempfile::tempdir().unwrap();
        let id = Uuid::new_v4();
        let p = Peer {
            device_id: id,
            name: "DESKTOP-1".into(),
            alias: None,
            fingerprint: [1; 32],
            pair_secret: [2; 32],
        };
        let mut s = Store::open(dir.path()).unwrap();
        s.upsert_peer(p.clone()).unwrap();
        assert_eq!(s.peers()[0].display_name(), "DESKTOP-1");
        s.rename_peer(&id, "  거실 PC ").unwrap();
        assert_eq!(s.peers()[0].name, "DESKTOP-1");
        assert_eq!(s.peers()[0].display_name(), "거실 PC");
        // Pairing again with the code (host sends its own name) keeps the alias.
        s.upsert_peer(Peer {
            name: "DESKTOP-NEW".into(),
            pair_secret: [3; 32],
            ..p.clone()
        })
        .unwrap();
        let s2 = Store::open(dir.path()).unwrap();
        assert_eq!(s2.peers()[0].name, "DESKTOP-NEW");
        assert_eq!(s2.peers()[0].display_name(), "거실 PC");
        // Clearing the alias (empty) falls back to the PC's own name.
        let mut s = s2;
        s.rename_peer(&id, "   ").unwrap();
        assert_eq!(s.peers()[0].alias, None);
        assert_eq!(s.peers()[0].display_name(), "DESKTOP-NEW");
    }

    #[test]
    fn auto_accept_defaults_on_without_settings_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Store::open(dir.path()).unwrap();
        assert!(s.auto_accept_code());
        assert_eq!(s.take_settings_warning(), None);
        // An existing install (identity, no settings file) is also on.
        drop(s);
        assert!(!dir.path().join("settings.json").exists());
        assert!(Store::open(dir.path()).unwrap().auto_accept_code());
    }

    #[test]
    fn auto_accept_off_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Store::open(dir.path()).unwrap();
        s.set_auto_accept_code(false).unwrap();
        assert!(!s.auto_accept_code());
        let mut s = Store::open(dir.path()).unwrap();
        assert!(!s.auto_accept_code());
        s.set_auto_accept_code(true).unwrap();
        assert!(Store::open(dir.path()).unwrap().auto_accept_code());
    }

    #[test]
    fn failed_settings_write_keeps_the_old_value() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Store::open(dir.path()).unwrap();
        // A directory where the temp file goes makes the write fail.
        std::fs::create_dir(dir.path().join("settings.json.tmp")).unwrap();
        assert!(s.set_auto_accept_code(false).is_err());
        assert!(s.auto_accept_code());
    }

    #[test]
    fn corrupt_settings_mean_auto_accept_on_with_warning() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("settings.json"), b"{not json").unwrap();
        let mut s = Store::open(dir.path()).unwrap();
        assert!(s.auto_accept_code());
        assert!(s.take_settings_warning().is_some());
        assert_eq!(s.take_settings_warning(), None);
        // Unknown fields alone are not corruption.
        std::fs::write(dir.path().join("settings.json"), br#"{"later":1}"#).unwrap();
        let mut s = Store::open(dir.path()).unwrap();
        assert!(s.auto_accept_code());
        assert_eq!(s.take_settings_warning(), None);
    }

    #[test]
    fn old_peers_file_without_alias_still_loads() {
        let dir = tempfile::tempdir().unwrap();
        let id = Uuid::new_v4();
        let json = format!(
            "[{{\"device_id\":\"{id}\",\"name\":\"A\",\"fingerprint\":\"{f}\",\"pair_secret\":\"{f}\"}}]",
            f = "01".repeat(32)
        );
        std::fs::write(dir.path().join("peers.json"), json).unwrap();
        let s = Store::open(dir.path()).unwrap();
        assert_eq!(s.peers()[0].display_name(), "A");
    }

    #[test]
    fn old_settings_file_keeps_defaults() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("settings.json"), r#"{"auto_accept_code":false}"#).unwrap();
        let s = Store::open(dir.path()).unwrap();
        assert!(!s.auto_accept_code());
        assert!(s.upnp());
        assert_eq!(s.fixed_port(), None);
    }

    #[test]
    fn hand_edited_port_settings_survive_other_changes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("settings.json"), r#"{"upnp":false,"fixed_port":47000}"#).unwrap();
        let mut s = Store::open(dir.path()).unwrap();
        assert!(!s.upnp());
        assert_eq!(s.fixed_port(), Some(47000));
        s.set_auto_accept_code(false).unwrap();
        let s = Store::open(dir.path()).unwrap();
        assert_eq!((s.upnp(), s.fixed_port()), (false, Some(47000)));
    }

    #[test]
    fn fixed_port_that_leaves_no_room_is_ignored() {
        for (v, want) in [("0", None), ("65535", None), ("65534", None), ("65533", Some(65533))] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("settings.json"), format!(r#"{{"fixed_port":{v}}}"#)).unwrap();
            assert_eq!(Store::open(dir.path()).unwrap().fixed_port(), want, "{v}");
        }
    }
}
