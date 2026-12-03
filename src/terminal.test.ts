import { describe, expect, it } from "vitest";
import { wordWrap } from "./terminal";
import type { Cell } from "./types";

function row(text: string, width = text.length): Cell[] {
  const cells: Cell[] = [];
  for (let i = 0; i < width; i++) {
    cells.push({ ch: text[i] ?? " ", fg: null, bg: null, bold: false, italic: false, underline: false, inverse: false, wide: false });
  }
  return cells;
}
const text = (cells: Cell[]) => cells.map((c) => c.ch).join("");

describe("wordWrap", () => {
  it("never splits a word across lines when it fits on its own line", () => {
    const segs = wordWrap(row("sent to commander-upscayl-fork another", 60), 25);
    for (const s of segs) expect(text(s.cells).trim()).not.toMatch(/^\S+-$/); // no dangling hyphenated half-word
    expect(segs.map((s) => text(s.cells).trim()).join(" ")).toBe("sent to commander-upscayl-fork another");
  });

  it("hard-splits a single token longer than the width", () => {
    const segs = wordWrap(row("a".repeat(30), 30), 10);
    expect(segs).toHaveLength(3);
    expect(segs.every((s) => s.cells.length <= 10)).toBe(true);
  });

  it("drops trailing padding instead of emitting empty wrapped lines", () => {
    const segs = wordWrap(row("hi", 200), 20);
    expect(segs).toHaveLength(1);
  });

  it("returns one empty segment for a fully blank row", () => {
    const segs = wordWrap(row("", 40), 20);
    expect(segs).toEqual([{ start: 0, cells: [] }]);
  });

  it("start offsets are contiguous and cover the whole wrapped content", () => {
    const segs = wordWrap(row("the quick brown fox jumps over the lazy dog", 50), 12);
    let expected = 0;
    for (const s of segs) {
      expect(s.start).toBeGreaterThanOrEqual(expected);
      expected = s.start + s.cells.length;
    }
  });
});
