//! "Pair device" commands: the Windows half of the Mac<->Windows peer pairing.
//! Logic that can be tested without a machine lives in `wooloo_core::pairing`; this file does the I/O.
use super::{s, App, Res};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::process::Command as Proc;
use tauri::path::BaseDirectory;
use tauri::{AppHandle, Manager, State};
use wooloo_core::clients::{self, ClientsFile};
use wooloo_core::machines::Machine;
use wooloo_core::pairing::{self, AnyPairCode, ConflictCheck, PairCode};

const KEY_FILE: &str = "wooloo_peer_ed25519";
const DISPATCHER: &str = "peer-dispatch.ps1";
/// Desktop bookkeeping of devices this PC authorized (wooloo_core::clients), in the app config dir.
const CLIENTS_FILE: &str = "clients.toml";
/// Android has no sshd: it can pair with a computer (full code) but can't let another device in (client code).
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
const CANT_HOST: &str = "this device can't host connections: it can only connect to a computer. Paste the other computer's code (it starts with wooloo-pair-v1:), not a phone's code.";

fn config_dir(h: &AppHandle) -> Res<PathBuf> {
    h.path().app_config_dir().map_err(|e| format!("cannot find the wooloo config directory: {e}"))
}

/// Re-copy the bundled dispatcher over an installed one, so an app update takes effect without re-pairing.
/// Only when a dispatcher is already installed (i.e. this PC has been paired); failures are ignored.
pub fn refresh_dispatcher(app: &AppHandle) {
    let Ok(cfg) = config_dir(app) else { return };
    let dst = cfg.join(DISPATCHER);
    if !dst.exists() {
        return;
    }
    copy_bundled(app, &cfg);
}

const SYNC_BIN: &str = "wooloo-sync.exe";

/// Copy the bundled dispatcher and sync responder into the config dir (errors ignored: best effort).
fn copy_bundled(app: &AppHandle, cfg: &std::path::Path) {
    for name in [DISPATCHER, SYNC_BIN, "herdr_compat.py", "herdr_client.py", "vt_mini.py", "conpty_mini.py"] {
        if let Ok(src) = app.path().resolve(format!("resources/{name}"), BaseDirectory::Resource) {
            // the repo carries an empty placeholder; the release build replaces it with the real binary
            if std::fs::metadata(&src).map(|m| m.len() > 0).unwrap_or(false) {
                let _ = std::fs::copy(&src, cfg.join(name));
            }
        }
    }
}

#[cfg_attr(target_os = "android", allow(dead_code))]
fn home() -> Res<PathBuf> {
    std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).map(PathBuf::from).ok_or_else(|| "no home directory".to_string())
}

/// A child process with no console window (this is a GUI app).
fn proc(cmd: &str) -> Proc {
    #[allow(unused_mut)]
    let mut c = Proc::new(cmd);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    c
}

fn run(cmd: &str, args: &[&str]) -> Option<String> {
    let o = proc(cmd).args(args).output().ok()?;
    o.status.success().then(|| String::from_utf8_lossy(&o.stdout).into_owned())
}

/// Error text for a file operation: what we tried, the path and the OS error.
fn io<'a>(what: &'a str, path: &'a Path) -> impl Fn(std::io::Error) -> String + 'a {
    move |e| format!("cannot {what} {}: {e}", path.display())
}

fn herdr_version() -> Res<String> {
    let mut r = wooloo_core::resolve::resolve_herdr();
    if r.is_err() {
        wooloo_core::resolve::invalidate();
        r = wooloo_core::resolve::resolve_herdr();
    }
    let r = r?;
    let exe = r.path.to_string_lossy().into_owned();
    let t = run(&exe, &["--version"]).ok_or_else(|| format!("cannot run `{exe} --version`: it failed. Resolved via:\n  {}", r.tried.join("\n  ")))?;
    let v = t.lines().next().unwrap_or("").trim().trim_start_matches("herdr").trim().to_string();
    if v.is_empty() { Err("`herdr --version` printed nothing".into()) } else { Ok(v) }
}

fn herdr_path() -> Option<String> {
    wooloo_core::resolve::resolve_herdr().ok().map(|r| r.path.to_string_lossy().into_owned())
}

