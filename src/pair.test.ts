import { describe, expect, it } from "vitest";
import { acceptedText, clientEntryHtml, errText, isAndroidUA, issuesHtml, reviewHtml, reviewIssues, type ClientEntry, type ConflictCheck, type Review } from "./pair";

const clear: ConflictCheck = { status: "clear", message: null, existing_fingerprints: [], needs_elevation: false };
const na: ConflictCheck = { status: "not_applicable", message: null, existing_fingerprints: [], needs_elevation: false };
const conflict = (message: string | null): ConflictCheck => ({ status: "conflict", message, existing_fingerprints: ["SHA256:old"], needs_elevation: false });
const unavailable = (message: string | null, needs_elevation = true): ConflictCheck => ({ status: "unavailable", message, existing_fingerprints: [], needs_elevation });

const full: Review = {
  kind: "full", label: "Mac", peer_id: "mac", public_fp: "SHA256:key", target: "me@100.1.2.3", session: "default", herdr_version: "0.5.0",
  host_fp: "SHA256:host", admin: false, authorized_keys_path: "C:\\Users\\me\\.ssh\\authorized_keys", herdr_path: "C:\\herdr.exe", conflict: clear, host_conflict: clear,
};
const client: Review = { ...full, kind: "client", label: "Pixel 9 Pro XL", peer_id: "pixel-9-pro-xl", target: null, session: null, herdr_version: null, host_fp: null, host_conflict: na };

describe("reviewIssues", () => {
  it("is empty when both halves are clear or not applicable", () => {
    expect(reviewIssues(full)).toEqual([]);
    expect(reviewIssues(client)).toEqual([]);
  });
  it("renders the server-half conflict message prominently", () => {
    const issues = reviewIssues({ ...client, conflict: conflict("This PC already lets a different key log in as 'pixel-9-pro-xl'.") });
    expect(issues).toHaveLength(1);
    expect(issues[0]).toMatchObject({ key: "conflict", tone: "conflict" });
    const html = issuesHtml(issues);
    expect(html).toContain("This PC already lets a different key log in as &#39;pixel-9-pro-xl&#39;.");
    expect(html).toContain('id="pair-ack-conflict"');
    expect(html).toContain("SHA256:old");
    expect(html).toContain('role="alert"');
  });
  it("renders an unavailable check with its reason, never as clear, and never gates Accept with a checkbox", () => {
    const issues = reviewIssues({ ...full, conflict: unavailable("Couldn't check ... needs administrator rights.") });
    expect(issues).toEqual([expect.objectContaining({ key: "conflict", tone: "unavailable", needs_elevation: true })]);
    const html = issuesHtml(issues);
    expect(html).toContain("Couldn&#39;t check ... needs administrator rights.");
    expect(html).toContain("administrator");
    expect(html).not.toContain('id="pair-ack-conflict"');
  });
  it("shows BOTH warnings when both halves report; only the conflict one needs acknowledgement", () => {
    const issues = reviewIssues({ ...full, conflict: unavailable("server half text"), host_conflict: conflict("client half text") });
    expect(issues.map((i) => i.key)).toEqual(["conflict", "host_conflict"]);
    const html = issuesHtml(issues);
    expect(html).toContain("server half text");
    expect(html).toContain("client half text");
    expect(html).not.toContain('id="pair-ack-conflict"');
    expect(html).toContain('id="pair-ack-host_conflict"');
  });
  it("fails closed: a missing message or an unknown status still warns", () => {
    const odd = { ...full.conflict, status: "weird" } as unknown as ConflictCheck;
    const issues = reviewIssues({ ...full, conflict: conflict(null), host_conflict: odd });
    expect(issues).toHaveLength(2);
    expect(issues[0].message).toMatch(/replaces an existing pairing/);
    expect(issues[1]).toMatchObject({ tone: "unavailable" });
    expect(issues[1].message).toMatch(/Couldn't check/);
  });
  it("escapes the message", () => {
    expect(issuesHtml(reviewIssues({ ...full, conflict: conflict("<script>x</script>") }))).not.toContain("<script>");
  });
});

describe("reviewHtml", () => {
  it("omits null rows for a client code and says it can't be connected to", () => {
    const h = reviewHtml(client, false);
    expect(h).toContain("a device that wants to connect TO this computer. It cannot be connected to.");
    expect(h).not.toMatch(/null|undefined/);
    expect(h).not.toContain("host ");
    expect(h).not.toContain("session");
    expect(h).toContain("SHA256:key");
  });
  it("keeps the full-code rows", () => {
    const h = reviewHtml(full, false);
    for (const s of ["me@100.1.2.3", "session default", "herdr 0.5.0", "host SHA256:host", "authorized_keys"]) expect(h).toContain(s);
  });
  it("on Android (no server half) does not mention authorized_keys or the local Herdr", () => {
    const h = reviewHtml({ ...full, authorized_keys_path: null, herdr_path: null }, true);
    expect(h).not.toContain("authorized_keys");
    expect(h).not.toContain("Herdr:");
    expect(h).toContain("pins its host key");
  });
});

describe("misc", () => {
  it("acceptedText uses the label, with or without a machine", () => {
    expect(acceptedText({ kind: "client", label: "Pixel" }, false)).toBe("Paired: Pixel can now connect to this PC.");
    expect(acceptedText({ kind: "full", label: "Mac" }, false)).toBe("Paired with Mac.");
  });
  it("errText shows plain command errors as text, not JSON", () => {
    const cantHost = "this device can't host connections: it can only connect to a computer.";
    expect(errText(cantHost)).toBe(cantHost);
    expect(errText(new Error("boom"))).toBe("boom");
    expect(errText({ message: "m" })).toBe("m");
  });
  it("detects the Android webview", () => {
    expect(isAndroidUA("Mozilla/5.0 (Linux; Android 16; Pixel 9 Pro XL Build/X; wv) AppleWebKit/537.36")).toBe(true);
    expect(isAndroidUA("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Edg/140")).toBe(false);
  });
  it("clientEntryHtml shows kind, state flags and the forget button only when pending", () => {
    const base: ClientEntry = { peer_id: "pixel", label: "Pixel", kind: "client", fingerprint: "SHA256:fp", paired_at_ms: 1764700000000, authorized: true, removal_pending: false, recorded: true };
    const ok = clientEntryHtml(base, 0);
    expect(ok).toContain("Phone");
    expect(ok).toContain("Can log in");
    expect(ok).toContain('data-act="revoke"');
    expect(ok).not.toContain('data-act="forget"');
    const pending = clientEntryHtml({ ...base, removal_pending: true, authorized: null }, 1);
    expect(pending).toContain("Removal pending");
    expect(pending).toContain('data-act="forget"');
    expect(clientEntryHtml({ ...base, authorized: false }, 2)).toContain("Not in authorized_keys");
    const old = clientEntryHtml({ ...base, kind: null, recorded: false, paired_at_ms: null, label: "oldpc" }, 3);
    expect(old).toContain("paired before this list existed");
    expect(old).toContain("Paired: unknown");
    expect(old).toContain('data-act="revoke"');
  });
});
