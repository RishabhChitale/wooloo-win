// "Pair device" dialog: peer-to-peer pairing with another computer running wooloo (Mac or Windows), plus
// phone pairing (Android shows a client-only code) and the list/revoke of devices that can log in to this PC.
// Self-contained: builds its own <dialog> and adds one button to the add-machine dialog.
import type { Machine } from "./types";

interface Defaults { target: string; user: string; host: string; notes: string[] }
interface LocalInfo { code: string; peer_id: string; public_fp: string; host_fp: string; herdr_path?: string | null }
// Android only: this device's client-only code (no target/host key: a phone has no sshd).
interface ClientLocalInfo { kind: "client"; code: string; peer_id: string; label: string; public_fp: string }
// status "unavailable" = could not check (e.g. admin keys file needs elevation): NOT the same as "clear".
export interface ConflictCheck { status: "clear" | "conflict" | "unavailable" | "not_applicable"; message: string | null; existing_fingerprints: string[]; needs_elevation: boolean }
// kind "client" (phone code): target/session/herdr_version/host_fp are null. authorized_keys_path is null on Android.
export interface Review { kind: "full" | "client"; label: string; target: string | null; session: string | null; herdr_version: string | null; peer_id: string; public_fp: string; host_fp: string | null; admin: boolean; authorized_keys_path: string | null; herdr_path?: string | null; conflict: ConflictCheck; host_conflict: ConflictCheck }
// machine is null for a client (phone) code: nothing to connect to, no machine row.
interface Accepted { kind: "full" | "client"; label: string; machine: Machine | null; peer_id: string; needs_elevation: string | null; elevated_commands: string | null; elevation_reason: string | null; authorized_keys_path: string | null; replaced?: string[] }
// A device that can log in to this PC. recorded:false = an authorized_keys entry from before clients.toml existed.
export interface ClientEntry { peer_id: string; label: string; kind: "client" | "full" | null; fingerprint: string; paired_at_ms: number | null; authorized: boolean | null; removal_pending: boolean; recorded: boolean }
// Note: needs_elevation is a bool here (a string|null key line in Accepted).
interface Removed { peer_id: string; removed_lines: number; needs_elevation: boolean; elevated_commands: string | null; elevation_reason: string | null; authorized_keys_path: string; forgotten: boolean }

async function call<T>(cmd: string, args: Record<string, unknown>): Promise<T> {
  const w = window as unknown as { __TAURI_INTERNALS__?: unknown };
  if (!w.__TAURI_INTERNALS__) throw new Error("Pairing needs the desktop app.");
  const { invoke } = await import("@tauri-apps/api/core");
  return invoke<T>(cmd, args);
}

export const esc = (s: string) => s.replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" })[c]!);

/** Android webview: its user agent carries "Android" (the same string diagnostics already reports). */
export const isAndroidUA = (ua: string) => /\bAndroid\b/i.test(ua);

/** A command error as readable text. Tauri commands reject with a plain string; never dump an object as JSON
 * when it has a message. */
export function errText(e: unknown): string {
  if (typeof e === "string") return e;
  if (e instanceof Error) return e.message;
  if (e && typeof e === "object" && typeof (e as { message?: unknown }).message === "string") return (e as { message: string }).message;
  try { return JSON.stringify(e); } catch { return String(e); }
}

/** One review-time warning the user must acknowledge before accepting. */
export interface ReviewIssue { key: "conflict" | "host_conflict"; tone: "conflict" | "unavailable"; title: string; message: string; fingerprints: string[]; needs_elevation: boolean }

/** Every warning in a review, from both halves. It fails closed: any status other than clear/not_applicable is
 * an issue, and a missing message gets a fallback text, so a warning is never silently dropped. */