/// `ssh-keyscan -t ed25519 <addr>`; Err text = exit status + first stderr line (or the spawn error).
fn keyscan(addr: &str) -> Result<String, String> {
    let o = proc("ssh-keyscan")
        .args(["-T", "5", "-t", "ed25519", addr])
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("cannot run ssh-keyscan (OpenSSH client missing?): {e}"))?;
    let out = String::from_utf8_lossy(&o.stdout);
    if o.status.success() {
        if let Some(k) = pairing::parse_keyscan(&out) {
            return Ok(k);
        }
    }
    let stderr = String::from_utf8_lossy(&o.stderr);
    let first = stderr.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
    let why = if o.status.success() { "no ed25519 key in output" } else { "" };
    Err(format!("{} {why} {first}", o.status).split_whitespace().collect::<Vec<_>>().join(" "))
}

/// This PC's sshd host key: ssh-keyscan on loopback first (any user may run it); the key file only as a fallback,
/// because C:\ProgramData\ssh\ssh_host_ed25519_key.pub is admin-only on Windows.
fn host_key() -> Res<String> {
    let pd = std::env::var("ProgramData").unwrap_or_else(|_| "C:\\ProgramData".into());
    let p = Path::new(&pd).join("ssh").join("ssh_host_ed25519_key.pub");
    pairing::resolve_host_key(
        keyscan,
        || {
            let attempt = |e: String| pairing::Attempt { what: String::new(), err: e };
            let t = std::fs::read_to_string(&p).map_err(|e| attempt(e.to_string()))?;
            pairing::key_of(&t).map_err(|e| attempt(e.to_string()))
        },
        &p.display().to_string(),
    )
}

/// (member of the Administrators group, running elevated). sshd reads administrators_authorized_keys for members.
#[cfg_attr(target_os = "android", allow(dead_code))]
fn admin_flags() -> (bool, bool) {
    run("whoami", &["/groups"]).map(|t| pairing::admin_flags(&t)).unwrap_or((false, false))
}

/// Writing C:\\ProgramData\\ssh\\administrators_authorized_keys and icacls need elevation; ~/.ssh/authorized_keys does not.
#[cfg_attr(target_os = "android", allow(dead_code))]
fn is_admin() -> bool {
    admin_flags().0
}

#[derive(Serialize)]
pub struct LocalInfo {
    code: String,
    peer_id: String,
    public_fp: String,
    host_fp: String,
    /// Absolute path of this PC's herdr executable (resolved from the registry / installer dirs), for display.
    herdr_path: Option<String>,
}

#[derive(Serialize)]
pub struct Defaults {
    /// `user@host` to prefill; the user may edit it. Empty parts are left out.
    target: String,
    user: String,
    host: String,
    /// What was found or what is missing / wrong, for the dialog to show.
    notes: Vec<String>,
}

/// Runs `tailscale` from PATH, then from the default Windows install folder.
fn tailscale(args: &[&str]) -> Option<String> {
    run("tailscale", args).or_else(|| {
        let pf = std::env::var("ProgramFiles").unwrap_or_else(|_| "C:\\Program Files".into());
        run(&Path::new(&pf).join("Tailscale").join("tailscale.exe").to_string_lossy(), args)
    })
}

/// Prefill for the Pair dialog's target box: this PC's Tailscale IPv4 (else its MagicDNS name) and the login from `whoami`.
#[tauri::command]
pub fn pair_defaults() -> Defaults {
    let mut notes = Vec::new();
    let host = match tailscale(&["ip", "-4"]).and_then(|t| pairing::parse_tailscale_ip(&t)) {
        Some(ip) => ip,
        None => match tailscale(&["status", "--json"]).and_then(|t| pairing::parse_magicdns(&t)) {
            Some(n) => {
                notes.push(format!("No Tailscale IPv4 from `tailscale ip -4`; using the MagicDNS name {n}."));
                n
            }
            None => {
                notes.push("Could not read this PC's Tailscale address (`tailscale ip -4` and `tailscale status --json` failed). Is Tailscale installed and signed in? Type the host as user@100.x.y.z.".into());
                String::new()
            }
        },
    };
    let user = match run("whoami", &[]) {
        Some(t) => {
            let u = pairing::login_from_whoami(&t);
            match pairing::check_login(&u) {
                Ok(()) => u,
                Err(e) => {
                    notes.push(e.to_string());
                    String::new()
                }
            }
        }
        None => {
            notes.push("Could not run `whoami` to find the Windows login; type it in the target box.".into());
            String::new()
        }
    };
    let target = match (user.is_empty(), host.is_empty()) {
        (false, false) => format!("{user}@{host}"),
        (false, true) => format!("{user}@"),
        (true, false) => format!("@{host}"),
        (true, true) => String::new(),
    };
    Defaults { target, user, host, notes }
}

