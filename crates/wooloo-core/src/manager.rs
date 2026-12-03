//! Per-machine connection manager: one tokio task per machine, state machine with
//! reconnect backoff (1, 2, 4 .. 30 s). Machines never block each other.
use crate::api::{ApiClient, Workspace};
use crate::machines::Machine;
use crate::surface::{self, Decoder, Frame, OutCell, Surface};
use crate::transport::{for_machine, Channel, Transport};
use crate::{Error, Result};
use serde::Serialize;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use tokio::time::Instant;

pub const BACKOFF_MAX: u64 = 30;
/// Limit on the endpoint's welcome after connecting. Each connect itself is limited by `Transport::connect_timeout`.
pub const HANDSHAKE: Duration = crate::transport::DEFAULT_CONNECT_TIMEOUT;
pub const HEALTH_INTERVAL: Duration = Duration::from_secs(5);
pub const HEALTH_DEADLINE: Duration = Duration::from_secs(10);
pub const CELL_PX: (u32, u32) = (9, 18);

/// Backoff delay in seconds for the n-th consecutive failure (n starts at 0): 1, 2, 4 .. 30.
pub fn backoff_secs(failures: u32) -> u64 {
    (1u64 << failures.min(5)).min(BACKOFF_MAX)
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Connected,
    Connecting,
    Failed,
}

#[derive(Debug, Clone, Serialize)]
pub struct CursorOut {
    pub x: usize,
    pub y: usize,
    pub visible: bool,
    pub shape: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct PaneSurface {
    pub pane_id: String,
    pub x: usize,
    pub y: usize,
    pub cols: usize,
    pub rows: usize,
    pub focused: bool,
    pub cursor: CursorOut,
    pub rows_data: Vec<Vec<OutCell>>,
    pub dirty_rows: Vec<usize>,
}

/// Events emitted to the host (the Tauri glue maps these 1:1 onto app events).
#[derive(Debug, Clone)]
pub enum Event {
    Status {
        machine_id: String,
        state: State,
        reason: Option<String>,
        retry_in_secs: Option<u64>,
        /// Endpoints that were tried (failed state only; empty otherwise).
        tried: Vec<String>,
        /// What the user can do about it (e.g. `herdr`), if anything.
        hint: Option<String>,
    },
    Snapshot { machine_id: String, workspaces: Vec<Workspace> },
    Surface { machine_id: String, tab_id: String, panes: Vec<PaneSurface> },
}

#[derive(Debug)]
pub enum Command {
    Reconnect,
    OpenSpace(String),
    SelectTab(String),
    FocusPane(String),
    Key { pane_id: String, text: Option<String>, code: String, ctrl: bool, alt: bool, shift: bool },
    Paste { pane_id: String, text: String },
    Resize { cols: u32, rows: u32 },
    Scroll { pane_id: String, lines: i32 },
    Stop,
}

/// Handle to a running machine task. Sending never blocks.
#[derive(Clone)]
pub struct MachineHandle {
    pub machine_id: String,
    tx: UnboundedSender<Command>,
}

impl MachineHandle {
    pub fn send(&self, c: Command) {
        let _ = self.tx.send(c);
    }
}

/// Starts the task for one machine. Must be called inside a tokio runtime.
pub fn spawn_machine(m: Machine, events: UnboundedSender<Event>) -> MachineHandle {
    let (tx, rx) = unbounded_channel();
    let id = m.id.clone();
    tokio::spawn(run_machine(m, events, rx));
    MachineHandle { machine_id: id, tx }
}

fn status(events: &UnboundedSender<Event>, id: &str, state: State, reason: Option<String>, retry: Option<u64>) {
    let _ = events.send(Event::Status { machine_id: id.into(), state, reason, retry_in_secs: retry, tried: Vec::new(), hint: None });
}

/// A precise, user-facing description of why a machine is unreachable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub reason: String,
    pub tried: Vec<String>,
    pub hint: Option<String>,
}

fn is_no_server(e: &Error) -> bool {
    matches!(e, Error::Io(io) if matches!(io.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused))
}

/// Shown when the Herdr server's pipe refuses us (server started from an elevated window).
pub const ELEVATED_SERVER_MSG: &str = "The Herdr server was started by a different (elevated) user context. Stop it with: herdr server stop (in the window where you started it) and click Start Herdr";

