//! `clients.toml`: devices this PC has authorized to log in through pairing (its server half), so the app can
//! list them and revoke one. Desktop-side bookkeeping only: the authorization itself is the authorized_keys line;
//! this file just remembers who it belongs to. (What a phone remembers about the PCs it connects to is the
//! Android credential store, `peer_store`, a different thing.)
//!
//! A record is written BEFORE the authorized_keys line, so an authorized key never exists without a record.
//! `authorized` in the list is computed from authorized_keys at read time, never stored.
use crate::pairing;
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// Which kind of pairing code authorized the device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClientKind {
    /// `wooloo-pair-client-v1`: a device that only connects out (phone).
    Client,
    /// `wooloo-pair-v1`: a desktop / Mac (it also has a machine row on this PC).
    Full,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedClient {
    pub peer_id: String,
    pub label: String,
    pub kind: ClientKind,
    /// `type blob` of the authorized key (public; used to tell whether authorized_keys still holds it).
    pub public_key: String,
    /// `SHA256:...` of `public_key`.
    pub fingerprint: String,
    /// When it was paired, epoch milliseconds UTC.
    pub paired_at_ms: u64,
    /// Revoke was asked for but needs the elevated PowerShell step; cleared by forgetting the record.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub removal_pending: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientsFile {
    #[serde(default, rename = "client")]
    pub clients: Vec<PairedClient>,
}

fn valid_peer_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 32 && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

impl PairedClient {
    pub fn new(peer_id: String, label: String, kind: ClientKind, public_key: String, paired_at_ms: u64) -> Result<Self> {
        if !valid_peer_id(&peer_id) {
            return Err(Error::Other(format!("bad peer id {peer_id:?}")));
        }
        let public_key = pairing::key_of(&public_key)?;
        let fingerprint = pairing::fingerprint(&public_key)?;
        Ok(PairedClient { peer_id, label, kind, public_key, fingerprint, paired_at_ms, removal_pending: false })
    }
}

impl ClientsFile {
    pub fn parse(text: &str) -> Result<Self> {
        let f: ClientsFile = toml::from_str(text).map_err(|e| Error::Toml(e.to_string()))?;
        if let Some(c) = f.clients.iter().find(|c| !valid_peer_id(&c.peer_id)) {
            return Err(Error::Other(format!("clients.toml: bad peer id {:?}", c.peer_id)));
        }
        Ok(f)
    }

    pub fn to_string(&self) -> Result<String> {
        toml::to_string_pretty(self).map_err(|e| Error::Toml(e.to_string()))
    }

    /// A missing file is an empty list. A damaged file is an error (never silently treated as empty, which
    /// would hide authorized devices from the revoke list).
    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(t) => Self::parse(&t),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(Error::Other(format!("cannot read {}: {e}", path.display()))),
        }
    }

    /// Writes to a temporary file, then renames it into place.
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, self.to_string()?)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    /// Adds or replaces (re-pairing) the record for `c.peer_id`; keeps the list sorted by peer id.
    pub fn upsert(&mut self, c: PairedClient) {
        self.clients.retain(|x| x.peer_id != c.peer_id);
        self.clients.push(c);
        self.clients.sort_by(|a, b| a.peer_id.cmp(&b.peer_id));
    }

    /// Drops the record for `peer_id`; true if there was one.
    pub fn remove(&mut self, peer_id: &str) -> bool {
        let n = self.clients.len();
        self.clients.retain(|x| x.peer_id != peer_id);
        self.clients.len() != n
    }

    /// Marks a record as waiting for the elevated revoke step; false if there is no record.
    pub fn mark_removal_pending(&mut self, peer_id: &str) -> bool {
        match self.clients.iter_mut().find(|x| x.peer_id == peer_id) {
            Some(c) => {
                c.removal_pending = true;
                true
            }
            None => false,
        }
    }

    pub fn get(&self, peer_id: &str) -> Option<&PairedClient> {
        self.clients.iter().find(|x| x.peer_id == peer_id)
    }
}

