//! Peer pairing (`wooloo-pair-v1`), the Windows half of the Mac<->Windows pairing in the Mac repo's
//! `docs/peer-pairing.md`. Pure code (no I/O) plus small helpers that drive the system `ssh-keygen`.
//!
//! A pairing code is `wooloo-pair-v1:` + base64url (no padding) of a JSON object with sorted keys:
//! `target`, `publicKey`, `hostKey`, `herdrVersion`, `session`, `label`. Decoding always validates.
//!
//! A client-only device (the Android phone: no sshd, so no host key and nothing to connect to) presents a
//! `wooloo-pair-client-v1:` code instead, same encoding, with only `publicKey` and `label`. The prefix is the
//! version marker, so an older decoder refuses it cleanly; see `ClientPairCode` and `decode_any`.
use crate::{Error, Result};
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE_NO_PAD};
use base64::Engine;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::Path;

pub const CODE_PREFIX: &str = "wooloo-pair-v1:";
/// Prefix of a client-only code (`ClientPairCode`).
pub const CLIENT_CODE_PREFIX: &str = "wooloo-pair-client-v1:";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PairCode {
    /// `user@host[:port]` or `user@[ipv6]:port`.
    pub target: String,
    /// `type blob` of the device's public key.
    pub public_key: String,
    /// `type blob` of the device's sshd host key.
    pub host_key: String,
    pub herdr_version: String,
    pub session: String,
    pub label: String,
}

fn bad<T>(m: &str) -> Result<T> {
    Err(Error::Other(format!("pairing code: {m}")))
}

/// `host`, `user` and `port` parts of a validated target.
pub fn split_target(t: &str) -> Result<(String, String, u16)> {
    let (user, rest) = match t.split_once('@') {
        Some((u, r)) if !u.is_empty() && !r.contains('@') => (u, r),
        _ => return bad("target must be user@host"),
    };
    let (host, port) = if let Some(r) = rest.strip_prefix('[') {
        let (h, tail) = r.split_once(']').ok_or_else(|| Error::Other("pairing code: bad ipv6 target".into()))?;
        match tail {
            "" => (h.to_string(), 22u16),
            _ => match tail.strip_prefix(':').and_then(|p| p.parse::<u16>().ok()) {
                Some(p) => (h.to_string(), p),
                None => return bad("bad port"),
            },
        }
    } else if let Some((h, p)) = rest.rsplit_once(':') {
        match p.parse::<u16>() {
            Ok(p) => (h.to_string(), p),
            Err(_) => return bad("bad port"),
        }
    } else {
        (rest.to_string(), 22)
    };
    if host.is_empty() || user.is_empty() || port == 0 {
        return bad("empty host, user or port");
    }
    Ok((user.to_string(), host, port))
}

/// Checks `type blob`: known type, base64 blob that starts with the same type string.
pub fn valid_key(k: &str) -> bool {
    let mut it = k.split(' ');
    let (Some(ty), Some(blob), None) = (it.next(), it.next(), it.next()) else { return false };
    if !matches!(ty, "ssh-ed25519" | "ssh-rsa" | "ecdsa-sha2-nistp256" | "ecdsa-sha2-nistp384" | "ecdsa-sha2-nistp521") {
        return false;
    }
    let Ok(raw) = STANDARD.decode(blob) else { return false };
    // wire format: uint32 length, type string, ...
    raw.len() > 4 + ty.len()
        && raw[..4] == (ty.len() as u32).to_be_bytes()
        && &raw[4..4 + ty.len()] == ty.as_bytes()
}

const TARGET_ALLOWED: &str = "letters, digits and . _ @ : [ ] - (no spaces or backslashes; must not start with '-'; at most 255 characters)";

fn target_char_ok(b: char) -> bool {
    b.is_ascii_alphanumeric() || "._@:[]-".contains(b)
}

/// The distinct offending characters of `s`, shown readably (a space as "space", `\` as "backslash").
fn offending(s: &str, ok: impl Fn(char) -> bool) -> String {
    let mut seen: Vec<char> = Vec::new();
    for c in s.chars().filter(|c| !ok(*c)) {
        if !seen.contains(&c) {
            seen.push(c);
        }
    }
    seen.iter()
        .map(|c| match c {
            ' ' => "space".to_string(),
            '\\' => "backslash".to_string(),
            c if c.is_control() => format!("control character U+{:04X}", *c as u32),
            c => format!("'{c}'"),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// True if `t` looks like what the Mac app emits: `user@100.x.y.z` or `user@name.tailnet.ts.net`.
pub fn looks_like_mac_target(t: &str) -> bool {
    let Some((u, h)) = t.split_once('@') else { return false };
    !u.is_empty()
        && u.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
        && !h.is_empty()
        && h.chars().all(|c| c.is_ascii_alphanumeric() || ".-".contains(c))
}

/// Validates an ssh target `user@host[:port]` with an error that names the field, the offending characters,
/// what is allowed and (for pasted codes) whether it looks like the Mac's format.
pub fn check_target(t: &str, field: &str, pasted: bool) -> Result<()> {
    let mac = if pasted {
        if looks_like_mac_target(t) {
            " The value looks like the Mac's format, so the code may have been edited or truncated; make a fresh code on the other device."
        } else {
            " The value does not look like the Mac's format (user@100.x.y.z or user@name.tailnet.ts.net); the other device may not have produced this code."
        }
    } else {
        ""
    };
    let wrap = |m: String| -> Result<()> { Err(Error::Other(format!("{}{mac}", m))) };
    if t.is_empty() {
        return wrap(format!("{field}: target is empty. Expected user@host, using {TARGET_ALLOWED}."));
    }
    if t.len() > 255 {
        return wrap(format!("{field}: target is {} characters long; at most 255 are allowed.", t.len()));
    }
    if t.starts_with('-') {
        return wrap(format!("{field}: target \"{t}\" starts with '-', which ssh would read as an option. Allowed: {TARGET_ALLOWED}."));
    }
    if !t.chars().all(target_char_ok) {
        let bad = offending(t, target_char_ok);
        let (user, _) = t.split_once('@').unwrap_or((t, ""));
        if !user.chars().all(target_char_ok) {
            return wrap(format!(
                "{field}: the user part \"{user}\" of target \"{t}\" has characters ssh targets cannot hold ({}). Allowed: {TARGET_ALLOWED}.",
                offending(user, target_char_ok)
            ));
        }
        return wrap(format!("{field}: target \"{t}\" has characters that are not allowed ({bad}). Allowed: {TARGET_ALLOWED}."));
    }
    split_target(t).map(|_| ()).or_else(|e| wrap(format!("{field}: target \"{t}\" is not valid ({e}). Expected user@host or user@host:port, host may be [ipv6].")))
}

/// Login part of `whoami` output: strips `PCNAME\` / `DOMAIN\`.
pub fn login_from_whoami(whoami: &str) -> String {
    let l = whoami.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
    l.rsplit('\\').next().unwrap_or(l).trim().to_string()
}

/// Checks a Windows login for use as the user part of an ssh target.
pub fn check_login(name: &str) -> Result<()> {
    let ok = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
    if name.is_empty() || name.starts_with('-') || !name.chars().all(ok) {
        let what = if name.is_empty() { "(empty)".to_string() } else { offending(name, ok) };
        let what = if what.is_empty() { "a leading '-'".to_string() } else { what };
        return Err(Error::Other(format!(
            "Windows account name {name} has characters ssh targets cannot hold ({what}); use or create a local account without spaces, or type a different login"
        )));
    }
    Ok(())
}

/// First IPv4 address (100.x for Tailscale) from `tailscale ip -4` output.
pub fn parse_tailscale_ip(out: &str) -> Option<String> {
    out.lines().map(str::trim).find(|l| {
        let p: Vec<&str> = l.split('.').collect();
        p.len() == 4 && p.iter().all(|x| !x.is_empty() && x.len() <= 3 && x.bytes().all(|b| b.is_ascii_digit()))
    }).map(String::from)
}

/// MagicDNS name (no trailing dot) from `tailscale status --json` text: the `Self` node's `DNSName`.
pub fn parse_magicdns(json: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let n = v.get("Self")?.get("DNSName")?.as_str()?.trim_end_matches('.');
    (!n.is_empty()).then(|| n.to_string())
}

impl PairCode {
    pub fn validate(&self) -> Result<()> {
        let t = &self.target;
        check_target(t, "pasted code, field `target`", true)?;
        split_target(t)?;
        if !valid_key(&self.public_key) {
            return bad("bad publicKey");
        }
        if !valid_key(&self.host_key) {
            return bad("bad hostKey");
        }
        let v = &self.herdr_version;
        if v.is_empty() || v.len() > 32 || !v.bytes().all(|b| b.is_ascii_alphanumeric() || b"+.-".contains(&b)) {
            return bad("bad herdrVersion");
        }
        let s = &self.session;
        if s.is_empty() || s.len() > 64 || !s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
            return bad("bad session");
        }
        if self.label.is_empty() || self.label.chars().count() > 64 || self.label.chars().any(|c| c.is_control()) {
            return bad("bad label");
        }
        Ok(())
    }

    pub fn encode(&self) -> Result<String> {
        self.validate()?;
        // serde_json::Value keeps keys sorted (no preserve_order feature).
        let v = serde_json::to_value(self).map_err(|e| Error::Other(e.to_string()))?;
        Ok(format!("{CODE_PREFIX}{}", URL_SAFE_NO_PAD.encode(v.to_string())))
    }

    pub fn decode(code: &str) -> Result<Self> {
        let body = match code.trim().strip_prefix(CODE_PREFIX) {
            Some(b) => b,
            None => return bad("not a wooloo-pair-v1 code"),
        };
        let raw = URL_SAFE_NO_PAD.decode(body).map_err(|_| Error::Other("pairing code: bad base64".into()))?;
        let c: PairCode = serde_json::from_slice(&raw).map_err(|e| Error::Other(format!("pairing code: {e}")))?;
        c.validate()?;
        Ok(c)
    }

    pub fn peer_id(&self) -> String {
        peer_id(&self.label)
    }
}

/// Label lowercased to `[a-z0-9-]` (other runs become one `-`), at most 32 chars, fallback `device`.
pub fn peer_id(label: &str) -> String {
    let mut out = String::new();
    for c in label.to_lowercase().chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            out.push(c);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let out: String = out.trim_matches('-').chars().take(32).collect();
    let out = out.trim_end_matches('-').to_string();
    if out.is_empty() { "device".into() } else { out }
}

/// Client-only pairing code (`wooloo-pair-client-v1:`): a device that connects out but can't be connected to
/// (the Android phone). It carries only what the accepting side's server half needs: the key to authorize and
/// the label its peer id comes from. Deliberately no `target`, `hostKey`, `session` or `herdrVersion`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ClientPairCode {
    /// `type blob` of the device's public key.
    pub public_key: String,
    pub label: String,
}

impl ClientPairCode {
    pub fn validate(&self) -> Result<()> {
        if !valid_key(&self.public_key) {
            return bad("bad publicKey");
        }
        // Same label rule as PairCode::validate.
        if self.label.is_empty() || self.label.chars().count() > 64 || self.label.chars().any(|c| c.is_control()) {
            return bad("bad label");
        }
        Ok(())
    }

    pub fn encode(&self) -> Result<String> {
        self.validate()?;
        // serde_json::Value keeps keys sorted (no preserve_order feature).
        let v = serde_json::to_value(self).map_err(|e| Error::Other(e.to_string()))?;
        Ok(format!("{CLIENT_CODE_PREFIX}{}", URL_SAFE_NO_PAD.encode(v.to_string())))
    }

    pub fn decode(code: &str) -> Result<Self> {
        let body = match code.trim().strip_prefix(CLIENT_CODE_PREFIX) {
            Some(b) => b,
            None => return bad("not a wooloo-pair-client-v1 code"),
        };
        let raw = URL_SAFE_NO_PAD.decode(body).map_err(|_| Error::Other("pairing code: bad base64".into()))?;
        let c: ClientPairCode = serde_json::from_slice(&raw).map_err(|e| Error::Other(format!("pairing code: {e}")))?;
        c.validate()?;
        Ok(c)
    }

    pub fn peer_id(&self) -> String {
        peer_id(&self.label)
    }
}

/// A decoded, validated pairing code of either kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnyPairCode {
    /// `wooloo-pair-v1:`: a device that can also be connected to (desktop, Mac).
    Full(PairCode),
    /// `wooloo-pair-client-v1:`: a device that only connects out (phone).
    Client(ClientPairCode),
}