/// Builds this device's pairing code to paste into the other device. `target` is `user@host[:port]` as the peer
/// should reach this PC (its Tailscale name or 100.x address).
#[tauri::command(rename_all = "snake_case")]
pub fn pair_local_info(app: AppHandle, target: String, session: Option<String>, label: Option<String>) -> Res<LocalInfo> {
    let target = target.trim().to_string();
    pairing::check_target(&target, "the Target box (this PC as the peer reaches it)", false).map_err(s)?;
    let key_path = config_dir(&app)?.join(KEY_FILE);
    let public_key = pairing::ensure_device_key(&key_path).map_err(s)?; // errors name the path / ssh-keygen command
    let host_key = host_key()?;
    let label = label.filter(|l| !l.trim().is_empty()).or_else(|| std::env::var("COMPUTERNAME").ok()).unwrap_or_else(|| "Windows PC".into());
    let c = PairCode {
        target,
        public_key: public_key.clone(),
        host_key: host_key.clone(),
        herdr_version: herdr_version()?,
        session: match session.filter(|x| !x.trim().is_empty()) {
            Some(x) => x,
            None => tauri::async_runtime::block_on(wooloo_core::discover::detect_pairing_session()), // the session the running Herdr really uses
        },
        label: label.trim().to_string(),
    };
    Ok(LocalInfo {
        code: c.encode().map_err(s)?,
        peer_id: c.peer_id(),
        public_fp: pairing::fingerprint(&public_key).map_err(s)?,
        host_fp: pairing::fingerprint(&host_key).map_err(s)?,
        herdr_path: herdr_path(),
    })
}

/// This device's client-only code (`wooloo-pair-client-v1:`), for a device with no sshd (Android).
#[derive(Serialize)]
pub struct ClientLocalInfo {
    /// Always "client".
    kind: &'static str,
    /// The code to send to the computer (text; the UI offers copy / Share).
    code: String,
    peer_id: String,
    /// The label in the code: the given one, else the device model, else "Android phone".
    label: String,
    /// `SHA256:...` of this device's key; the computer's review shows the same value.
    public_fp: String,
}

/// Device model from Android's system properties (`getprop ro.product.model`, e.g. "Pixel 9 Pro XL").
#[cfg(target_os = "android")]
fn device_model() -> Option<String> {
    run("getprop", &["ro.product.model"]).map(|t| t.trim().to_string()).filter(|t| !t.is_empty())
}

/// Builds this device's client-only pairing code (Android only: it has no sshd, host key, Herdr or session, so
/// it can't make a full code). The key comes from the credential store; desktop returns an error and uses
/// `pair_local_info`.
#[tauri::command(rename_all = "snake_case")]
pub fn pair_local_client_info(label: Option<String>) -> Res<ClientLocalInfo> {
    #[cfg(not(target_os = "android"))]
    {
        let _ = label;
        Err("pair_local_client_info is only for devices that can't host connections (Android); this computer makes a full code with pair_local_info".into())
    }
    #[cfg(target_os = "android")]
    {
        let store = wooloo_core::peer_store::credential_store().ok_or_else(|| "credential store not initialized".to_string())?;
        let public_key = store.ensure_device_key().map_err(s)?;
        let c = pairing::ClientPairCode {
            public_key: public_key.clone(),
            label: pairing::client_label(label.as_deref(), device_model().as_deref(), "Android phone"),
        };
        Ok(ClientLocalInfo {
            kind: "client",
            code: c.encode().map_err(s)?,
            peer_id: c.peer_id(),
            public_fp: pairing::fingerprint(&public_key).map_err(s)?,
            label: c.label,
        })
    }
}

fn kind_name(c: &AnyPairCode) -> &'static str {
    match c {
        AnyPairCode::Full(_) => "full",
        AnyPairCode::Client(_) => "client",
    }
}

#[derive(Serialize)]
pub struct Review {
    /// "full" (`wooloo-pair-v1`: a computer this device will also connect to) or "client"
    /// (`wooloo-pair-client-v1`: a phone that only connects to this PC).
    kind: &'static str,
    label: String,
    peer_id: String,
    /// `SHA256:...` of the key this PC will authorize.
    public_fp: String,
    /// Full codes only (None for "client").
    target: Option<String>,
    session: Option<String>,
    herdr_version: Option<String>,
    host_fp: Option<String>,
    admin: bool,
    /// The file the server half writes; None when this device has no server half (Android).
    authorized_keys_path: Option<String>,
    /// Absolute path of this PC's herdr executable, for display (None if not found).
    herdr_path: Option<String>,
    /// Server half: would accepting replace another device's key under this peer id in authorized_keys?
    /// `status` "unavailable" means the file could not be read (admin file, not elevated): NOT safe, say so.
    conflict: ConflictCheck,
    /// Client half: would accepting replace a different computer's pinned host key under this peer id?
    host_conflict: ConflictCheck,
}

