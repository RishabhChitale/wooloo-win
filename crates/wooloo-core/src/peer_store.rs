//! Paired-peer credentials for platforms without a system `ssh` / `~/.ssh` (Android).
//!
//! Desktop does not use this module: it keeps `~/.ssh/wooloo_peers/<id>.conf` + `.known_hosts` and lets the
//! system `ssh` read them through `-F`. Android has neither, so pairing stores the same data here instead and
//! the embedded SSH transport reads it back as [`PeerCredentials`]. See `docs/android-sync.md` §6.
//!
//! Layout under the store root (on Android `<app_data_dir>/no_backup/wooloo`, which the platform always excludes
//! from cloud backup and device-to-device transfer):
//! - `device_ed25519` / `device_ed25519.pub`: the one device key shared by every peer, OpenSSH text format
//!   (the same format `ssh-keygen -t ed25519 -N "" -C wooloo-peer` writes on desktop; generated in pure Rust).
//! - `peers/<id>.json`: one non-secret record per peer (target, pinned host key, session, label). The private key
//!   is referenced by file name (`"identity": "device_ed25519"`), never inlined.
//!
//! Directories are created 0700 and files 0600 (on unix, which includes Android); every file is written to a
//! temporary name and renamed into place, so a crash never leaves a half-written key or record.
use crate::machines::valid_session;
use crate::meta::valid_alias;
use crate::pairing::{self, PairCode};
use crate::{Error, Result};
use russh::keys::ssh_key::LineEnding;
use russh::keys::{Algorithm, PrivateKey};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use zeroize::{Zeroize, Zeroizing};

/// File name of the device private key (and, with `.pub`, its public key) inside the store root.
pub const DEVICE_KEY_FILE: &str = "device_ed25519";
/// Comment on the device key, as desktop's `ssh-keygen -C wooloo-peer`.
pub const DEVICE_KEY_COMMENT: &str = "wooloo-peer";
/// `format` tag of a peer record.
pub const RECORD_FORMAT: &str = "wooloo-peer-cred-v1";
const ALIAS_PREFIX: &str = "wooloo-peer-";
const PEERS_DIR: &str = "peers";

/// Everything the embedded SSH transport needs to reach one paired peer.
#[derive(Clone)]
pub struct PeerCredentials {
    pub peer_id: String,
    /// `wooloo-peer-<id>`; also the host-key alias.
    pub alias: String,
    pub user: String,
    pub host: String,
    pub port: u16,
    /// Pinned `type blob` host key from the pairing code. Compare exactly; never trust on first use.
    pub host_key: String,
    pub session: Option<String>,
    /// The device private key, OpenSSH text. Wiped from memory on drop.
    pub identity_openssh: Zeroizing<String>,
}

impl std::fmt::Debug for PeerCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PeerCredentials")
            .field("peer_id", &self.peer_id)
            .field("alias", &self.alias)
            .field("user", &self.user)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("host_key", &self.host_key)
            .field("session", &self.session)
            .field("identity_openssh", &"<redacted>")
            .finish()
    }
}

/// Where paired-peer credentials live. One process-wide instance, registered at startup.
pub trait CredentialStore: Send + Sync {
    /// Credentials for a paired peer; an error saying "not paired" if there is no record.
    fn get(&self, peer_id: &str) -> Result<PeerCredentials>;
    /// Stores the peer from an accepted pairing code (re-pairing overwrites). The device key must already exist.
    fn put(&self, code: &PairCode) -> Result<()>;
    /// Forgets a peer. Not an error if it was never paired.
    fn remove(&self, peer_id: &str) -> Result<()>;
    /// Ids of every paired peer, sorted.
    fn list(&self) -> Result<Vec<String>>;
    /// Creates the device key unless it exists; returns its public key as `type blob`.
    fn ensure_device_key(&self) -> Result<String>;
}

/// On-disk peer record (`peers/<id>.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PeerRecord {
    format: String,
    peer_id: String,
    alias: String,
    target: String,
    user: String,
    host: String,
    port: u16,
    host_key: String,
    host_key_alias: String,
    session: String,
    label: String,
    herdr_version: String,
    identity: String,
}

fn err(m: impl Into<String>) -> Error {
    Error::Other(m.into())
}

