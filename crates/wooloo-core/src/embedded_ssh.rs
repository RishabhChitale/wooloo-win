//! Embedded SSH transport (pure Rust, russh) to a paired peer, for platforms with no system `ssh` (Android).
//!
//! Everything comes from the [`PeerCredentials`] written at pairing time: address, user, the device key and the
//! PC's pinned host key. Nothing under `~/.ssh` is read. The trust rules (docs/android-sync.md §6):
//! - the pinned host key is the only trust anchor: the server must present exactly that key (compared as key
//!   material, not text). Any other key, or any certificate, aborts the handshake with
//!   [`Error::HostKeyMismatch`] before authentication, so the device key is never offered to an impostor;
//! - no trust-on-first-use, no fallback key list, no "accept and remember";
//! - the only remote command sent is the paired-peer request from [`crate::transport::peer_request`], which the
//!   PC's forced-command dispatcher allow-lists.
//!
//! One SSH connection per [`Transport::connect`] call (no connection sharing).
use crate::peer_store::PeerCredentials;
use crate::transport::{bridge_session, peer_request, BoxStream, Channel, Transport};
use crate::{Error, Result};
use async_trait::async_trait;
use russh::client::{self, AuthResult, Handle, Handler};
use russh::keys::{Algorithm, HashAlg, PrivateKey, PrivateKeyWithHashAlg, PublicKey, PublicKeyOrCertificate};
use russh::{ChannelMsg, ChannelReadHalf, ChannelWriteHalf};
use std::borrow::Cow;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, DuplexStream, ReadBuf, ReadHalf, WriteHalf};

/// TCP connect limit (as desktop's `ConnectTimeout=5`).
const TCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Limit on the whole setup: TCP + key exchange + host-key check + login + channel + exec.
pub(crate) const SETUP_TIMEOUT: Duration = Duration::from_secs(15);
/// What `connect_timeout` asks of the caller (the manager): the setup limit plus a moment, so this transport's own
/// timeouts always fire first and the user gets their specific text (e.g. "check Tailscale") and diagnostics.
const CALLER_TIMEOUT: Duration = Duration::from_secs(SETUP_TIMEOUT.as_secs() + 1);
/// Keepalives, as desktop's `ServerAliveInterval=10`, `ServerAliveCountMax=2`.
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);
const KEEPALIVE_MAX: usize = 2;
/// Buffer between the SSH channel and the stream handed to the caller.
const PIPE_BUF: usize = 64 * 1024;

/// Error type of the russh client handler; mapped to [`Error`] in `connect`.
#[derive(Debug)]
pub enum EmbeddedSshError {
    Russh(russh::Error),
    /// The server's host key is not the pinned one. Fingerprints are `SHA256:...`.
    HostKeyMismatch { expected: String, offered: String },
    /// The server presented a certificate. `offered` describes it (its key and signer fingerprints).
    HostCertificateRefused { offered: String },
}

impl From<russh::Error> for EmbeddedSshError {
    fn from(e: russh::Error) -> Self {
        EmbeddedSshError::Russh(e)
    }
}

/// russh client handler that accepts exactly one host key: the one pinned at pairing.
pub(crate) struct PinnedHostKey {
    pinned: PublicKey,
}

impl Handler for PinnedHostKey {
    type Error = EmbeddedSshError;

    /// Called once, after russh has verified the server's signature over the key exchange and before any
    /// authentication. `Ok(true)` only on exact equality of key material; every other path is an `Err`, which
    /// aborts the connection (never `Ok(false)`, which would surface as a generic "unknown key").
    async fn check_server_key(&mut self, offered: &PublicKeyOrCertificate) -> std::result::Result<bool, Self::Error> {
        let key = match offered {
            PublicKeyOrCertificate::PublicKey { key, .. } => key,
            // Pairing pinned a plain key. A certificate is never acceptable, whoever signed it and whatever key it
            // certifies (the client offers no certificate algorithms, so a compliant server never sends one).
            PublicKeyOrCertificate::Certificate(cert) => {
                return Err(EmbeddedSshError::HostCertificateRefused {
                    offered: format!(
                        "an SSH certificate (for key {}, signed by {})",
                        cert.public_key().fingerprint(HashAlg::Sha256),
                        cert.signature_key().fingerprint(HashAlg::Sha256)
                    ),
                });
            }
        };
        // Algorithm + public key bytes (`KeyData: Eq`); a comment in the pinned text plays no part.
        if key.key_data() == self.pinned.key_data() {
            Ok(true)
        } else {
            Err(EmbeddedSshError::HostKeyMismatch {
                expected: self.pinned.fingerprint(HashAlg::Sha256).to_string(),
                offered: key.fingerprint(HashAlg::Sha256).to_string(),
            })
        }
    }
}

/// Host-key algorithms the client offers: only the pinned key's, so the server must present *that* key (a PC with
/// several host keys can't pick one we never pinned). `ssh-rsa` parses as SHA-1 signatures, which modern OpenSSH
/// refuses, so an RSA pin offers the SHA-2 variants of the same key instead.
fn host_key_algorithms(pinned: &PublicKey) -> Vec<Algorithm> {
    match pinned.algorithm() {
        Algorithm::Rsa { .. } => vec![Algorithm::Rsa { hash: Some(HashAlg::Sha512) }, Algorithm::Rsa { hash: Some(HashAlg::Sha256) }],
        a => vec![a],
    }
}