#[cfg_attr(target_os = "android", allow(dead_code))]
fn authorized_keys_path(admin: bool) -> Res<PathBuf> {
    if admin {
        let pd = std::env::var("ProgramData").unwrap_or_else(|_| "C:\\ProgramData".into());
        Ok(Path::new(&pd).join("ssh").join("administrators_authorized_keys"))
    } else {
        Ok(home()?.join(".ssh").join("authorized_keys"))
    }
}

/// Server-half collision check: (admin, authorized_keys path, check). Reads the same file `pair_accept` writes.
#[cfg(not(target_os = "android"))]
fn server_check(peer: &str, public_key: &str) -> Res<(bool, Option<String>, ConflictCheck)> {
    let admin = is_admin();
    let ak = authorized_keys_path(admin)?;
    let shown = ak.display().to_string();
    let check = pairing::server_conflict_check(std::fs::read_to_string(&ak), &shown, peer, public_key);
    Ok((admin, Some(shown), check))
}

#[cfg(target_os = "android")]
fn server_check(_peer: &str, _public_key: &str) -> Res<(bool, Option<String>, ConflictCheck)> {
    Ok((false, None, ConflictCheck::not_applicable()))
}

/// Client-half collision check: is a different host key already pinned for this peer id?
/// Desktop: `~/.ssh/wooloo_peers/<id>.known_hosts`. Android: the credential store's `peers/<id>.json`.
fn client_check(peer: &str, host_key: &str) -> ConflictCheck {
    #[cfg(not(target_os = "android"))]
    {
        match home() {
            Ok(h) => {
                let p = h.join(".ssh").join("wooloo_peers").join(format!("{peer}.known_hosts"));
                pairing::client_conflict_check(std::fs::read_to_string(&p), &p.display().to_string(), peer, host_key)
            }
            Err(e) => ConflictCheck::unavailable(format!("Couldn't check whether this device already has a paired computer with id '{peer}': {e}. Accepting replaces any existing pairing with this id."), false),
        }
    }
    #[cfg(target_os = "android")]
    {
        let unavailable = |why: String| ConflictCheck::unavailable(format!("Couldn't check whether this device already has a paired computer with id '{peer}': {why}. Accepting replaces any existing pairing with this id."), false);
        let Some(store) = wooloo_core::peer_store::credential_store() else { return unavailable("credential store not initialized".into()) };
        match store.list() {
            Err(e) => unavailable(e.to_string()),
            Ok(ids) => {
                let existing = ids.iter().any(|i| i == peer).then(|| store.get(peer).map(|c| c.host_key.clone()).map_err(|e| e.to_string()));
                pairing::stored_host_conflict_check(existing, peer, host_key)
            }
        }
    }
}

/// Decodes and validates a pasted code (either kind) and returns what the user must check before accepting,
/// including both collision checks.
#[tauri::command]
pub fn pair_review(code: String) -> Res<Review> {
    let c = pairing::decode_any(&code).map_err(s)?;
    #[cfg(target_os = "android")]
    if matches!(c, AnyPairCode::Client(_)) {
        return Err(CANT_HOST.into());
    }
    let peer = c.peer_id();
    let public_fp = pairing::fingerprint(c.public_key()).map_err(s)?;
    let (admin, authorized_keys_path, conflict) = server_check(&peer, c.public_key())?;
    let full = match &c {
        AnyPairCode::Full(f) => Some(f),
        AnyPairCode::Client(_) => None,
    };
    let host_conflict = full.map(|f| client_check(&peer, &f.host_key)).unwrap_or_else(ConflictCheck::not_applicable);
    Ok(Review {
        kind: kind_name(&c),
        label: c.label().to_string(),
        peer_id: peer,
        public_fp,
        target: full.map(|f| f.target.clone()),
        session: full.map(|f| f.session.clone()),
        herdr_version: full.map(|f| f.herdr_version.clone()),
        host_fp: full.map(|f| pairing::fingerprint(&f.host_key)).transpose().map_err(s)?,
        admin,
        authorized_keys_path,
        herdr_path: herdr_path(),
        conflict,
        host_conflict,
    })
}

