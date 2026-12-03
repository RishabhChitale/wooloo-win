import type { PaneSurface, SurfaceEvent } from "./types";
import { selectionText } from "./selection";
import { Composer } from "./compose";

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
  private composer: Composer;
  private panes: PaneChat[] = [];
  private ids: string[] = [];
  private focused: string | null = null;

  constructor(private cb: ChatCallbacks) {
    this.el = document.createElement("div");
    this.el.id = "chat";
    this.el.hidden = true;
    this.headEl = document.createElement("div"); this.headEl.id = "chat-head";
    this.toggleEl = document.createElement("div"); this.toggleEl.id = "chat-toggle";
    this.headEl.appendChild(this.toggleEl);
    this.listEl = document.createElement("div"); this.listEl.id = "chat-list";
    this.composer = new Composer({
      send: (text) => {
        if (!this.focused) return;
        this.chatOf(this.focused).bubbles.push({ who: "me", text, at: Date.now() });
        this.cb.send(this.focused, text);
        this.renderList();
      },
      attach: (f) => {
        if (!this.focused) return;
        this.chatOf(this.focused).bubbles.push({ who: "me", text: `\u{1F4CE} ${f.name}`, at: Date.now() });
        this.cb.attach(this.focused, f);
        this.renderList();
      },
    });
    this.el.append(this.headEl, this.listEl, this.composer.el);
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