impl AnyPairCode {
    /// `type blob` of the device key the server half authorizes.
    pub fn public_key(&self) -> &str {
        match self {
            AnyPairCode::Full(c) => &c.public_key,
            AnyPairCode::Client(c) => &c.public_key,
        }
    }

    pub fn label(&self) -> &str {
        match self {
            AnyPairCode::Full(c) => &c.label,
            AnyPairCode::Client(c) => &c.label,
        }
    }

    pub fn peer_id(&self) -> String {
        peer_id(self.label())
    }
}

/// Decodes either kind of code, picked by prefix. The two prefixes can't be confused: neither starts with the other.
pub fn decode_any(text: &str) -> Result<AnyPairCode> {
    let t = text.trim();
    if t.starts_with(CODE_PREFIX) {
        PairCode::decode(t).map(AnyPairCode::Full)
    } else if t.starts_with(CLIENT_CODE_PREFIX) {
        ClientPairCode::decode(t).map(AnyPairCode::Client)
    } else {
        bad("not a wooloo pairing code (it should start with wooloo-pair-v1: or wooloo-pair-client-v1:)")
    }
}

/// Quote for `command="..."` inside an authorized_keys line: only `"` is escaped (as `\"`).
fn cmd_quote(s: &str) -> String {
    s.replace('"', "\\\"")
}

/// Forward slashes avoid backslash escapes; PowerShell and OpenSSH on Windows accept them.
pub fn slash_path(p: &str) -> String {
    p.replace('\\', "/")
}

/// One authorized_keys line that forces the peer's key through the dispatcher.
/// `herdr` is the paired herdr.exe path (`None` = dispatcher searches PATH). Paths with spaces are quoted.
pub fn authorized_keys_line(dispatcher: &str, peer: &str, herdr: Option<&str>, public_key: &str) -> Result<String> {
    if !valid_key(public_key) {
        return bad("bad publicKey");
    }
    if peer.is_empty() || !peer.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') {
        return bad("bad peer id");
    }
    let q = |p: &str| -> Result<String> {
        let p = slash_path(p);
        if p.chars().any(|c| c.is_control()) {
            return bad("control characters in path");
        }
        Ok(if p.contains(' ') { format!("\"{p}\"") } else { p })
    };
    let mut cmd = format!("powershell -NoProfile -NonInteractive -ExecutionPolicy Bypass -File {} -Peer {peer}", q(dispatcher)?);
    if let Some(h) = herdr {
        cmd.push_str(&format!(" -Herdr {}", q(h)?));
    }
    Ok(format!("command=\"{}\",restrict {public_key}", cmd_quote(&cmd)))
}

/// Adds `line` to an authorized_keys text unless the same key already has an entry. Returns the new text and
/// whether it changed. Replaces an earlier wooloo entry for the same peer id (re-pairing).
pub fn merge_authorized_keys(existing: &str, peer: &str, line: &str) -> (String, bool) {
    let key = line.rsplit(' ').take(2).collect::<Vec<_>>();
    let blob = key.first().copied().unwrap_or("");
    let mut out: Vec<&str> = Vec::new();
    for l in existing.lines() {
        if l == line {
            return (existing.to_string(), false);
        }
        if l.starts_with("command=") && dispatcher_peer(l) == Some(peer) {
            continue;
        }
        if !blob.is_empty() && l.ends_with(blob) && !l.starts_with("command=") {
            // the same key already has an unrestricted entry: leave it exactly as it was
            return (existing.to_string(), false);
        }
        out.push(l);
    }
    out.push(line);
    (out.join("\r\n") + "\r\n", true)
}

fn peer_id_char(c: char) -> bool {
    c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'
}

/// Peer id of a wooloo dispatcher line (`command="... -File <dir>/peer-dispatch.ps1 -Peer <id> ...",restrict <key>`),
/// as `authorized_keys_line` writes it with the dispatcher path unquoted or quoted (`\"...\"`, path with spaces).
/// The id ends at a non-id character, so `-Peer mac` is not mistaken for `-Peer mac-studio`. None for other lines.
pub fn dispatcher_peer(line: &str) -> Option<&str> {
    if !line.trim_start().starts_with("command=") {
        return None;
    }
    ["peer-dispatch.ps1 -Peer ", "peer-dispatch.ps1\\\" -Peer "].iter().find_map(|m| {
        let at = line.find(m)? + m.len();
        let rest = &line[at..];
        let id = &rest[..rest.find(|c: char| !peer_id_char(c)).unwrap_or(rest.len())];
        (!id.is_empty()).then_some(id)
    })
}

/// The `type blob` key at the end of an authorized_keys line that starts with `command="..."` options
/// (`\"` inside the quotes is an escaped quote). None if the line has no such options or no key after them.
fn key_after_options(line: &str) -> Option<String> {
    let rest = line.trim_start().strip_prefix("command=\"")?;
    let b = rest.as_bytes();
    let mut i = 0;
    let close = loop {
        match b.get(i)? {
            b'\\' if b.get(i + 1) == Some(&b'"') => i += 2,
            b'"' => break i,
            _ => i += 1,
        }
    };
    // the rest of the options (`,restrict`) runs up to the first whitespace, then `type blob [comment]`
    let (_, key) = rest[close + 1..].split_once(char::is_whitespace)?;
    let mut it = key.split_whitespace();
    Some(format!("{} {}", it.next()?, it.next()?))
}

/// Accepting a code whose peer id is already paired to a *different* key would replace that device's
/// authorized_keys entry (`merge_authorized_keys` drops the old line for the id), silently revoking its access.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PeerIdConflict {
    /// The peer id both devices map to.
    pub peer_id: String,
    /// `type blob` of every key now authorized under this id that differs from the incoming one.
    pub existing_keys: Vec<String>,
    /// `SHA256:...` of each of `existing_keys`, same order (`(unreadable key)` if one can't be parsed).
    pub existing_fingerprints: Vec<String>,
}

impl PeerIdConflict {
    /// Text for the review dialog, asking the user to confirm the replacement.
    pub fn message(&self) -> String {
        format!(
            "This PC already has a paired device with id '{}' that uses a different key ({}). Accepting this code \
             replaces that pairing: the device paired before loses access to this PC. If that is not what you want, \
             cancel and give the new device a different name. Continue?",
            self.peer_id,
            self.existing_fingerprints.join(", ")
        )
    }
}

/// Collision guard for the review step: `authorized_keys` is the text of the file `pair_accept` would write
/// (empty if it does not exist), `peer` the incoming code's peer id, `public_key` its `type blob` key.
/// Some(conflict) if a dispatcher entry for `peer` exists with a different key; None for a first pairing,
/// a re-pair with the same key, or entries for other ids only. Pure: the caller reads the file.
pub fn peer_id_conflict(authorized_keys: &str, peer: &str, public_key: &str) -> Option<PeerIdConflict> {
    let incoming = key_of(public_key).unwrap_or_else(|_| public_key.trim().to_string());
    let mut existing_keys: Vec<String> = Vec::new();
    for l in authorized_keys.lines() {
        if dispatcher_peer(l) != Some(peer) {
            continue;
        }
        // An entry for the id whose key can't be read still counts: accepting would delete it.
        let k = key_after_options(l).unwrap_or_else(|| "(unreadable key)".to_string());
        if k != incoming && !existing_keys.contains(&k) {
            existing_keys.push(k);
        }
    }
    if existing_keys.is_empty() {
        return None;
    }
    let existing_fingerprints = existing_keys.iter().map(|k| fingerprint(k).unwrap_or_else(|_| "(unreadable key)".into())).collect();
    Some(PeerIdConflict { peer_id: peer.to_string(), existing_keys, existing_fingerprints })
}

/// `~/.ssh/wooloo_peers/<id>.known_hosts` content.
pub fn known_hosts_line(peer: &str, host_key: &str) -> String {
    format!("wooloo-peer-{peer} {host_key}\n")
}

/// `~/.ssh/wooloo_peers/<id>.conf` content. Paths use forward slashes.
pub fn ssh_conf(peer: &str, target: &str, identity: &str, known_hosts: &str) -> Result<String> {
    let (user, host, port) = split_target(target)?;
    Ok(format!(
        "Host wooloo-peer-{peer}\n    HostName {host}\n    User {user}\n    Port {port}\n    IdentityFile {}\n    IdentitiesOnly yes\n    HostKeyAlias wooloo-peer-{peer}\n    UserKnownHostsFile {}\n    StrictHostKeyChecking yes\n",
        slash_path(identity),
        slash_path(known_hosts)
    ))
}

pub const INCLUDE_LINE: &str = "Include ~/.ssh/wooloo_peers/*.conf";