#[derive(Serialize)]
pub struct Accepted {
    /// "full" or "client", as in Review.
    kind: &'static str,
    /// The paired device's label (use this, not machine.label: a client code has no machine).
    label: String,
    /// The machine row this device now connects to; None for a client code (the phone only connects in).
    machine: Option<Machine>,
    peer_id: String,
    /// Set when the authorized_keys file could not be written (not elevated): add this line by hand, see docs.
    needs_elevation: Option<String>,
    /// PowerShell to paste into an elevated prompt (same condition as `needs_elevation`).
    elevated_commands: Option<String>,
    /// Why the write was skipped or failed (not elevated / the OS error), when `needs_elevation` is set.
    elevation_reason: Option<String>,
    /// The file the server half wrote (or needs elevation to write); None when there is no server half (Android).
    authorized_keys_path: Option<String>,
    /// Ids of earlier rows for this same peer that were replaced (the UI drops them).
    replaced: Vec<String>,
}

#[cfg_attr(target_os = "android", allow(dead_code))]
enum KeysOutcome {
    Written,
    /// Needs an elevated prompt; the string says why (path + OS error).
    NeedsElevation(String),
}

/// Read-modify-write of an authorized_keys file with the elevation handling both add and revoke share:
/// admin file + not elevated -> NeedsElevation without touching it; PermissionDenied on read/write ->
/// NeedsElevation; `edit` returns (new text, changed). The admin file's ACL is (re)set after a write, and
/// also when unchanged if `acl_always` (the add path, as before).
#[cfg_attr(target_os = "android", allow(dead_code))]
fn update_keys(path: &Path, admin: bool, elevated: bool, acl_always: bool, edit: impl FnOnce(&str) -> (String, bool)) -> Res<KeysOutcome> {
    use std::io::ErrorKind::PermissionDenied;
    if admin && !elevated {
        return Ok(KeysOutcome::NeedsElevation(format!(
            "not running elevated: writing {} and setting its ACL (icacls) need administrator rights",
            path.display()
        )));
    }
    let denied = |what: &str, e: std::io::Error| -> Res<KeysOutcome> {
        let msg = format!("cannot {what} {}: {e}", path.display());
        if e.kind() == PermissionDenied { Ok(KeysOutcome::NeedsElevation(msg)) } else { Err(msg) }
    };
    let old = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return denied("read", e),
    };
    let (text, changed) = edit(&old);
    if changed {
        if let Some(d) = path.parent() {
            if let Err(e) = std::fs::create_dir_all(d) {
                return denied("create directory for", e);
            }
        }
        if let Err(e) = std::fs::write(path, text) {
            return denied("write", e);
        }
    }
    if admin && (changed || acl_always) {
        // sshd ignores administrators_authorized_keys unless only SYSTEM and Administrators may touch it.
        let o = proc("icacls")
            .arg(path)
            .args(["/inheritance:r", "/grant", "SYSTEM:F", "/grant", "Administrators:F"])
            .output()
            .map_err(|e| format!("cannot run `icacls {}`: {e}", path.display()))?;
        if !o.status.success() {
            let msg = format!(
                "`icacls {} /inheritance:r /grant SYSTEM:F /grant Administrators:F` failed ({}): {}{}",
                path.display(),
                o.status,
                String::from_utf8_lossy(&o.stderr).trim(),
                String::from_utf8_lossy(&o.stdout).trim()
            );
            return Ok(KeysOutcome::NeedsElevation(msg));
        }
    }
    Ok(KeysOutcome::Written)
}

#[cfg_attr(target_os = "android", allow(dead_code))]
fn write_keys(path: &Path, peer: &str, line: &str, admin: bool, elevated: bool) -> Res<KeysOutcome> {
    update_keys(path, admin, elevated, true, |old| pairing::merge_authorized_keys(old, peer, line))
}

/// Serializes read-modify-write of clients.toml between concurrent commands.
static CLIENTS_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Loads clients.toml, applies `f`, saves if it returns true.
#[cfg_attr(target_os = "android", allow(dead_code))]
fn with_clients<T>(cfg: &Path, f: impl FnOnce(&mut ClientsFile) -> (T, bool)) -> Res<T> {
    let _g = CLIENTS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = cfg.join(CLIENTS_FILE);
    let mut file = ClientsFile::load(&path).map_err(s)?;
    let (r, changed) = f(&mut file);
    if changed {
        file.save(&path).map_err(|e| format!("cannot save {}: {e}", path.display()))?;
    }
    Ok(r)
}