export function reviewIssues(r: Pick<Review, "conflict" | "host_conflict" | "peer_id">): ReviewIssue[] {
  const halves: [ReviewIssue["key"], ConflictCheck | undefined, string, string][] = [
    ["conflict", r.conflict, "This PC's login keys", `a device that can log in to this PC as '${r.peer_id}'`],
    ["host_conflict", r.host_conflict, "Pinned computer key", `a computer this device connects to as '${r.peer_id}'`],
  ];
  const out: ReviewIssue[] = [];
  for (const [key, c, what, who] of halves) {
    if (!c || c.status === "clear" || c.status === "not_applicable") continue;
    const tone = c.status === "conflict" ? "conflict" : "unavailable";
    const fallback = tone === "conflict"
      ? `Accepting replaces an existing pairing with ${who} that uses a different key.`
      : `Couldn't check whether accepting replaces an existing pairing with ${who}.`;
    out.push({
      key, tone,
      title: tone === "conflict" ? `${what}: accepting REPLACES an existing pairing` : `${what}: couldn't check for an existing pairing`,
      message: c.message || fallback,
      fingerprints: c.existing_fingerprints ?? [],
      needs_elevation: !!c.needs_elevation,
    });
  }
  return out;
}

/** The warning banners. A "conflict" issue carries its own acknowledgement checkbox (id `pair-ack-<key>`) and
 * Accept stays disabled until it's ticked. An "unavailable" issue (couldn't check, not a known conflict) is
 * warn-only: shown, but never required, so an admin account running wooloo non-elevated — where the admin
 * keys file can't be read at all — doesn't need a fresh checkbox tick on every single review. */
export function issuesHtml(issues: ReviewIssue[]): string {
  return issues.map((i) => {
    const color = i.tone === "conflict" ? "var(--red)" : "var(--amber)";
    const fps = i.fingerprints.length ? `<div>Key it replaces: ${i.fingerprints.map((f) => `<code>${esc(f)}</code>`).join(", ")}</div>` : "";
    const elev = i.tone === "unavailable" && i.needs_elevation ? `<div>Reason: reading that file needs administrator rights. To check first, close wooloo, run it as administrator, and review this code again.</div>` : "";
    const ack = i.tone === "conflict"
      ? `<label style="display:flex;gap:6px;align-items:center;margin:4px 0 0;color:var(--text);font-size:12px"><input id="pair-ack-${i.key}" type="checkbox" style="width:auto"> I understand: replace the existing pairing</label>`
      : "";
    return `<div class="pair-issue" data-key="${i.key}" role="alert" style="border:2px solid ${color};border-radius:6px;padding:8px;display:grid;gap:4px;background:rgba(0,0,0,.2)">
      <b style="color:${color}">${i.tone === "conflict" ? "Warning" : "Not checked"}: ${esc(i.title)}</b>
      <div style="white-space:pre-wrap">${esc(i.message)}</div>${fps}${elev}${ack}
    </div>`;
  }).join("");
}

/** The review details: only the rows the code carries (a client code has no target/session/herdr/host key). */
export function reviewHtml(r: Review, android: boolean): string {
  const rows: string[] = [];
  if (r.kind === "client") {
    rows.push(`This is <b>${esc(r.label)}</b> (id ${esc(r.peer_id)}), a device that wants to connect TO this computer. It cannot be connected to.`);
  } else {
    let head = `<b>${esc(r.label)}</b> (id ${esc(r.peer_id)})`;
    if (r.target) head += ` at <code>${esc(r.target)}</code>`;
    if (r.session) head += `, session ${esc(r.session)}`;
    if (r.herdr_version) head += `, herdr ${esc(r.herdr_version)}`;
    rows.push(head);
  }
  rows.push(`key ${esc(r.public_fp)}`);
  if (r.host_fp) rows.push(`host ${esc(r.host_fp)}`);
  if (!android) rows.push(`Herdr: ${esc(r.herdr_path ?? "not found")}`);
  if (r.authorized_keys_path) {
    rows.push(`Accepting lets that device's key run only Herdr bridge commands on this PC (entry in <code>${esc(r.authorized_keys_path)}</code>).${r.kind === "full" ? " It is also added to your machines, so this PC can connect to it." : ""}`);
  } else if (r.kind === "full") {
    rows.push(`Accepting adds this computer to your machines and pins its host key, so this device can connect to it.`);
  }
  rows.push(`Check the fingerprints match what the other device shows.`);
  return rows.join("<br>");
}