/// One row of the paired-devices list: a record, or an authorized_keys entry with no record (paired before
/// clients.toml existed, or added by hand).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ClientEntry {
    pub peer_id: String,
    /// The record's label; the peer id for an entry with no record.
    pub label: String,
    /// None for an entry with no record.
    pub kind: Option<ClientKind>,
    pub fingerprint: String,
    pub paired_at_ms: Option<u64>,
    /// true: authorized_keys holds this key under this id. false: it doesn't (revoked by hand, the elevated step
    /// never ran, or another key took the id). None: authorized_keys could not be read (usually needs elevation).
    pub authorized: Option<bool>,
    pub removal_pending: bool,
    /// false for an authorized_keys entry that clients.toml doesn't know.
    pub recorded: bool,
}

/// Merges the records with what authorized_keys holds (`authorized_keys` = None if it could not be read; the
/// text, empty if the file doesn't exist, otherwise). Records first (sorted by id), then unrecorded entries in
/// file order, one per (id, key).
pub fn list_entries(file: &ClientsFile, authorized_keys: Option<&str>) -> Vec<ClientEntry> {
    let entries = authorized_keys.map(pairing::dispatcher_entries);
    let mut out: Vec<ClientEntry> = file
        .clients
        .iter()
        .map(|c| ClientEntry {
            peer_id: c.peer_id.clone(),
            label: c.label.clone(),
            kind: Some(c.kind),
            fingerprint: c.fingerprint.clone(),
            paired_at_ms: Some(c.paired_at_ms),
            authorized: entries.as_ref().map(|es| es.iter().any(|(p, k)| *p == c.peer_id && *k == c.public_key)),
            removal_pending: c.removal_pending,
            recorded: true,
        })
        .collect();
    for (p, k) in entries.iter().flatten() {
        let known = file.clients.iter().any(|c| c.peer_id == *p && c.public_key == *k);
        if known || out.iter().any(|e| !e.recorded && e.peer_id == *p && e.fingerprint == fp(k)) {
            continue;
        }
        out.push(ClientEntry {
            peer_id: p.clone(),
            label: p.clone(),
            kind: None,
            fingerprint: fp(k),
            paired_at_ms: None,
            authorized: Some(true),
            removal_pending: false,
            recorded: false,
        });
    }
    out
}