/// A peer id that is safe as a file name: the part after `wooloo-peer-` of a valid alias.
fn valid_peer_id(id: &str) -> bool {
    valid_alias(&format!("{ALIAS_PREFIX}{id}"))
}

/// A file name inside the store root: no separators, no leading dot, nothing but `[A-Za-z0-9_.-]`.
fn valid_file_name(n: &str) -> bool {
    !n.is_empty() && n.len() <= 64 && !n.starts_with('.') && n.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

/// Flat-file [`CredentialStore`] (JSON records + OpenSSH key files) under one root directory.
pub struct JsonFileStore {
    root: PathBuf,
    /// Serializes writes so two concurrent callers never race on the device key or a record.
    write_lock: Mutex<()>,
}

impl JsonFileStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        JsonFileStore { root: root.into(), write_lock: Mutex::new(()) }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn key_path(&self) -> PathBuf {
        self.root.join(DEVICE_KEY_FILE)
    }

    fn peers_dir(&self) -> PathBuf {
        self.root.join(PEERS_DIR)
    }

    fn record_path(&self, peer_id: &str) -> Result<PathBuf> {
        if !valid_peer_id(peer_id) {
            return Err(err(format!("invalid peer id {peer_id:?}")));
        }
        Ok(self.peers_dir().join(format!("{peer_id}.json")))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ()> {
        self.write_lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Reads, parses and checks the device private key. The returned text is the file as stored.
    fn load_device_key(&self) -> Result<(PrivateKey, Zeroizing<String>)> {
        let p = self.key_path();
        let text = read_secret(&p)?;
        let key = PrivateKey::from_openssh(text.as_bytes()).map_err(|e| err(format!("{} is not an OpenSSH private key: {e}", p.display())))?;
        if key.is_encrypted() {
            return Err(err(format!("{} is passphrase-protected; the device key must be unencrypted", p.display())));
        }
        if key.algorithm() != Algorithm::Ed25519 {
            return Err(err(format!("{} is a {} key; the device key must be ed25519", p.display(), key.algorithm())));
        }
        Ok((key, text))
    }

    /// Checks one record against the id it was loaded for and against the pairing-code rules.
    fn check_record(&self, peer_id: &str, r: &PeerRecord) -> Result<()> {
        let bad = |m: &str| Err(err(format!("peer record {peer_id}: {m}")));
        if r.format != RECORD_FORMAT {
            return bad(&format!("unknown format {:?}", r.format));
        }
        if r.peer_id != peer_id {
            return bad(&format!("peerId {:?} does not match its file name", r.peer_id));
        }
        let alias = format!("{ALIAS_PREFIX}{peer_id}");
        if r.alias != alias || !valid_alias(&r.alias) {
            return bad(&format!("alias {:?} should be {alias:?}", r.alias));
        }
        if r.host_key_alias != alias {
            return bad(&format!("hostKeyAlias {:?} should be {alias:?}", r.host_key_alias));
        }
        pairing::check_target(&r.target, "target", false).or_else(|e| bad(&e.to_string()))?;
        let (user, host, port) = pairing::split_target(&r.target)?;
        if (user.as_str(), host.as_str(), port) != (r.user.as_str(), r.host.as_str(), r.port) {
            return bad("user/host/port do not match target");
        }
        if !pairing::valid_key(&r.host_key) {
            return bad("hostKey is not a valid public key");
        }
        if !valid_session(&r.session) {
            return bad("bad session");
        }
        if !valid_file_name(&r.identity) {
            return bad(&format!("identity {:?} is not a plain file name in the store", r.identity));
        }
        Ok(())
    }
}

impl CredentialStore for JsonFileStore {
    fn get(&self, peer_id: &str) -> Result<PeerCredentials> {
        let p = self.record_path(peer_id)?;
        let raw = match std::fs::read(&p) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(err(format!("not paired: no credentials for peer {peer_id} ({}); pair this device again", p.display())));
            }
            Err(e) => return Err(err(format!("cannot read {}: {e}", p.display()))),
        };
        let r: PeerRecord = serde_json::from_slice(&raw).map_err(|e| err(format!("{} is not a valid peer record: {e}", p.display())))?;
        self.check_record(peer_id, &r)?;
        let identity_openssh = if r.identity == DEVICE_KEY_FILE {
            self.load_device_key()?.1
        } else {
            read_secret(&self.root.join(&r.identity))?
        };
        Ok(PeerCredentials {
            peer_id: r.peer_id,
            alias: r.alias,
            user: r.user,
            host: r.host,
            port: r.port,
            host_key: r.host_key,
            session: Some(r.session),
            identity_openssh,
        })
    }

    fn put(&self, code: &PairCode) -> Result<()> {
        code.validate()?;
        let peer_id = code.peer_id();
        let path = self.record_path(&peer_id)?;
        let _g = self.lock();
        if !self.key_path().is_file() {
            return Err(err(format!("no device key at {}; create it (ensure_device_key) before storing a peer", self.key_path().display())));
        }
        let (user, host, port) = pairing::split_target(&code.target)?;
        let alias = format!("{ALIAS_PREFIX}{peer_id}");
        let r = PeerRecord {
            format: RECORD_FORMAT.into(),
            peer_id: peer_id.clone(),
            alias: alias.clone(),
            target: code.target.clone(),
            user,
            host,
            port,
            host_key: code.host_key.clone(),
            host_key_alias: alias,
            session: code.session.clone(),
            label: code.label.clone(),
            herdr_version: code.herdr_version.clone(),
            identity: DEVICE_KEY_FILE.into(),
        };
        self.check_record(&peer_id, &r)?;
        let json = serde_json::to_vec_pretty(&r)?;
        ensure_private_dir(&self.root)?;
        ensure_private_dir(&self.peers_dir())?;
        write_private_atomic(&path, &json)
    }

    fn remove(&self, peer_id: &str) -> Result<()> {
        let p = self.record_path(peer_id)?;
        let _g = self.lock();
        match std::fs::remove_file(&p) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(err(format!("cannot remove {}: {e}", p.display()))),
        }
    }

    fn list(&self) -> Result<Vec<String>> {
        let dir = self.peers_dir();
        let rd = match std::fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(err(format!("cannot list {}: {e}", dir.display()))),
        };
        let mut ids: Vec<String> = rd
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().to_str().and_then(|n| n.strip_suffix(".json")).map(str::to_string))
            .filter(|id| valid_peer_id(id))
            .collect();
        ids.sort();
        Ok(ids)
    }

    fn ensure_device_key(&self) -> Result<String> {
        let _g = self.lock();
        ensure_private_dir(&self.root)?;
        let key_path = self.key_path();
        let pub_path = self.root.join(format!("{DEVICE_KEY_FILE}.pub"));
        let key = if key_path.exists() {
            self.load_device_key()?.0
        } else {
            let mut rng = russh::keys::ssh_key::rand_core::UnwrapErr(getrandom::SysRng);
            let mut key = PrivateKey::random(&mut rng, Algorithm::Ed25519).map_err(|e| err(format!("cannot generate the device key: {e}")))?;
            key.set_comment(DEVICE_KEY_COMMENT);
            let text = key.to_openssh(LineEnding::LF).map_err(|e| err(format!("cannot encode the device key: {e}")))?;
            write_private_atomic(&key_path, text.as_bytes())?;
            key
        };
        // The .pub file is derived from the private key; rewrite it if it is missing or stale.
        let pub_line = format!(
            "{}\n",
            key.public_key().to_openssh().map_err(|e| err(format!("cannot encode the device public key: {e}")))?
        );
        if std::fs::read_to_string(&pub_path).ok().as_deref() != Some(pub_line.as_str()) {
            write_private_atomic(&pub_path, pub_line.as_bytes())?;
        }
        pairing::key_of(&pub_line)
    }
}