/// Appends to a diagnostics tail, keeping roughly the last 2000 bytes once it passes 4000 (as `SshTransport`).
fn push_tail(tail: &Mutex<String>, s: &str) {
    let mut t = tail.lock().unwrap_or_else(|e| e.into_inner());
    t.push_str(s);
    if t.len() > 4000 {
        let mut cut = t.len() - 2000;
        while !t.is_char_boundary(cut) {
            cut += 1;
        }
        *t = t[cut..].to_string();
    }
}

pub struct EmbeddedSshTransport {
    /// `wooloo-peer-<id>`, for messages.
    alias: String,
    user: String,
    host: String,
    port: u16,
    pinned_host_key: PublicKey,
    identity: Arc<PrivateKey>,
    /// Already checked by `bridge_session`.
    session: String,
    /// The last connect error (cleared by a successful connect). Shown first by `diagnostics`.
    last_error: Arc<Mutex<Option<String>>>,
    /// Remote stderr (the PC dispatcher's refusal text) and exit statuses, as `SshTransport`'s stderr tail.
    stderr_tail: Arc<Mutex<String>>,
}

impl EmbeddedSshTransport {
    /// Checks and parses everything up front (sync, as `for_machine` is): the pinned host key, the identity and
    /// the session. `session` is the machine's; without one the pairing's session is used, else `default`.
    pub fn new(creds: PeerCredentials, session: Option<String>) -> Result<Self> {
        let PeerCredentials { alias, user, host, port, host_key, session: paired_session, identity_openssh, .. } = creds;
        let unusable = |what: &str, e: &dyn std::fmt::Display| {
            Error::Other(format!("paired record for {alias} has an unusable {what}: {e}; pair this device again"))
        };
        let pinned_host_key = PublicKey::from_openssh(host_key.trim()).map_err(|e| unusable("host key", &e))?;
        if matches!(pinned_host_key.algorithm(), Algorithm::Other(_)) {
            return Err(unusable("host key", &format!("unsupported key type {}", pinned_host_key.algorithm())));
        }
        let identity = PrivateKey::from_openssh(identity_openssh.as_bytes()).map_err(|e| unusable("device key", &e))?;
        drop(identity_openssh); // Zeroizing: the key text is wiped here
        if identity.is_encrypted() {
            return Err(unusable("device key", &"it is passphrase-protected"));
        }
        if matches!(identity.algorithm(), Algorithm::Other(_)) {
            return Err(unusable("device key", &format!("unsupported key type {}", identity.algorithm())));
        }
        let session = bridge_session(session.as_deref().or(paired_session.as_deref()))?;
        Ok(EmbeddedSshTransport {
            alias,
            user,
            host,
            port,
            pinned_host_key,
            identity: Arc::new(identity),
            session,
            last_error: Arc::new(Mutex::new(None)),
            stderr_tail: Arc::new(Mutex::new(String::new())),
        })
    }

    fn config(&self) -> client::Config {
        let mut cfg = client::Config {
            keepalive_interval: Some(KEEPALIVE_INTERVAL),
            keepalive_max: KEEPALIVE_MAX,
            nodelay: true,
            // An idle Client channel must not be dropped; keepalives detect a dead peer.
            inactivity_timeout: None,
            ..Default::default()
        };
        cfg.preferred.key = Cow::Owned(host_key_algorithms(&self.pinned_host_key));
        // `preferred.host_key_certificates` stays at its empty default: no certificate is ever acceptable.
        cfg
    }

    fn where_(&self) -> String {
        format!("{} at {}:{}", self.alias, self.host, self.port)
    }

    fn unreachable(&self, reason: &str) -> Error {
        Error::Other(format!(
            "cannot reach {} ({reason}). Check that Tailscale is connected on this device and that the PC is on and signed in to the same tailnet.",
            self.where_()
        ))
    }

    fn handler_error(&self, e: EmbeddedSshError) -> Error {
        match e {
            EmbeddedSshError::HostKeyMismatch { expected, offered } => Error::HostKeyMismatch { peer: self.where_(), expected, offered },
            // Same severity and variant: what was presented is not the pinned key.
            EmbeddedSshError::HostCertificateRefused { offered } => Error::HostKeyMismatch {
                peer: self.where_(),
                expected: self.pinned_host_key.fingerprint(HashAlg::Sha256).to_string(),
                offered,
            },
            EmbeddedSshError::Russh(e) => self.russh_error(e),
        }
    }

    fn russh_error(&self, e: russh::Error) -> Error {
        Error::Other(format!("ssh to {}: {e}", self.where_()))
    }

