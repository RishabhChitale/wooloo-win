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

## 8. Explicitly deferred (not v1 scope)

- **Space-metadata sync over the embedded transport** (`MetaStore::
  sync_ssh_with`, `meta.rs:272`) — Android will be able to view/use live
  terminals in v1 without this. Without it, Android does not sync Space
  metadata changes; that's an accepted v1 gap, to be picked up as a
  fast-follow once live terminal access works end to end. Noted here so it
  doesn't get lost.
- **Safe-area / responsive UI pass** (status bar area, hole-punch camera
  cutout on Pixel 9 Pro XL, general phone-dimension layout) — real UI work,
  deliberately sequenced after the transport (this doc) rather than before
  it, since there's little to usefully test the layout against until real
  content is flowing over a real connection.
- **Elevated-path authorized_keys duplicate-key bug** (found 2026-12-02,
  commit `9436053`'s collision-guard work): when a pairing needs elevation,
  the generated apply script appends the new authorized_keys line via
  `Select-String` but does not remove any existing line for that peer id.
  A re-pair or an id collision on that path leaves **both** the old and new
  key authorized, rather than correctly replacing the old one (the opposite
  failure mode from the prefix-match bug fixed in the same commit — that one
  silently over-revoked; this one silently under-revokes). Pre-existing, not
  introduced by the phone feature, lower urgency than the collision guard
  itself (a stale extra key is a smaller risk than silently losing access),
  but tracked here so it isn't lost.
- **Elevated-script ACL over-grant on a non-admin user's own file** (found
  2026-12-02, Part 2 of the pairing work): both the add script and the new
  revoke script always run `icacls /inheritance:r /grant SYSTEM /grant
  Administrators` after writing. That's correct for
  `administrators_authorized_keys`, but if either script ever ran on a
  regular user's own `~/.ssh/authorized_keys` (only reachable via an
  unusual `PermissionDenied`-on-your-own-file path), it would strip that
  user's own access to their own file. Narrow edge case, not urgent.
- **Revoke can target the wrong authorized_keys file if admin status
  changed since pairing** (found 2026-12-02, Part 2): `remove_paired_client`
  picks user vs. admin file based on the *current* elevation state, not the
  state at pairing time. If a peer was paired while admin and the user is
  no longer admin (or vice versa), revoke looks in the wrong file and
  silently misses the entry — though `list_paired_clients` does show it as
  `authorized:false`, so it's visible, just not auto-corrected.
- **Admin-account review friction** (found 2026-12-02, Part 3): on an admin
  account running wooloo non-elevated, `administrators_authorized_keys`
  can't be read, so the server-half conflict check reports `unavailable` on
  *every* review, requiring a checkbox tick each time before Accept
  unlocks. This is the guard working exactly as designed (fail-safe, not
  silently "clear") — not a bug — but it means real day-to-day friction for
  an admin user who doesn't run wooloo elevated. If this proves annoying in
  practice, the one-line fix is treating `unavailable` as warn-only (no
  required checkbox) in `pair.ts`'s `gate()` function, trading the fail-safe
  property for less friction. Not changed now; tracked here in case it
  needs revisiting.
- **`#notes` ignores its `hidden` attribute on desktop** (found 2026-12-02,
  safe-area pass): `#notes{display:flex}` in `style.css` overrides the
  `hidden` attribute, so the (empty) notes column always shows even when
  nothing should make it visible. Pre-existing, not introduced by the
  phone work. Fixed for phone-portrait only in the same pass (keeping
  desktop a true no-op there); the one-line global fix
  (`#notes[hidden]{display:none}` outside the media query) would change
  current desktop behavior (notes column disappears until Notes is
  clicked), so it wasn't applied without a decision on that.
- **Drag-to-reorder doesn't work on touch** (found 2026-12-02, safe-area
  pass): the existing reorder feature uses HTML5 drag-and-drop, which
  touch doesn't support at all. Pre-existing, untested, unrelated to the
  phone-sync work beyond being noticed while auditing touch interactions.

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
