# Android sync: EmbeddedSshTransport

Status: architecture note, pre-implementation. Target: a Tauri v2 Android build
of wooloo-win reusing `crates/wooloo-core` and `crates/wooloo-sync` as-is,
plus a new transport for the one piece Android can't do today.

## 1. Why a new transport

`crates/wooloo-core/src/transport.rs` dispatches on `MachineKind` via
`for_machine(&Machine)`, building an `Arc<dyn Transport>`:

- `MachineKind::Local` -> `UnixTransport` (cfg unix) or `PipeTransport` (cfg
  windows), connecting to the local Herdr socket/pipe.
- `MachineKind::Ssh` -> `SshTransport`, which builds an argv and spawns the
  system `ssh`/`ssh.exe` binary with piped stdio, using the paired alias's
  `~/.ssh/wooloo_peers/<id>.conf` (via `-F`) to reach the peer's forced-command
  dispatcher (`wooloo-peer api <session>` / `wooloo-peer client <session>`).

Android has no system `ssh` binary to shell out to, and no `~/.ssh` the way a
desktop OS does. `UnixTransport` would compile on Android (it counts as
`unix`) but has no local Herdr socket to connect to that matters for this use
case. So the Android build needs its own `MachineKind::Ssh` implementation:
an **embedded** SSH client, done in-process instead of by spawning a binary.

Everything above the transport layer — `surface.rs`'s frame decode/encode,
`src/terminal.ts`'s `PaneView` canvas rendering, the sync protocol itself —
is transport-agnostic and should work unmodified once bytes are flowing
through the new variant's `BoxStream`.

## 2. The `Transport` trait (unchanged)

```rust
#[async_trait]
pub trait Transport: Send + Sync {
    async fn connect(&self, channel: Channel) -> Result<BoxStream>;
    fn diagnostics(&self) -> Option<String> { None }
    fn endpoints(&self) -> Vec<String> { Vec::new() }
    fn is_local(&self) -> bool { false }
}
```

`BoxStream = Box<dyn AsyncStream>`, where `AsyncStream` is any
`AsyncRead + AsyncWrite + Send + Unpin`. A new variant only has to hand back a
tokio-compatible duplex byte stream — it does not need to touch `Channel`
(`Api`, newline-delimited JSON; `Client`, binary generation-1) or anything
above the trait.

## 3. `EmbeddedSshTransport`

New struct, cfg-gated to Android (or behind a Cargo feature, if testing on
desktop before the Android target is wired up end to end), implementing
`Transport`:

- Holds: the peer's tailnet host/port, the paired private key and pinned host
  key (see §6), and the session name.