/// True for Windows "Access is denied" (os error 5) or a PermissionDenied kind.
pub fn is_access_denied_io(io: &std::io::Error) -> bool {
    io.kind() == std::io::ErrorKind::PermissionDenied || io.raw_os_error() == Some(5)
}

fn is_access_denied(e: &Error) -> bool {
    matches!(e, Error::Io(io) if is_access_denied_io(io))
}

/// Builds the failure text. `tried` = endpoints attempted, `diag` = transport diagnostics (ssh stderr).
pub fn build_failure(local: bool, tried: &[String], err: &Error, diag: Option<&str>) -> Failure {
    let list = tried.join(", ");
    if local {
        if is_no_server(err) {
            return Failure {
                reason: format!("no Herdr server found: tried {list}; start it with: herdr"),
                tried: tried.to_vec(),
                hint: Some("herdr".into()),
            };
        }
        if is_access_denied(err) {
            return Failure { reason: ELEVATED_SERVER_MSG.into(), tried: tried.to_vec(), hint: Some("herdr server stop".into()) };
        }
        let at = tried.first().map(String::as_str).unwrap_or("the Herdr endpoint");
        return Failure {
            reason: format!("connected to {at} but handshake failed: {err}"),
            tried: tried.to_vec(),
            hint: None,
        };
    }
    let first = diag.and_then(|d| d.lines().map(str::trim).find(|l| !l.is_empty()));
    let reason = match first {
        Some(l) => format!("{l} ({list})"),
        None => format!("{err} ({list})"),
    };
    Failure { reason, tried: tried.to_vec(), hint: None }
}

/// Shown with a failure that is not retried on a timer (see [`retries_automatically`]).
pub const NO_AUTO_RETRY_HINT: &str = "Not retried automatically. Reload to try again (after pairing again, if the PC was reinstalled or its SSH keys changed).";

/// Whether a failed connection is retried on the backoff timer. A host-key mismatch (or a refused host
/// certificate) is not: the machine reached is not the paired peer, possibly an impostor, and re-approaching it
/// every 30 s forever is wrong. That failure stays on screen until the user reloads or stops the machine.
pub fn retries_automatically(e: &Error) -> bool {
    !matches!(e, Error::HostKeyMismatch { .. })
}

/// Consecutive-failure counter behind the retry delays (1, 2, 4, 8, 16, 30, 30 ... seconds).
#[derive(Debug, Default, Clone, Copy)]
pub struct Backoff {
    failures: u32,
}

impl Backoff {
    /// Delay for the failure that just happened; the next call is one step longer.
    pub fn next_wait(&mut self) -> u64 {
        let w = backoff_secs(self.failures);
        self.failures = self.failures.saturating_add(1);
        w
    }
    /// Manual reload or a good connection: start again at 1 s.
    pub fn reset(&mut self) {
        self.failures = 0;
    }
}

/// Transport for this attempt. A local machine with no explicit session (and no pipe override) looks up
/// its own running Herdr sessions each time; `Err(Failure)` means the choice is ambiguous.
async fn resolve_transport(m: &Machine) -> std::result::Result<Arc<dyn Transport>, Failure> {
    use crate::machines::MachineKind;
    let mut mm = m.clone();
    // Herdr's "default" session is the unnamed root, never `sessions\default`.
    if mm.kind == MachineKind::Local && mm.session.as_deref() == Some("default") {
        mm.session = None;
    }
    if mm.kind == MachineKind::Local && mm.session.is_none() && mm.pipe_path.as_deref().map_or(true, str::is_empty) {
        match crate::discover::discover().await {
            crate::discover::Decision::Use(s) => mm.session = s,
            crate::discover::Decision::Ambiguous(names) => {
                let (reason, hint) = crate::discover::ambiguous_reason(&names);
                return Err(Failure { reason, tried: Vec::new(), hint: Some(hint) });
            }
            crate::discover::Decision::Fallback => {}
        }
    }
    for_machine(&mm).map_err(|e| Failure { reason: e.to_string(), tried: Vec::new(), hint: None })
}

/// What a failed machine does while waiting to retry.
enum Wait {
    Retry,
    Reconnect,
    Stop,
}