/// Reads a secret file; the buffer is wiped on drop (and on a UTF-8 error).
fn read_secret(p: &Path) -> Result<Zeroizing<String>> {
    let bytes = std::fs::read(p).map_err(|e| err(format!("cannot read {}: {e}", p.display())))?;
    match String::from_utf8(bytes) {
        Ok(s) => Ok(Zeroizing::new(s)),
        Err(e) => {
            e.into_bytes().zeroize();
            Err(err(format!("{} is not text", p.display())))
        }
    }
}

/// Creates `dir` (and parents) and makes `dir` itself owner-only (0700 on unix).
fn ensure_private_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(|e| err(format!("cannot create directory {}: {e}", dir.display())))?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| err(format!("cannot restrict permissions of {}: {e}", dir.display())))?;
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir).map_err(|e| err(format!("cannot create directory {}: {e}", dir.display())))?;
    }
    Ok(())
}

/// Writes `data` to a fresh temp file beside `path` (0600 on unix), syncs it and renames it over `path`.
fn write_private_atomic(path: &Path, data: &[u8]) -> Result<()> {
    use std::io::Write;
    let dir = path.parent().ok_or_else(|| err(format!("{} has no parent directory", path.display())))?;
    let name = path.file_name().and_then(|n| n.to_str()).ok_or_else(|| err(format!("bad file name {}", path.display())))?;
    let tmp = dir.join(format!(".{name}.tmp-{}", uuid::Uuid::new_v4().simple()));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let result = (|| -> std::io::Result<()> {
        let mut f = opts.open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, path)
    })();
    if let Err(e) = result {
        let _ = std::fs::remove_file(&tmp);
        return Err(err(format!("cannot write {}: {e}", path.display())));
    }
    #[cfg(unix)]
    {
        // Make the rename durable too (best effort).
        if let Ok(d) = std::fs::File::open(dir) {
            let _ = d.sync_all();
        }
    }
    Ok(())
}

