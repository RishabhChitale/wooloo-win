export interface ComposeCallbacks {
  send(text: string): void;
  attach(file: File): void;
}

let nextId = 0;
const id = () => `composer-${nextId++}`;

/** Text + camera/photo/file compose bar, shared by the chat view and the phone terminal view's own composer
 *  (docs/android-sync.md): both just type-and-submit into whichever pane is currently focused. */
export class Composer {
  readonly el: HTMLFormElement;
  private inputEl: HTMLTextAreaElement;
  private chips: HTMLDivElement;
  private pendingFiles: File[] = [];

  constructor(private cb: ComposeCallbacks, placeholder = "Message") {
    this.el = document.createElement("form");
    this.el.className = "composer";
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
    const prefix = id();
    const [camIn, camBtn] = attBtn(`${prefix}-camera`, "\u{1F4F7}", "Camera", "image/*", "environment");
    const [picIn, picBtn] = attBtn(`${prefix}-photo`, "\u{1F5BC}", "Photo library", "image/*");
    const [fileIn, fileBtn] = attBtn(`${prefix}-file`, "\u{1F4CE}", "File", "*/*");
    this.chips = document.createElement("div"); this.chips.className = "att-chips"; this.chips.hidden = true;
    this.inputEl = document.createElement("textarea");
    this.inputEl.className = "composer-input"; this.inputEl.rows = 1; this.inputEl.placeholder = placeholder;
    this.inputEl.addEventListener("input", () => this.autosize());
    this.inputEl.addEventListener("keydown", (e) => {
      if (e.key === "Enter" && !e.shiftKey) { e.preventDefault(); this.submit(); }
    });
    const sendBtn = document.createElement("button");
    sendBtn.type = "submit"; sendBtn.className = "composer-send"; sendBtn.textContent = "➤"; sendBtn.title = "Send";
    this.el.append(camBtn, picBtn, fileBtn, camIn, picIn, fileIn, this.inputEl, sendBtn);
    this.el.addEventListener("submit", (e) => { e.preventDefault(); this.submit(); });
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
    const text = this.inputEl.value.trim();
    const files = this.pendingFiles.splice(0, this.pendingFiles.length);
    this.renderChips();
    if (!text && files.length === 0) return;
    for (const f of files) this.cb.attach(f);
    if (text) this.cb.send(text);
    this.inputEl.value = ""; this.autosize();
  }
}
