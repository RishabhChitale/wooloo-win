import type { PaneSurface, SurfaceEvent } from "./types";
import { selectionText } from "./selection";

// Phone product shape (docs/android-sync.md §10): a chat view, not a ported terminal. One pane visible at a
// time; incoming "bubbles" come from the cheap agent_status JSON field settling on "idle" with new text, not
// from ANSI/heuristic text parsing. No canvas, no continuous redraw: the only per-frame work is a cheap
// row-join of the latest cell grid, and only while idle -- this is what keeps RAM near nothing compared to
// the desktop's live cell-grid renderer. Gated on "currently idle" rather than a captured working->idle edge,
// since a fast turn can flip back to idle between two snapshot polls and the edge is never observed.

interface Bubble { who: "me" | "agent"; text: string; at: number }

interface PaneChat { bubbles: Bubble[]; lastAgentText: string }

export interface ChatCallbacks {
  /** Send text to a pane: types it, then submits (paste + Enter), matching the existing input primitives. */
  send(paneId: string, text: string): void;
  attach(paneId: string, file: File): void;
}

function extractText(surf: PaneSurface): string {
  return selectionText(surf.rows_data, { x: 0, y: 0 }, { x: surf.cols - 1, y: surf.rows - 1 }).replace(/\n+$/, "");
}

/** One pane visible at a time, chat-bubble style, with a toggle between panes (commander / second-commander in
 *  the common 2-pane case) and a compose bar (text + camera/photo/file). */
export class ChatView {
  readonly el: HTMLDivElement;
  private headEl: HTMLDivElement;
  private toggleEl: HTMLDivElement;
  private listEl: HTMLDivElement;
  private inputEl: HTMLTextAreaElement;
  private chips: HTMLDivElement;
  private panes: PaneChat[] = [];
  private ids: string[] = [];
  private focused: string | null = null;
  private pendingFiles: File[] = [];

  constructor(private cb: ChatCallbacks) {
    this.el = document.createElement("div");
    this.el.id = "chat";
    this.el.hidden = true;
    this.headEl = document.createElement("div"); this.headEl.id = "chat-head";
    this.toggleEl = document.createElement("div"); this.toggleEl.id = "chat-toggle";
    this.headEl.appendChild(this.toggleEl);
    this.listEl = document.createElement("div"); this.listEl.id = "chat-list";
    const compose = document.createElement("form"); compose.id = "compose";
    const attBtn = (id: string, label: string, title: string, accept: string, capture?: string) => {
      const input = document.createElement("input");
      input.type = "file"; input.id = id; input.accept = accept; input.hidden = true;
      if (capture) input.setAttribute("capture", capture);
      input.addEventListener("change", () => { if (input.files?.[0]) this.queueFile(input.files[0]); input.value = ""; });
      const btn = document.createElement("button");
      btn.type = "button"; btn.className = "att-btn"; btn.title = title; btn.textContent = label;
      btn.addEventListener("click", () => input.click());
      return [input, btn] as const;
    };
    const [camIn, camBtn] = attBtn("att-camera", "\u{1F4F7}", "Camera", "image/*", "environment");
    const [picIn, picBtn] = attBtn("att-photo", "\u{1F5BC}", "Photo library", "image/*");
    const [fileIn, fileBtn] = attBtn("att-file", "\u{1F4CE}", "File", "*/*");
    this.chips = document.createElement("div"); this.chips.id = "att-chips"; this.chips.hidden = true;
    this.inputEl = document.createElement("textarea");
    this.inputEl.id = "compose-input"; this.inputEl.rows = 1; this.inputEl.placeholder = "Message";
    this.inputEl.addEventListener("input", () => this.autosize());
    this.inputEl.addEventListener("keydown", (e) => {
      if (e.key === "Enter" && !e.shiftKey) { e.preventDefault(); this.submit(); }
    });
    const sendBtn = document.createElement("button");
    sendBtn.type = "submit"; sendBtn.id = "send-btn"; sendBtn.textContent = "➤"; sendBtn.title = "Send";
    compose.append(camBtn, picBtn, fileBtn, camIn, picIn, fileIn, this.inputEl, sendBtn);
    compose.addEventListener("submit", (e) => { e.preventDefault(); this.submit(); });
    this.el.append(this.headEl, this.listEl, this.chips, compose);
  }

