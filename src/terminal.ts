import type { Cell, PaneSurface, RGB } from "./types";
import { batchRow, fontFor, rgbCss } from "./runs";
import { isSelected, normalizeSel, selectionText, type CellPos } from "./selection";
import { theme } from "./theme";
import { snapCellSize } from "./cell";

export const FONT_FAMILY = '"Cascadia Mono", Consolas, "SF Mono", Menlo, monospace';
export const FONT_PX = 14;

const hex = (h: string): RGB => [parseInt(h.slice(1, 3), 16), parseInt(h.slice(3, 5), 16), parseInt(h.slice(5, 7), 16)];
export const DEF_FG = hex(theme.foreground);
export const DEF_BG = hex(theme.background);

export interface CellSize { w: number; h: number }

/** One visual row of a soft-wrapped logical row: `start` is its first logical column, `cells` its content. */
export interface WrapSeg { start: number; cells: Cell[] }

const isBlank = (c: Cell) => !c.ch || c.ch === " ";

/** Breaks `row` into `WrapSeg`s at most `width` cells wide, at word boundaries where possible (trailing
 *  blanks -- the normal padding out to the pane's real width -- are dropped first so they don't balloon into
 *  dozens of empty wrapped lines). Only a single token wider than `width` on its own is hard-split mid-word. */
export function wordWrap(row: Cell[], width: number): WrapSeg[] {
  let end = row.length;
  while (end > 0 && isBlank(row[end - 1])) end--;
  if (end === 0) return [{ start: 0, cells: [] }];
  const segs: WrapSeg[] = [];
  let lineStart = 0, i = 0;
  while (i < end) {
    const blank = isBlank(row[i]);
    let j = i;
    while (j < end && isBlank(row[j]) === blank) j++;
    if (j - lineStart > width) {
      if (i > lineStart) { segs.push({ start: lineStart, cells: row.slice(lineStart, i) }); lineStart = i; }
      while (j - lineStart > width) {
        segs.push({ start: lineStart, cells: row.slice(lineStart, lineStart + width) });
        lineStart += width;
      }
    }
    i = j;
  }
  if (lineStart < end) segs.push({ start: lineStart, cells: row.slice(lineStart, end) });
  return segs;
}

let measured: (CellSize & { dpr: number }) | null = null;
/** Cell size in CSS px, snapped to whole device pixels and re-measured when the display scale changes. */
export function measureCell(): CellSize {
  const dpr = window.devicePixelRatio || 1;
  if (measured && measured.dpr === dpr) return measured;
  const c = document.createElement("canvas").getContext("2d")!;
  c.font = fontFor({ bold: false, italic: false }, FONT_PX, FONT_FAMILY);
  measured = { dpr, ...snapCellSize(c.measureText("M").width, FONT_PX, dpr) };
  return measured;
}
// The first measurement can happen before the terminal font has loaded; measure again once fonts are ready.
if (typeof document !== "undefined" && document.fonts?.ready) {
  void document.fonts.ready.then(() => { measured = null; window.dispatchEvent(new Event("resize")); });
}

export interface PaneCallbacks {
  focus(): void;
  paste(text: string): void;
  scroll(lines: number): void;
}

/** One pane: a canvas that draws the latest cell grid, with selection, cursor and wheel/touch scrollback. */
export class PaneView {
  readonly el: HTMLDivElement;
  private canvas = document.createElement("canvas");
  private ctx = this.canvas.getContext("2d", { alpha: false })!; // opaque: allows sharper subpixel text
  private surf: PaneSurface | null = null;
  private sel: [CellPos, CellPos] | null = null;
  private anchor: CellPos | null = null;
  private wheelAcc = 0;
  private touchY: number | null = null;
  private touchAcc = 0;
  private wrapCols: number | null = null;
  focused = false;

  constructor(readonly paneId: string, private cb: PaneCallbacks) {
    this.el = document.createElement("div");
    this.el.className = "pane";
    this.el.appendChild(this.canvas);
    this.el.addEventListener("mousedown", (e) => this.onDown(e));
    window.addEventListener("mousemove", this.onMove);
    window.addEventListener("mouseup", this.onUp);
    this.el.addEventListener("wheel", (e) => this.onWheel(e), { passive: false });
    // Touch has no wheel events: a one-finger vertical drag is scrollback instead (not text selection --
    // phone input goes through the compose bar, not touch-drag select), mirroring onWheel's own accumulator.
    this.el.addEventListener("touchstart", this.onTouchStart, { passive: false });
    this.el.addEventListener("touchmove", this.onTouchMove, { passive: false });
    this.el.addEventListener("touchend", this.onTouchEnd);
    this.el.addEventListener("touchcancel", this.onTouchEnd);
  }