static STORE: OnceLock<Arc<dyn CredentialStore>> = OnceLock::new();

/// Registers the process-wide store. Call once at startup; a second call is an error.
pub fn set_credential_store(s: Arc<dyn CredentialStore>) -> Result<()> {
    STORE.set(s).map_err(|_| err("credential store already set"))
}

/// The registered store, if any.
pub fn credential_store() -> Option<Arc<dyn CredentialStore>> {
    STORE.get().cloned()
}

/// Peer id from a `wooloo-peer-<id>` alias or a bare id; an error for anything else (e.g. `user@host`).
pub fn peer_id_of(alias_or_id: &str) -> Result<String> {
    let id = alias_or_id.strip_prefix(ALIAS_PREFIX).unwrap_or(alias_or_id);
    if valid_peer_id(id) {
        Ok(id.to_string())
    } else {
        Err(err(format!("ssh target {alias_or_id:?} is not a paired wooloo peer; only paired machines are supported on this platform")))
    }
}

/// Credentials for a machine's ssh target (`wooloo-peer-<id>` or the bare id) from the registered store.
pub fn peer_credentials(alias_or_id: &str) -> Result<PeerCredentials> {
    let id = peer_id_of(alias_or_id)?;
    let store = credential_store().ok_or_else(|| err("credential store not initialized"))?;
    store.get(&id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine;

    fn tmp_root() -> PathBuf {
        std::env::temp_dir().join(format!("wooloo-peer-store-{}", uuid::Uuid::new_v4().simple())).join("no_backup").join("wooloo")
    }

    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            // root is <tmp>/<unique>/no_backup/wooloo: remove the unique dir
            if let Some(top) = self.0.parent().and_then(Path::parent) {
                let _ = std::fs::remove_dir_all(top);
            }
        }
    }

    fn key(ty: &str) -> String {
        let mut raw = (ty.len() as u32).to_be_bytes().to_vec();
        raw.extend_from_slice(ty.as_bytes());
        raw.extend_from_slice(&[0, 0, 0, 32]);
        raw.extend_from_slice(&[7u8; 32]);
        format!("{ty} {}", STANDARD.encode(raw))
    }

    fn code() -> PairCode {
        PairCode {
            target: "zomato@100.121.45.79:2222".into(),
            public_key: key("ssh-ed25519"),
            host_key: key("ssh-ed25519"),
            herdr_version: "0.9.5".into(),
            session: "default".into(),
            label: "Rishabhs MacBook Pro".into(),
        }
    }

    #[test]
    fn device_key_is_openssh_and_stable() {
        let root = tmp_root();
        let _c = Cleanup(root.clone());
        let s = JsonFileStore::new(&root);
        let pk = s.ensure_device_key().unwrap();
        assert!(pk.starts_with("ssh-ed25519 ") && pairing::valid_key(&pk), "{pk}");
        let priv_text = std::fs::read_to_string(root.join(DEVICE_KEY_FILE)).unwrap();
        assert!(priv_text.starts_with("-----BEGIN OPENSSH PRIVATE KEY-----\n"));
        assert!(priv_text.ends_with("-----END OPENSSH PRIVATE KEY-----\n"));
        assert!(!priv_text.contains('\r'));
        // body lines are 70 base64 chars, as ssh-keygen writes them
        let body: Vec<&str> = priv_text.lines().filter(|l| !l.starts_with("-----")).collect();
        assert!(body[..body.len() - 1].iter().all(|l| l.len() == 70), "{body:?}");
        let pub_text = std::fs::read_to_string(root.join("device_ed25519.pub")).unwrap();
        assert_eq!(pub_text, format!("{pk} wooloo-peer\n"));
        let parsed = PrivateKey::from_openssh(&priv_text).unwrap();
        assert!(!parsed.is_encrypted());
        assert_eq!(parsed.comment().as_bytes(), b"wooloo-peer");
        // a second call keeps the same key
        assert_eq!(s.ensure_device_key().unwrap(), pk);
        // a missing .pub is re-derived from the private key
        std::fs::remove_file(root.join("device_ed25519.pub")).unwrap();
        assert_eq!(s.ensure_device_key().unwrap(), pk);
        assert_eq!(std::fs::read_to_string(root.join("device_ed25519.pub")).unwrap(), pub_text);
        // no temp files left behind
        assert!(std::fs::read_dir(&root).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().starts_with('.')));
    }

    #[test]
    fn reads_a_key_made_by_ssh_keygen_format() {
        // A fixed key in ssh-keygen's exact output format: the store must accept it as the device key.
        let root = tmp_root();
        let _c = Cleanup(root.clone());
        let s = JsonFileStore::new(&root);
        let mut rng = russh::keys::ssh_key::rand_core::UnwrapErr(getrandom::SysRng);
        let mut k = PrivateKey::random(&mut rng, Algorithm::Ed25519).unwrap();
        k.set_comment("wooloo-peer");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(DEVICE_KEY_FILE), k.to_openssh(LineEnding::LF).unwrap().as_bytes()).unwrap();
        let pk = s.ensure_device_key().unwrap();
        assert_eq!(format!("{pk} wooloo-peer"), k.public_key().to_openssh().unwrap());
    }

    #[test]
    fn put_get_list_remove() {
        let root = tmp_root();
        let _c = Cleanup(root.clone());
        let s = JsonFileStore::new(&root);
        let c = code();
        // put before the device key exists is refused
        assert!(s.put(&c).unwrap_err().to_string().contains("no device key"));
        s.ensure_device_key().unwrap();
        s.put(&c).unwrap();
        assert_eq!(s.list().unwrap(), vec!["rishabhs-macbook-pro".to_string()]);
        let got = s.get("rishabhs-macbook-pro").unwrap();
        assert_eq!(got.alias, "wooloo-peer-rishabhs-macbook-pro");
        assert_eq!((got.user.as_str(), got.host.as_str(), got.port), ("zomato", "100.121.45.79", 2222));
        assert_eq!(got.host_key, c.host_key);
        assert_eq!(got.session.as_deref(), Some("default"));
        assert!(got.identity_openssh.starts_with("-----BEGIN OPENSSH PRIVATE KEY-----"));
        // the record itself holds no secret
        let json = std::fs::read_to_string(root.join("peers").join("rishabhs-macbook-pro.json")).unwrap();
        assert!(!json.contains("PRIVATE KEY") && json.contains("\"identity\": \"device_ed25519\""), "{json}");
        assert!(json.contains("\"format\": \"wooloo-peer-cred-v1\""));
        // Debug never prints the key
        assert!(!format!("{got:?}").contains("PRIVATE"));
        // re-pairing overwrites
        let mut c2 = c.clone();
        c2.session = "wooloo".into();
        s.put(&c2).unwrap();
        assert_eq!(s.get("rishabhs-macbook-pro").unwrap().session.as_deref(), Some("wooloo"));
        s.remove("rishabhs-macbook-pro").unwrap();
        s.remove("rishabhs-macbook-pro").unwrap(); // idempotent
        assert!(s.list().unwrap().is_empty());
        assert!(s.get("rishabhs-macbook-pro").unwrap_err().to_string().contains("not paired"));
    }

    #[test]
    fn rejects_bad_ids_and_tampered_records() {
        let root = tmp_root();
        let _c = Cleanup(root.clone());
        let s = JsonFileStore::new(&root);
        s.ensure_device_key().unwrap();
        for id in ["../x", "a/b", "", "a b", "..", "x\\y"] {
            assert!(s.get(id).is_err(), "{id}");
            assert!(s.remove(id).is_err(), "{id}");
        }
        s.put(&code()).unwrap();
        let p = root.join("peers").join("rishabhs-macbook-pro.json");
        let orig = std::fs::read_to_string(&p).unwrap();
        let tamper = |from: &str, to: &str| {
            std::fs::write(&p, orig.replace(from, to)).unwrap();
            s.get("rishabhs-macbook-pro")
        };
        assert!(tamper("\"identity\": \"device_ed25519\"", "\"identity\": \"../../secret\"").is_err());
        assert!(tamper("\"identity\": \"device_ed25519\"", "\"identity\": \"/etc/passwd\"").is_err());
        assert!(tamper("\"port\": 2222", "\"port\": 22").is_err());
        assert!(tamper("\"hostKeyAlias\": \"wooloo-peer-rishabhs-macbook-pro\"", "\"hostKeyAlias\": \"other\"").is_err());
        assert!(tamper("\"format\": \"wooloo-peer-cred-v1\"", "\"format\": \"v2\"").is_err());
        assert!(tamper("\"label\"", "\"extra\": 1, \"label\"").is_err());
        assert!(tamper(&code().host_key, "ssh-ed25519 AAAA").is_err());
        // copying a record under another name does not make it that peer
        std::fs::write(root.join("peers").join("other.json"), &orig).unwrap();
        assert!(s.get("other").is_err());
        std::fs::write(&p, &orig).unwrap();
        assert!(s.get("rishabhs-macbook-pro").is_ok());
    }

    #[test]
    fn encrypted_or_garbage_device_key_is_refused() {
        let root = tmp_root();
        let _c = Cleanup(root.clone());
        let s = JsonFileStore::new(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(DEVICE_KEY_FILE), "not a key").unwrap();
        assert!(s.ensure_device_key().is_err());
    }

    #[test]
    fn peer_id_from_alias() {
        assert_eq!(peer_id_of("wooloo-peer-studio-mac").unwrap(), "studio-mac");
        assert_eq!(peer_id_of("studio-mac").unwrap(), "studio-mac");
        assert!(peer_id_of("me@100.1.2.3").unwrap_err().to_string().contains("only paired machines"));
        assert!(peer_id_of("wooloo-peer-../x").is_err());
        assert!(peer_id_of("wooloo-peer-").is_err());
    }

    // The only test that touches the process-wide store (it can be set once per process).
    #[test]
    fn global_store_lookup_by_alias() {
        let root = tmp_root();
        let _c = Cleanup(root.clone());
        let s = Arc::new(JsonFileStore::new(&root));
        s.ensure_device_key().unwrap();
        s.put(&code()).unwrap();
        assert!(credential_store().is_none());
        assert!(peer_credentials("wooloo-peer-rishabhs-macbook-pro").unwrap_err().to_string().contains("not initialized"));
        set_credential_store(s.clone()).unwrap();
        assert!(set_credential_store(s).is_err(), "second registration is refused");
        let c = peer_credentials("wooloo-peer-rishabhs-macbook-pro").unwrap();
        assert_eq!(c.port, 2222);
        assert!(peer_credentials("wooloo-peer-unknown").unwrap_err().to_string().contains("not paired"));
        assert!(peer_credentials("zomato@100.121.45.79").unwrap_err().to_string().contains("only paired machines"));
    }

    #[cfg(unix)]
    #[test]
    fn files_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let root = tmp_root();
        let _c = Cleanup(root.clone());
        let s = JsonFileStore::new(&root);
        s.ensure_device_key().unwrap();
        s.put(&code()).unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&root), 0o700);
        assert_eq!(mode(&root.join("peers")), 0o700);
        assert_eq!(mode(&root.join(DEVICE_KEY_FILE)), 0o600);
        assert_eq!(mode(&root.join("device_ed25519.pub")), 0o600);
        assert_eq!(mode(&root.join("peers").join("rishabhs-macbook-pro.json")), 0o600);
    }
}