    /// TCP + handshake + login + exec; on success, a stream over the channel (see `pump_*`).
    /// `pub(crate)`: `meta::sync_ssh_with`'s Android path calls this directly for the `wooloo-peer sync`
    /// request, which isn't a [`Channel`] and so doesn't go through [`Transport::connect`].
    pub(crate) async fn open(&self, request: String) -> Result<BoxStream> {
        let tcp = match tokio::time::timeout(TCP_CONNECT_TIMEOUT, tokio::net::TcpStream::connect((self.host.as_str(), self.port))).await {
            Err(_) => return Err(self.unreachable("no answer within 5 s")),
            Ok(Err(e)) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
                return Err(Error::Other(format!(
                    "cannot reach {} (connection refused): the PC is up but its SSH server is not running or not listening on port {}.",
                    self.where_(),
                    self.port
                )));
            }
            Ok(Err(e)) => return Err(self.unreachable(&e.to_string())),
            Ok(Ok(s)) => s,
        };
        let _ = tcp.set_nodelay(true);
        // A second handle on the socket that shuts the connection down when dropped: held here until the stream
        // exists (so a cancelled or failed setup releases it), then by the stream (so dropping it does too).
        let local = |e: std::io::Error| Error::Other(format!("ssh to {}: {e}", self.where_()));
        let tcp = tcp.into_std().map_err(local)?;
        let close_on_drop = CloseOnDrop(tcp.try_clone().map_err(local)?);
        let tcp = tokio::net::TcpStream::from_std(tcp).map_err(local)?;
        let handler = PinnedHostKey { pinned: self.pinned_host_key.clone() };
        // The host key is checked inside this call; on any mismatch it returns Err and nothing below runs.
        let mut handle = client::connect_stream(Arc::new(self.config()), tcp, handler).await.map_err(|e| self.handler_error(e))?;
        let auth = handle
            .authenticate_publickey(self.user.clone(), PrivateKeyWithHashAlg::new(self.identity.clone(), None))
            .await
            .map_err(|e| self.russh_error(e))?;
        if let AuthResult::Failure { .. } = auth {
            return Err(Error::Other(format!(
                "{} refused this device's key for {} ({}). The pairing may have been removed on the PC; pair this device again.",
                self.host, self.user, self.alias
            )));
        }
        let chan = handle.channel_open_session().await.map_err(|e| self.russh_error(e))?;
        // No PTY, env or shell request: only the allow-listed exec.
        chan.exec(true, request).await.map_err(|e| self.russh_error(e))?;
        let (rd, wr) = chan.split();
        let (app, pump) = tokio::io::duplex(PIPE_BUF);
        let (pump_r, pump_w) = tokio::io::split(pump);
        tokio::spawn(pump_from_remote(rd, pump_w, self.stderr_tail.clone(), self.alias.clone()));
        tokio::spawn(pump_to_remote(wr, pump_r));
        Ok(Box::new(EmbeddedSshStream { _handle: handle, inner: app, _close: close_on_drop }))
    }
}

/// Shuts the TCP connection down (both directions) when dropped. russh runs the SSH session in a task of its
/// own that owns the socket; during the key exchange that task waits on nothing but the network (no keepalive or
/// inactivity timer runs then), and later it can sit behind a stalled channel window. So when `open` is cancelled
/// (our setup timeout or the caller's) or the stream is dropped, nothing else is guaranteed to stop it. Shutting
/// the socket makes its read fail: the task ends and the connection is released.
struct CloseOnDrop(std::net::TcpStream);

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        let _ = self.0.shutdown(std::net::Shutdown::Both);
    }
}

/// Channel -> caller. Data goes to the stream; stderr (ext 1), exit status and a refused exec go to the
/// diagnostics tail. Messages are handled in order, so stderr the PC sent before closing is recorded before the
/// caller sees EOF.
async fn pump_from_remote(mut rd: ChannelReadHalf, mut to_app: WriteHalf<DuplexStream>, stderr: Arc<Mutex<String>>, alias: String) {
    let mut app_open = true;
    while let Some(msg) = rd.wait().await {
        match msg {
            ChannelMsg::Data { data } => {
                if app_open && to_app.write_all(&data).await.is_err() {
                    // The caller dropped the stream; keep draining so the channel can close cleanly.
                    app_open = false;
                }
            }
            ChannelMsg::ExtendedData { data, ext: 1 } => push_tail(&stderr, &String::from_utf8_lossy(&data)),
            ChannelMsg::ExitStatus { exit_status } if exit_status != 0 => {
                push_tail(&stderr, &format!("\n{alias}: remote request exited with status {exit_status}\n"));
            }
            ChannelMsg::ExitSignal { signal_name, error_message, .. } => {
                push_tail(&stderr, &format!("\n{alias}: remote request killed by signal {signal_name:?} {error_message}\n"));
            }
            // Reply to `exec(want_reply = true)`: sshd refused to run the request.
            ChannelMsg::Failure => push_tail(&stderr, &format!("\n{alias}: the PC's SSH server refused the request\n")),
            ChannelMsg::Eof => {
                let _ = to_app.shutdown().await;
            }
            ChannelMsg::Close => break,
            _ => {}
        }
    }
    let _ = to_app.shutdown().await;
}

/// Caller -> channel. Ends when the caller shuts down or drops its stream; then sends EOF on the channel.
async fn pump_to_remote(wr: ChannelWriteHalf<client::Msg>, mut from_app: ReadHalf<DuplexStream>) {
    if wr.data(&mut from_app).await.is_ok() {
        let _ = wr.eof().await;
    }
}