#[cfg_attr(target_os = "android", allow(dead_code))]
fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// Installs the pairing on this PC after the user confirmed the fingerprints in the dialog.
#[tauri::command(rename_all = "snake_case")]
pub fn pair_accept(app: AppHandle, state: State<App>, code: String, include_ssh_config: bool) -> Res<Accepted> {
    // Never let a panic take the app down: turn it into an error shown in the dialog.
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| pair_accept_inner(&app, &state, code, include_ssh_config)))
        .unwrap_or_else(|p| Err(format!("pairing failed unexpectedly: {} (details in crash.log under %APPDATA%\\wooloo)", panic_text(p.as_ref()))))
}

fn panic_text(p: &(dyn std::any::Any + Send)) -> String {
    p.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| p.downcast_ref::<String>().cloned()).unwrap_or_else(|| "unknown panic".into())
}

/// What the server half did (all None/empty when there is no server half).
#[derive(Default)]
struct ServerHalf {
    needs_elevation: Option<String>,
    elevated_commands: Option<String>,
    elevation_reason: Option<String>,
    authorized_keys_path: Option<String>,
}

/// Server half (desktop): lets the code's device into THIS PC. Dispatcher, a clients.toml record, then the
/// authorized_keys entry (forced command, restrict). Uses only the code's publicKey + label, so it serves both kinds.
#[cfg(not(target_os = "android"))]
fn server_half(app: &AppHandle, cfg: &Path, c: &AnyPairCode, peer: &str) -> Res<ServerHalf> {
    // 1. dispatcher: copy the bundled script into the app config dir
    let src = app.path().resolve(format!("resources/{DISPATCHER}"), BaseDirectory::Resource).map_err(|e| format!("cannot locate bundled resources/{DISPATCHER}: {e}"))?;
    let dst = cfg.join(DISPATCHER);
    std::fs::copy(&src, &dst).map_err(|e| format!("cannot copy dispatcher {} to {}: {e}", src.display(), dst.display()))?;
    copy_bundled(app, cfg);

    // 2. record who this key belongs to BEFORE authorizing it, so an authorized key is never missing from
    //    list_paired_clients (a failed write below leaves a record that lists as not authorized, removable).
    let kind = match c {
        AnyPairCode::Full(_) => clients::ClientKind::Full,
        AnyPairCode::Client(_) => clients::ClientKind::Client,
    };
    let rec = clients::PairedClient::new(peer.to_string(), c.label().to_string(), kind, c.public_key().to_string(), now_ms()).map_err(s)?;
    with_clients(cfg, |f| {
        f.upsert(rec);
        ((), true)
    })?;

    // 3. authorized_keys entry for the peer's key (forced command, restrict)
    let (admin, elevated) = admin_flags();
    let ak = authorized_keys_path(admin)?;
    let hp = herdr_path();
    let line = pairing::authorized_keys_line(&dst.to_string_lossy(), peer, hp.as_deref(), c.public_key()).map_err(s)?;
    // Not elevated: never fail the pairing. Hand the user the exact line and the elevated commands instead.
    let (needs_elevation, elevated_commands, elevation_reason) = match write_keys(&ak, peer, &line, admin, elevated)? {
        KeysOutcome::Written => (None, None, None),
        KeysOutcome::NeedsElevation(why) => {
            (Some(line.clone()), Some(pairing::elevated_commands(&ak.display().to_string(), peer, &line).map_err(s)?), Some(why))
        }
    };
    Ok(ServerHalf { needs_elevation, elevated_commands, elevation_reason, authorized_keys_path: Some(ak.display().to_string()) })
}