/// Waits `secs` before the next attempt, or, with `None`, for the user (reload or stop) only.
async fn wait_to_retry(secs: Option<u64>, rx: &mut UnboundedReceiver<Command>, cfg: &mut ViewState) -> Wait {
    let sleep = async {
        match secs {
            Some(s) => tokio::time::sleep(Duration::from_secs(s)).await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(sleep);
    loop {
        tokio::select! {
            _ = &mut sleep => return Wait::Retry,
            c = rx.recv() => match c {
                None | Some(Command::Stop) => return Wait::Stop,
                Some(Command::Reconnect) => return Wait::Reconnect,
                Some(Command::Resize { cols, rows }) => { cfg.cols = cols; cfg.rows = rows; }
                Some(_) => {}
            }
        }
    }
}

type Resolved = std::result::Result<Arc<dyn Transport>, Failure>;

async fn run_machine(m: Machine, events: UnboundedSender<Event>, rx: UnboundedReceiver<Command>) {
    run_machine_with(m, events, rx, |m| Box::pin(async move { resolve_transport(&m).await })).await
}

/// The machine loop; `resolve` builds the transport for each attempt (tests pass a fake one).
async fn run_machine_with<R>(m: Machine, events: UnboundedSender<Event>, mut rx: UnboundedReceiver<Command>, mut resolve: R)
where
    R: FnMut(Machine) -> std::pin::Pin<Box<dyn std::future::Future<Output = Resolved> + Send>>,
{
    let mut backoff = Backoff::default();
    let mut cfg = ViewState { cols: 120, rows: 40 };
    loop {
        // Amber while trying: Connecting is sent before every attempt (first, timed retry, manual reload).
        status(&events, &m.id, State::Connecting, None, None);
        let transport = match resolve(m.clone()).await {
            Ok(t) => t,
            Err(f) => {
                let wait = backoff.next_wait();
                let _ = events.send(Event::Status {
                    machine_id: m.id.clone(),
                    state: State::Failed,
                    reason: Some(f.reason),
                    retry_in_secs: Some(wait),
                    tried: f.tried,
                    hint: f.hint,
                });
                match wait_to_retry(Some(wait), &mut rx, &mut cfg).await {
                    Wait::Stop => return,
                    Wait::Reconnect => backoff.reset(),
                    Wait::Retry => {}
                }
                continue;
            }
        };
        let mut connected = false;
        let res = session(&*transport, &m.id, &events, &mut rx, &mut cfg, &mut connected).await;
        match res {
            Ok(Exit::Stop) => return,
            Ok(Exit::Reconnect) => {
                backoff.reset();
                continue;
            }
            Err(e) => {
                if connected {
                    backoff.reset();
                }
                let f = build_failure(transport.is_local(), &transport.endpoints(), &e, transport.diagnostics().as_deref());
                // No timer for a security refusal: the failure stays until the user reloads or stops.
                let (wait, hint) = if retries_automatically(&e) {
                    (Some(backoff.next_wait()), f.hint)
                } else {
                    (None, Some(NO_AUTO_RETRY_HINT.to_string()))
                };
                let _ = events.send(Event::Status {
                    machine_id: m.id.clone(),
                    state: State::Failed,
                    reason: Some(f.reason),
                    retry_in_secs: wait,
                    tried: f.tried,
                    hint,
                });
                match wait_to_retry(wait, &mut rx, &mut cfg).await {
                    Wait::Stop => return,
                    Wait::Reconnect => backoff.reset(),
                    Wait::Retry => {}
                }
            }
        }
    }
}

struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);
impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

enum Exit {
    Stop,
    Reconnect,
}

struct ViewState {
    cols: u32,
    rows: u32,
}

async fn session(
    t: &dyn Transport,
    id: &str,
    events: &UnboundedSender<Event>,
    rx: &mut UnboundedReceiver<Command>,
    cfg: &mut ViewState,
    connected: &mut bool,
) -> Result<Exit> {
    // JSON API: a subscribed connection is event-only (the server closes it on any other request),
    // so events use one connection and snapshots/requests a second one. Subscribe first, then snapshot.
    let ev_stream = tokio::time::timeout(t.connect_timeout(), t.connect(Channel::Api))
        .await
        .map_err(|_| Error::Timeout("api events connect"))??;
    let mut api = ApiClient::new(ev_stream);
    api.subscribe().await.map_err(|e| Error::protocol(format!("events.subscribe: {e}")))?;
    let req_stream = tokio::time::timeout(t.connect_timeout(), t.connect(Channel::Api))
        .await
        .map_err(|_| Error::Timeout("api request connect"))??;
    let mut req = ApiClient::new(req_stream);
    let snap = req.snapshot().await.map_err(|e| Error::protocol(format!("session.snapshot: {e}")))?;
    let mut focused_tab = snap.focused_tab_id.clone().unwrap_or_default();
    // Once this client has explicitly picked a tab (OpenSpace/SelectTab), that pin sticks: an unrelated
    // snapshot refresh (any change anywhere the server is watching, not just this tab) must not silently
    // steal focused_tab back, or this client's own view would go stale while nothing it did caused it to.
    let mut tab_pinned = false;
    let _ = events.send(Event::Snapshot { machine_id: id.into(), workspaces: snap.workspaces.clone() });
    let mut workspaces = snap.workspaces;
    // Dedicated reader task owns the API connection; the select! below only awaits the channel.
    let (api_tx, mut api_rx) = tokio::sync::mpsc::channel::<Result<crate::api::Snapshot>>(8);
    let api_task = AbortOnDrop(tokio::spawn(async move {
        loop {
            if let Err(e) = api.next_event().await {
                let _ = api_tx.send(Err(e)).await;
                return;
            }
            let r = req.snapshot().await;
            let failed = r.is_err();
            if api_tx.send(r).await.is_err() || failed {
                return;
            }
        }
    }));

    // Binary client endpoint.
    let client = tokio::time::timeout(t.connect_timeout(), t.connect(Channel::Client))
        .await
        .map_err(|_| Error::Timeout("client connect"))??;
    let (crd_, mut cwr) = tokio::io::split(client);
    let (cw, ch) = CELL_PX;
    cwr.write_all(&surface::frame(&surface::hello(cw, ch, cfg.cols, cfg.rows))).await?;
    cwr.write_all(&surface::frame(&surface::focus(true))).await?;

    let mut crd = crd_;
    let mut dec = Decoder::new();
    let (fr_tx, mut fr_rx) = tokio::sync::mpsc::channel::<Result<Vec<Vec<u8>>>>(64);
    let _frame_task = AbortOnDrop(tokio::spawn(async move {
        let mut buf: Vec<u8> = Vec::new();
        let mut chunk = vec![0u8; 65536];
        loop {
            let r: Result<Vec<Vec<u8>>> = match crd.read(&mut chunk).await {
                Ok(0) => Err(Error::protocol("client endpoint closed")),
                Ok(n) => {
                    buf.extend_from_slice(&chunk[..n]);
                    surface::drain_frames(&mut buf)
                }
                Err(e) => Err(e.into()),
            };
            let stop = r.is_err();
            if fr_tx.send(r).await.is_err() || stop {
                return;
            }
        }
    }));
    let _keep = &api_task;
    let mut welcomed = false;
    let started = Instant::now();
    let mut last_rx = Instant::now();
    let mut ping = tokio::time::interval(HEALTH_INTERVAL);
    let mut ping_n = 0u64;

    loop {
        tokio::select! {
            frames = fr_rx.recv() => {
                let frames = frames.ok_or_else(|| Error::protocol("reader stopped"))??;
                last_rx = Instant::now();
                for f in frames {
                    match dec.apply(&f) {
                        Ok(Frame::Full) => {
                            emit_surface(events, id, &focused_tab, dec.surface.as_ref().unwrap(), None);
                        }
                        Ok(Frame::Patch { dirty_rows }) => {
                            emit_surface(events, id, &focused_tab, dec.surface.as_ref().unwrap(), Some(&dirty_rows));
                        }
                        Ok(Frame::Control { kind, .. }) => {
                            if kind == "endpoint.welcome.v1" && !welcomed {
                                welcomed = true;
                                *connected = true;
                                status(events, id, State::Connected, None, None);
                            }
                        }
                        Ok(_) => {}
                        // A frame we cannot apply desynchronises the grid: reconnect for a fresh full surface.
                        Err(e) => return Err(e),
                    }
                }
            }
            snap = api_rx.recv() => {
                // Any change event made the reader task re-fetch the snapshot.
                let snap = snap.ok_or_else(|| Error::protocol("api reader stopped"))??;
                if !tab_pinned {
                    if let Some(ft) = snap.focused_tab_id { focused_tab = ft; }
                }
                workspaces = snap.workspaces;
                let _ = events.send(Event::Snapshot { machine_id: id.into(), workspaces: workspaces.clone() });
            }
            _ = ping.tick() => {
                if !welcomed && started.elapsed() > HANDSHAKE { return Err(Error::Timeout("endpoint handshake")); }
                if last_rx.elapsed() > HEALTH_DEADLINE { return Err(Error::Timeout("health reply")); }
                ping_n += 1;
                write(&mut cwr, &surface::ping(&ping_n.to_string())).await?;
            }
            c = rx.recv() => {
                let Some(c) = c else { return Ok(Exit::Stop) };
                match c {
                    Command::Stop => return Ok(Exit::Stop),
                    Command::Reconnect => return Ok(Exit::Reconnect),
                    Command::Resize { cols, rows } => {
                        cfg.cols = cols; cfg.rows = rows;
                        write(&mut cwr, &surface::resize(cw, ch, cols, rows)).await?;
                    }
                    Command::OpenSpace(ws_id) => {
                        if let Some(w) = workspaces.iter().find(|w| w.id == ws_id) {
                            if let Some(t) = w.tabs.iter().find(|t| t.focused).or(w.tabs.first()) {
                                focused_tab = t.id.clone();
                                tab_pinned = true;
                            }
                        }
                        api_via_endpoint(&mut cwr, &dec, "workspace.focus", serde_json::json!({"workspace_id": ws_id})).await?;
                        resend_surface(events, id, &focused_tab, &dec);
                    }
                    Command::SelectTab(tab_id) => {
                        focused_tab = tab_id.clone();
                        tab_pinned = true;
                        api_via_endpoint(&mut cwr, &dec, "tab.focus", serde_json::json!({"tab_id": tab_id})).await?;
                        resend_surface(events, id, &focused_tab, &dec);
                    }
                    Command::FocusPane(pane_id) => {
                        api_via_endpoint(&mut cwr, &dec, "pane.focus", serde_json::json!({"pane_id": pane_id})).await?;
                    }
                    Command::Key { pane_id, text, code, ctrl, alt, shift } => {
                        let plain = !ctrl && !alt;
                        let msg = match text.as_deref() {
                            Some(t) if plain && !t.is_empty() && t.chars().count() >= 1 && code.chars().count() != 0
                                && surface::key_code(&code, shift).is_none() => Some(surface::input_text(&pane_id, t)),
                            _ => surface::input_key(&pane_id, &code, ctrl, alt, shift),
                        };
                        if let Some(m) = msg { write(&mut cwr, &m).await?; }
                    }
                    Command::Paste { pane_id, text } => write(&mut cwr, &surface::input_paste(&pane_id, &text)).await?,
                    Command::Scroll { pane_id, lines } => {
                        if lines != 0 {
                            let (col, row) = dec.surface.as_ref().and_then(|s| s.panes.iter().find(|p| p.id == pane_id))
                                .map(|p| (p.inner.x + p.inner.w / 2, p.inner.y + p.inner.h / 2)).unwrap_or((0, 0));
                            let m = surface::input_wheel(&pane_id, lines > 0, col as u32, row as u32, lines.unsigned_abs());
                            write(&mut cwr, &m).await?;
                        }
                    }
                }
            }
        }
    }
}

async fn write<W: AsyncWriteExt + Unpin>(w: &mut W, payload: &[u8]) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        w.write_all(&surface::frame(payload)).await?;
        w.flush().await
    })
    .await
    .map_err(|_| Error::Timeout("write"))??;
    Ok(())
}