/// The stream returned by `connect`. Dropping it tears down the connection, as `SshStream` kills its child: it
/// owns the russh `Handle` and, last, the socket's [`CloseOnDrop`], which ends the session even if a pump task is
/// stuck (e.g. the PC stopped granting channel window).
struct EmbeddedSshStream {
    _handle: Handle<PinnedHostKey>,
    inner: DuplexStream,
    _close: CloseOnDrop,
}

impl AsyncRead for EmbeddedSshStream {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for EmbeddedSshStream {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[async_trait]
impl Transport for EmbeddedSshTransport {
    async fn connect(&self, channel: Channel) -> Result<BoxStream> {
        let request = peer_request(channel, Some(&self.session))?;
        let result = match tokio::time::timeout(SETUP_TIMEOUT, self.open(request)).await {
            Ok(r) => r,
            Err(_) => Err(Error::Other(format!(
                "ssh to {}: no complete answer within {} s (key exchange, login or request)",
                self.where_(),
                SETUP_TIMEOUT.as_secs()
            ))),
        };
        let mut last = self.last_error.lock().unwrap_or_else(|e| e.into_inner());
        match &result {
            Ok(_) => *last = None,
            Err(e) => *last = Some(e.to_string()),
        }
        result
    }

    fn connect_timeout(&self) -> Duration {
        CALLER_TIMEOUT
    }

    fn diagnostics(&self) -> Option<String> {
        let last = self.last_error.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let tail = self.stderr_tail.lock().unwrap_or_else(|e| e.into_inner()).trim().to_string();
        let t = match (last, tail.is_empty()) {
            (Some(l), false) => format!("{l}\n{tail}"),
            (Some(l), true) => l,
            (None, _) => tail,
        };
        if t.is_empty() { None } else { Some(t) }
    }

    fn endpoints(&self) -> Vec<String> {
        vec![format!("ssh {}@{}:{} ({})", self.user, self.host, self.port, self.alias)]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use russh::keys::ssh_key::certificate::{Builder as CertBuilder, CertType};
    use russh::keys::ssh_key::LineEnding;
    use russh::server::{self, Session as SrvSession};
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::io::AsyncReadExt;

    fn rng() -> russh::keys::ssh_key::rand_core::UnwrapErr<getrandom::SysRng> {
        russh::keys::ssh_key::rand_core::UnwrapErr(getrandom::SysRng)
    }

    fn ed25519() -> PrivateKey {
        PrivateKey::random(&mut rng(), Algorithm::Ed25519).unwrap()
    }

    // ---- in-process russh server (the PC side) ----

    #[derive(Clone, Copy, PartialEq)]
    enum Mode {
        /// Answers the exec with `got:<request>\n`, then echoes `echo:<data>`; closes on EOF.
        Echo,
        /// Like the PC dispatcher refusing a request: stderr line, exit 64, EOF, close.
        Refuse,
        /// Rejects every login.
        RejectAuth,
    }

    #[derive(Clone)]
    struct Srv {
        mode: Mode,
        auth_seen: Arc<AtomicBool>,
    }

    impl server::Handler for Srv {
        type Error = russh::Error;
        async fn auth_publickey(&mut self, _: &str, _: server::VerifiedPublicKey<'_>) -> std::result::Result<server::Auth, Self::Error> {
            self.auth_seen.store(true, Ordering::SeqCst);
            Ok(match self.mode {
                Mode::RejectAuth => server::Auth::Reject { proceed_with_methods: None, partial_success: false },
                _ => server::Auth::Accept,
            })
        }
        async fn channel_open_session(
            &mut self,
            _c: russh::Channel<server::Msg>,
            reply: server::ChannelOpenHandle,
            _s: &mut SrvSession,
        ) -> std::result::Result<(), Self::Error> {
            reply.accept().await;
            Ok(())
        }
        async fn exec_request(&mut self, ch: russh::ChannelId, data: &[u8], s: &mut SrvSession) -> std::result::Result<(), Self::Error> {
            let _ = s.channel_success(ch);
            match self.mode {
                Mode::Refuse => {
                    s.extended_data(ch, 1, b"wooloo-peer-bridge: request not allowed\n".to_vec())?;
                    let _ = s.exit_status_request(ch, 64);
                    let _ = s.eof(ch);
                    let _ = s.close(ch);
                }
                _ => {
                    let mut out = b"got:".to_vec();
                    out.extend_from_slice(data);
                    out.push(b'\n');
                    s.data(ch, out)?;
                }
            }
            Ok(())
        }
        async fn data(&mut self, ch: russh::ChannelId, data: &[u8], s: &mut SrvSession) -> std::result::Result<(), Self::Error> {
            let mut out = b"echo:".to_vec();
            out.extend_from_slice(data);
            s.data(ch, out)?;
            Ok(())
        }
        async fn channel_eof(&mut self, ch: russh::ChannelId, s: &mut SrvSession) -> std::result::Result<(), Self::Error> {
            let _ = s.exit_status_request(ch, 0);
            let _ = s.eof(ch);
            let _ = s.close(ch);
            Ok(())
        }
    }

    fn server_config(host_keys: Vec<PrivateKey>) -> server::Config {
        let mut cfg = server::Config::default();
        cfg.keys = host_keys;
        cfg.auth_rejection_time = Duration::from_millis(10);
        cfg.auth_rejection_time_initial = Some(Duration::from_millis(0));
        cfg
    }

    /// Serves one connection on 127.0.0.1 with the given config; returns the port and a receiver that fires
    /// when the server's session has ended (connection gone).
    async fn serve_with(cfg: server::Config, mode: Mode, auth_seen: Arc<AtomicBool>) -> (u16, tokio::sync::oneshot::Receiver<()>) {
        let cfg = Arc::new(cfg);
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (sock, _) = l.accept().await.unwrap();
            if let Ok(rs) = server::run_stream(cfg, sock, Srv { mode, auth_seen }).await {
                let _ = rs.await;
            }
            let _ = done_tx.send(());
        });
        (port, done_rx)
    }