  destroy() {
    window.removeEventListener("mousemove", this.onMove);
    window.removeEventListener("mouseup", this.onUp);
    this.el.remove();
  }

  setFocused(f: boolean) { this.focused = f; this.el.classList.toggle("focused", f); this.draw(); }

  update(s: PaneSurface, totalCols: number, totalRows: number) {
    this.surf = s;
    const st = this.el.style;
    st.left = `${(s.x / totalCols) * 100}%`;
    st.top = `${(s.y / totalRows) * 100}%`;
    st.width = `${(s.cols / totalCols) * 100}%`;
    st.height = `${(s.rows / totalRows) * 100}%`;
    this.draw();
  }

  /** Phone, one pane full-screen: soft-wraps a logical row onto extra visual rows instead of clipping it when
   *  it's wider than `cols` -- a client-side rendering choice only (the real pane, and whatever else is
   *  viewing the same tab, e.g. the desktop, is never resized or otherwise touched by this). `null` (desktop's
   *  default) renders exactly one visual row per logical row, same as before this existed. */
  setWrapCols(cols: number | null) {
    if (this.wrapCols === cols) return;
    this.wrapCols = cols;
    this.draw();
  }

  /** Per logical row, its word-wrapped visual segments, and which visual row each starts at (`vStart[y]`) --
   *  shared by draw() and cellAt() so a pointer position maps back to the same logical cell draw() put there.
   *  Identity (one segment per row, `vStart[y] = y`) when wrapping is off. */
  private wrapMap(): { cols: number; vStart: number[]; segs: WrapSeg[][]; total: number } {
    const s = this.surf;
    if (!s) return { cols: 1, vStart: [], segs: [], total: 0 };
    const cols = this.wrapCols && this.wrapCols > 0 && this.wrapCols < s.cols ? this.wrapCols : s.cols;
    const wrap = cols < s.cols;
    const vStart: number[] = [];
    const segs: WrapSeg[][] = [];
    let total = 0;
    for (const row of s.rows_data) {
      const rowSegs = wrap ? wordWrap(row, cols) : [{ start: 0, cells: row }];
      segs.push(rowSegs);
      vStart.push(total);
      total += rowSegs.length;
    }
    return { cols, vStart, segs, total };
  }

  private cellAt(e: MouseEvent): CellPos {
    const r = this.canvas.getBoundingClientRect();
    const { w, h } = measureCell();
    const s = this.surf;
    const { vStart, segs, total } = this.wrapMap();
    const vx = Math.floor((e.clientX - r.left) / w);
    const visRow = Math.max(0, Math.min(total - 1, Math.floor((e.clientY - r.top) / h)));
    let y = 0;
    for (let i = vStart.length - 1; i >= 0; i--) { if (vStart[i] <= visRow) { y = i; break; } }
    const seg = segs[y]?.[visRow - vStart[y]] ?? { start: 0, cells: [] };
    const x = seg.start + Math.max(0, vx);
    return { x: Math.max(0, Math.min((s?.cols ?? 1) - 1, x)), y: Math.max(0, Math.min((s?.rows ?? 1) - 1, y)) };
  }

  private onDown(e: MouseEvent) {
    if (e.button !== 0) return;
    this.cb.focus();
    this.anchor = this.cellAt(e);
    this.sel = null;
    this.draw();
  }
  private onMove = (e: MouseEvent) => {
    if (!this.anchor) return;
    const p = this.cellAt(e);
    this.sel = p.x === this.anchor.x && p.y === this.anchor.y ? null : normalizeSel(this.anchor, p);
    this.draw();
  };
  private onUp = () => { this.anchor = null; };

  private onWheel(e: WheelEvent) {
    e.preventDefault();
    const { h } = measureCell();
    const unit = e.deltaMode === 1 ? 1 : e.deltaMode === 2 ? (this.surf?.rows ?? 24) : h;
    this.wheelAcc += (-e.deltaY / unit); // wheel up (negative deltaY) => positive = older output
    const lines = Math.trunc(this.wheelAcc);
    if (lines !== 0) { this.wheelAcc -= lines; this.cb.scroll(lines); }
  }