/** The accept outcome when there is no elevation step. */
export function acceptedText(r: Pick<Accepted, "kind" | "label">, android: boolean): string {
  if (r.kind === "client") return `Paired: ${r.label} can now connect to this PC.`;
  if (android) return `Paired with ${r.label}. It is now in your machines.`;
  return `Paired with ${r.label}.`;
}

/** The Administrator PowerShell step, shared by accept and revoke. Ids: `<p>-elev`, `<p>-copy`, `<p>-copied`. */
export function elevationHtml(p: string, title: string, path: string, reason: string | null, commands: string, what: string): string {
  return `<div style="border:1px solid var(--amber);border-radius:6px;padding:8px;display:grid;gap:6px">
    <b>${esc(title)}</b>
    <div>Windows keeps administrator keys in <code>${esc(path)}</code>, which only an elevated (Administrator) process can write (${esc(reason ?? "needs an elevated write")}).</div>
    <ol style="margin:0;padding-left:18px"><li>Click <b>Copy commands</b>.</li><li>Open the Start menu, type PowerShell, right-click Windows PowerShell and choose <b>Run as administrator</b>.</li><li>Paste and press Enter.</li></ol>
    <div>${esc(what)}</div>
    <textarea id="${p}-elev" readonly rows="8" style="width:100%;font-family:monospace">${esc(commands)}</textarea>
    <div><button id="${p}-copy" type="button">Copy commands</button> <span id="${p}-copied" style="color:var(--green)"></span></div>
  </div>`;
}

/** Clipboard write, falling back to selecting the text (webviews without clipboard access). */
async function copyText(text: string, box: HTMLTextAreaElement | null): Promise<boolean> {
  try { await navigator.clipboard.writeText(text); return true; } catch { /* fall through */ }
  if (box) { box.focus(); box.select(); try { if (document.execCommand("copy")) return true; } catch { /* ignore */ } }
  return false;
}

function wireCopy(root: HTMLElement, p: string, text: string) {
  root.querySelector(`#${p}-copy`)?.addEventListener("click", () => {
    void copyText(text, root.querySelector<HTMLTextAreaElement>(`#${p}-elev`)).then((ok) => { const c = root.querySelector(`#${p}-copied`); if (c) c.textContent = ok ? "Copied" : "Select the text and copy it"; });
  });
}

/** One row of the paired-devices (revoke) list. */
export function clientEntryHtml(c: ClientEntry, i: number): string {
  const kind = c.kind === "client" ? "Phone" : c.kind === "full" ? "Computer (PC/Mac)" : "Unknown kind (paired before this list existed)";
  const when = c.paired_at_ms != null ? new Date(c.paired_at_ms).toLocaleString() : "unknown";
  const flags: string[] = [];
  if (c.removal_pending) flags.push(`<span style="color:var(--amber)">Removal pending: the Administrator PowerShell commands still need to run. After running them, click "I ran it, remove from list".</span>`);
  if (c.authorized === false) flags.push(`<span style="color:var(--amber)">Not in authorized_keys now, so it can't log in (removed by hand, the administrator step never ran, or another key took this id).</span>`);
  else if (c.authorized === null) flags.push(`<span style="color:var(--sub)">Couldn't read authorized_keys to confirm it can log in (needs administrator rights).</span>`);
  else if (!c.removal_pending) flags.push(`<span style="color:var(--green)">Can log in</span>`);
  const forget = c.removal_pending && c.recorded ? ` <button type="button" data-act="forget" data-i="${i}">I ran it, remove from list</button>` : "";
  return `<div class="pair-client" style="border:1px solid var(--surface1);border-radius:6px;padding:6px 8px;display:grid;gap:2px">
    <div style="display:flex;gap:6px;align-items:baseline"><b style="flex:1">${esc(c.label)}</b><span style="color:var(--sub)">${esc(kind)}</span></div>
    <div>id ${esc(c.peer_id)} · key <code>${esc(c.fingerprint)}</code></div>
    <div>Paired: ${esc(when)}</div>
    ${flags.join("<br>")}
    <div style="display:flex;gap:6px;justify-content:flex-end"><button type="button" data-act="revoke" data-i="${i}">Revoke…</button>${forget}</div>
    <div class="pair-client-out" data-i="${i}"></div>
  </div>`;
}