fn fp(k: &str) -> String {
    pairing::fingerprint(k).unwrap_or_else(|_| "(unreadable key)".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine;

    fn ed_key(fill: u8) -> String {
        let mut raw = 11u32.to_be_bytes().to_vec();
        raw.extend_from_slice(b"ssh-ed25519");
        raw.extend_from_slice(&[0, 0, 0, 32]);
        raw.extend_from_slice(&[fill; 32]);
        format!("ssh-ed25519 {}", STANDARD.encode(raw))
    }

    fn line(peer: &str, k: &str) -> String {
        pairing::authorized_keys_line("C:/x/peer-dispatch.ps1", peer, None, k).unwrap()
    }

    #[test]
    fn roundtrip_upsert_remove_pending() {
        let mut f = ClientsFile::default();
        f.upsert(PairedClient::new("pixel".into(), "Pixel 9".into(), ClientKind::Client, format!("{} comment\n", ed_key(1)), 5).unwrap());
        f.upsert(PairedClient::new("mac".into(), "Mac".into(), ClientKind::Full, ed_key(2), 6).unwrap());
        assert_eq!(f.clients.iter().map(|c| c.peer_id.as_str()).collect::<Vec<_>>(), ["mac", "pixel"]);
        assert_eq!(f.get("pixel").unwrap().public_key, ed_key(1)); // comment stripped
        assert_eq!(f.get("pixel").unwrap().fingerprint, pairing::fingerprint(&ed_key(1)).unwrap());
        // re-pair replaces
        f.upsert(PairedClient::new("pixel".into(), "Pixel 9 Pro".into(), ClientKind::Client, ed_key(3), 7).unwrap());
        assert_eq!(f.clients.len(), 2);
        assert_eq!(f.get("pixel").unwrap().label, "Pixel 9 Pro");
        assert!(f.mark_removal_pending("pixel"));
        assert!(!f.mark_removal_pending("nope"));
        let t = f.to_string().unwrap();
        assert!(t.contains("[[client]]") && t.contains("removal_pending = true") && t.contains("kind = \"client\""), "{t}");
        assert_eq!(ClientsFile::parse(&t).unwrap(), f);
        assert!(f.remove("pixel"));
        assert!(!f.remove("pixel"));
        assert_eq!(ClientsFile::parse("").unwrap(), ClientsFile::default());
        // bad ids / keys refused
        assert!(PairedClient::new("Bad".into(), "x".into(), ClientKind::Client, ed_key(1), 0).is_err());
        assert!(PairedClient::new("ok".into(), "x".into(), ClientKind::Client, "nope".into(), 0).is_err());
        assert!(ClientsFile::parse("[[client]]\npeer_id = \"../x\"\nlabel = \"x\"\nkind = \"client\"\npublic_key = \"k\"\nfingerprint = \"f\"\npaired_at_ms = 0\n").is_err());
        assert!(ClientsFile::parse("garbage =").is_err());
    }

    #[test]
    fn load_missing_is_empty_and_save_is_readable() {
        let dir = std::env::temp_dir().join(format!("wooloo-clients-test-{}", std::process::id()));
        let p = dir.join("clients.toml");
        assert_eq!(ClientsFile::load(&p).unwrap(), ClientsFile::default());
        let mut f = ClientsFile::default();
        f.upsert(PairedClient::new("pixel".into(), "Pixel".into(), ClientKind::Client, ed_key(1), 1).unwrap());
        f.save(&p).unwrap();
        assert_eq!(ClientsFile::load(&p).unwrap(), f);
        std::fs::write(&p, "not toml [").unwrap();
        assert!(ClientsFile::load(&p).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn list_merges_records_with_authorized_keys() {
        let (k1, k2, k3) = (ed_key(1), ed_key(2), ed_key(3));
        let mut f = ClientsFile::default();
        f.upsert(PairedClient::new("pixel".into(), "Pixel".into(), ClientKind::Client, k1.clone(), 1).unwrap());
        f.upsert(PairedClient::new("mac".into(), "Mac".into(), ClientKind::Full, k2.clone(), 2).unwrap());
        // authorized_keys: pixel's key, mac under a DIFFERENT key, an unrecorded legacy peer (twice), a non-wooloo line
        let ak = format!("ssh-rsa AAAAx me\r\n{}\r\n{}\r\n{}\r\n{}\r\n", line("pixel", &k1), line("mac", &k3), line("old-pc", &k3), line("old-pc", &k3));
        let l = list_entries(&f, Some(&ak));
        assert_eq!(l.len(), 4, "{l:?}");
        assert_eq!((l[0].peer_id.as_str(), l[0].authorized, l[0].recorded), ("mac", Some(false), true));
        assert_eq!((l[1].peer_id.as_str(), l[1].authorized, l[1].kind), ("pixel", Some(true), Some(ClientKind::Client)));
        // mac's unknown key shows as its own unrecorded row (someone else holds the id)
        assert_eq!((l[2].peer_id.as_str(), l[2].recorded, l[2].authorized), ("mac", false, Some(true)));
        assert_eq!(l[2].fingerprint, pairing::fingerprint(&k3).unwrap());
        assert_eq!((l[3].peer_id.as_str(), l[3].label.as_str(), l[3].kind, l[3].paired_at_ms), ("old-pc", "old-pc", None, None));
        // missing file: every record unauthorized
        assert!(list_entries(&f, Some("")).iter().all(|e| e.authorized == Some(false)));
        // unreadable file: authorized unknown, never true or false; no unrecorded rows can be found
        let l = list_entries(&f, None);
        assert_eq!(l.len(), 2);
        assert!(l.iter().all(|e| e.authorized.is_none()));
    }
}