- `connect(channel)`:
  1. Open a TCP connection to the peer over the tailnet, same 5s timeout
     `SshTransport`/`UnixTransport` already use.
  2. Run the SSH client handshake, verifying the server's host key against
     the pinned one from pairing (reject on mismatch — no "accept and
     remember" prompt on first use, since pairing already establishes trust).
  3. Authenticate with the paired private key.
  4. Open a session channel and `exec` the identical allow-listed command
     string the system-ssh path already sends for a paired alias:
     `wooloo-peer api <session>` or `wooloo-peer client <session>`. The
     forced-command dispatcher on the peer doesn't need to know or care which
     SSH implementation sent it.
  5. Wrap the channel as `AsyncRead + AsyncWrite` and box it as `BoxStream`.
- `diagnostics()` returns the last client error or channel stderr.
- `endpoints()` returns the ssh target (host:port).
- `is_local()` stays `false`.
- `for_machine` selects `EmbeddedSshTransport` for `MachineKind::Ssh` on
  Android instead of `SshTransport`. The command-string construction
  (`valid_alias` check, shell-quoting) should be factored out of
  `SshTransport::args` into a shared helper so both variants build and send
  the exact same request.
- Keepalive (`ServerAliveInterval`/`ServerAliveCountMax` on the system-ssh
  path) needs an equivalent set in the embedded client's session config.

## 4. Crate choice: russh, not ssh2-rs

| | russh | ssh2 (ssh2-rs) |
|---|---|---|
| Implementation | Pure-Rust SSH protocol, pick one crypto backend feature | Binds libssh2 (C) + OpenSSL via `libssh2-sys`, or `vendored-openssl` |
| Async | Native tokio async (`channel.exec(...)`, `.wait()`) | Blocking API; needs `spawn_blocking` + bridging on tokio |
| Android NDK risk | Low — no C ssh/TLS library, only the crypto backend crate | High — cross-compiling libssh2 + OpenSSL per NDK target is a known failure point (reported pkg-config/NDK-version breakage) |
| Client exec | First-class, documented (`client_exec_simple.rs`) | Supported (`channel.exec`) but blocking |
| `BoxStream` fit | Channel wraps directly as `AsyncRead + AsyncWrite` | Needs a blocking-to-async bridge |

**Decision: russh.** Matches the existing tokio runtime, avoids the NDK C
cross-compile risk entirely, and its channel type satisfies `BoxStream`
without an adapter layer.

### Crypto backend and build config (proven working, 2026-12-02)

russh 0.65.4 defaults to the `aws-lc-rs` backend. For this project, pin
`ring` instead — it's the smaller, better-known quantity for NDK
cross-compiles, and this was confirmed to build and link cleanly:

```toml
russh = { version = "0.65.4", default-features = false, features = ["ring", "flate2", "rsa"] }
```

`.cargo/config.toml`:

```toml
[target.aarch64-linux-android]
linker = "<NDK>/toolchains/llvm/prebuilt/windows-x86_64/bin/aarch64-linux-android34-clang.cmd"
ar = "<NDK>/toolchains/llvm/prebuilt/windows-x86_64/bin/llvm-ar.exe"
```

(`<NDK>` = `$ANDROID_NDK_HOME`, e.g.
`...\Android\sdk\ndk\26.3.11579264`.)

`ring` compiles C internally, and its build script (via the `cc` crate) also
needs these set in the environment, not just in `config.toml`:

```
CC_aarch64_linux_android = <same clang.cmd path as above>
AR_aarch64_linux_android = <same llvm-ar.exe path as above>
```

Verified: `cargo build --target aarch64-linux-android` succeeds in ~37s with
NDK 26.3.11579264 / API level 34, producing a working ELF that links against
russh's real client path (not just a compile-only stub). Not yet verified:
whether `CC_`/`AR_` env vars are redundant once the linker is set in
`config.toml` — keep both set in CI until that's confirmed, it's cheap
insurance.

## 5. What this does NOT change

- `surface.rs` (frame reader/writer, surface decoder, input encoder) — no
  changes. It only needs an `AsyncRead + AsyncWrite` stream, which is what
  `BoxStream` already is.
- `src/terminal.ts` (`PaneView`) — no changes. It consumes whatever bytes the
  Rust side delivers to the frontend, same as on desktop.
- The sync protocol (`docs/sync-protocol.md`) — no changes. It's a separate
  concern running over the same kind of SSH session; `EmbeddedSshTransport`
  just gives Android a way to open that session at all.

## 6. Open item: pairing storage on Android

Pairing currently writes SSH config and keys to `~/.ssh/wooloo_peers/<id>.conf`
(read via `-F` by the system-ssh path). That path, and the assumption of a
POSIX-style `~/.ssh` the OS and SSH tooling both understand, doesn't hold on
Android.

Android needs its own app-private store. **Decided (2026-12-02):** a flat
file under the app's private data dir, specifically
`app.path().app_data_dir()/no_backup/wooloo/` — not Keystore or
`EncryptedSharedPreferences`. This matches desktop's own security posture
(OS file permissions only, no extra encryption layer) and avoids the JNI /
cross-compile risk a Keystore-backed Tauri plugin would add, for marginal
gain over what desktop already does. `no_backup/` specifically (not just
`app_data_dir()` directly) because Android's platform guarantees that
directory is excluded from both cloud backup and device-to-device transfer
unconditionally — a free second layer on top of the manifest fix below.

Layout:
- `device_ed25519` / `device_ed25519.pub` — a single device key shared by
  every peer (mirrors desktop, which also has one device key, not one per
  peer), OpenSSH text format, generated with russh's re-exported `ssh-key`
  crate (no `ssh-keygen` binary exists on Android).
- `peers/<id>.json` — one file per paired peer, replacing desktop's
  `<id>.conf` + `<id>.known_hosts`. Holds alias, target (user/host/port),
  the pinned host key, session, label. The private key is referenced by
  filename (`"identity": "device_ed25519"`), not inlined, so the per-peer
  JSON itself holds no secret.

New `crates/wooloo-core/src/peer_store.rs`: a `CredentialStore` trait
(`get`/`put`/`remove`/`list`/`ensure_device_key`) with a `JsonFileStore`
implementation, registered process-wide via `OnceLock` at Tauri setup.
`EmbeddedSshTransport` takes `PeerCredentials` through its constructor and
never touches a path directly, per the rule above. `transport::for_machine`
branches on `cfg(target_os = "android")` to build `PeerCredentials` via
`peer_store::peer_credentials(&target)` instead of going through
`SshTransport`; desktop is unchanged and keeps reading `~/.ssh/wooloo_peers`
via system ssh.

### Backup exclusion (required, three layers — do all three)

The manifest (`src-tauri/gen/android/app/src/main/AndroidManifest.xml`) sets
no `allowBackup` today, which defaults to `true`. `allowBackup="false"`
alone is **not sufficient** on API 31+ (we target 37): per Android's own
docs it blocks cloud backup but not device-to-device transfer, which needs
a separate `dataExtractionRules` XML. Required:
1. `android:allowBackup="false"` on `<application>` — covers cloud backup
   and adb backup, all API levels.
2. `android:dataExtractionRules="@xml/data_extraction_rules"` pointing at a
   new `res/xml/data_extraction_rules.xml` that excludes every domain
   (`root`, `file`, `database`, `sharedpref`, `external`) from both
   `<cloud-backup>` and `<device-transfer>` — covers D2D transfer on API 31+.
3. The `no_backup/` storage location itself (above) — platform-level
   guarantee regardless of manifest state, a safety net if (1) or (2) is
   ever lost (e.g. a future `tauri android init` re-run overwriting the
   manifest without the hand-edit).

**Correction (2026-12-02, caught by pawn-8):** `src-tauri/gen/` is
gitignored (`.gitignore` line 4), so despite an earlier version of this doc
claiming otherwise, the manifest edit and `data_extraction_rules.xml` are
**not tracked by git** — commit `a9d1b9c` only touched `.cargo/config.toml`,
which lives outside `gen/`. A fresh clone or a deleted-and-regenerated
`gen/android` builds an APK *without* layers 1 and 2 (layer 3, `no_backup/`,
still protects the keys regardless). This needs a decision: either
un-ignore the specific manifest/XML files (`!` rules in `.gitignore`), track
`gen/android` more broadly (minus `build/`/`.gradle/`/`jniLibs/`), or accept
the risk and document that a re-init requires re-applying the hand-edit
(add a comment in the manifest either way, noting it must survive a
future `tauri android init`).

## 7. Phone-side pairing protocol (decided 2026-12-02)

The phone has no `sshd` and no host key of its own, so it cannot produce a
normal `PairCode` (which requires a `hostKey` from a local sshd for the
other side to pin). **Decision: build a proper client-only `PairCode`
variant** — the phone presents a real pairing code like the existing
Mac↔PC flow, not a manual-paste stopgap. This is more than a storage change:
it touches the pairing protocol/`PairCode` format itself, likely on both the
Android app and whatever validates/consumes `PairCode` on the PC side.
**Before implementation starts:** scope exactly what the new variant needs
(no `hostKey`/`target` fields, phone just presents its pubkey) and confirm
whether `PairCode`'s format is shared/versioned with the Mac fork — if so,
that side needs to understand the new variant too, not just wooloo-win.

**Status: done** (commits `9436053`, `03492fd`, `a5f3e9e`) — `ClientPairCode`
(`wooloo-pair-client-v1:` prefix), `decode_any`/`AnyPairCode`, the server-half
and client-half collision guards (`conflict`/`host_conflict` in `Review`,
rendered as confirmation-gated warning banners in `pair.ts`), and the
desktop-side revoke/list UI (`list_paired_clients`/`remove_paired_client`/
`forget_paired_client`) are all implemented, tested (including a real
headless-Chrome check that the warning banners actually block Accept, not
just render), and pushed. No Mac code change needed for phone↔PC; a
doc-only note for `wooloo-mac-ui/docs/peer-pairing.md` is still outstanding
(not done by this work, flagged for separate review since it's a different
repo).

**Known limitation (not a bug, document and move on):** the revoke list's
`recorded:false` entries (pairings made before this feature existed) are
built entirely by reading `authorized_keys`. When that file isn't readable
(e.g. an admin account running wooloo non-elevated, where the file is
`administrators_authorized_keys`), those entries simply can't be listed —
there's no fallback source for them. Revoking a pre-existing pairing from
the UI only works when `authorized_keys` is readable (a non-admin user, or
wooloo run elevated). Accepted for v1; this is a visible, documented gap
rather than something silently wrong, and doesn't need a backend addendum
right now.

## 8. Status (updated 2026-12-03) and what's actually left

**Done and verified end to end, including against a real paired PC:**
- Space-metadata sync over the embedded transport. `meta.rs`'s
  `sync_ssh_with` is now split by `cfg(target_os = "android")`: desktop/Mac
  keep the system-`ssh` subprocess path; Android opens the allow-listed
  `wooloo-peer sync` request over the same `EmbeddedSshTransport` the
  terminal connection already uses (built from the paired credential
  store), bridging its async stream to the existing blocking
  `sync_over_with` via `Handle::block_on` (safe: always run inside
  `spawn_blocking`). No longer a v1 gap.
- Safe-area / responsive UI pass (as already noted below, §9 item 7).
- The chat-UI product-shape revision (§10): built (`src/chat.ts`), not just
  designed. The viewport-resize bug it exposed (`#panes` collapsing to 0 in
  chat mode made `reportViewport()` report a bogus 2x2 and resize the real
  remote PTY down to it) is also fixed.
- **Elevated-path authorized_keys duplicate-key bug** (found 2026-12-02,
  fixed 2026-12-03): `elevated_commands` now takes the peer id and removes
  any existing line for that peer (same regex as `elevated_remove_commands`)
  before the idempotent-append check, so a re-pair with a new key replaces
  the old line instead of leaving both authorized.
- **Revoke could target the wrong authorized_keys file if admin status
  changed since pairing** (found 2026-12-02, fixed 2026-12-03):
  `remove_paired_client` now checks both possible files (reading each,
  read-only) and acts on whichever actually has the peer's line, falling
  back to the admin-status-implied file when neither does.
- **Admin-account review friction** (found 2026-12-02, fixed 2026-12-03):
  an "unavailable" (couldn't check) issue in the pairing review no longer
  has an acknowledgement checkbox and no longer gates Accept — only a real
  "conflict" does. `pair.ts`'s `gate()` and `issuesHtml()` updated
  accordingly; `pair.test.ts` updated to match.
- **`#notes` ignored its `hidden` attribute on desktop** (found 2026-12-02,
  fixed 2026-12-03): `#notes[hidden]{display:none}` is now a plain global
  rule (the phone-portrait-only duplicate of it was removed as redundant).
  The notes column now actually hides when the Notes toggle says it should,
  on desktop too.
- **Drag-to-reorder didn't work on touch** (found 2026-12-02, fixed
  2026-12-03): HTML5 drag-and-drop has no touch support at all. Added a
  parallel long-press-then-drag fallback via Pointer Events in
  `wireSpaceRow` (main.ts), engaged only for `pointerType === "touch"` so
  desktop's existing HTML5 DnD is untouched; a long-press (350 ms, &lt;10px
  of movement) starts the drag and acquires pointer capture, so an ordinary
  scroll gesture is never hijacked.