    /// Serves one connection on 127.0.0.1 with the given host keys; returns the port.
    async fn serve_once(host_keys: Vec<PrivateKey>, mode: Mode, auth_seen: Arc<AtomicBool>) -> u16 {
        serve_with(server_config(host_keys), mode, auth_seen).await.0
    }

    fn creds(port: u16, pinned: &PublicKey, device: &PrivateKey, session: Option<&str>) -> PeerCredentials {
        PeerCredentials {
            peer_id: "pc".into(),
            alias: "wooloo-peer-pc".into(),
            user: "me".into(),
            host: "127.0.0.1".into(),
            port,
            host_key: pinned.to_openssh().unwrap(),
            session: session.map(str::to_string),
            identity_openssh: zeroize::Zeroizing::new(device.to_openssh(LineEnding::LF).unwrap().to_string()),
        }
    }

    async fn read_exact_str(s: &mut BoxStream, n: usize) -> String {
        let mut buf = vec![0u8; n];
        tokio::time::timeout(Duration::from_secs(10), s.read_exact(&mut buf)).await.unwrap().unwrap();
        String::from_utf8(buf).unwrap()
    }

    // ---- host-key pin: unit level ----

    #[tokio::test]
    async fn pin_accepts_only_the_exact_key() {
        let real = ed25519();
        let other = ed25519();
        // the pinned text as pairing stores it ("type blob"), and with a comment: both mean the same key
        let text = real.public_key().to_openssh().unwrap();
        for pinned_text in [text.clone(), format!("{text} some-comment")] {
            let mut h = PinnedHostKey { pinned: PublicKey::from_openssh(&pinned_text).unwrap() };
            let same = PublicKeyOrCertificate::PublicKey { key: real.public_key().clone(), hash_alg: None };
            assert!(matches!(h.check_server_key(&same).await, Ok(true)));
            let diff = PublicKeyOrCertificate::PublicKey { key: other.public_key().clone(), hash_alg: None };
            match h.check_server_key(&diff).await {
                Err(EmbeddedSshError::HostKeyMismatch { expected, offered }) => {
                    assert_eq!(expected, real.public_key().fingerprint(HashAlg::Sha256).to_string());
                    assert_eq!(offered, other.public_key().fingerprint(HashAlg::Sha256).to_string());
                }
                r => panic!("expected HostKeyMismatch, got {r:?}"),
            }
        }
    }

    #[tokio::test]
    async fn certificate_is_refused_even_for_the_pinned_key() {
        let real = ed25519();
        let ca = ed25519();
        let mut h = PinnedHostKey { pinned: real.public_key().clone() };
        // A host certificate certifying the very key that was pinned, signed by some CA: still refused.
        let mut b = CertBuilder::new_with_random_nonce(&mut rng(), real.public_key().key_data().clone(), 0, u64::MAX).unwrap();
        b.cert_type(CertType::Host).unwrap();
        b.key_id("pc").unwrap();
        b.all_principals_valid().unwrap();
        let cert = b.sign(&ca).unwrap();
        match h.check_server_key(&PublicKeyOrCertificate::Certificate(cert)).await {
            Err(EmbeddedSshError::HostCertificateRefused { offered }) => {
                assert!(offered.contains("certificate"), "{offered}");
                assert!(offered.contains(&ca.public_key().fingerprint(HashAlg::Sha256).to_string()), "{offered}");
            }
            r => panic!("expected HostCertificateRefused, got {r:?}"),
        }
        // and maps to the security error, naming the pinned key
        let t = EmbeddedSshTransport::new(creds(22, real.public_key(), &ed25519(), None), None).unwrap();
        let e = t.handler_error(EmbeddedSshError::HostCertificateRefused { offered: "an SSH certificate (x)".into() });
        match e {
            Error::HostKeyMismatch { expected, .. } => assert_eq!(expected, real.public_key().fingerprint(HashAlg::Sha256).to_string()),
            e => panic!("{e:?}"),
        }
    }