/// Puts the Include line first in an ssh config text, once.
pub fn with_include(config: &str) -> String {
    if config.lines().any(|l| l.trim() == INCLUDE_LINE) {
        config.to_string()
    } else {
        format!("{INCLUDE_LINE}\n{config}")
    }
}

/// Addresses tried, in order, by `ssh-keyscan -t ed25519 <addr>` to read this PC's own sshd host key
/// (readable by any user, unlike C:\\ProgramData\\ssh\\ssh_host_ed25519_key.pub).
pub const KEYSCAN_HOSTS: [&str; 3] = ["127.0.0.1", "::1", "localhost"];

/// The ed25519 `type blob` from `ssh-keyscan -t ed25519` output. Lines look like `127.0.0.1 ssh-ed25519 AAAA...`
/// (host may be `[host]:port` or hashed); `# host:22 SSH-2.0-OpenSSH_9.5` comment lines, blank lines and other
/// key types (rsa, ecdsa) are skipped. None if no valid ed25519 key is present.
pub fn parse_keyscan(out: &str) -> Option<String> {
    out.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).find_map(|l| {
        let toks: Vec<&str> = l.split_whitespace().collect();
        let i = toks.iter().take(2).position(|t| *t == "ssh-ed25519")?;
        let blob = toks.get(i + 1)?;
        let k = format!("ssh-ed25519 {blob}");
        valid_key(&k).then_some(k)
    })
}

/// One attempt to learn the host key, for building the error message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attempt {
    /// What was tried, e.g. `ssh-keyscan -t ed25519 127.0.0.1` or the file path.
    pub what: String,
    /// Exit status / stderr first line / OS error.
    pub err: String,
}

/// Host key lookup order as a pure function: each keyscan address in order, then (only if all failed) the file.
/// `keyscan` and `file` are the actual I/O, called lazily; the first success wins and later ones are not run.
pub fn resolve_host_key(
    mut keyscan: impl FnMut(&str) -> std::result::Result<String, String>,
    file: impl FnOnce() -> std::result::Result<String, Attempt>,
    file_path: &str,
) -> std::result::Result<String, String> {
    let mut tried: Vec<Attempt> = Vec::new();
    for h in KEYSCAN_HOSTS {
        match keyscan(h) {
            Ok(k) => return Ok(k),
            Err(e) => tried.push(Attempt { what: format!("ssh-keyscan -t ed25519 {h}"), err: e }),
        }
    }
    match file() {
        Ok(k) => Ok(k),
        Err(a) => {
            tried.push(Attempt { what: format!("read {file_path}"), ..a });
            Err(host_key_error(&tried))
        }
    }
}

/// Error text naming every attempt and the exact fix.
pub fn host_key_error(tried: &[Attempt]) -> String {
    let list: Vec<String> = tried.iter().map(|a| format!("{}: {}", a.what, a.err)).collect();
    format!(
        "cannot get this PC's SSH host key. Tried: {}. Fix: start the OpenSSH server (PowerShell as Administrator: Start-Service sshd), \
         install the OpenSSH client (ssh-keyscan), or run wooloo as administrator once.",
        list.join(" | ")
    )
}

/// PowerShell for an elevated prompt that replaces `peer`'s key line in `path` (administrators_authorized_keys)
/// with `line` and locks its ACL the way sshd requires. Single quotes are doubled so any line is a safe
/// PowerShell literal. Removes any existing line for `peer` first (same regex as `elevated_remove_commands`)
/// before the idempotent-append check, so a re-pair with a new key replaces the old one instead of leaving
/// both authorized (the elevated-path counterpart of what `merge_authorized_keys` already does in-process).
pub fn elevated_commands(path: &str, peer: &str, line: &str) -> Result<String> {
    if peer.is_empty() || peer.len() > 32 || !peer.chars().all(peer_id_char) {
        return bad("bad peer id");
    }
    let q = |s: &str| s.replace('\'', "''");
    Ok(format!(
        "# wooloo: let the paired device log in to this PC (run in PowerShell as Administrator)\n# Replaces any existing key line for device id '{peer}' with one restricted line and locks the OpenSSH admin keys file's permissions as sshd requires.\n$p = '{}'\n$line = '{}'\n$re = '^\\s*command=.*peer-dispatch\\.ps1(\\\\\")? -Peer {peer}(?![a-z0-9-])'\nNew-Item -ItemType Directory -Force -Path (Split-Path $p) | Out-Null\n$keep = if (Test-Path $p) {{ @(Get-Content -Path $p | Where-Object {{ $_ -cnotmatch $re }}) }} else {{ @() }}\nif (-not ($keep -ccontains $line)) {{ $keep += $line }}\nSet-Content -Path $p -Value $keep -Encoding ascii\nicacls $p /inheritance:r /grant 'SYSTEM:F' /grant 'Administrators:F'",
        q(path),
        q(line)
    ))
}

/// Parsed `whoami /groups`: (member of the Administrators group, process is elevated).
/// A non-elevated admin still lists S-1-5-32-544 (deny-only); elevation shows as High (S-1-16-12288) or System integrity.
pub fn admin_flags(whoami_groups: &str) -> (bool, bool) {
    let member = whoami_groups.contains("S-1-5-32-544");
    let elevated = whoami_groups.contains("S-1-16-12288") || whoami_groups.contains("S-1-16-16384");
    (member, elevated)
}

/// Runs the system `ssh-keygen` (desktop device-key generation; fingerprints are computed in Rust, see `fingerprint`).
fn keygen(args: &[&str]) -> Result<String> {
    let mut cmd = std::process::Command::new("ssh-keygen");
    cmd.args(args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let out = cmd
        .output()
        .map_err(|e| Error::Other(format!("cannot run `ssh-keygen {}` (install the OpenSSH client): {e}", args.join(" "))))?;
    if !out.status.success() {
        return Err(Error::Other(format!(
            "`ssh-keygen {}` failed ({}): {}",
            args.join(" "),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Creates an ed25519 key (no passphrase: BatchMode) at `path` unless it exists; returns the `type blob` of the public key.
pub fn ensure_device_key(path: &Path) -> Result<String> {
    if !path.exists() {
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d).map_err(|e| Error::Other(format!("cannot create {}: {e}", d.display())))?;
        }
        keygen(&["-q", "-t", "ed25519", "-N", "", "-C", "wooloo-peer", "-f", &path.to_string_lossy()])?;
    }
    let pubpath = format!("{}.pub", path.to_string_lossy());
    let pubtext = std::fs::read_to_string(&pubpath).map_err(|e| Error::Other(format!("cannot read {pubpath}: {e}")))?;
    key_of(&pubtext)
}

/// `type blob` from a public key file line (drops the comment).
pub fn key_of(line: &str) -> Result<String> {
    let mut it = line.split_whitespace();
    match (it.next(), it.next()) {
        (Some(t), Some(b)) if valid_key(&format!("{t} {b}")) => Ok(format!("{t} {b}")),
        _ => bad("not a public key"),
    }
}

/// Reads SSH wire-format fields (RFC 4251: uint32 length + bytes).
struct Wire<'a>(&'a [u8]);

impl<'a> Wire<'a> {
    fn string(&mut self) -> Option<&'a [u8]> {
        let n = u32::from_be_bytes(self.0.get(..4)?.try_into().ok()?) as usize;
        let s = self.0.get(4..4usize.checked_add(n)?)?;
        self.0 = &self.0[4 + n..];
        Some(s)
    }

    /// A non-negative mpint, returned without its leading zero bytes.
    fn mpint(&mut self) -> Option<&'a [u8]> {
        let s = self.string()?;
        if s.first().is_some_and(|b| b & 0x80 != 0) {
            return None; // negative
        }
        let z = s.iter().position(|b| *b != 0).unwrap_or(s.len());
        Some(&s[z..])
    }
}

/// Decoded wire blob of a `type blob` key, after the structure checks `ssh-keygen -l` makes: ed25519 key of
/// exactly 32 bytes; ecdsa curve name matching the type and an uncompressed point of the curve's size; RSA
/// exponent nonzero and modulus 1024-16384 bits; no trailing bytes. (Like ssh-keygen -l, the ecdsa point
/// is not checked to be on the curve.)
fn key_blob(key: &str) -> Result<Vec<u8>> {
    let refuse = || bad("bad key");
    if !valid_key(key) {
        return refuse();
    }
    let Some((ty, b64)) = key.split_once(' ') else { return refuse() };
    let Ok(raw) = STANDARD.decode(b64) else { return refuse() };
    let mut w = Wire(&raw);
    if w.string() != Some(ty.as_bytes()) {
        return refuse();
    }
    let ok = match ty {
        "ssh-ed25519" => w.string().is_some_and(|k| k.len() == 32),
        "ssh-rsa" => match (w.mpint(), w.mpint()) {
            (Some(e), Some(n)) if !e.is_empty() && !n.is_empty() => {
                let bits = (n.len() - 1) * 8 + (8 - n[0].leading_zeros() as usize);
                (1024..=16384).contains(&bits)
            }
            _ => false,
        },
        _ => {
            // ecdsa-sha2-nistpNNN
            let curve = &ty["ecdsa-sha2-".len()..];
            let len = match curve {
                "nistp256" => 65,
                "nistp384" => 97,
                "nistp521" => 133,
                _ => return refuse(),
            };
            w.string() == Some(curve.as_bytes()) && w.string().is_some_and(|q| q.len() == len && q[0] == 0x04)
        }
    };
    if !ok || !w.0.is_empty() {
        return refuse();
    }
    Ok(raw)
}

/// `SHA256:...` fingerprint of a `type blob` key, exactly as `ssh-keygen -lf` prints it (unpadded standard
/// base64 of the SHA-256 of the key blob). Pure Rust: works where there is no ssh-keygen (Android). Refuses
/// keys ssh-keygen would refuse (see `key_blob`), so a fingerprint shown in review is always of a usable key.
pub fn fingerprint(key: &str) -> Result<String> {
    let raw = key_blob(key)?;
    Ok(format!("SHA256:{}", STANDARD_NO_PAD.encode(Sha256::digest(&raw))))
}

// ---- Review-time collision checks (both halves) -------------------------------------------------------------

/// Outcome of one collision check shown at review. `Unavailable` is NOT "no conflict": the check could not
/// see the existing state (typically administrators_authorized_keys, readable only when elevated), so the UI
/// must say it could not check rather than imply the pairing is safe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    /// Checked: nothing under this peer id would be replaced (first pairing, or a re-pair with the same key).
    Clear,
    /// Checked: accepting replaces an existing pairing under this peer id that uses a different key.
    Conflict,
    /// Could not check (the existing state could not be read). Accepting may replace an existing pairing.
    Unavailable,
    /// This half does not run for this code on this device (e.g. no client half for a client-only code).
    NotApplicable,
}