async fn api_via_endpoint<W: AsyncWriteExt + Unpin>(
    w: &mut W,
    dec: &Decoder,
    method: &str,
    params: serde_json::Value,
) -> Result<()> {
    let Some(sf) = &dec.surface else { return Ok(()) };
    let rid = uuid::Uuid::new_v4().to_string();
    write(w, &surface::api_request(&sf.boot_id, &rid, method, params)).await
}

fn resend_surface(events: &UnboundedSender<Event>, id: &str, tab: &str, dec: &Decoder) {
    if let Some(sf) = &dec.surface {
        emit_surface(events, id, tab, sf, None);
    }
}

/// Splits the whole-screen grid into per-pane full grids. `dirty` limits the dirty-row list
/// (surface rows); `None` means everything is dirty.
pub fn pane_surfaces(sf: &Surface, dirty: Option<&[usize]>) -> Vec<PaneSurface> {
    sf.panes
        .iter()
        .filter(|p| p.inner.w > 0 && p.inner.h > 0 && p.inner.x + p.inner.w <= sf.width && p.inner.y + p.inner.h <= sf.height)
        .map(|p| {
            let r = p.inner;
            let rows_data: Vec<Vec<OutCell>> = (r.y..r.y + r.h)
                .map(|y| sf.row(y)[r.x..r.x + r.w].iter().map(surface::out_cell).collect())
                .collect();
            let dirty_rows = match dirty {
                None => (0..r.h).collect(),
                Some(d) => d.iter().filter(|&&y| y >= r.y && y < r.y + r.h).map(|y| y - r.y).collect(),
            };
            let cursor = sf.cursor.filter(|c| p.focused && c.x >= r.x && c.x < r.x + r.w && c.y >= r.y && c.y < r.y + r.h)
                .map(|c| CursorOut { x: c.x - r.x, y: c.y - r.y, visible: c.visible, shape: if c.shape == 0 { "block" } else { "other" } })
                .unwrap_or(CursorOut { x: 0, y: 0, visible: false, shape: "block" });
            PaneSurface { pane_id: p.id.clone(), x: r.x, y: r.y, cols: r.w, rows: r.h, focused: p.focused, cursor, rows_data, dirty_rows }
        })
        .collect()
}