    #[test]
    fn offers_only_the_pinned_algorithm() {
        assert_eq!(host_key_algorithms(ed25519().public_key()), vec![Algorithm::Ed25519]);
        let t = EmbeddedSshTransport::new(creds(22, ed25519().public_key(), &ed25519(), None), None).unwrap();
        let cfg = t.config();
        assert_eq!(cfg.preferred.key.as_ref(), &[Algorithm::Ed25519]);
        assert!(cfg.preferred.host_key_certificates.is_empty());
        assert_eq!((cfg.keepalive_interval, cfg.keepalive_max, cfg.nodelay, cfg.inactivity_timeout), (Some(KEEPALIVE_INTERVAL), 2, true, None));
        // Everything else stays russh's safe default. In particular the "none" key exchange must never be offered:
        // russh negotiates it without any host key and then never calls check_server_key, i.e. no pin at all.
        let d = russh::Preferred::DEFAULT;
        assert!(!cfg.preferred.kex.contains(&russh::kex::NONE));
        assert!(!cfg.preferred.cipher.contains(&russh::cipher::NONE));
        assert_eq!((&cfg.preferred.kex, &cfg.preferred.cipher, &cfg.preferred.mac), (&d.kex, &d.cipher, &d.mac));
    }

    #[test]
    fn rsa_pin_offers_only_its_sha2_variants() {
        // `ssh-rsa` text parses as SHA-1 signatures; the pin must still offer only RSA, with SHA-2 hashes.
        let rsa = PublicKey::from_openssh(RSA_PUB).unwrap();
        assert_eq!(
            host_key_algorithms(&rsa),
            vec![Algorithm::Rsa { hash: Some(HashAlg::Sha512) }, Algorithm::Rsa { hash: Some(HashAlg::Sha256) }]
        );
    }

    /// A throwaway RSA public key (no private half kept), for the algorithm-list test.
    const RSA_PUB: &str = "ssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAABAQCnGzB6t1n0Hhe9HCc37rwwMcuRnshyHvnNTBuT93yFJQcdl/uHX26WCZM00gbEXIRbNypZ189GR0Yx3fk3z7dY/qMgjPMvdCv19puqeSD+77baJZpW30OVHI4ZSm9oBdKMOd3p3jIqS9HRcQebqAKlSrmWRgAggZqXi9R6Q6jp1+oEb93HQddtbkK7s3NbBhLXaMauDJMCvB2Rmu4o5ALNaGHI8LlLhpQoGW+FRpmaeIQtX1z2I99UgLaT7fmfADWqfrDETRmou1n0ZeQUjD6hJcPQ9J0Tx5XTRVlbG+0JdurXztEf70uz3pXH6dnvEK1OTDWiTzSWxNYgQ/H3wjub";

    #[tokio::test]
    async fn e2e_server_offering_no_key_exchange_is_refused_before_auth() {
        // A server that offers only the "none" key exchange (no host key, nothing to pin against). The client
        // doesn't offer it, so there is no common algorithm and auth never happens.
        let pc = ed25519();
        let seen = Arc::new(AtomicBool::new(false));
        let mut cfg = server_config(vec![pc.clone()]);
        cfg.preferred.kex = Cow::Owned(vec![russh::kex::NONE]);
        let (port, _) = serve_with(cfg, Mode::Echo, seen.clone()).await;
        let t = EmbeddedSshTransport::new(creds(port, pc.public_key(), &ed25519(), None), None).unwrap();
        // Refused at negotiation. (Were "none" offered, the handshake would complete with no host-key check at
        // all; russh's own server then happens to break before auth, so `seen` alone would not catch it.)
        let e = t.connect(Channel::Api).await.err().expect("must be refused").to_string();
        assert!(e.contains("No common Kex algorithm"), "{e}");
        assert!(!seen.load(Ordering::SeqCst), "auth must not be attempted without a verified host key");
    }

    // ---- new(): early checks and session choice ----

    #[test]
    fn new_checks_and_session_fallback() {
        let pc = ed25519();
        let dev = ed25519();
        let c = |s: Option<&str>| creds(22, pc.public_key(), &dev, s);
        assert_eq!(EmbeddedSshTransport::new(c(Some("paired")), Some("mine".into())).unwrap().session, "mine");
        assert_eq!(EmbeddedSshTransport::new(c(Some("paired")), None).unwrap().session, "paired");
        assert_eq!(EmbeddedSshTransport::new(c(None), None).unwrap().session, "default");
        assert!(EmbeddedSshTransport::new(c(None), Some("a.b".into())).is_err());
        assert!(EmbeddedSshTransport::new(c(Some("x y")), None).is_err());
        let mut bad = c(None);
        bad.host_key = "ssh-ed25519 AAAA".into();
        assert!(EmbeddedSshTransport::new(bad, None).err().unwrap().to_string().contains("unusable host key"));
        let mut bad = c(None);
        bad.identity_openssh = zeroize::Zeroizing::new("not a key".into());
        assert!(EmbeddedSshTransport::new(bad, None).err().unwrap().to_string().contains("unusable device key"));
        let t = EmbeddedSshTransport::new(c(None), None).unwrap();
        assert_eq!(t.endpoints(), vec!["ssh me@127.0.0.1:22 (wooloo-peer-pc)".to_string()]);
        assert!(t.diagnostics().is_none());
    }

    // ---- end to end against a real in-process SSH server ----