/// One review-time collision check, serialized as part of `pair_review`'s `Review`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConflictCheck {
    pub status: CheckStatus,
    /// Dialog text: set for `Conflict` and `Unavailable`, None otherwise.
    pub message: Option<String>,
    /// `SHA256:...` of each key accepting would replace (`Conflict` only; `(unreadable ...)` if unparseable).
    pub existing_fingerprints: Vec<String>,
    /// `Unavailable` because reading needs administrator rights (run wooloo elevated to check).
    pub needs_elevation: bool,
}

impl ConflictCheck {
    pub fn clear() -> Self {
        ConflictCheck { status: CheckStatus::Clear, message: None, existing_fingerprints: Vec::new(), needs_elevation: false }
    }

    pub fn not_applicable() -> Self {
        ConflictCheck { status: CheckStatus::NotApplicable, ..Self::clear() }
    }

    pub fn unavailable(message: String, needs_elevation: bool) -> Self {
        ConflictCheck { status: CheckStatus::Unavailable, message: Some(message), existing_fingerprints: Vec::new(), needs_elevation }
    }

    /// True only when the check ran and found nothing to replace, or did not apply. Unavailable is not safe.
    pub fn is_safe(&self) -> bool {
        matches!(self.status, CheckStatus::Clear | CheckStatus::NotApplicable)
    }
}

/// `Unavailable` for a failed read of `path`. PermissionDenied (administrators_authorized_keys when not elevated)
/// says elevation is needed.
fn read_failed(what: &str, path: &str, peer: &str, e: &std::io::Error) -> ConflictCheck {
    let elev = e.kind() == std::io::ErrorKind::PermissionDenied;
    let how = if elev { " Run wooloo as administrator to check first." } else { "" };
    ConflictCheck::unavailable(
        format!(
            "Couldn't check whether {what} with id '{peer}': cannot read {path} ({e}{}). Accepting replaces any \
             existing pairing with this id.{how}",
            if elev { "; reading it needs administrator rights" } else { "" }
        ),
        elev,
    )
}

/// Server-half check (this PC authorizes the incoming key): `read` is the result of reading the authorized_keys
/// file `pair_accept` would write, at `path`. NotFound = nothing paired yet = Clear. Any other read error is
/// Unavailable, never Clear. Otherwise `peer_id_conflict`.
pub fn server_conflict_check(read: std::io::Result<String>, path: &str, peer: &str, public_key: &str) -> ConflictCheck {
    let text = match read {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return ConflictCheck::clear(),
        Err(e) => return read_failed("this PC already has a paired device", path, peer, &e),
    };
    match peer_id_conflict(&text, peer, public_key) {
        None => ConflictCheck::clear(),
        Some(c) => ConflictCheck {
            status: CheckStatus::Conflict,
            message: Some(c.message()),
            existing_fingerprints: c.existing_fingerprints,
            needs_elevation: false,
        },
    }
}

/// Accepting a full code whose peer id already has a pinned host key that differs from the incoming one
/// replaces that pin (`<id>.known_hosts` + `<id>.conf` + the machine row on desktop, `peers/<id>.json` on
/// Android): two computers with the same label would silently swap, and this device would trust the new one.
fn host_conflict(peer: &str, existing_fingerprints: Vec<String>) -> ConflictCheck {
    ConflictCheck {
        status: CheckStatus::Conflict,
        message: Some(format!(
            "This device already has a paired computer with id '{peer}' pinned to a different host key ({}). \
             Accepting this code replaces that pairing: this device stops trusting the computer paired before and \
             connects to the new one under the same name. If these are two different computers, cancel and give one \
             of them a different name. Continue?",
            existing_fingerprints.join(", ")
        )),
        existing_fingerprints,
        needs_elevation: false,
    }
}

/// Client-half check on desktop: `read` is the result of reading `~/.ssh/wooloo_peers/<peer>.known_hosts` at
/// `path`; `host_key` is the incoming code's host key. NotFound = Clear. Every key line in the file that differs
/// from the incoming key is a conflict; a line whose key can't be parsed counts too (accepting overwrites it).
pub fn client_conflict_check(read: std::io::Result<String>, path: &str, peer: &str, host_key: &str) -> ConflictCheck {
    let text = match read {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return ConflictCheck::clear(),
        Err(e) => return read_failed("this device already has a paired computer", path, peer, &e),
    };
    let incoming = key_of(host_key).unwrap_or_else(|_| host_key.trim().to_string());
    let mut keys: Vec<String> = Vec::new();
    for l in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
        // `<host> <type> <blob>`
        let mut it = l.split_whitespace().skip(1);
        let k = match (it.next(), it.next()) {
            (Some(t), Some(b)) => format!("{t} {b}"),
            _ => "(unreadable key)".to_string(),
        };
        if k != incoming && !keys.contains(&k) {
            keys.push(k);
        }
    }
    if keys.is_empty() {
        return ConflictCheck::clear();
    }
    let fps = keys.iter().map(|k| fingerprint(k).unwrap_or_else(|_| "(unreadable key)".into())).collect();
    host_conflict(peer, fps)
}

/// Client-half check against a credential-store record (Android): `existing` is None when no record exists for
/// `peer`, Some(Ok(host_key)) for a readable record, Some(Err(why)) for a record that exists but can't be read
/// (it still counts: accepting overwrites it).
pub fn stored_host_conflict_check(existing: Option<std::result::Result<String, String>>, peer: &str, host_key: &str) -> ConflictCheck {
    let incoming = key_of(host_key).unwrap_or_else(|_| host_key.trim().to_string());
    match existing {
        None => ConflictCheck::clear(),
        Some(Ok(k)) => {
            let k = key_of(&k).unwrap_or_else(|_| k.trim().to_string());
            if k == incoming {
                ConflictCheck::clear()
            } else {
                let fp = fingerprint(&k).unwrap_or_else(|_| "(unreadable key)".into());
                host_conflict(peer, vec![fp])
            }
        }
        Some(Err(why)) => host_conflict(peer, vec![format!("(unreadable record: {why})")]),
    }
}

// ---- Paired-client revoke (server half) ---------------------------------------------------------------------

/// Every wooloo dispatcher entry in an authorized_keys text: (peer id, `type blob` key or `(unreadable key)`),
/// in file order.
pub fn dispatcher_entries(authorized_keys: &str) -> Vec<(String, String)> {
    authorized_keys
        .lines()
        .filter_map(|l| {
            let p = dispatcher_peer(l)?;
            Some((p.to_string(), key_after_options(l).unwrap_or_else(|| "(unreadable key)".to_string())))
        })
        .collect()
}

/// Drops every wooloo dispatcher line for `peer` (whole-id match, both quoting forms: `dispatcher_peer`).
/// Returns the new text and how many lines were dropped; the text is unchanged when none were.
pub fn remove_peer_lines(existing: &str, peer: &str) -> (String, usize) {
    let mut n = 0;
    let kept: Vec<&str> = existing
        .lines()
        .filter(|l| {
            let hit = dispatcher_peer(l) == Some(peer);
            n += hit as usize;
            !hit
        })
        .collect();
    if n == 0 {
        return (existing.to_string(), 0);
    }
    let text = if kept.is_empty() { String::new() } else { kept.join("\r\n") + "\r\n" };
    (text, n)
}

/// PowerShell for an elevated prompt that removes every dispatcher line for `peer` from `path`
/// (administrators_authorized_keys) and re-locks its ACL, the revoke counterpart of `elevated_commands`.
/// The regex matches what `dispatcher_peer` matches: a `command=` line with `peer-dispatch.ps1 -Peer <id>` or
/// `peer-dispatch.ps1\" -Peer <id>` where the id is not followed by another id character. Case-sensitive (`-cnotmatch`).
pub fn elevated_remove_commands(path: &str, peer: &str) -> Result<String> {
    if peer.is_empty() || peer.len() > 32 || !peer.chars().all(peer_id_char) {
        return bad("bad peer id");
    }
    let q = |s: &str| s.replace('\'', "''");
    Ok(format!(
        "# wooloo: revoke a paired device's access to this PC (run in PowerShell as Administrator)\n# Removes every key line for device id '{peer}' from the OpenSSH admin keys file and keeps the file's permissions as sshd requires.\n$p = '{}'\n$re = '^\\s*command=.*peer-dispatch\\.ps1(\\\\\")? -Peer {peer}(?![a-z0-9-])'\nif (Test-Path $p) {{ $keep = @(Get-Content -Path $p | Where-Object {{ $_ -cnotmatch $re }}); Set-Content -Path $p -Value $keep -Encoding ascii; icacls $p /inheritance:r /grant 'SYSTEM:F' /grant 'Administrators:F' }}",
        q(path)
    ))
}