/// Client half: lets THIS device into the code's computer. Desktop: `~/.ssh/wooloo_peers` files for system ssh
/// (+ optional Include line). Android: the app-private credential store (docs/android-sync.md §6). Then the
/// machine row in machines.toml (re-pairing replaces the old entry), started right away.
fn client_half(state: &State<App>, cfg: &Path, c: &PairCode, peer: &str, include_ssh_config: bool) -> Res<(Machine, Vec<String>)> {
    #[cfg(not(target_os = "android"))]
    {
        let dir = home()?.join(".ssh").join("wooloo_peers");
        std::fs::create_dir_all(&dir).map_err(io("create directory", &dir))?;
        let kh = dir.join(format!("{peer}.known_hosts"));
        std::fs::write(&kh, pairing::known_hosts_line(peer, &c.host_key)).map_err(io("write", &kh))?;
        let conf = pairing::ssh_conf(peer, &c.target, &cfg.join(KEY_FILE).to_string_lossy(), &kh.to_string_lossy()).map_err(s)?;
        let confp = dir.join(format!("{peer}.conf"));
        std::fs::write(&confp, conf).map_err(io("write", &confp))?;
        if include_ssh_config {
            let cp = home()?.join(".ssh").join("config");
            if std::fs::symlink_metadata(&cp).map(|m| m.file_type().is_symlink()).unwrap_or(false) {
                return Err("~/.ssh/config is a symlink; not touching it (Include line skipped, everything else done)".into());
            }
            let old = std::fs::read_to_string(&cp).unwrap_or_default();
            let new = pairing::with_include(&old);
            if new != old {
                std::fs::write(&cp, new).map_err(io("write", &cp))?;
            }
        }
    }
    #[cfg(target_os = "android")]
    {
        let _ = (cfg, include_ssh_config);
        let store = wooloo_core::peer_store::credential_store().ok_or_else(|| "credential store not initialized".to_string())?;
        store.ensure_device_key().map_err(s)?;
        store.put(c).map_err(s)?;
    }

    let host_alias = format!("wooloo-peer-{peer}");
    let (m, replaced) = {
        let mut f = state.file.lock().unwrap_or_else(|e| e.into_inner());
        let old: Vec<String> = f.machines.iter().filter(|m| m.ssh_target.as_deref() == Some(host_alias.as_str())).map(|m| m.id.clone()).collect();
        for id in &old {
            f.remove(id);
        }
        let m = f.add_ssh(c.label.clone(), host_alias, Some(c.session.clone())).map_err(s)?;
        f.save(&state.path).map_err(|e| format!("cannot save {}: {e}", state.path.display()))?;
        (m, old)
    };
    {
        let mut h = state.handles.lock().unwrap_or_else(|e| e.into_inner());
        for id in &replaced {
            if let Some(h) = h.remove(id) {
                h.send(wooloo_core::manager::Command::Stop);
            }
        }
    }
    state.start(&m);
    Ok((m, replaced))
}

/// PC + full code: both halves (as before). PC + client code: server half only. Android + full code: client
/// half only. Android + client code: refused.
fn pair_accept_inner(app: &AppHandle, state: &State<App>, code: String, include_ssh_config: bool) -> Res<Accepted> {
    let c = pairing::decode_any(&code).map_err(s)?;
    #[cfg(target_os = "android")]
    if matches!(c, AnyPairCode::Client(_)) {
        return Err(CANT_HOST.into());
    }
    let peer = c.peer_id();
    let cfg = config_dir(app)?;
    std::fs::create_dir_all(&cfg).map_err(io("create directory", &cfg))?;

    #[cfg(not(target_os = "android"))]
    let server = server_half(app, &cfg, &c, &peer)?;
    #[cfg(target_os = "android")]
    let server = ServerHalf::default(); // no sshd: nothing to authorize, no dispatcher

    let (machine, replaced) = match &c {
        AnyPairCode::Full(full) => {
            let (m, r) = client_half(state, &cfg, full, &peer, include_ssh_config)?;
            (Some(m), r)
        }
        AnyPairCode::Client(_) => (None, Vec::new()), // nothing to connect to
    };
    Ok(Accepted {
        kind: kind_name(&c),
        label: c.label().to_string(),
        machine,
        peer_id: peer,
        needs_elevation: server.needs_elevation,
        elevated_commands: server.elevated_commands,
        elevation_reason: server.elevation_reason,
        authorized_keys_path: server.authorized_keys_path,
        replaced,
    })
}

// ---- Paired devices this PC authorized: list / revoke (desktop) ---------------------------------------------

/// Every device that can log in to this PC through pairing: clients.toml records merged with the dispatcher
/// entries in authorized_keys (see wooloo_core::clients::ClientEntry; `authorized` null = the file could not be
/// read, usually administrators_authorized_keys when not elevated). Android: always empty (it hosts nothing).
#[tauri::command]
pub fn list_paired_clients(app: AppHandle) -> Res<Vec<clients::ClientEntry>> {
    #[cfg(target_os = "android")]
    {
        let _ = app;
        Ok(Vec::new())
    }
    #[cfg(not(target_os = "android"))]
    {
        let cfg = config_dir(&app)?;
        let file = with_clients(&cfg, |f| (f.clone(), false))?;
        let ak = authorized_keys_path(is_admin())?;
        let text = match std::fs::read_to_string(&ak) {
            Ok(t) => Some(t),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(String::new()),
            Err(_) => None,
        };
        Ok(clients::list_entries(&file, text.as_deref()))
    }
}