    #[tokio::test]
    async fn e2e_matching_pin_connects_and_sends_the_allowlisted_request() {
        let pc = ed25519();
        let dev = ed25519();
        let seen = Arc::new(AtomicBool::new(false));
        let port = serve_once(vec![pc.clone()], Mode::Echo, seen.clone()).await;
        let t = EmbeddedSshTransport::new(creds(port, pc.public_key(), &dev, Some("default")), Some("wooloo".into())).unwrap();
        let mut s = t.connect(Channel::Api).await.expect("matching pin should connect");
        assert!(seen.load(Ordering::SeqCst), "server saw the login");
        // the exec string reached the server byte for byte
        let want = "got:wooloo-peer api wooloo\n";
        assert_eq!(read_exact_str(&mut s, want.len()).await, want);
        // writes go out through the pump and come back
        s.write_all(b"ping").await.unwrap();
        s.flush().await.unwrap();
        assert_eq!(read_exact_str(&mut s, 9).await, "echo:ping");
        // half-close: the server sees EOF, closes, and the stream ends
        s.shutdown().await.unwrap();
        let mut rest = Vec::new();
        tokio::time::timeout(Duration::from_secs(10), s.read_to_end(&mut rest)).await.unwrap().unwrap();
        assert!(rest.is_empty(), "{rest:?}");
        assert!(t.diagnostics().is_none(), "{:?}", t.diagnostics());
    }

    #[tokio::test]
    async fn e2e_impostor_key_is_refused_before_auth() {
        let pc = ed25519();
        let impostor = ed25519();
        let dev = ed25519();
        let seen = Arc::new(AtomicBool::new(false));
        let port = serve_once(vec![impostor.clone()], Mode::Echo, seen.clone()).await;
        let t = EmbeddedSshTransport::new(creds(port, pc.public_key(), &dev, None), None).unwrap();
        let err = t.connect(Channel::Client).await.err().expect("impostor must be refused");
        let fp_pc = pc.public_key().fingerprint(HashAlg::Sha256).to_string();
        let fp_imp = impostor.public_key().fingerprint(HashAlg::Sha256).to_string();
        match &err {
            Error::HostKeyMismatch { peer, expected, offered } => {
                assert_eq!(expected, &fp_pc);
                assert_eq!(offered, &fp_imp);
                assert_eq!(peer, &format!("wooloo-peer-pc at 127.0.0.1:{port}"));
            }
            e => panic!("expected HostKeyMismatch, got {e:?}"),
        }
        let msg = err.to_string();
        assert!(msg.starts_with("SECURITY:") && msg.contains(&fp_pc) && msg.contains(&fp_imp), "{msg}");
        // the device key was never offered: the server's auth callback never ran
        assert!(!seen.load(Ordering::SeqCst), "auth must not be attempted against an impostor");
        // and the warning is what diagnostics (hence the failure reason) shows first
        assert!(t.diagnostics().unwrap().lines().next().unwrap().starts_with("SECURITY:"));
    }

    #[tokio::test]
    async fn e2e_server_without_the_pinned_key_type_is_refused_before_auth() {
        // The client offers only ed25519 (the pinned type). A server with only some other key type can't
        // negotiate, so the handshake fails and auth never happens.
        let pc = ed25519();
        let other = PrivateKey::random(&mut rng(), Algorithm::Ecdsa { curve: russh::keys::EcdsaCurve::NistP256 }).unwrap();
        let seen = Arc::new(AtomicBool::new(false));
        let port = serve_once(vec![other], Mode::Echo, seen.clone()).await;
        let t = EmbeddedSshTransport::new(creds(port, pc.public_key(), &ed25519(), None), None).unwrap();
        assert!(t.connect(Channel::Api).await.is_err());
        assert!(!seen.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn e2e_server_with_several_host_keys_presents_the_pinned_one() {
        // A PC that also has an ecdsa host key: the client asks for ed25519 only, so it gets the pinned key.
        let pc = ed25519();
        let extra = PrivateKey::random(&mut rng(), Algorithm::Ecdsa { curve: russh::keys::EcdsaCurve::NistP256 }).unwrap();
        let seen = Arc::new(AtomicBool::new(false));
        let port = serve_once(vec![extra, pc.clone()], Mode::Echo, seen.clone()).await;
        let t = EmbeddedSshTransport::new(creds(port, pc.public_key(), &ed25519(), None), None).unwrap();
        let mut s = t.connect(Channel::Client).await.expect("should connect with the pinned ed25519 key");
        let want = "got:wooloo-peer client default\n";
        assert_eq!(read_exact_str(&mut s, want.len()).await, want);
    }

    #[tokio::test]
    async fn e2e_dispatcher_refusal_surfaces_in_diagnostics() {
        let pc = ed25519();
        let seen = Arc::new(AtomicBool::new(false));
        let port = serve_once(vec![pc.clone()], Mode::Refuse, seen.clone()).await;
        let t = EmbeddedSshTransport::new(creds(port, pc.public_key(), &ed25519(), None), None).unwrap();
        let mut s = t.connect(Channel::Api).await.expect("connects; the refusal comes after exec");
        // the caller sees EOF (no protocol bytes) ...
        let mut out = Vec::new();
        tokio::time::timeout(Duration::from_secs(10), s.read_to_end(&mut out)).await.unwrap().unwrap();
        assert!(out.is_empty(), "stderr must not enter the protocol stream: {out:?}");
        // ... and by then the PC's stderr is in diagnostics (recorded before the EOF was passed on)
        let d = t.diagnostics().expect("diagnostics after a refused request");
        assert!(d.lines().next().unwrap().contains("wooloo-peer-bridge: request not allowed"), "{d}");
    }

    #[tokio::test]
    async fn e2e_rejected_login_says_pair_again() {
        let pc = ed25519();
        let seen = Arc::new(AtomicBool::new(false));
        let port = serve_once(vec![pc.clone()], Mode::RejectAuth, seen.clone()).await;
        let t = EmbeddedSshTransport::new(creds(port, pc.public_key(), &ed25519(), None), None).unwrap();
        let e = t.connect(Channel::Api).await.err().unwrap().to_string();
        assert!(seen.load(Ordering::SeqCst));
        assert!(e.contains("refused this device's key for me") && e.contains("pair this device again"), "{e}");
        assert_eq!(t.diagnostics().as_deref(), Some(e.as_str()));
    }

    /// A server that sends its SSH version line and then stalls (never finishes the key exchange). Reports
    /// whether this side closed the TCP connection within `hold` of the last bytes it received.
    fn stalling_server(hold: Duration) -> (u16, std::sync::mpsc::Receiver<&'static str>) {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            s.write_all(b"SSH-2.0-stall\r\n").unwrap();
            s.set_read_timeout(Some(hold)).unwrap();
            let mut buf = [0u8; 4096];
            let r = loop {
                match s.read(&mut buf) {
                    Ok(0) => break "closed",
                    Ok(_) => continue,
                    Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => break "still open",
                    Err(_) => break "closed", // reset/aborted
                }
            };
            let _ = tx.send(r);
        });
        (port, rx)
    }