- **Attachments (camera/photo/file) now actually reach the peer, and
  scrollback works through the same path** (found 2026-12-02/03, fixed
  2026-12-03, corrected twice along the way — see below for the dead ends).
  The final shape: `resources/herdr_compat.py`'s `wooloo.drop` (writes under
  `~/.wooloo-drops`, 25 MB cap, day-old files pruned on every upload) and
  `herdr_client.py`'s live terminal mirror are real, working code — but
  `peer-dispatch.ps1` only routes to them when the paired session is
  literally `"herdr-app"`; any other session name falls through to the
  standalone `herdr.exe` server, which has no file-transfer method at all.
  `crates/wooloo-core/src/discover.rs`'s `detect_pairing_session()` now
  probes for a locally running herdr-core (`hc server status`) and prefers
  `"herdr-app"` automatically whenever it's live — a strict superset of a
  standalone session (same real terminal control, plus attachments) — so
  every *future* pairing gets it with no manual config-editing, the way the
  Mac's own PC-peer entry previously had to be hand-edited to get. The
  phone was re-paired under this fix and both attachments (`send_attachment`
  → `wooloo.drop`, confirmed by reading the file it wrote back) and scroll
  (confirmed via the adapter's own log showing the wheel frame received)
  were verified live against the real PC, not just unit-tested.
  Along the way: `herdr_client.py`'s `handle_input` had no case at all for
  wheel/scroll input (`kind == 2`, surface.rs's `input_wheel`) — silently
  dropped — and `vt_mini.py`'s screen emulator kept no scrollback buffer
  whatsoever, only the live viewport. Both fixed: `vt_mini.Screen` now keeps
  up to 5000 lines of history (only for a full-height primary-screen scroll,
  not alt-screen/TUI apps, matching real terminal scrollback conventions),
  and `herdr_client.py` tracks a per-pane scroll offset that `pane_cells`
  renders from, reset to the live view on any keypress (standard terminal
  UX). This was needed either way, independent of the session-routing fix,
  since switching *any* peer to `"herdr-app"` would otherwise have silently
  broken scrolling that worked fine against a standalone `herdr.exe` peer.
  This PC's own `machines.toml` entry for the Mac peer was deliberately
  left at `session = "wooloo"` rather than switched too: whether the Mac
  runs an equivalent herdr-core/hc daemon under the same convention
  couldn't be confirmed from this side, and guessing wrong would have
  risked breaking a currently-working connection. Same goes for the `hc.exe`
  path probe itself (`%USERPROFILE%\AppData\Local\Programs\herdr-core\hc.exe`):
  it's Windows-specific and simply returns false (safely, not incorrectly)
  on a Mac with a different install layout, so the Mac's own future
  pairings don't get this automatic upgrade until someone confirms its
  install path and extends the probe.
  **Dead ends worth remembering, so they aren't re-walked:** first assumed
  `wooloo.drop` was reachable over the *existing* Channel::Api connection
  as-is (wrong — real `herdr.exe`'s method list has no such method, found by
  testing live against the real PC, not by reading source, since `herdr.exe`
  itself is closed binary); then assumed the fix needed a whole new
  transport (a different binary/connection) matching `terminal.put` over
  `hc`'s own protocol (also wrong in the opposite direction — `hc put` is
  a plain local subprocess call, no new wire protocol to build at all); the
  actual gate was a one-line session-name string comparison in
  `peer-dispatch.ps1`, already satisfied by this PC's herdr-core install.
  A live test also turned up a confusing but ultimately unrelated
  red herring: immediately after re-pairing, the phone showed the machine
  "offline" and a `scroll` call silently never reached the peer, while
  stale frames kept arriving — caused by 3 leftover SSH sessions from a
  prior pairing attempt still alive and writing to the same shared
  `client.log`. A clean restart of the phone app (closing its SSH
  connections client-side; killing the server-side `sshd-session.exe`
  processes directly needs elevation this account doesn't have) resolved
  it immediately and every subsequent test passed. Opening three SSH
  sessions per paired machine (one per `Channel`/dispatch verb) turned out
  to be the normal shape, not a leak; the dead end was mistaking "offline" +
  stale frames for a code bug instead of leftover processes from testing.
- **`~/.wooloo-drops` cleanup**: no longer theoretical — `herdr_compat.py`'s
  `drop()` genuinely prunes files older than a day on every upload, and
  this is now the real, reachable path (see above), not a fallback-only one.
- **Elevated-script ACL over-grant on a non-admin user's own file** (found
  2026-12-02, not yet fixed): both the add script and the revoke script
  always run `icacls /inheritance:r /grant SYSTEM /grant Administrators`
  after writing. Correct for `administrators_authorized_keys`; if either
  ever ran on a regular user's own `~/.ssh/authorized_keys` (only reachable
  via an unusual `PermissionDenied`-on-your-own-file path), it would strip
  that user's own access to their own file. Narrow edge case, not urgent.