#[derive(Serialize)]
pub struct Removed {
    peer_id: String,
    /// authorized_keys lines removed (0 when elevation is needed: nothing was written).
    removed_lines: usize,
    /// The admin keys file needs an elevated prompt: show `elevated_commands` like pair_accept's elevation step.
    needs_elevation: bool,
    /// PowerShell to paste into an elevated prompt (set with `needs_elevation`).
    elevated_commands: Option<String>,
    /// Why the write was skipped or failed (set with `needs_elevation`).
    elevation_reason: Option<String>,
    authorized_keys_path: String,
    /// The clients.toml record is gone. False while elevation is pending: the record stays (removal_pending)
    /// until the user ran the commands and the UI calls forget_paired_client.
    forgotten: bool,
}

/// Revokes a paired device's access to this PC: strips every authorized_keys dispatcher line for `peer_id`
/// (whole-id match), then drops its clients.toml record. Admin file and not elevated: returns the elevated
/// PowerShell instead (same pattern as pair_accept) and marks the record removal_pending. Leaves any machine
/// row / ssh files for that peer alone (that is the other direction; remove_machine handles it).
#[tauri::command(rename_all = "snake_case")]
pub fn remove_paired_client(app: AppHandle, peer_id: String) -> Res<Removed> {
    #[cfg(target_os = "android")]
    {
        let _ = (app, peer_id);
        Err(CANT_HOST.into())
    }
    #[cfg(not(target_os = "android"))]
    {
        let peer = peer_id.trim().to_string();
        if peer.is_empty() || peer.len() > 32 || !peer.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') {
            return Err(format!("bad peer id {peer:?}"));
        }
        let cfg = config_dir(&app)?;
        let (admin, elevated) = admin_flags();
        // Prefer whichever authorized_keys file actually has this peer's line: admin_flags()'s group-membership
        // check reflects this account's CURRENT state, which can differ from pairing time (account added to or
        // removed from Administrators since) and would otherwise make revoke silently look in the wrong file.
        let has_peer = |admin: bool| -> bool {
            authorized_keys_path(admin)
                .ok()
                .and_then(|p| std::fs::read_to_string(p).ok())
                .map(|t| pairing::remove_peer_lines(&t, &peer).1 > 0)
                .unwrap_or(false)
        };
        let want_admin = if has_peer(admin) { admin } else if has_peer(!admin) { !admin } else { admin };
        let ak = authorized_keys_path(want_admin)?;
        let shown = ak.display().to_string();
        let mut removed = 0usize;
        let outcome = update_keys(&ak, want_admin, elevated, false, |old| {
            let (t, n) = pairing::remove_peer_lines(old, &peer);
            removed = n;
            (t, n > 0)
        })?;
        match outcome {
            KeysOutcome::Written => {
                with_clients(&cfg, |f| {
                    let had = f.remove(&peer);
                    ((), had)
                })?;
                Ok(Removed { peer_id: peer, removed_lines: removed, needs_elevation: false, elevated_commands: None, elevation_reason: None, authorized_keys_path: shown, forgotten: true })
            }
            KeysOutcome::NeedsElevation(why) => {
                with_clients(&cfg, |f| {
                    let had = f.mark_removal_pending(&peer);
                    ((), had)
                })?;
                Ok(Removed {
                    elevated_commands: Some(pairing::elevated_remove_commands(&shown, &peer).map_err(s)?),
                    peer_id: peer,
                    removed_lines: 0,
                    needs_elevation: true,
                    elevation_reason: Some(why),
                    authorized_keys_path: shown,
                    forgotten: false,
                })
            }
        }
    }
}

/// Drops a clients.toml record without touching authorized_keys: for after the user ran remove_paired_client's
/// elevated commands. Returns whether a record existed.
#[tauri::command(rename_all = "snake_case")]
pub fn forget_paired_client(app: AppHandle, peer_id: String) -> Res<bool> {
    let cfg = config_dir(&app)?;
    with_clients(&cfg, |f| {
        let had = f.remove(peer_id.trim());
        (had, had)
    })
}