  private onTouchStart = (e: TouchEvent) => {
    if (e.touches.length !== 1) return;
    this.cb.focus();
    this.touchY = e.touches[0].clientY;
    this.touchAcc = 0;
  };
  private onTouchMove = (e: TouchEvent) => {
    if (this.touchY === null || e.touches.length !== 1) return;
    e.preventDefault();
    const y = e.touches[0].clientY;
    const dy = y - this.touchY;
    this.touchY = y;
    const { h } = measureCell();
    this.touchAcc += dy / h; // drag down (content follows finger) => positive = older output, same as onWheel
    const lines = Math.trunc(this.touchAcc);
    if (lines !== 0) { this.touchAcc -= lines; this.cb.scroll(lines); }
  };
  private onTouchEnd = () => { this.touchY = null; this.touchAcc = 0; };

  hasSelection(): boolean { return this.sel !== null; }
  selectedText(): string {
    if (!this.sel || !this.surf) return "";
    return selectionText(this.surf.rows_data, this.sel[0], this.sel[1]);
  }
  clearSelection() { this.sel = null; this.draw(); }

  draw() {
    const s = this.surf;
    if (!s) return;
    const { w, h } = measureCell();
    const dpr = window.devicePixelRatio || 1;
    const { cols, vStart, segs, total } = this.wrapMap();
    const pw = cols * w, ph = total * h;
    if (this.canvas.width !== Math.round(pw * dpr) || this.canvas.height !== Math.round(ph * dpr)) {
      this.canvas.width = Math.round(pw * dpr); this.canvas.height = Math.round(ph * dpr);
      this.canvas.style.width = `${pw}px`; this.canvas.style.height = `${ph}px`;
    }
    const g = this.ctx;
    g.setTransform(dpr, 0, 0, dpr, 0, 0);
    g.textBaseline = "alphabetic";
    g.fillStyle = theme.background;
    g.fillRect(0, 0, pw, ph);
    const baseline = Math.round(h * 0.78 * dpr) / dpr;
    segs.forEach((rowSegs, y) => {
      for (let sub = 0; sub < rowSegs.length; sub++) {
      const top = (vStart[y] + sub) * h;
      const seg = rowSegs[sub];
      for (const run of batchRow(seg.cells, DEF_FG, DEF_BG)) {
        const x = run.col * w;
        if (run.bg) { g.fillStyle = rgbCss(run.bg); g.fillRect(x, top, run.cells * w, h); }
        g.font = fontFor(run, FONT_PX, FONT_FAMILY);
        g.fillStyle = run.fg ? rgbCss(run.fg) : theme.foreground;
        if (run.hasWide) {
          let cx = run.col;
          for (const ch of run.text) {
            const wide = /[ᄀ-ᅟ⺀-꓏가-힣豈-﫿︰-﹯＀-｠￠-￦]|[\u{1f300}-\u{1faff}\u{20000}-\u{3fffd}]/u.test(ch);
            g.fillText(ch, cx * w, top + baseline);
            cx += wide ? 2 : 1;
          }
        } else if (run.text.trim() !== "") {
          g.fillText(run.text, x, top + baseline);
        }
        if (run.underline) { g.fillRect(x, top + h - 2, run.cells * w, 1); }
      }
      if (this.sel) {
        g.fillStyle = "rgba(88,91,112,0.65)";
        for (let x = 0; x < seg.cells.length; x++) if (isSelected(this.sel, seg.start + x, y)) g.fillRect(x * w, top, w, h);
      }
      }
    });
    const c = s.cursor;
    if (c.visible && c.y < s.rows_data.length && c.x < s.cols) {
      const rowSegs = segs[c.y] ?? [{ start: 0, cells: [] }];
      let csub = rowSegs.length - 1, ccol = Math.max(0, c.x - rowSegs[csub].start);
      for (let k = 0; k < rowSegs.length; k++) {
        if (c.x < rowSegs[k].start + Math.max(1, rowSegs[k].cells.length)) { csub = k; ccol = c.x - rowSegs[k].start; break; }
      }
      g.fillStyle = theme.cursor;
      const cx = ccol * w, cy = (vStart[c.y] + csub) * h;
      if (!this.focused) { g.strokeStyle = theme.cursor; g.strokeRect(cx + 0.5, cy + 0.5, w - 1, h - 1); }
      else if (c.shape === "bar") g.fillRect(cx, cy, 2, h);
      else if (c.shape === "underline") g.fillRect(cx, cy + h - 2, w, 2);
      else {
        g.globalAlpha = 0.85; g.fillRect(cx, cy, w, h); g.globalAlpha = 1;
        const cell = s.rows_data[c.y]?.[c.x];
        if (cell && cell.ch.trim()) { g.fillStyle = theme.background; g.font = fontFor(cell, FONT_PX, FONT_FAMILY); g.fillText(cell.ch, cx, cy + baseline); }
      }
    }
  }
}