export function initPair(addDlg: HTMLDialogElement, onAdded: (m: Machine, replaced: string[]) => void): () => void {
  const android = isAndroidUA(navigator.userAgent);
  const nav = navigator as Navigator & { share?: (d: { title?: string; text?: string }) => Promise<void> };
  const canShare = typeof nav.share === "function"; // Web Share; Android System WebView usually lacks it -> copy
  const dlg = document.createElement("dialog");
  dlg.id = "pairdlg";
  dlg.innerHTML = `
    <div style="${android ? "width:calc(100vw - 80px)" : "min-width:420px"};max-width:560px;display:grid;gap:8px;overflow-wrap:anywhere">
      <h3 style="margin:0">Pair device</h3>
      <div><b>1. Show this ${android ? "device" : "PC"}'s code</b></div>
      ${android
        ? `<div style="display:flex;gap:6px;align-items:center"><span style="flex:1;font-size:12px;color:var(--sub)">Give this code to the computer this device will connect to.</span><button id="pair-make" type="button">Generate code</button></div>`
        : `<div style="display:flex;gap:6px"><input id="pair-target" placeholder="this PC as the peer reaches it: user@100.x.y.z" style="flex:1"><button id="pair-make" type="button">Generate code</button></div>
      <div id="pair-notes" style="font-size:12px;color:#c80"></div>`}
      <div id="pair-local" style="font-size:12px"></div>
      <div><b>2. Enter ${android ? "the computer's" : "a"} code</b></div>
      <textarea id="pair-code" rows="3" placeholder="wooloo-pair-v1:..." style="width:100%"></textarea>
      <button id="pair-review" type="button">Review</button>
      <div id="pair-info" style="font-size:12px"></div>
      <div id="pair-issues" style="display:grid;gap:6px;font-size:12px"></div>
      ${android ? "" : `<label id="pair-inc" style="display:none;font-size:12px"><input id="pair-incbox" type="checkbox" checked> Add an Include line to ~/.ssh/config so plain ssh also knows this peer</label>`}
      <div style="display:flex;gap:6px;justify-content:flex-end"><button id="pair-accept" type="button" disabled>Accept pairing</button><button id="pair-close" type="button">Close</button></div>
      ${android ? "" : `<div style="display:flex;align-items:baseline;gap:6px;margin-top:6px;border-top:1px solid var(--surface1);padding-top:8px"><b style="flex:1">3. Devices that can log in to this PC</b><button id="pair-list-refresh" type="button">Refresh</button></div>
      <div id="pair-list" style="display:grid;gap:6px;font-size:12px;max-height:280px;overflow-y:auto"></div>`}
    </div>`;
  document.body.appendChild(dlg);
  const q = <T extends HTMLElement>(id: string) => dlg.querySelector<T>("#" + id)!;
  const local = q("pair-local"), info = q("pair-info"), issuesEl = q("pair-issues"), accept = q<HTMLButtonElement>("pair-accept");
  const fail = (el: HTMLElement, e: unknown) => { el.innerHTML = `<span style="color:#c33;white-space:pre-wrap">${esc(errText(e))}</span>`; };

  const prefill = async () => {
    if (android) return; // pair_defaults autodetects this PC's sshd user/host: a phone has no sshd
    try {
      const d = await call<Defaults>("pair_defaults", {});
      const box = q<HTMLInputElement>("pair-target");
      if (!box.value) box.value = d.target;
      q("pair-notes").innerHTML = d.notes.map((n) => esc(n)).join("<br>");
    } catch (e) { q("pair-notes").textContent = errText(e); }
  };

  q("pair-make").addEventListener("click", async () => {
    try {
      if (android) {
        const r = await call<ClientLocalInfo>("pair_local_client_info", {});
        local.innerHTML = `Send this code to the computer (and compare the fingerprint there):<br><textarea id="pair-mycode" readonly rows="3" style="width:100%">${esc(r.code)}</textarea>
          <div style="display:flex;gap:6px;align-items:center"><span style="flex:1">${esc(r.label)} · key ${esc(r.public_fp)}</span><button id="pair-share" type="button">${canShare ? "Share" : "Copy code"}</button></div>
          <div id="pair-shared" style="color:var(--green)"></div>`;
        q("pair-share").addEventListener("click", async () => {
          const out = q("pair-shared");
          if (canShare) {
            try { await nav.share!({ title: "wooloo pairing code", text: r.code }); out.textContent = ""; return; }
            catch (e) { if (e instanceof Error && e.name === "AbortError") return; /* other failure: copy instead */ }
          }
          out.textContent = (await copyText(r.code, q<HTMLTextAreaElement>("pair-mycode"))) ? "Copied. Paste it into Pair device on the computer." : "Select the code above and copy it.";
        });
      } else {
        const r = await call<LocalInfo>("pair_local_info", { target: q<HTMLInputElement>("pair-target").value });
        local.innerHTML = `Send this code to the other device (and compare fingerprints there):<br><textarea readonly rows="3" style="width:100%">${esc(r.code)}</textarea>key ${esc(r.public_fp)}<br>host ${esc(r.host_fp)}<br>Herdr: ${esc(r.herdr_path ?? "not found")}`;
      }
    } catch (e) { fail(local, e); }
  });

  // Accept is enabled only after a successful review AND once every warning's checkbox is ticked.
  let reviewed = "";
  let issues: ReviewIssue[] = [];
  const gate = () => {
    // Only a "conflict" issue (a known, specific replacement) gates Accept; "unavailable" (couldn't check) is
    // warn-only and has no checkbox to tick.
    const acked = issues.filter((i) => i.tone === "conflict").every((i) => dlg.querySelector<HTMLInputElement>(`#pair-ack-${i.key}`)?.checked === true);
    accept.disabled = !reviewed || !acked;
    accept.textContent = !reviewed ? "Accept pairing" : issues.some((i) => i.tone === "conflict") ? "Replace and accept" : issues.length ? "Accept anyway" : "Accept pairing";
    accept.style.cssText = reviewed && issues.length ? "border:1px solid var(--red);color:var(--red)" : "";
  };
  const resetReview = () => { reviewed = ""; issues = []; issuesEl.innerHTML = ""; gate(); };

  q("pair-review").addEventListener("click", async () => {
    resetReview();
    info.innerHTML = "";
    const code = q<HTMLTextAreaElement>("pair-code").value.trim();
    try {
      const r = await call<Review>("pair_review", { code });
      info.innerHTML = reviewHtml(r, android);
      issues = reviewIssues(r);
      issuesEl.innerHTML = issuesHtml(issues);
      for (const i of issues) { if (i.tone === "conflict") q<HTMLInputElement>(`pair-ack-${i.key}`).addEventListener("change", gate); }
      if (!android) q("pair-inc").style.display = r.kind === "full" ? "block" : "none"; // a client code writes no ssh config
      reviewed = code;
      gate();
    } catch (e) { fail(info, e); }
  });
  q("pair-code").addEventListener("input", () => { if (reviewed) { resetReview(); info.innerHTML = "Code changed: review it again."; } });

  accept.addEventListener("click", async () => {
    if (!reviewed) return;
    accept.disabled = true;
    try {
      const r = await call<Accepted>("pair_accept", { code: reviewed, include_ssh_config: android ? false : q<HTMLInputElement>("pair-incbox").checked });
      if (r.machine) onAdded(r.machine, r.replaced ?? []); // null for a client (phone) code: no machine row
      resetReview();
      info.innerHTML = r.needs_elevation
        ? elevationHtml("pair", "One more step: allow the other device to log in to this PC", r.authorized_keys_path ?? "", r.elevation_reason, r.elevated_commands ?? "",
          "What it does: adds one key line, limited to Herdr bridge commands, to that file (skipped if already there) and sets the file permissions sshd requires. Nothing else changes.")
        : esc(acceptedText(r, android));
      wireCopy(info, "pair", r.elevated_commands ?? "");
      void loadClients();
    } catch (e) { fail(info, e); gate(); }
  });

  // ---- 3. Devices that can log in to this PC. Desktop only: a phone hosts nothing (list_paired_clients is
  // always [] there and remove_paired_client errors).
  let clients: ClientEntry[] = [];
  const listEl = android ? null : q("pair-list");
  async function loadClients() {
    if (!listEl) return;
    try {
      clients = await call<ClientEntry[]>("list_paired_clients", {});
      listEl.innerHTML = clients.length ? clients.map(clientEntryHtml).join("") : `<span style="color:var(--sub)">No paired devices can log in to this PC.</span>`;
    } catch (e) { fail(listEl, e); }
  }
  if (listEl) {
    q("pair-list-refresh").addEventListener("click", () => void loadClients());
    listEl.addEventListener("click", async (ev) => {
      const b = (ev.target as HTMLElement).closest<HTMLButtonElement>("button[data-act]");
      if (!b) return;
      const i = Number(b.dataset.i), c = clients[i];
      const out = listEl.querySelector<HTMLElement>(`.pair-client-out[data-i="${i}"]`);
      if (!c || !out) return;
      if (b.dataset.act === "revoke") {
        if (b.dataset.armed !== "1") { // two clicks: revoking cuts off that device's access
          b.dataset.armed = "1"; b.textContent = `Really revoke ${c.label}?`; b.style.cssText = "border:1px solid var(--red);color:var(--red)";
          return;
        }
        b.disabled = true;
        try {
          const r = await call<Removed>("remove_paired_client", { peer_id: c.peer_id });
          if (r.needs_elevation) {
            const p = `pair-rm-${i}`;
            out.innerHTML = elevationHtml(p, `One more step: remove ${c.label}'s key from this PC`, r.authorized_keys_path, r.elevation_reason, r.elevated_commands ?? "",
              "What it does: removes every key line for this device id from that file and re-applies the file permissions sshd requires. Nothing else changes. wooloo can't check that file afterwards without administrator rights, so the device stays listed until you confirm below.")
              + `<div style="display:flex;justify-content:flex-end;margin-top:6px"><button type="button" data-act="forget" data-i="${i}">I ran it, remove from list</button></div>`;
            wireCopy(out, p, r.elevated_commands ?? "");
            b.disabled = false; b.dataset.armed = ""; b.textContent = "Revoke…"; b.style.cssText = "";
          } else {
            await loadClients();
            const n = r.removed_lines;
            listEl.insertAdjacentHTML("afterbegin", `<div style="color:var(--green)">${esc(`Revoked ${c.label}: removed ${n} key line${n === 1 ? "" : "s"}${n === 0 ? " (none were in authorized_keys)" : ""}.`)}</div>`);
          }
        } catch (e) { fail(out, e); b.disabled = false; }
      } else if (b.dataset.act === "forget") {
        b.disabled = true;
        try {
          const had = await call<boolean>("forget_paired_client", { peer_id: c.peer_id });
          await loadClients();
          if (!had) listEl.insertAdjacentHTML("afterbegin", `<div style="color:var(--sub)">${esc(`${c.label} had no saved record. If it is still listed, its key is still in authorized_keys.`)}</div>`);
        }
        catch (e) { fail(out, e); b.disabled = false; }
      }
    });
  }

  q("pair-close").addEventListener("click", () => dlg.close());

  const open = () => { if (addDlg.open) addDlg.close(); dlg.showModal(); void prefill(); void loadClients(); };
  const btn = document.createElement("button");
  btn.type = "button";
  btn.textContent = "Pair device…";
  btn.addEventListener("click", open);
  (addDlg.querySelector("form") ?? addDlg).appendChild(btn);
  return open;
}