## 9. Sequencing

1. Android target scaffold (`tauri android init`) — existing desktop UI
   running in an Android webview, no new transport wired in yet. **Done.**
2. 16KB page-size ELF alignment fix. **Done** (commit `a9d1b9c`).
3. Pairing storage for Android (§6) + backup exclusion (§6). **Done**
   (commit `9436053`).
4. `EmbeddedSshTransport` implementation, wired into `for_machine`. Still
   stubbed (returns a clear not-yet-implemented error on Android) as of
   commit `9436053` — next transport-layer work after pairing.
5. Phone-initiated pairing protocol (§7). **Done** (commits `9436053`,
   `03492fd`, `a5f3e9e`).
6. Live-terminal end-to-end test over Tailscale, phone to PC. Blocked on 4.
7. Safe-area / responsive UI pass (§8). **Done** (commit `cd8c6c6`) —
   confirmed on the real Pixel 9 Pro XL: content clears the status bar and
   camera cutout, and the terminal view uses the full screen width instead
   of being squeezed to 0px. The one open risk from that pass (whether the
   real device's WebView reports non-zero `env(safe-area-inset-*)` at all)
   is closed.

**Milestone (2026-12-02): items 1, 2, 3, 5 and 7 are all done and
confirmed on real hardware.** The pairing system (storage, client-only
codes, collision guards, revoke UI) and the safe-area/layout pass are both
complete end to end. The only remaining item before the phone can actually
reach a live Herdr terminal is item 4, `EmbeddedSshTransport` — still a
stub. That's the next piece of work.

## 10. Product-shape revision (2026-12-02): chat UI, not a ported terminal

User decision, received after §9's milestone and after `EmbeddedSshTransport`
step 1 (transport-layer scoping) was already underway:

1. **No agent ever runs on the phone.** PC and Mac remain the only places
   agents run; the phone is a side-hand convenience extension, not a dev
   environment.
2. **The phone UI is a messaging app, not a terminal emulator.** Type
   messages to the commander pane, chat-bubble style, with camera/photo
   library/file picker reachable from the compose bar — not the desktop's
   full cell-grid terminal view.
3. **One pane visible at a time**, commander or second-commander, switched
   by a toggle icon. Not the full Pawn-bench/multi-pane grid.
4. **Herdr's own design language**, not a generic chat-app look — matching
   how Mac wooloo already presents itself.
5. **RAM near-nothing.** Lightweight companion, not a heavy client.

**Revised again (2026-12-03): terminal-first, chat secondary.** Point 2
above is superseded after a round of explicit UI/functionality questions
with the user, once attachments and scrollback (§8) made the full terminal
genuinely usable on a phone. The phone's primary surfaces are now full
terminal control (`PaneView`'s own canvas renderer, not a text-only chat
transcript) and Space/task management — a quick-glance overview, not just
messaging. Chat-bubble mode (this section's original design) is kept as a
secondary view, reachable by a Chat/Terminal toggle button, for when
bubble-style history reads better than raw terminal output; it is not the
default. See §11 for the navigation shape this produced. Points 1
(no agent on the phone), 4 (Herdr's own look) and 5 (RAM near-nothing,
unaffected — the terminal view already existed on desktop; nothing new
here is heavier) still hold.

`EmbeddedSshTransport` (§3) is unaffected — it's UI-agnostic byte-stream
plumbing and was correctly **not** paused for this. What changes is what
consumes its stream. This section is the technical reality-check on that,
from reading the actual wire protocol (not guessing):

### What's actually on the wire today

Two channels per `Transport::connect` (`transport.rs`):
- **`Channel::Api`** — newline-delimited JSON-RPC (`ApiClient::call`). Only
  two methods are used anywhere in wooloo-win today:
  `session.snapshot` and `events.subscribe`. The snapshot
  (`api.rs::Snapshot`) is metadata only — workspace/tab/pane ids, labels,
  focus state, and **`Pane.agent_status` / `Workspace.agent_state`**
  (free-text, e.g. `"idle"`, confirmed from a real fixture). **No pane
  text/scrollback content is exposed on this channel at all.**
- **`Channel::Client`** — the binary "surface" protocol (`surface.rs`).
  This is the actual terminal: a `hello`/`resize`/frame-decode handshake
  producing a `Surface{ width, height, cells: Vec<Cell>, cursor, panes,
  .. }`, where `Cell{ symbol: String, fg, bg, modifier, .. }` is one
  character cell with styling. **This is the only channel that carries
  real text**, and it's a full cell-grid snapshot (what desktop's canvas
  renderer draws), not discrete messages. Input also goes over this
  channel: `surface::input_text(pane_id, text)` / `input_paste(..)`.

**There is no existing message-log / turn-chunked endpoint.** Herdr's wire
protocol (as wooloo-win uses it today) is fundamentally a live terminal
feed, not a chat transcript. Building a chat UI means deriving messages
client-side; nothing upstream hands them over pre-chunked.

### How "chat bubbles" can be built from this (recommended approach, not yet built)

1. **Use `agent_status` (cheap, JSON, already-structured) as the
   turn-boundary signal**, not ANSI/heuristic text parsing. A transition
   idle → working → idle on the focused pane is a natural "the agent just
   produced a turn" boundary (this is very likely the same signal `hc
   ls --all`'s own `status: working/idle` surfaces — i.e. the underlying
   mechanism this very session's pawn-status checks have been polling all
   along).
2. **Only open the heavier `Client`/surface connection to pull text when a
   turn completes** (or while actively viewing the pane), extract the new
   screen/scrollback content as plain text (walk `cells`, join `symbol`s
   per row, drop color/style), turn it into one chat bubble, and **discard
   the cell grid** — don't hold a live Surface in memory continuously.
   This is what actually delivers the "near-nothing RAM" requirement: no
   persistent canvas buffer, no continuous redraw loop, no full terminal
   emulation running at all times.
3. **Only one `Client` connection open at a time**, for whichever of
   commander/second-commander is the currently-visible pane (requirement
   3). The *other* pane's activity (e.g. "second-commander is typing…")
   can still be shown cheaply from the `Api` channel's `agent_status`
   alone, without a live `Client` connection to it.
4. **Sending a message** = `surface::input_text(pane_id, text)` over the
   `Client` channel — this primitive already exists and needs no new
   protocol work.

### Attachments (photo/file as part of a message)

**Researched (2026-12-02), evidence-based, offline schema dumps, no live
server probing:** neither Herdr protocol carries an image as structured
multimodal input to an agent. `herdr api schema --json` (Herdr TUI,
`Channel::Api`, ~120 methods) has zero hits for image/attach/media/
mime/base64/png/jpeg anywhere in its ~272 KB schema; every input method
(`pane.send_input`, `pane.send_text`, `agent.prompt`) takes text and keys
only. `hc schema` (herdr-core, the backend under herdr-app, 35 methods) has
one relevant method, **`terminal.put`**: write base64 bytes (≤8 MB raw) to
a file beside a live terminal, "for its program to read (a pasted
image)" — removed with the terminal, name kept. It **types nothing**; the
caller still has to paste the resulting path into a message. Herdr's own
intended flow for an image is exactly this: `terminal.put` for the file,
then a text message naming the path, with the agent CLI (Claude Code,
Codex, …) opening it itself — multimodal-in-practice depends on the agent,
not on anything Herdr guarantees.

**Decided (2026-12-02), corrected twice, settled (2026-12-03): `wooloo.drop`
as-is — but only once the peer is paired under session `"herdr-app"`.**
`resources/herdr_compat.py`'s `wooloo.drop` (~lines 110–136) is real,
working code, but it is never wooloo-win's own Channel::Api method the way
every other call here is: `peer-dispatch.ps1` only routes a request to it
(and to `herdr_client.py`'s live-terminal adapter) when the paired session
is literally `"herdr-app"`; any other session name reaches the standalone
`herdr.exe` server instead, whose own method list has no attachment/upload
method at all (confirmed live against a real peer: "unknown variant
`wooloo.drop`"). The fix was not new transport work — `hc put`/`terminal.put`
turned out to be a plain local subprocess call `herdr_compat.py` already
wraps, not a separate wire protocol — it was making sure the peer is
actually paired under that session name. `crates/wooloo-core/src/discover.rs`
now auto-prefers `"herdr-app"` at pairing time whenever herdr-core is
running locally, so this just works for every future pairing. See §8 for
the full story, the scrollback gap this surfaced, and the live
verification (attachment confirmed by reading the file back; scroll
confirmed via the adapter's own log).

(`~/.wooloo-drops` cleanup is tracked in §8.)

**"Send as image context to the agent" half: answered, not a Herdr
feature.** No true multimodal primitive exists in either protocol. The
practical v1 answer: save the file (via whichever of the two mechanisms
above), then send a text message containing the path — for Claude agents
specifically this gets close to real multimodal in practice, since Claude
Code reads image files from a path given in its prompt, but that is agent
behavior, not something Herdr's protocol provides or guarantees. Tell the
user plainly: "file-save works; true image-to-agent isn't a Herdr protocol
feature, but naming the path in a message gets Claude agents most of the
way there in practice."

### Scope implication

No desktop canvas/cell-grid renderer needs porting to the phone. The
Android frontend becomes: a chat-bubble list (derived from `agent_status`
transitions + on-demand `Client`-channel text extraction), a compose bar
(text + camera/photo-library/file-picker), a single-pane toggle, and
Herdr's visual design language — not a resize-aware terminal emulator.
This is a smaller, different UI build than what was originally scoped,
not an addition to it.

**Flagged back to the commander, not yet actioned as code:** no pawn has
written chat-UI or attachment code against this. `EmbeddedSshTransport`
step 2 (the byte-stream plumbing) proceeds in parallel, since it doesn't
depend on how the UI consumes the stream.

## 11. Drill-down navigation (2026-12-03)

Supersedes this section's own "Scope implication" above and §10's original
chat-only design (see the "Revised again" note in §10): the phone frontend
*does* reuse the desktop's canvas cell-grid renderer (`PaneView`,
`terminal.ts`) after all — a CSS-only override (`.phone-focused`, scoped to
the phone media query, a no-op on desktop), not a port or a rewrite.

- **`#rail` is the overview** (quick glance): the existing machine/Space
  list, unchanged, now shown full-screen on phone instead of squeezed above
  a permanently-stacked `#main`. Tapping a Space drills into `#main`,
  full-screen, toggled purely by a `phoneView: "overview" | "space"` JS
  state and a `body.phone-space` CSS class — `applyPhoneNav()` in
  `main.ts`. A real last-output text snippet per Space was considered and
  explicitly dropped: the synced `Snapshot`/`Workspace` data (labels,
  `agent_state`, presence) never includes pane text for a Space that isn't
  currently open, and getting real preview text would need a new backend
  capability (subscribing to many Spaces' surfaces at once just for a
  preview), out of scope for this UI pass. The overview shows exactly what
  is genuinely known without opening each Space.
- **One pane full-screen + tab strip**: desktop's multi-pane grid math
  (`PaneView.update`'s percentage positioning) is untouched; on phone,
  `renderPanes()` additionally toggles a `.phone-focused` class onto the
  one view matching `focusedPane` (CSS forces it to 100%/100%) and
  `display:none`s the rest. A back button (`#phone-back`) sits in a new
  `#tabbar` wrapper so it survives `#tabs`' own `replaceChildren()` re-render.
- **Pane switcher for multi-pane tabs** (`#pane-switch`, "Commander" / "2nd
  commander" / "Pane N"): the tab strip switches *Tabs*; a Tab with more
  than one live pane (the common commander/second-commander split) needs a
  second, separate way to pick which pane is shown full-screen. Sourced
  from the live surface event's own pane list (`surfaces.get(...)`.panes),
  the same source `ChatView.setPanes` already used correctly — a first
  attempt read the Tab's *static* `panes` metadata instead and silently
  never showed the switcher, because that list didn't reliably match the
  live split. Rebuilds its DOM only when the live pane-id set changes, not
  on every surface frame (same `setPanes`-style early-exit as chat).
- **Minimal, paste-based text input**: a new `Composer` (`src/compose.ts`)
  extracted from `ChatView`'s own compose bar (text input + camera/photo/
  file attach, unchanged behavior) so both the chat view and a persistent
  `#pane-compose-wrap` bar under the full-screen terminal can use the exact
  same widget — typing is still paste + Enter into the focused pane
  (`sendChatText`), never a per-keystroke wire-key input box or an
  on-screen Ctrl/Tab/Esc row.
- **Chat is a secondary view**, not the phone default: a Chat/Terminal
  toggle button (`#chat-toggle-btn`) flips `phoneShowChat`; `renderPanes()`
  branches on it the same way it always branched on `mobileChat()`, just
  renamed (`phoneMode()`) and no longer unconditional.

Verified live on the real paired Pixel (not just unit tests): drill-down,
back navigation, the pane switcher actually switching between two real
live panes with different content, and the persistent composer, all
against a real multi-pane Space with live agent output. One real
pre-existing-environment gotcha hit during this pass, not a code bug:
repeated reinstall/relaunch cycles during testing left stale duplicate
`sshd-session.exe` processes (6 instead of the expected steady-state count)
whose surface stream had gone quiet; a client-side force-stop + relaunch
(`adb shell am force-stop app.wooloo.win`) cleared it immediately, same fix
as the identical issue hit during the attachment work in §8.

## 12. Phone pane rendering fixes (2026-12-03): clipping, scroll, wrap

After §11's drill-down navigation shipped, live testing on the real phone
turned up three bugs in the full-screen pane view: text clipping, a
multi-pane tab's second pane rendering wrong, no scrollback on touch, and
dead space under the text. All three traced back to one fact: a pane's
real cell-grid size (`cols`/`rows`) is server-decided and shared with
whatever else is viewing the same tab (the desktop included) — there is no
per-pane "maximize" on the wire. `resize_viewport` resizes the whole tab's
shared grid, which a real split just divides between its panes again. A
phone-focused pane's real size therefore rarely matches the phone screen.

**First attempt, reverted**: `PaneView.fitTo()` scaled the canvas with a
CSS `transform: scale()` to exactly fill the screen. This technically
filled it with no clipping or dead space (confirmed live), but the user
caught that it visibly distorted the monospace glyphs whenever the real
aspect ratio didn't match — rejected outright, removed entirely
(`fitTo`/`clearFit` deleted, `.phone-focused` reverted to natural-size,
top-left-anchored).

**Second attempt, also incomplete**: natural size, top-left anchored, no
scale. No distortion, but still genuinely clipped on the right whenever
the real pane was wider than the phone (an honest limitation, not a
workaround for one, but still not good enough).

**Landed fix**: soft-wrap overflowing rows onto extra visual lines instead
of clipping or scaling — `PaneView.setWrapCols()` plus a new `wordWrap()`
(`src/terminal.ts`) that breaks a row into `WrapSeg`s (`{start, cells}`) at
word boundaries, same as normal text reflow, hard-splitting a token only
when it alone is wider than the line (e.g. a long path with no spaces). A
first version wrapped at a fixed column stride with no word-awareness,
which visibly split words mid-word ("Center," became "C" / "enter,") and
rendered flush to the screen edges — both caught live and fixed: word-wrap
plus a 12px/10px pane margin matching the padding used everywhere else in
the UI (`#rail-head`, `#chat-list`, ...). `draw()`'s cell/cursor/selection
math and `cellAt()`'s reverse pixel-to-cell mapping all go through the same
per-row segment list so a click or the cursor lands on the same logical
cell draw() put there; identity (one segment per row) when wrapping is off,
so desktop (`wrapCols` always `null`) is provably unchanged. This is a
**client-side rendering choice only** — the real pane, and the desktop's
own view of the same tab, are never resized or otherwise touched.
`src/terminal.test.ts` covers `wordWrap()` directly (no split on a word
that fits, hard-split only when a token alone exceeds the width, dropped
trailing padding, contiguous segment offsets).

**Scrollback: root-caused and fixed (2026-12-03), in the peer script, not
wooloo-win's Rust/TS.** `Command::Scroll` forwards a scroll as a synthetic
terminal mouse-wheel event (`surface::input_wheel`, `crates/wooloo-core/
src/manager.rs`) over the wire — this part was always correct, and
`tag=13` scroll frames reliably reach the peer. On the PC side, session
`herdr-app` answers via `resources/herdr_client.py`'s `Observer` class,
which runs a real `vt_mini.Screen` VT emulator per pane and *does* have a
genuine client-side `history` buffer (`scroll_off` slides a window back
into `history + grid`, independent of whatever the remote CLI/TUI does
with mouse-wheel input — Herdr's own desktop mouse-wheel scroll uses this
same mechanism, not a PTY-level escape sequence). The bug: a freshly
started Observer's `history` is always empty — it only accumulates lines
that scroll off the top *while the Observer itself is alive*, so scrolling
up on a pane nobody has observed yet (any pane, right after the phone
reconnects — reconnecting tears down and recreates every Observer) showed
nothing even though the terminal has real scrollback. Fixed by seeding
`history` at Observer start from `hc read <t> --lines N --json` (herdr-core's
own "screen + N lines of history above it" command, plain text/no color,
confirmed by `hc read --help`), converted into the same cell-tuple rows
`history` already uses, minus the screen-height tail (that part comes from
the live feed instead). Best-effort: `hc read` occasionally returns exit 1
when several Observers start at once (looks like resource contention
spawning multiple `hc.exe` children together) — that pane's scrollback
silently stays empty until the next reconnect, same as before this fix,
not a regression. Verified live on-device: before the fix, swiping up on an
idle pane produced byte-identical screenshots despite real `tag=13` frames
arriving; after, genuinely older content (confirmed against the pane's own
chat history) renders after a swipe.

**Deployment gotcha hit while fixing this**: editing `resources/
herdr_client.py` in the repo does *not* reach the live peer by itself.
`refresh_dispatcher()` (`src-tauri/src/pair.rs`, called from `lib.rs`'s
`.setup()`) re-copies the bundled resource files into the real config dir
— `app.path().app_config_dir()`, which resolves to `%APPDATA%\app.wooloo.win\`
on this machine (**not** `~/.local/share/wooloo-peer/`, which is where the
peer script's own hardcoded `client.log` path happens to live — easy to
confuse the two, since the log is the easiest thing to go looking at).
Relaunching the desktop app alone wasn't enough to pick up a source edit
either, because `target/debug/wooloo.exe`'s bundled resources are a
build-time copy (`target/debug/resources/`), not a live link to the repo's
`resources/` folder — a plain `cargo build`/`tauri dev` rebuild should
refresh that copy going forward, but wasn't re-verified this session (the
fix here was deployed with a direct file copy instead, to unblock
testing). Also worth noting: Python's bytecode cache (`__pycache__`) next
to the deployed script can go stale after an in-place edit independently
of this — delete it after hand-deploying a change, same as was needed here.

**Scrollback, part 2: the real on-device bug (2026-12-03, later the same
day).** The `history`-seeding fix above was real and necessary, but after
shipping it the user still reported "I still can't scroll up panes" on
their actual phone, even though adb-synthetic swipes kept working
reliably in every automated test. Root-caused by instrumenting both sides
live (a temporary on-screen touch/surface-event overlay in `terminal.ts`/
`main.ts`, and temporary log lines in the deployed `herdr_client.py`'s
wheel handler and send loop — none of this survived into the final diff).
Findings, in order:
- Raw touch input (`adb shell getevent`) confirmed genuine, well-formed
  single-finger swipes reaching the touchscreen driver — ruled out a
  hardware/input-method problem.
- The touch handlers in `terminal.ts` *did* fire and call `cb.scroll(n)`
  correctly for real swipes once the phone's screen hadn't gone idle
  mid-test (an early false negative was just the lock screen eating the
  first gesture after a long wait).
- The PC side genuinely recomputed a different `scroll_off` and a
  different frame body per swipe (confirmed via `pane_cells`/`pump()`
  tracing) and actually sent it (`send tag=13`, with a changed `sig`).
  So every layer *up to the wire* worked.
- The real bug: `crates/wooloo-core/src/manager.rs`'s `session()` tracks
  **one `focused_tab` per machine connection**, shared across every tab
  any client has ever opened on that machine — not one per tab the phone
  is actually looking at. It's seeded from `snap.focused_tab_id` at
  connect, explicitly pinned by this client's own `Command::OpenSpace`/
  `Command::SelectTab`, but then **silently overwritten** by the line
  `if let Some(ft) = snap.focused_tab_id { focused_tab = ft; }` every time
  *any* snapshot refresh arrives — which fires on any change the server
  is watching anywhere, not just this tab (in practice: any of the many
  other active commander/pawn sessions on the same machine doing
  anything that changes focus). `Command::FocusPane` (what touching a
  pane sends) never reasserts it either. Net effect: the phone's own
  scroll (and, by the same mechanism, plain tab-switching — this is very
  likely the single root cause behind the separately-reported "switching
  top-level tabs sometimes shows stale content" bug too) could keep
  computing correctly server-side while the *push* silently landed under
  a `tab_id` that no longer matched the phone's `selTab`, so
  `api.ts`'s `onSurface` handler correctly-but-uselessly stored it and
  never called `renderPanes()`. Confirmed directly by logging `tab_id`
  vs `selTab` match on every surface push: long runs of `match=false`
  for unrelated tabs interleaved with occasional `match=true` bursts,
  with no correlation to what the user was doing.
- Fix: `manager.rs` now has a `tab_pinned` bool, set `true` the moment
  this client explicitly picks a tab (`OpenSpace`/`SelectTab`), after
  which the snapshot-driven overwrite is skipped entirely. The client's
  own choice of tab now sticks until it explicitly changes it.
- Also tightened `herdr_client.py`'s push throttle while here (it was
  independently making scrolling feel laggy even once it rendered):
  `DIRTY.wait` 0.15s → 0.05s, minimum gap between sends 0.1s → 0.03s.
- Caveat found while verifying the fix, later shown to be a second, real
  bug rather than a data-availability fact: Claude Code CLI panes (and
  presumably any other full-screen TUI agent) specifically kept scrolling
  only in lockstep with the real desktop app, never on their own. `hc read
  <t> --lines 500 --json` consistently returned `"complete":false,
  "how":"screen"` (screen-only, no stitched history) for these panes no
  matter the `--lines` value, while a plain shell pane on the same machine
  stitched hundreds of real lines fine — so this is pane-*type*-specific,
  not about how recently the tab was reorganized. `hc attach --history N`
  (its own flag for seeding scrollback) turned out to be no help either:
  its help text says "main screen only", and a direct `hc attach --observe
  --json --history 2000 <pane>` against one of these panes returned a
  single small screen redraw, not 2000 lines of real content. The actual
  explanation: a full-screen TUI agent like Claude Code's CLI runs on the
  terminal's *alternate* screen and keeps its own internal scroll position
  for its transcript — there is no separate real scrollback buffer for
  `hc read`/`--history` to retrieve at all. What looked like "mirroring the
  desktop" was real: the desktop's own scroll action sends actual mouse-wheel
  input into the pty, which the CLI's own TUI responds to by redrawing
  itself further back, and both the desktop and our passive Observer mirror
  that new output identically — it's live output, not retrieved history.
  Fix: `herdr_client.py`'s wheel handler (`handle_input`, `kind == 2`) now
  checks `cap = len(o.scr.history)`; when it's `0` (nothing real to page
  through locally) it forwards a genuine SGR mouse-wheel sequence
  (`\x1b[<64/65;col;rowM`) into the attached pty instead of just bumping
  `scroll_off`, i.e. it does exactly what a human scrolling that terminal
  directly would do, and lets the TUI redraw its own history. Verified live
  on-device: two successive real swipes on a Claude Code CLI pane pulled up
  two distinct, genuinely older points in that conversation's transcript,
  not a frozen or repeated view.

  **2026-12-07: `cap == 0` was the wrong test — the Mac mirror's scroll
  never worked at all, even though it's the same shared `herdr_client.py`
  (this file is also what `peer-dispatch.ps1` runs for the Mac's
  `wooloo-peer client herdr-app` SSH session, not just the phone's). Root
  cause: `vt_mini.py`'s `history` only *stops growing* once the alternate
  screen activates — it isn't cleared, so any pane that printed so much as
  a shell prompt or the launch command before `claude` started has
  `cap > 0`. That silently took the *other* branch (`o.scroll_off`), which
  pages through `history + grid`, i.e. stale pre-launch primary-screen text
  concatenated with the live alt-screen grid — not the TUI's own
  scrollback, which doesn't exist in that buffer at all. Fixed by checking
  `o.scr.alt is not None` instead of `cap == 0`: that's the real signal
  for "this pane is a full-screen TUI app with its own scroll position,"
  regardless of whatever history happened to accumulate before it launched.