    #[tokio::test]
    async fn dropping_the_stream_ends_the_connection() {
        let pc = ed25519();
        let seen = Arc::new(AtomicBool::new(false));
        let (port, done) = serve_with(server_config(vec![pc.clone()]), Mode::Echo, seen).await;
        let t = EmbeddedSshTransport::new(creds(port, pc.public_key(), &ed25519(), None), None).unwrap();
        let mut s = t.connect(Channel::Api).await.unwrap();
        let want = "got:wooloo-peer api default\n";
        assert_eq!(read_exact_str(&mut s, want.len()).await, want);
        drop(s);
        tokio::time::timeout(Duration::from_secs(10), done).await.expect("server session should end").unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn setup_cancelled_by_the_caller_closes_the_connection() {
        // The manager wraps every connect in its own (5 s) timeout. Dropping connect() mid-handshake must not
        // leave russh's session task and the TCP connection behind (it would sit in the key exchange forever).
        let (port, closed) = stalling_server(Duration::from_secs(4));
        let t = EmbeddedSshTransport::new(creds(port, ed25519().public_key(), &ed25519(), None), None).unwrap();
        assert!(tokio::time::timeout(Duration::from_millis(500), t.connect(Channel::Api)).await.is_err());
        let r = tokio::task::spawn_blocking(move || closed.recv_timeout(Duration::from_secs(10))).await.unwrap().unwrap();
        assert_eq!(r, "closed");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stalled_setup_gets_the_full_setup_time_and_its_own_message() {
        // The caller (manager) limits each connect by `connect_timeout()`. For this transport that must outlast
        // SETUP_TIMEOUT, so a slow PC gets the whole 15 s and the user sees this transport's specific error (and
        // diagnostics), not the caller's generic "timeout: api events connect" after 5 s.
        assert!(CALLER_TIMEOUT > SETUP_TIMEOUT && SETUP_TIMEOUT > crate::transport::DEFAULT_CONNECT_TIMEOUT);
        let (port, _closed) = stalling_server(Duration::from_secs(60));
        let t = EmbeddedSshTransport::new(creds(port, ed25519().public_key(), &ed25519(), None), None).unwrap();
        let start = std::time::Instant::now();
        let r = tokio::time::timeout(t.connect_timeout(), t.connect(Channel::Api)).await;
        let took = start.elapsed();
        let e = r.expect("the transport's own timeout must fire before the caller's").err().unwrap().to_string();
        assert!(e.contains("no complete answer within 15 s"), "{e}");
        assert!(took >= SETUP_TIMEOUT && took < CALLER_TIMEOUT, "{took:?}");
        assert_eq!(t.diagnostics().as_deref(), Some(e.as_str()));
    }

    #[tokio::test]
    async fn closed_port_says_ssh_server_not_running() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        drop(l);
        let pc = ed25519();
        let t = EmbeddedSshTransport::new(creds(port, pc.public_key(), &ed25519(), None), None).unwrap();
        let e = t.connect(Channel::Api).await.err().unwrap().to_string();
        assert!(e.contains(&format!("cannot reach wooloo-peer-pc at 127.0.0.1:{port}")), "{e}");
    }
}