fn emit_surface(events: &UnboundedSender<Event>, id: &str, tab: &str, sf: &Surface, dirty: Option<&[usize]>) {
    let panes = pane_surfaces(sf, dirty);
    if dirty.is_some() && panes.iter().all(|p| p.dirty_rows.is_empty()) && sf.cursor.is_none() {
        return;
    }
    let _ = events.send(Event::Surface { machine_id: id.into(), tab_id: tab.into(), panes });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_sequence() {
        let v: Vec<u64> = (0..8).map(backoff_secs).collect();
        assert_eq!(v, vec![1, 2, 4, 8, 16, 30, 30, 30]);
    }

    fn io(k: std::io::ErrorKind) -> Error {
        Error::Io(std::io::Error::new(k, "x"))
    }

    #[test]
    fn local_missing_server_lists_paths_and_hint() {
        let t = vec![r"\\.\pipe\C:\a\herdr.sock".to_string()];
        let f = build_failure(true, &t, &io(std::io::ErrorKind::NotFound), None);
        assert_eq!(f.reason, format!("no Herdr server found: tried {}; start it with: herdr", t[0]));
        assert_eq!(f.tried, t);
        assert_eq!(f.hint.as_deref(), Some("herdr"));
    }

    #[test]
    fn local_handshake_failure_names_endpoint() {
        let t = vec!["/p/herdr.sock".to_string()];
        let f = build_failure(true, &t, &Error::protocol("bad hello"), None);
        assert_eq!(f.reason, "connected to /p/herdr.sock but handshake failed: protocol: bad hello");
        assert_eq!(f.hint, None);
    }

    #[test]
    fn local_access_denied_maps_to_elevated_message() {
        let t = vec![r"\\.\pipe\C:\Users\risha\AppData\Roaming\herdr\herdr.sock".to_string()];
        let f = build_failure(true, &t, &Error::Io(std::io::Error::from_raw_os_error(5)), None);
        assert_eq!(f.reason, "The Herdr server was started by a different (elevated) user context. Stop it with: herdr server stop (in the window where you started it) and click Start Herdr");
        assert_eq!(f.hint.as_deref(), Some("herdr server stop"));
        let f = build_failure(true, &t, &io(std::io::ErrorKind::PermissionDenied), None);
        assert_eq!(f.reason, ELEVATED_SERVER_MSG);
        let f = build_failure(true, &t, &Error::protocol("bad hello"), None);
        assert!(f.reason.contains("handshake failed"));
    }

    #[test]
    fn ssh_uses_first_stderr_line() {
        let t = vec!["ssh me@mac".to_string()];
        let f = build_failure(false, &t, &Error::Timeout("api events connect"), Some("\nssh: connect to host mac port 22: Connection refused\nmore"));
        assert_eq!(f.reason, "ssh: connect to host mac port 22: Connection refused (ssh me@mac)");
        let g = build_failure(false, &t, &Error::Timeout("client connect"), None);
        assert_eq!(g.reason, "timeout: client connect (ssh me@mac)");
    }
    #[test]
    fn backoff_reload_resets() {
        let mut b = Backoff::default();
        let v: Vec<u64> = (0..7).map(|_| b.next_wait()).collect();
        assert_eq!(v, vec![1, 2, 4, 8, 16, 30, 30]);
        b.reset();
        assert_eq!(b.next_wait(), 1);
        assert_eq!(b.next_wait(), 2);
    }

    #[tokio::test]
    async fn wait_reload_returns_immediately_and_stop_stops() {
        let (tx, mut rx) = unbounded_channel();
        let mut cfg = ViewState { cols: 1, rows: 1 };
        tx.send(Command::Resize { cols: 5, rows: 6 }).unwrap();
        tx.send(Command::Reconnect).unwrap();
        // A 1-hour wait must end at once on Reconnect (and still apply the earlier Resize).
        assert!(matches!(wait_to_retry(Some(3600), &mut rx, &mut cfg).await, Wait::Reconnect));
        assert_eq!((cfg.cols, cfg.rows), (5, 6));
        tx.send(Command::Stop).unwrap();
        assert!(matches!(wait_to_retry(Some(3600), &mut rx, &mut cfg).await, Wait::Stop));
    }

    #[tokio::test(start_paused = true)]
    async fn wait_elapses_to_retry() {
        let (_tx, mut rx) = unbounded_channel::<Command>();
        let mut cfg = ViewState { cols: 1, rows: 1 };
        assert!(matches!(wait_to_retry(Some(4), &mut rx, &mut cfg).await, Wait::Retry));
    }

    #[tokio::test(start_paused = true)]
    async fn wait_without_timer_waits_for_the_user() {
        let (tx, mut rx) = unbounded_channel::<Command>();
        let mut cfg = ViewState { cols: 1, rows: 1 };
        // No timer: a day passes and it is still waiting.
        assert!(tokio::time::timeout(Duration::from_secs(86_400), wait_to_retry(None, &mut rx, &mut cfg)).await.is_err());
        tx.send(Command::Reconnect).unwrap();
        assert!(matches!(wait_to_retry(None, &mut rx, &mut cfg).await, Wait::Reconnect));
    }

    /// Fails every connect with the error from `err`, counting the attempts.
    struct FailingTransport {
        attempts: Arc<std::sync::atomic::AtomicUsize>,
        err: fn() -> Error,
    }

    #[async_trait::async_trait]
    impl Transport for FailingTransport {
        async fn connect(&self, _: Channel) -> Result<crate::transport::BoxStream> {
            self.attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err((self.err)())
        }
        fn endpoints(&self) -> Vec<String> {
            vec!["ssh me@pc:22 (wooloo-peer-pc)".into()]
        }
    }

    fn mismatch() -> Error {
        Error::HostKeyMismatch { peer: "wooloo-peer-pc at 100.64.0.1:22".into(), expected: "SHA256:pinned".into(), offered: "SHA256:other".into() }
    }

    fn refused() -> Error {
        Error::Io(std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "refused"))
    }

    /// Runs the real machine loop over a `FailingTransport` for `secs` of (paused, auto-advanced) time.
    /// Returns the attempt counter, the command sender, the events so far and the loop's task.
    async fn run_failing(
        err: fn() -> Error,
        secs: u64,
    ) -> (Arc<std::sync::atomic::AtomicUsize>, UnboundedSender<Command>, UnboundedReceiver<Event>, tokio::task::JoinHandle<()>) {
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (ev_tx, ev_rx) = unbounded_channel();
        let (cmd_tx, cmd_rx) = unbounded_channel();
        let m = Machine { id: "pc".into(), label: "PC".into(), kind: crate::machines::MachineKind::Ssh, ssh_target: Some("wooloo-peer-pc".into()), session: None, pipe_path: None };
        let a = attempts.clone();
        let task = tokio::spawn(run_machine_with(m, ev_tx, cmd_rx, move |_| {
            let t: Arc<dyn Transport> = Arc::new(FailingTransport { attempts: a.clone(), err });
            Box::pin(async move { Ok(t) })
        }));
        tokio::time::sleep(Duration::from_secs(secs)).await;
        (attempts, cmd_tx, ev_rx, task)
    }

    fn failed_statuses(ev: &mut UnboundedReceiver<Event>) -> Vec<(Option<String>, Option<u64>, Option<String>)> {
        let mut v = Vec::new();
        while let Ok(e) = ev.try_recv() {
            if let Event::Status { state: State::Failed, reason, retry_in_secs, hint, .. } = e {
                v.push((reason, retry_in_secs, hint));
            }
        }
        v
    }

    /// A connect that never answers; `timeout` overrides `connect_timeout` when set.
    struct StallingTransport {
        timeout: Option<Duration>,
    }

    #[async_trait::async_trait]
    impl Transport for StallingTransport {
        async fn connect(&self, _: Channel) -> Result<crate::transport::BoxStream> {
            std::future::pending().await
        }
        fn connect_timeout(&self) -> Duration {
            self.timeout.unwrap_or(crate::transport::DEFAULT_CONNECT_TIMEOUT)
        }
    }

    /// Runs the real machine loop over a `StallingTransport` and returns how long the first connect was given
    /// before the machine reported Failed, and the reason.
    async fn time_to_first_failure(timeout: Option<Duration>) -> (Duration, String) {
        let (ev_tx, mut ev_rx) = unbounded_channel();
        let (cmd_tx, cmd_rx) = unbounded_channel();
        let m = Machine { id: "m".into(), label: "M".into(), kind: crate::machines::MachineKind::Local, ssh_target: None, session: None, pipe_path: None };
        let start = Instant::now();
        let task = tokio::spawn(run_machine_with(m, ev_tx, cmd_rx, move |_| {
            let t: Arc<dyn Transport> = Arc::new(StallingTransport { timeout });
            Box::pin(async move { Ok(t) })
        }));
        let reason = loop {
            if let Event::Status { state: State::Failed, reason, .. } = ev_rx.recv().await.unwrap() {
                break reason.unwrap();
            }
        };
        let took = start.elapsed();
        cmd_tx.send(Command::Stop).unwrap();
        task.await.unwrap();
        (took, reason)
    }

    #[tokio::test(start_paused = true)]
    async fn connect_is_limited_by_the_transports_own_timeout() {
        // Every ordinary transport (pipe, unix socket, system ssh): 5 s, as before.
        let (took, reason) = time_to_first_failure(None).await;
        assert_eq!(took, Duration::from_secs(5));
        assert!(reason.contains("timeout: api events connect"), "{reason}");
        // A transport that asks for longer (the embedded SSH one) gets it, rather than being cut off at 5 s.
        let (took, reason) = time_to_first_failure(Some(Duration::from_secs(16))).await;
        assert_eq!(took, Duration::from_secs(16));
        assert!(reason.contains("timeout: api events connect"), "{reason}");
    }

    #[test]
    fn only_a_host_key_mismatch_skips_auto_retry() {
        assert!(!retries_automatically(&mismatch()));
        for e in [refused(), Error::Timeout("api events connect"), Error::Other("cannot reach".into()), Error::protocol("x")] {
            assert!(retries_automatically(&e), "{e}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn host_key_mismatch_is_not_retried() {
        let (attempts, cmd, mut ev, task) = run_failing(mismatch, 600).await;
        // Ten minutes and exactly one connection attempt: no timed retry towards a possible impostor.
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
        let failed = failed_statuses(&mut ev);
        assert_eq!(failed.len(), 1, "{failed:?}");
        let (reason, retry, hint) = &failed[0];
        assert!(reason.as_deref().unwrap().starts_with("SECURITY:"), "{reason:?}");
        assert_eq!(*retry, None);
        assert_eq!(hint.as_deref(), Some(NO_AUTO_RETRY_HINT));
        // A reload from the user does try again (once), then it waits again.
        cmd.send(Command::Reconnect).unwrap();
        tokio::time::sleep(Duration::from_secs(600)).await;
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
        cmd.send(Command::Stop).unwrap();
        task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn ordinary_failures_still_retry_with_backoff() {
        for err in [refused as fn() -> Error, || Error::Timeout("api events connect")] {
            let (attempts, cmd, mut ev, task) = run_failing(err, 600).await;
            // 1+2+4+8+16+30+30... s of waiting: well over 10 attempts in ten minutes.
            assert!(attempts.load(std::sync::atomic::Ordering::SeqCst) > 10);
            let failed = failed_statuses(&mut ev);
            assert_eq!(failed.iter().map(|f| f.1).take(7).collect::<Vec<_>>(), [1, 2, 4, 8, 16, 30, 30].map(Some));
            assert!(failed.iter().all(|f| f.2.is_none()), "{failed:?}");
            cmd.send(Command::Stop).unwrap();
            task.await.unwrap();
        }
    }
}