  private autosize() {
    this.inputEl.style.height = "auto";
    this.inputEl.style.height = `${Math.min(120, this.inputEl.scrollHeight)}px`;
  }

  private queueFile(f: File) {
    this.pendingFiles.push(f);
    this.renderChips();
  }

  private renderChips() {
    this.chips.replaceChildren();
    this.chips.hidden = this.pendingFiles.length === 0;
    this.pendingFiles.forEach((f, i) => {
      const c = document.createElement("span"); c.className = "chip";
      c.textContent = f.name;
      const x = document.createElement("button"); x.type = "button"; x.textContent = "✕";
      x.addEventListener("click", () => { this.pendingFiles.splice(i, 1); this.renderChips(); });
      c.appendChild(x);
      this.chips.appendChild(c);
    });
  }

  private submit() {
    if (!this.focused) return;
    const text = this.inputEl.value.trim();
    const files = this.pendingFiles.splice(0, this.pendingFiles.length);
    this.renderChips();
    if (!text && files.length === 0) return;
    const chat = this.chatOf(this.focused);
    for (const f of files) {
      chat.bubbles.push({ who: "me", text: `\u{1F4CE} ${f.name}`, at: Date.now() });
      this.cb.attach(this.focused, f);
    }
    if (text) {
      chat.bubbles.push({ who: "me", text, at: Date.now() });
      this.cb.send(this.focused, text);
    }
    this.inputEl.value = ""; this.autosize();
    this.renderList();
  }

  private chatOf(id: string): PaneChat {
    const i = this.ids.indexOf(id);
    return this.panes[i];
  }

  /** The pane set for the current tab (ids in tab order); first two map to the common commander /
   *  second-commander case, extra panes just get numbered. Preserves each pane's bubble history across calls. */
  setPanes(ids: string[]) {
    if (ids.length === this.ids.length && ids.every((id, i) => id === this.ids[i])) return;
    const old = new Map(this.ids.map((id, i) => [id, this.panes[i]]));
    this.ids = ids.slice();
    this.panes = ids.map((id) => old.get(id) ?? { bubbles: [], lastAgentText: "" });
    if (!this.focused || !ids.includes(this.focused)) this.focused = ids[0] ?? null;
    this.renderToggle();
    this.renderList();
  }

  private labelFor(i: number): string {
    return i === 0 ? "Commander" : i === 1 ? "Second commander" : `Pane ${i + 1}`;
  }

  private renderToggle() {
    this.toggleEl.replaceChildren();
    if (this.ids.length <= 1) return;
    this.ids.forEach((id, i) => {
      const b = document.createElement("button");
      b.className = "chat-tab" + (id === this.focused ? " active" : "");
      b.textContent = this.labelFor(i);
      b.addEventListener("click", () => { this.focused = id; this.renderToggle(); this.renderList(); });
      this.toggleEl.appendChild(b);
    });
  }

  private renderList() {
    this.listEl.replaceChildren();
    const chat = this.focused ? this.chatOf(this.focused) : undefined;
    if (!chat || chat.bubbles.length === 0) {
      const e = document.createElement("div"); e.className = "chat-empty";
      e.textContent = "No messages yet";
      this.listEl.appendChild(e);
      return;
    }
    for (const b of chat.bubbles.slice(-50)) {
      const d = document.createElement("div");
      d.className = `bubble ${b.who}`;
      d.textContent = b.text;
      this.listEl.appendChild(d);
    }
    this.listEl.scrollTop = this.listEl.scrollHeight;
  }

  /** Feed the latest frame for every pane in the current tab; extracts a new agent bubble whenever the pane
   *  is idle and its text changed, discarding the cell grid immediately after. */
  update(ev: SurfaceEvent, statusOf: (paneId: string) => string | undefined) {
    let changed = false;
    for (const p of ev.panes) {
      const chat = this.chatOf(p.pane_id);
      if (!chat) continue;
      if (statusOf(p.pane_id) !== "idle") continue;
      const text = extractText(p);
      if (text && text !== chat.lastAgentText) {
        chat.lastAgentText = text;
        chat.bubbles.push({ who: "agent", text, at: Date.now() });
        if (p.pane_id === this.focused) changed = true;
      }
    }
    if (changed) this.renderList();
  }

  show() { this.el.hidden = false; }
  hide() { this.el.hidden = true; }
}