/// Default label for a client-only code: the device model if known (control characters dropped, trimmed, at most
/// 64 characters), else `fallback`. Always passes the pairing-code label rule.
pub fn client_label(given: Option<&str>, model: Option<&str>, fallback: &str) -> String {
    let clean = |s: &str| -> String {
        let s: String = s.chars().filter(|c| !c.is_control()).collect();
        s.trim().chars().take(64).collect::<String>().trim().to_string()
    };
    [given, model].into_iter().flatten().map(clean).find(|s| !s.is_empty()).unwrap_or_else(|| fallback.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    // Real ed25519 wire blobs (32 zero-ish bytes of key material are enough for structure checks).
    fn key(ty: &str) -> String {
        let mut raw = (ty.len() as u32).to_be_bytes().to_vec();
        raw.extend_from_slice(ty.as_bytes());
        raw.extend_from_slice(&[0, 0, 0, 32]);
        raw.extend_from_slice(&[7u8; 32]);
        format!("{ty} {}", STANDARD.encode(raw))
    }

    fn code() -> PairCode {
        PairCode {
            target: "me@100.64.1.2".into(),
            public_key: key("ssh-ed25519"),
            host_key: key("ssh-ed25519"),
            herdr_version: "0.9.5".into(),
            session: "wooloo".into(),
            label: "Studio Mac".into(),
        }
    }

    #[test]
    fn roundtrip_and_sorted_keys() {
        let c = code();
        let s = c.encode().unwrap();
        assert!(s.starts_with(CODE_PREFIX));
        assert!(!s.contains('='));
        let json = String::from_utf8(URL_SAFE_NO_PAD.decode(&s[CODE_PREFIX.len()..]).unwrap()).unwrap();
        let order: Vec<usize> = ["\"herdrVersion\"", "\"hostKey\"", "\"label\"", "\"publicKey\"", "\"session\"", "\"target\""]
            .iter()
            .map(|k| json.find(k).unwrap())
            .collect();
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{json}");
        assert_eq!(PairCode::decode(&s).unwrap(), c);
        assert_eq!(PairCode::decode(&format!("  {s}\n")).unwrap(), c);
    }

    #[test]
    fn decode_mac_style_code_and_rejects_path_field() {
        // The code carries NO Herdr path: the Mac peer's `{herdr}` is baked into its own dispatcher.
        let mut c = code();
        c.target = "rishabh@100.101.102.103".into();
        let enc = c.encode().unwrap();
        assert_eq!(PairCode::decode(&enc).unwrap().target, "rishabh@100.101.102.103");
        let json = serde_json::json!({"target":"me@100.64.1.2","publicKey":c.public_key,"hostKey":c.host_key,"herdrVersion":"0.9.5","session":"wooloo","label":"Mac","herdrPath":"/Users/me/.local/share/wooloo/peer/herdr"});
        let raw = format!("{CODE_PREFIX}{}", URL_SAFE_NO_PAD.encode(json.to_string()));
        assert!(PairCode::decode(&raw).is_err());
    }

    #[test]
    fn decode_rejects_bad_input() {
        assert!(PairCode::decode("nope").is_err());
        assert!(PairCode::decode("wooloo-pair-v1:!!!").is_err());
        let mut c = code();
        for t in ["-oProxyCommand=x@h", "a@b@c", "me@host:0", "me@host:70000", "me@ho st", "@host", "me", &"a".repeat(300)] {
            c.target = t.into();
            assert!(c.validate().is_err(), "{t}");
        }
        c = code();
        c.public_key = "ssh-ed25519 AAAA".into();
        assert!(c.validate().is_err());
        c = code();
        c.session = "a b".into();
        assert!(c.validate().is_err());
        c = code();
        c.herdr_version = "1;rm".into();
        assert!(c.validate().is_err());
        c = code();
        c.label = "x\ny".into();
        assert!(c.validate().is_err());
        c = code();
        c.label = "x".repeat(65);
        assert!(c.validate().is_err());
        // extra keys are refused
        let body = URL_SAFE_NO_PAD.encode(r#"{"extra":1}"#);
        assert!(PairCode::decode(&format!("{CODE_PREFIX}{body}")).is_err());
    }

    #[test]
    fn targets() {
        assert_eq!(split_target("me@host").unwrap(), ("me".into(), "host".into(), 22));
        assert_eq!(split_target("me@host:2222").unwrap(), ("me".into(), "host".into(), 2222));
        assert_eq!(split_target("me@[fd7a::1]:2200").unwrap(), ("me".into(), "fd7a::1".into(), 2200));
        assert_eq!(split_target("me@[fd7a::1]").unwrap().2, 22);
    }

    #[test]
    fn target_samples_and_messages() {
        for ok in ["zomato@rishabhs-macbook-pro.tail7fd3ee.ts.net", "zomato@100.121.45.79", "me@[fd7a::1]:2200"] {
            assert!(check_target(ok, "t", true).is_ok(), "{ok}");
            let mut c = code();
            c.target = ok.into();
            assert!(c.validate().is_ok(), "{ok}");
        }
        let e = check_target("Rishabh Chitale@100.1.2.3", "the Target box", false).unwrap_err().to_string();
        assert!(e.contains("the Target box") && e.contains("space") && e.contains("Allowed"), "{e}");
        let e = check_target("PC\\user@100.1.2.3", "f", true).unwrap_err().to_string();
        assert!(e.contains("backslash") && e.contains("Mac's format"), "{e}");
        assert!(check_target("user name@host", "f", true).unwrap_err().to_string().contains("space"));
        let e = check_target("-oProxyCommand=x@h", "f", true).unwrap_err().to_string();
        assert!(e.contains("starts with '-'"), "{e}");
        assert!(check_target("", "f", false).unwrap_err().to_string().contains("empty"));
        assert!(check_target("me", "f", false).unwrap_err().to_string().contains("user@host"));
        assert!(!looks_like_mac_target("PC\\user@h"));
        assert!(looks_like_mac_target("zomato@100.121.45.79"));
    }

    #[test]
    fn windows_login_and_tailscale_parsing() {
        assert_eq!(login_from_whoami("pc-name\\rishabh\r\n"), "rishabh");
        assert_eq!(login_from_whoami("DOMAIN\\Rishabh Chitale"), "Rishabh Chitale");
        assert_eq!(login_from_whoami("plain"), "plain");
        assert!(check_login("rishabh").is_ok());
        let e = check_login("Rishabh Chitale").unwrap_err().to_string();
        assert_eq!(e, "Windows account name Rishabh Chitale has characters ssh targets cannot hold (space); use or create a local account without spaces, or type a different login");
        assert!(check_login("a\\b").unwrap_err().to_string().contains("backslash"));
        assert_eq!(parse_tailscale_ip("100.101.102.103\r\nfd7a::1\n").as_deref(), Some("100.101.102.103"));
        assert_eq!(parse_tailscale_ip("not running"), None);
        assert_eq!(parse_magicdns(r#"{"Self":{"DNSName":"pc.tail7fd3ee.ts.net."}}"#).as_deref(), Some("pc.tail7fd3ee.ts.net"));
        assert_eq!(parse_magicdns("garbage"), None);
    }

    #[test]
    fn ids() {
        assert_eq!(peer_id("Studio Mac!"), "studio-mac");
        assert_eq!(peer_id("???"), "device");
        assert_eq!(peer_id(&"a".repeat(50)).len(), 32);
        assert_eq!(code().peer_id(), "studio-mac");
    }

    #[test]
    fn authorized_keys() {
        let k = key("ssh-ed25519");
        let l = authorized_keys_line("C:\\ProgramData\\wooloo\\peer-dispatch.ps1", "studio-mac", None, &k).unwrap();
        assert_eq!(
            l,
            format!("command=\"powershell -NoProfile -NonInteractive -ExecutionPolicy Bypass -File C:/ProgramData/wooloo/peer-dispatch.ps1 -Peer studio-mac\",restrict {k}")
        );
        // spaces get quoted with \" inside command="..."
        let l = authorized_keys_line("C:\\Users\\A B\\p.ps1", "x", Some("C:\\h\\herdr.exe"), &k).unwrap();
        assert!(l.contains("-File \\\"C:/Users/A B/p.ps1\\\" -Peer x -Herdr C:/h/herdr.exe\",restrict "), "{l}");
        assert!(authorized_keys_line("p", "Bad Id", None, &k).is_err());
        assert!(authorized_keys_line("p", "x", None, "ssh-ed25519 AAAA").is_err());
        assert!(authorized_keys_line("p\n", "x", None, &k).is_err());
    }

    #[test]
    fn merge() {
        let k = key("ssh-ed25519");
        let l = authorized_keys_line("C:/w/peer-dispatch.ps1", "mac", None, &k).unwrap();
        let (t, changed) = merge_authorized_keys("", "mac", &l);
        assert!(changed && t == format!("{l}\r\n"));
        // idempotent
        assert!(!merge_authorized_keys(&t, "mac", &l).1);
        // re-pairing replaces the old entry for that peer
        let k2 = key("ecdsa-sha2-nistp256");
        let l2 = authorized_keys_line("C:/w/peer-dispatch.ps1", "mac", None, &k2).unwrap();
        let (t2, changed) = merge_authorized_keys(&t, "mac", &l2);
        assert!(changed && t2.contains(&k2) && !t2.contains(&k));
        // other lines are kept; an existing unrestricted entry for the same key is left alone
        let other = "ssh-ed25519 AAAAother me@x";
        let (t3, _) = merge_authorized_keys(&format!("{other}\r\n"), "mac", &l);
        assert!(t3.starts_with(other));
        let unrestricted = format!("{k}");
        let (t4, changed) = merge_authorized_keys(&format!("{unrestricted}\r\n"), "mac", &l);
        assert!(!changed && t4.starts_with(&unrestricted));
    }

    #[test]
    fn ssh_files() {
        let k = key("ssh-ed25519");
        assert_eq!(known_hosts_line("mac", &k), format!("wooloo-peer-mac {k}\n"));
        let c = ssh_conf("mac", "me@100.64.1.2:2222", "C:\\u\\key", "C:\\u\\mac.known_hosts").unwrap();
        assert!(c.starts_with("Host wooloo-peer-mac\n    HostName 100.64.1.2\n    User me\n    Port 2222\n    IdentityFile C:/u/key\n"));
        assert!(c.contains("StrictHostKeyChecking yes"));
        assert_eq!(with_include("Host a\n"), format!("{INCLUDE_LINE}\nHost a\n"));
        let once = with_include("Host a\n");
        assert_eq!(with_include(&once), once);
    }

    const ED_BLOB: &str = "AAAAC3NzaC1lZDI1NTE5AAAAICL2jZ5OHmGEQ+JCAFHyZFZq9g9k+e44/DsZhPfT6/d4";
    const RSA_BLOB: &str = "AAAAB3NzaC1yc2EAAAADAQABAAAACDEyMzQ1Njc4";

    #[test]
    fn keyscan_parses_real_lines() {
        let want = format!("ssh-ed25519 {ED_BLOB}");
        assert_eq!(parse_keyscan(&format!("127.0.0.1 ssh-ed25519 {ED_BLOB}\n")), Some(want.clone()));
        // comment lines before/after, CRLF, [host]:port, trailing comment
        let out = format!("# 127.0.0.1:22 SSH-2.0-OpenSSH_for_Windows_9.5\r\n[127.0.0.1]:2222 ssh-ed25519 {ED_BLOB} extra\r\n# done\r\n");
        assert_eq!(parse_keyscan(&out), Some(want.clone()));
        // no host column
        assert_eq!(parse_keyscan(&format!("ssh-ed25519 {ED_BLOB}")), Some(want.clone()));
        // rsa line first, ed25519 second
        let mixed = format!("127.0.0.1 ssh-rsa {RSA_BLOB}\n127.0.0.1 ssh-ed25519 {ED_BLOB}\n");
        assert_eq!(parse_keyscan(&mixed), Some(want));
    }

    #[test]
    fn keyscan_rejects_empty_rsa_only_and_garbage() {
        assert_eq!(parse_keyscan(""), None);
        assert_eq!(parse_keyscan("# 127.0.0.1:22 SSH-2.0-OpenSSH_9.5\n"), None);
        assert_eq!(parse_keyscan(&format!("127.0.0.1 ssh-rsa {RSA_BLOB}\n")), None);
        assert_eq!(parse_keyscan("127.0.0.1 ssh-ed25519 AAAA\n"), None); // blob not a real key
        assert_eq!(parse_keyscan("127.0.0.1 ssh-ed25519\n"), None);
    }

    #[test]
    fn host_key_order_keyscan_then_file() {
        use std::cell::RefCell;
        let good = format!("ssh-ed25519 {ED_BLOB}");
        let calls = RefCell::new(Vec::<String>::new());
        // first address works: later addresses and the file are never touched
        let r = resolve_host_key(
            |h| { calls.borrow_mut().push(h.into()); Ok(good.clone()) },
            || panic!("file must not be read"),
            "F",
        );
        assert_eq!(r.unwrap(), good);
        assert_eq!(*calls.borrow(), vec!["127.0.0.1"]);
        // first fails, ::1 works
        calls.borrow_mut().clear();
        let r = resolve_host_key(
            |h| { calls.borrow_mut().push(h.into()); if h == "::1" { Ok(good.clone()) } else { Err("exit 255".into()) } },
            || panic!("file must not be read"),
            "F",
        );
        assert_eq!(r.unwrap(), good);
        assert_eq!(*calls.borrow(), vec!["127.0.0.1", "::1"]);
        // all keyscans fail: file is the fallback
        calls.borrow_mut().clear();
        let r = resolve_host_key(|h| { calls.borrow_mut().push(h.into()); Err("x".into()) }, || Ok(good.clone()), "F");
        assert_eq!(r.unwrap(), good);
        assert_eq!(*calls.borrow(), vec!["127.0.0.1", "::1", "localhost"]);
    }

    #[test]
    fn host_key_error_names_every_attempt_and_fix() {
        let e = resolve_host_key(
            |h| Err(format!("exit 255: connect to host {h} port 22: Connection refused")),
            || Err(Attempt { what: String::new(), err: "Access is denied. (os error 5)".into() }),
            "C:\\ProgramData\\ssh\\ssh_host_ed25519_key.pub",
        )
        .unwrap_err();
        for s in ["ssh-keyscan -t ed25519 127.0.0.1", "ssh-keyscan -t ed25519 ::1", "ssh-keyscan -t ed25519 localhost", "Connection refused",
            "read C:\\ProgramData\\ssh\\ssh_host_ed25519_key.pub", "Access is denied. (os error 5)", "Start-Service sshd", "administrator"] {
            assert!(e.contains(s), "missing {s:?} in {e}");
        }
    }

    #[test]
    fn elevated_script_quotes_and_acl_and_replaces_old_peer_line() {
        let line = "command=\"powershell -File C:/w/p.ps1 -Peer a\",restrict ssh-ed25519 AAAA it's";
        let s = elevated_commands("C:\\ProgramData\\ssh\\administrators_authorized_keys", "a", line).unwrap();
        assert!(s.contains("$p = 'C:\\ProgramData\\ssh\\administrators_authorized_keys'"));
        assert!(s.contains("it''s"));
        assert!(s.contains("$line = 'command="));
        assert!(s.contains("-Peer a(?![a-z0-9-])'"), "must remove any existing line for this peer first");
        assert!(s.contains("Set-Content -Path $p -Value $keep"));
        assert!(s.contains("run in PowerShell as Administrator"));
        assert!(s.contains("ccontains $line"), "must still be idempotent against the same line");
        assert!(s.contains("icacls $p /inheritance:r /grant 'SYSTEM:F' /grant 'Administrators:F'"));
        assert!(elevated_commands("p", "a'b", line).is_err());
        assert!(elevated_commands("p", "", line).is_err());
    }

    #[test]
    fn admin_flags_distinguish_member_from_elevated() {
        let member_only = "BUILTIN\\Administrators Alias S-1-5-32-544 Group used for deny only\nMandatory Label\\Medium Mandatory Level Label S-1-16-8192";
        assert_eq!(admin_flags(member_only), (true, false));
        let elevated = "BUILTIN\\Administrators Alias S-1-5-32-544 Enabled group\nMandatory Label\\High Mandatory Level Label S-1-16-12288";
        assert_eq!(admin_flags(elevated), (true, true));
        assert_eq!(admin_flags("Everyone S-1-1-0\nMandatory Label\\Medium Mandatory Level Label S-1-16-8192"), (false, false));
    }

    // Real code from the user's Mac (public key + host key only).
    const MAC_CODE: &str = "wooloo-pair-v1:eyJoZXJkclZlcnNpb24iOiIwLjkuNSIsImhvc3RLZXkiOiJzc2gtZWQyNTUxOSBBQUFBQzNOemFDMWxaREkxTlRFNUFBQUFJR2Z0ZDlZUFZKZ2ExMHd2SjVEdlRlY3k0cE9PSEh6RWtTaEZrYkt5U1ZqTSIsImxhYmVsIjoicmlzaGFiaHMtbWFjYm9vay1wcm8iLCJwdWJsaWNLZXkiOiJzc2gtZWQyNTUxOSBBQUFBQzNOemFDMWxaREkxTlRFNUFBQUFJQmtCTnljaElHU2wrL083TDJpbGxtRlRHbzJOekZmdUVCQWxqMVRrUlJvSyIsInNlc3Npb24iOiJkZWZhdWx0IiwidGFyZ2V0Ijoiem9tYXRvQDEwMC4xMjEuNDUuNzkifQ";

    #[test]
    fn real_mac_code_decodes_and_builds_every_pairing_artifact() {
        let c = PairCode::decode(MAC_CODE).expect("mac code decodes");
        assert_eq!(c.label, "rishabhs-macbook-pro");
        assert_eq!(c.target, "zomato@100.121.45.79");
        assert_eq!(c.session, "default");
        assert_eq!(c.herdr_version, "0.9.5");
        let peer = c.peer_id();
        assert_eq!(peer, "rishabhs-macbook-pro");
        assert!(c.validate().is_ok());
        let line = authorized_keys_line("C:\\Users\\risha\\AppData\\Roaming\\wooloo\\peer-dispatch.ps1", &peer, Some("C:\\Users\\risha\\.herdr\\herdr.exe"), &c.public_key).unwrap();
        assert!(line.contains("restrict"));
        let (merged, changed) = merge_authorized_keys("", &peer, &line);
        assert!(changed && merged.contains(&peer));
        assert!(!known_hosts_line(&peer, &c.host_key).is_empty());
        let conf = ssh_conf(&peer, &c.target, "C:\\u\\key", "C:\\u\\kh").unwrap();
        assert!(conf.contains("100.121.45.79") && conf.contains("zomato"));
        assert!(!elevated_commands("C:\\ProgramData\\ssh\\administrators_authorized_keys", &peer, &line).unwrap().is_empty());
        assert!(with_include("").starts_with(INCLUDE_LINE));
        assert_eq!(split_target(&c.target).unwrap(), ("zomato".to_string(), "100.121.45.79".to_string(), 22));
    }

    // ---- client-only codes (wooloo-pair-client-v1) ----

    fn client() -> ClientPairCode {
        ClientPairCode { public_key: key("ssh-ed25519"), label: "Pixel 9 Pro XL".into() }
    }

    fn json_code(prefix: &str, json: serde_json::Value) -> String {
        format!("{prefix}{}", URL_SAFE_NO_PAD.encode(json.to_string()))
    }

    #[test]
    fn client_code_roundtrip() {
        let c = client();
        let s = c.encode().unwrap();
        assert!(s.starts_with(CLIENT_CODE_PREFIX) && !s.contains('='), "{s}");
        assert_eq!(ClientPairCode::decode(&s).unwrap(), c);
        assert_eq!(ClientPairCode::decode(&format!("  {s}\r\n")).unwrap(), c);
        assert_eq!(c.peer_id(), "pixel-9-pro-xl");
        assert_eq!(decode_any(&s).unwrap(), AnyPairCode::Client(c.clone()));
        let a = decode_any(&s).unwrap();
        assert_eq!((a.public_key(), a.label(), a.peer_id()), (c.public_key.as_str(), "Pixel 9 Pro XL", "pixel-9-pro-xl".to_string()));
    }

    #[test]
    fn client_code_sorted_keys() {
        let s = client().encode().unwrap();
        let json = String::from_utf8(URL_SAFE_NO_PAD.decode(&s[CLIENT_CODE_PREFIX.len()..]).unwrap()).unwrap();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v.as_object().unwrap().keys().collect::<Vec<_>>(), ["label", "publicKey"]);
        assert!(json.find("\"label\"").unwrap() < json.find("\"publicKey\"").unwrap(), "{json}");
    }

    #[test]
    fn wrong_prefix_is_rejected_both_ways() {
        let full = code().encode().unwrap();
        let cli = client().encode().unwrap();
        let e = ClientPairCode::decode(&full).unwrap_err().to_string();
        assert!(e.contains("not a wooloo-pair-client-v1 code"), "{e}");
        let e = PairCode::decode(&cli).unwrap_err().to_string();
        assert!(e.contains("not a wooloo-pair-v1 code"), "{e}");
        // the right body under the wrong prefix fails too (unknown or missing fields)
        assert!(ClientPairCode::decode(&format!("{CLIENT_CODE_PREFIX}{}", &full[CODE_PREFIX.len()..])).is_err());
        assert!(PairCode::decode(&format!("{CODE_PREFIX}{}", &cli[CLIENT_CODE_PREFIX.len()..])).is_err());
        assert!(decode_any(&format!("{CODE_PREFIX}{}", &cli[CLIENT_CODE_PREFIX.len()..])).is_err());
        // dispatch
        assert!(matches!(decode_any(&full).unwrap(), AnyPairCode::Full(_)));
        assert!(matches!(decode_any(MAC_CODE).unwrap(), AnyPairCode::Full(_)));
        for t in ["", "nope", "wooloo-pair-v2:abc", "wooloo-pair-client-v2:abc", "WOOLOO-PAIR-V1:abc"] {
            let e = decode_any(t).unwrap_err().to_string();
            assert!(e.contains("not a wooloo pairing code"), "{t}: {e}");
        }
    }

    #[test]
    fn client_code_rejects_unknown_fields_and_bad_values() {
        let c = client();
        let extra = json_code(CLIENT_CODE_PREFIX, serde_json::json!({"publicKey": c.public_key, "label": "x", "hostKey": c.public_key}));
        assert!(ClientPairCode::decode(&extra).is_err());
        assert!(decode_any(&extra).is_err());
        let extra = json_code(CLIENT_CODE_PREFIX, serde_json::json!({"publicKey": c.public_key, "label": "x", "platform": "android"}));
        assert!(ClientPairCode::decode(&extra).is_err());
        let ok = json_code(CLIENT_CODE_PREFIX, serde_json::json!({"publicKey": c.public_key, "label": "x"}));
        assert!(ClientPairCode::decode(&ok).is_ok());
        let missing = json_code(CLIENT_CODE_PREFIX, serde_json::json!({"publicKey": c.public_key}));
        assert!(ClientPairCode::decode(&missing).is_err());
        assert!(ClientPairCode::decode(&format!("{CLIENT_CODE_PREFIX}!!!")).is_err());
        let mut b = client();
        b.public_key = "ssh-ed25519 AAAA".into();
        assert!(b.validate().is_err() && b.encode().is_err());
        for l in ["", "x\ny", &"x".repeat(65)] {
            let mut b = client();
            b.label = l.into();
            assert!(b.validate().is_err(), "{l:?}");
        }
    }

    /// Security regression guard: a full (v1) code must still carry all six fields. A client-shaped code, or a
    /// full code with `hostKey` (the pinned host key) left out, must never decode under the v1 prefix.
    #[test]
    fn v1_code_missing_host_key_is_rejected() {
        let c = code();
        let all = serde_json::json!({"target": c.target, "publicKey": c.public_key, "hostKey": c.host_key,
            "herdrVersion": c.herdr_version, "session": c.session, "label": c.label});
        assert!(PairCode::decode(&json_code(CODE_PREFIX, all.clone())).is_ok());
        for field in ["hostKey", "target", "publicKey", "herdrVersion", "session", "label"] {
            let mut j = all.clone();
            j.as_object_mut().unwrap().remove(field);
            let s = json_code(CODE_PREFIX, j);
            let e = PairCode::decode(&s).unwrap_err().to_string();
            assert!(e.contains(&format!("missing field `{field}`")), "{field}: {e}");
            assert!(decode_any(&s).is_err(), "{field}");
        }
        // hostKey present but empty or null is refused too
        for v in [serde_json::json!(""), serde_json::Value::Null] {
            let mut j = all.clone();
            j["hostKey"] = v;
            assert!(PairCode::decode(&json_code(CODE_PREFIX, j)).is_err());
        }
    }

    // ---- peer-id collision guard ----

    fn ed_key(fill: u8) -> String {
        let mut raw = 11u32.to_be_bytes().to_vec();
        raw.extend_from_slice(b"ssh-ed25519");
        raw.extend_from_slice(&[0, 0, 0, 32]);
        raw.extend_from_slice(&[fill; 32]);
        format!("ssh-ed25519 {}", STANDARD.encode(raw))
    }

    #[test]
    fn peer_id_collision_guard() {
        let (k1, k2) = (ed_key(1), ed_key(2));
        let line = |peer: &str, k: &str| authorized_keys_line("C:\\Users\\risha\\AppData\\Roaming\\wooloo\\peer-dispatch.ps1", peer, None, k).unwrap();
        let ak = format!("ssh-rsa AAAAunrelated me@laptop\r\n{}\r\n", line("rishabhs-macbook-pro", &k1));
        // nothing paired yet
        assert_eq!(peer_id_conflict("", "rishabhs-macbook-pro", &k2), None);
        // same id + same key: a normal re-pair, no warning
        assert_eq!(peer_id_conflict(&ak, "rishabhs-macbook-pro", &k1), None);
        assert_eq!(peer_id_conflict(&ak, "rishabhs-macbook-pro", &format!("{k1}\n")), None);
        // same id + different key: warning naming the id and the existing key
        let c = peer_id_conflict(&ak, "rishabhs-macbook-pro", &k2).expect("conflict");
        assert_eq!(c.peer_id, "rishabhs-macbook-pro");
        assert_eq!(c.existing_keys, vec![k1.clone()]);
        assert_eq!(c.existing_fingerprints, vec![fingerprint(&k1).unwrap()]);
        assert!(c.message().contains("'rishabhs-macbook-pro'") && c.message().contains(&c.existing_fingerprints[0]));
        // different id: no warning, whatever the key
        assert_eq!(peer_id_conflict(&ak, "pixel-9-pro-xl", &k2), None);
        assert_eq!(peer_id_conflict(&ak, "pixel-9-pro-xl", &k1), None);
        // an id that is a prefix of an existing one is a different id
        assert_eq!(peer_id_conflict(&ak, "rishabhs-macbook", &k2), None);
        assert_eq!(peer_id_conflict(&ak, "rishabhs-macbook-pro-2", &k2), None);
        // the default "device" id two unnamed devices share
        let ak2 = format!("{}\r\n", line("device", &k1));
        assert!(peer_id_conflict(&ak2, "device", &k2).is_some());
        // dispatcher path with spaces (written quoted as \"...\"), with -Herdr after the id
        let q = authorized_keys_line("C:\\Users\\A B\\peer-dispatch.ps1", "mac", Some("C:\\h\\herdr.exe"), &k1).unwrap();
        assert_eq!(dispatcher_peer(&q), Some("mac"));
        assert!(peer_id_conflict(&q, "mac", &k2).is_some());
        assert_eq!(peer_id_conflict(&q, "mac", &k1), None);
        // a non-wooloo line that merely mentions the marker is not an entry
        assert_eq!(dispatcher_peer("ssh-ed25519 AAAA peer-dispatch.ps1 -Peer mac"), None);
        // the result is exactly what merge would replace: accepting k2 drops the k1 line
        let (merged, _) = merge_authorized_keys(&ak, "rishabhs-macbook-pro", &line("rishabhs-macbook-pro", &k2));
        assert!(!merged.contains(&k1) && merged.contains(&k2) && merged.contains("AAAAunrelated"));
    }

    #[test]
    fn merge_matches_whole_peer_id_and_quoted_paths() {
        let (k1, k2, k3) = (ed_key(1), ed_key(2), ed_key(3));
        let d = "C:/w/peer-dispatch.ps1";
        let mac = authorized_keys_line(d, "mac", None, &k1).unwrap();
        let studio = authorized_keys_line(d, "mac-studio", None, &k2).unwrap();
        let text = format!("{mac}\r\n{studio}\r\n");
        // re-pairing "mac" must not drop "mac-studio" (a prefix of its id)
        let (t, changed) = merge_authorized_keys(&text, "mac", &authorized_keys_line(d, "mac", None, &k3).unwrap());
        assert!(changed && t.contains(&studio) && !t.contains(&mac) && t.contains(&k3), "{t}");
        // a quoted dispatcher path (spaces) is recognized, so re-pairing replaces instead of piling up entries
        let dq = "C:/Users/A B/peer-dispatch.ps1";
        let old = authorized_keys_line(dq, "mac", None, &k1).unwrap();
        let (t, changed) = merge_authorized_keys(&format!("{old}\r\n"), "mac", &authorized_keys_line(dq, "mac", None, &k3).unwrap());
        assert!(changed && !t.contains(&k1) && t.contains(&k3), "{t}");
    }

    // ---- pure-Rust fingerprint ----

    /// Expected values are `ssh-keygen -lf` output (OpenSSH_for_Windows and OpenSSH_10.5p1, identical),
    /// captured 2026-12-02 from these exact keys.
    const FP_VECTORS: [(&str, &str); 6] = [
        // MAC_CODE publicKey and hostKey
        ("ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIBkBNychIGSl+/O7L2illmFTGo2NzFfuEBAlj1TkRRoK", "SHA256:JahbI0QO1pAWRvbuAZjud9gZYIGjN9PQbb/+/zbh3Tw"),
        ("ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIGftd9YPVJga10wvJ5DvTecy4pOOHHzEkShFkbKySVjM", "SHA256:Jb8q4Qz2EihMijukEjcnkILHwEHou3ijKZkS/y0f8oM"),
        // ED_BLOB
        ("ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAICL2jZ5OHmGEQ+JCAFHyZFZq9g9k+e44/DsZhPfT6/d4", "SHA256:K6LHg3y6nMFITw7JxwgfdpAb0iDBSESQILt9Z1kfM2w"),
        ("ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBPz7g3It7V8nfhivdPrreSyGgmHyyGWlx2P+Au8/DSqy5XObqKyM4LibJp+ACiPPqlbKRk627OTT1ewjA0QT4vw=", "SHA256:OuY+XceieN89KKZrupnwRpPP/8CAzp/jQpn9mWH4/9o"),
        ("ecdsa-sha2-nistp384 AAAAE2VjZHNhLXNoYTItbmlzdHAzODQAAAAIbmlzdHAzODQAAABhBBL/GDkFaxiNM5ZIRUpJVgksPSGJ/yhoii24STLYC+KvTC7RclKKBxAlWbfV/9/s8MTEaJRMWb7WciWXSMxht6aSttZH8XrGBIlDfcRmUICuQUvZVmcsZgqVWnSr6tIVvQ==", "SHA256:t+nJBZ8QrRth4HZxRWythixM/kZUfAabhv9AT4jGT/c"),
        ("ssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAAAgQC6qLpbOBYiX3VjL1EaCsfg9wN6sEHYEicDoiXJ8/EnknCXXc5tDdIWv/YVRsQGh8jmJKgO99sbJ4wEtfLcg4Kx5p9y73otGJopLC3uaJU8/5exLDl6a1FT+L9/63XyfFGXw9l5o+uctogqIbngyAGaSb4KxGwPyoPiJzGFqon6Vw==", "SHA256:tUeTRr0dw6tSvM8a0ndpsaPQPOgTT7J74/L0IleahVk"),
    ];

    #[test]
    fn fingerprint_matches_ssh_keygen() {
        for (k, fp) in FP_VECTORS {
            assert_eq!(fingerprint(k).unwrap(), fp, "{k}");
        }
        let c = PairCode::decode(MAC_CODE).unwrap();
        assert_eq!(fingerprint(&c.public_key).unwrap(), FP_VECTORS[0].1);
        assert_eq!(fingerprint(&c.host_key).unwrap(), FP_VECTORS[1].1);
        // the 32 x 0x07 fixture key: ssh-keygen -lf says SHA256:gNSIRW+2Iyiuvsdp/bgjy38bvWHw6wQm3tuoXrl3WjQ
        assert_eq!(fingerprint(&key("ssh-ed25519")).unwrap(), "SHA256:gNSIRW+2Iyiuvsdp/bgjy38bvWHw6wQm3tuoXrl3WjQ");
    }

    #[test]
    fn fingerprint_refuses_what_ssh_keygen_refuses() {
        let ed = |body: &[u8]| {
            let mut raw = 11u32.to_be_bytes().to_vec();
            raw.extend_from_slice(b"ssh-ed25519");
            raw.extend_from_slice(body);
            format!("ssh-ed25519 {}", STANDARD.encode(raw))
        };
        let mut trailing = vec![0, 0, 0, 32];
        trailing.extend_from_slice(&[7; 33]); // 32-byte key + 1 stray byte (ssh-keygen: "not a public key file")
        let mut short = vec![0, 0, 0, 31];
        short.extend_from_slice(&[7; 31]);
        let mut truncated = vec![0, 0, 0, 32];
        truncated.extend_from_slice(&[7; 16]);
        for k in [ed(&trailing), ed(&short), ed(&truncated), ed(&[]),
            format!("ssh-rsa {RSA_BLOB}"), // 64-bit modulus: ssh-keygen refuses it
            "ssh-ed25519 AAAA".into(), "nonsense".into(), String::new(),
            format!("ssh-ed25519 {ED_BLOB} comment")] {
            assert!(fingerprint(&k).is_err(), "{k}");
        }
        // ecdsa: curve name must match the type
        let p256 = FP_VECTORS[3].0;
        let raw = STANDARD.decode(p256.split(' ').nth(1).unwrap()).unwrap();
        let mut swapped = raw.clone();
        let at = swapped.windows(8).rposition(|w| w == b"nistp256").unwrap();
        swapped[at..at + 8].copy_from_slice(b"nistp384");
        assert!(fingerprint(&format!("ecdsa-sha2-nistp256 {}", STANDARD.encode(swapped))).is_err());
    }

    /// Same answer as the ssh-key crate pawn-8's keygen uses (only built with the embedded-ssh feature).
    #[cfg(feature = "embedded-ssh")]
    #[test]
    fn fingerprint_matches_ssh_key_crate() {
        use russh::keys::{HashAlg, PublicKey};
        for (k, fp) in FP_VECTORS {
            let pk = PublicKey::from_openssh(k).unwrap();
            assert_eq!(pk.fingerprint(HashAlg::Sha256).to_string(), fp, "{k}");
            assert_eq!(fingerprint(k).unwrap(), fp);
        }
    }

    fn io_err(kind: std::io::ErrorKind) -> std::io::Result<String> {
        Err(std::io::Error::new(kind, "simulated"))
    }

    #[test]
    fn server_check_never_reports_clear_when_file_unreadable() {
        let (k1, k2) = (ed_key(1), ed_key(2));
        let path = "C:\\ProgramData\\ssh\\administrators_authorized_keys";
        let line = authorized_keys_line("C:/x/peer-dispatch.ps1", "pixel", None, &k1).unwrap();
        // missing file: nothing paired yet
        let c = server_conflict_check(io_err(std::io::ErrorKind::NotFound), path, "pixel", &k2);
        assert_eq!(c.status, CheckStatus::Clear);
        assert!(c.is_safe());
        // the admin file when not elevated: PermissionDenied must be Unavailable + needs_elevation, never Clear
        let c = server_conflict_check(io_err(std::io::ErrorKind::PermissionDenied), path, "pixel", &k2);
        assert_eq!(c.status, CheckStatus::Unavailable);
        assert!(c.needs_elevation);
        assert!(!c.is_safe());
        let m = c.message.unwrap();
        assert!(m.starts_with("Couldn't check whether this PC already has a paired device with id 'pixel'"), "{m}");
        assert!(m.contains(path) && m.contains("administrator"), "{m}");
        // any other read error: Unavailable too, without the elevation hint
        let c = server_conflict_check(io_err(std::io::ErrorKind::InvalidData), path, "pixel", &k2);
        assert_eq!(c.status, CheckStatus::Unavailable);
        assert!(!c.needs_elevation && !c.is_safe());
        // readable: conflict / same key / other id
        let c = server_conflict_check(Ok(format!("{line}\r\n")), path, "pixel", &k2);
        assert_eq!(c.status, CheckStatus::Conflict);
        assert_eq!(c.existing_fingerprints, vec![fingerprint(&k1).unwrap()]);
        assert!(c.message.unwrap().contains("id 'pixel'"));
        assert_eq!(server_conflict_check(Ok(line.clone()), path, "pixel", &k1).status, CheckStatus::Clear);
        assert_eq!(server_conflict_check(Ok(line), path, "pixel-2", &k2).status, CheckStatus::Clear);
        // serialized shape the UI reads
        let j = serde_json::to_value(server_conflict_check(io_err(std::io::ErrorKind::PermissionDenied), path, "p", &k2)).unwrap();
        assert_eq!(j["status"], "unavailable");
        assert_eq!(j["needs_elevation"], true);
        assert_eq!(serde_json::to_value(ConflictCheck::not_applicable()).unwrap()["status"], "not_applicable");
    }

    #[test]
    fn client_half_host_key_collision() {
        let (h1, h2) = (ed_key(3), ed_key(4));
        let path = "C:/Users/r/.ssh/wooloo_peers/studio.known_hosts";
        let kh = known_hosts_line("studio", &h1);
        // no pinned key yet
        assert_eq!(client_conflict_check(io_err(std::io::ErrorKind::NotFound), path, "studio", &h2).status, CheckStatus::Clear);
        // same host key: re-pair (e.g. the PC's address changed), no warning
        assert_eq!(client_conflict_check(Ok(kh.clone()), path, "studio", &h1).status, CheckStatus::Clear);
        assert_eq!(client_conflict_check(Ok(kh.clone()), path, "studio", &format!("{h1}\n")).status, CheckStatus::Clear);
        // a second computer with the same label: different host key -> conflict naming the pinned key
        let c = client_conflict_check(Ok(kh.clone()), path, "studio", &h2);
        assert_eq!(c.status, CheckStatus::Conflict);
        assert_eq!(c.existing_fingerprints, vec![fingerprint(&h1).unwrap()]);
        let m = c.message.unwrap();
        assert!(m.contains("paired computer with id 'studio'") && m.contains(&fingerprint(&h1).unwrap()), "{m}");
        // garbage in the file still counts (accepting overwrites it)
        let c = client_conflict_check(Ok("wooloo-peer-studio\n".into()), path, "studio", &h2);
        assert_eq!(c.status, CheckStatus::Conflict);
        assert_eq!(c.existing_fingerprints, vec!["(unreadable key)".to_string()]);
        // comments and blank lines are ignored
        assert_eq!(client_conflict_check(Ok("# x\n\n".into()), path, "studio", &h2).status, CheckStatus::Clear);
        // unreadable file: Unavailable, not Clear
        let c = client_conflict_check(io_err(std::io::ErrorKind::PermissionDenied), path, "studio", &h2);
        assert_eq!(c.status, CheckStatus::Unavailable);
        assert!(c.message.unwrap().starts_with("Couldn't check whether this device already has a paired computer with id 'studio'"));

        // Android credential-store variant
        assert_eq!(stored_host_conflict_check(None, "studio", &h2).status, CheckStatus::Clear);
        assert_eq!(stored_host_conflict_check(Some(Ok(h1.clone())), "studio", &h1).status, CheckStatus::Clear);
        let c = stored_host_conflict_check(Some(Ok(h1.clone())), "studio", &h2);
        assert_eq!(c.status, CheckStatus::Conflict);
        assert_eq!(c.existing_fingerprints, vec![fingerprint(&h1).unwrap()]);
        let c = stored_host_conflict_check(Some(Err("bad json".into())), "studio", &h2);
        assert_eq!(c.status, CheckStatus::Conflict);
        assert!(c.existing_fingerprints[0].contains("bad json"));
    }

    #[test]
    fn revoke_removes_whole_id_lines_only() {
        let (k1, k2, k3) = (ed_key(1), ed_key(2), ed_key(3));
        let plain = authorized_keys_line("C:/Users/r/AppData/Roaming/wooloo/peer-dispatch.ps1", "mac", None, &k1).unwrap();
        let quoted = authorized_keys_line("C:/Users/A B/peer-dispatch.ps1", "mac", Some("C:/Program Files/herdr.exe"), &k2).unwrap();
        let other = authorized_keys_line("C:/Users/r/AppData/Roaming/wooloo/peer-dispatch.ps1", "mac-studio", None, &k3).unwrap();
        let text = format!("ssh-rsa AAAAunrelated me@laptop\r\n{plain}\r\n{other}\r\n{quoted}\r\n");
        assert_eq!(
            dispatcher_entries(&text),
            vec![("mac".to_string(), k1.clone()), ("mac-studio".to_string(), k3.clone()), ("mac".to_string(), k2.clone())]
        );
        let (out, n) = remove_peer_lines(&text, "mac");
        assert_eq!(n, 2);
        assert_eq!(out, format!("ssh-rsa AAAAunrelated me@laptop\r\n{other}\r\n"));
        // nothing to remove: text untouched (no line-ending rewrite)
        let (same, n) = remove_peer_lines("a\nb", "mac");
        assert_eq!((same.as_str(), n), ("a\nb", 0));
        // removing the last line leaves an empty file
        assert_eq!(remove_peer_lines(&format!("{plain}\r\n"), "mac"), (String::new(), 1));
        // the elevated script: quoted path, id checked
        let s = elevated_remove_commands("C:\\ProgramData\\ssh\\administrators_authorized_keys", "mac").unwrap();
        assert!(s.contains("$p = 'C:\\ProgramData\\ssh\\administrators_authorized_keys'"), "{s}");
        assert!(s.contains(r#"$re = '^\s*command=.*peer-dispatch\.ps1(\\")? -Peer mac(?![a-z0-9-])'"#), "{s}");
        assert!(s.contains("-cnotmatch $re") && s.contains("icacls $p /inheritance:r"), "{s}");
        assert!(elevated_remove_commands("p", "Mac").is_err());
        assert!(elevated_remove_commands("p", "a'b").is_err());
        assert!(elevated_remove_commands("p", "").is_err());
        assert!(elevated_remove_commands("it's", "mac").unwrap().contains("$p = 'it''s'"));
    }

    #[test]
    fn client_label_defaults() {
        assert_eq!(client_label(None, Some("Pixel 9 Pro XL"), "Android phone"), "Pixel 9 Pro XL");
        assert_eq!(client_label(Some("  My phone "), Some("Pixel"), "Android phone"), "My phone");
        assert_eq!(client_label(Some("   "), None, "Android phone"), "Android phone");
        assert_eq!(client_label(None, Some("\n\t"), "Android phone"), "Android phone");
        assert_eq!(client_label(None, Some("Pix\u{7}el"), "x"), "Pixel");
        let long = "a".repeat(100);
        assert_eq!(client_label(Some(&long), None, "x").chars().count(), 64);
        for l in [client_label(None, Some("Pixel 9 Pro XL"), "Android phone"), client_label(Some(&long), None, "x")] {
            let c = ClientPairCode { public_key: ed_key(9), label: l };
            assert!(c.validate().is_ok());
        }
    }
}
