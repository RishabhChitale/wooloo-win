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

**Investigated, corrected scope, not yet buildable as originally planned:**
- **Attachments (camera/photo/file) are still UI-only.** The §10 plan below
  ("use `wooloo.drop` as-is") turned out to be wrong when checked against a
  *real* paired PC, not just the bundled Python fallback: `wooloo.drop` is
  a method `resources/herdr_compat.py` implements, and that file is only
  the fallback peer-dispatch responder copied to a peer that has no real
  `herdr.exe` installed. A peer actually running real Herdr answers over
  its real `Channel::Api` protocol, whose full method list (confirmed live,
  2026-12-03: `ping`, `session.snapshot`, `workspace.*`, `tab.*`, `agent.*`,
  `pane.*`, …) has no `wooloo.drop` and no attachment/upload method of any
  kind — matching this doc's own §10 research that Channel::Api has zero
  image/attach/media hits. A `send_attachment` command was built and tested
  against this exact real PC, confirmed to fail with "unknown variant
  `wooloo.drop`", then reverted rather than ship something that only works
  against the fallback responder. The real mechanism, per §10's own
  research, is `terminal.put` over `hc` (herdr-core)'s own protocol — a
  different binary and a different connection entirely from anything
  wooloo-win currently opens. Wiring that up is a real, separate piece of
  transport work (a new connection type, not a new method call on the
  existing one), not something to fold into a "finish what's left" pass
  without scoping it on its own.
- **`~/.wooloo-drops` cleanup**: moot for now — `herdr_compat.py`'s `drop()`
  does prune files older than a day on every upload, but since that
  function is only the fallback responder's (not real Herdr's), this stays
  untested in practice until attachments actually land against `terminal.put`.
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

**Decided (2026-12-02), corrected (2026-12-03): `wooloo.drop` is NOT
reachable from wooloo-win's existing protocol path against a real peer.**
The original call below assumed `resources/herdr_compat.py`'s `wooloo.drop`
(~lines 110–136) was wooloo-win's own Channel::Api method, reachable the
same way every other call here is. It isn't: that file is only the
fallback peer-dispatch responder copied to a peer with no real `herdr.exe`
installed. Built and tested live against a real paired PC (2026-12-03): the
real Channel::Api server rejects `wooloo.drop` outright ("unknown
variant"), because its real method list has no attachment/upload method at
all. See §8 for the corrected status. The actual mechanism is still
`terminal.put` over `hc`'s own protocol, as this section's own research
already found — a new connection type is needed, not just a new method
call on the connection wooloo-win already has open. The original
reasoning is kept below for the record, but "use `wooloo.drop` as-is" did
not hold up.

~~**Decided (2026-12-02): no new SFTP/SCP transport needed; use `wooloo.drop`
as-is.**~~ `resources/herdr_compat.py` (the wooloo-win shim over `hc`)
already has `wooloo.drop` (~lines 110–136): saves an uploaded file (≤25 MB)
under `~/.wooloo-drops` and returns the path — the exact same pattern as
`hc`'s own `terminal.put`, already built, already reachable from
wooloo-win's existing protocol path. Chosen over exposing `terminal.put`
instead: tying file lifetime to the terminal is a nice-in-theory benefit,
but nothing says it's actually needed — not worth building a new shim
exposure for a speculative gain. The SFTP-over-EmbeddedSshTransport idea
floated earlier is dropped entirely; it was the right call before this was
found, not needed now.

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
