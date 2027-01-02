/**
 * Pure speed-reader (RSVP: Rapid Serial Visual Presentation) helpers: ORP pivot splitting, word-unit building
 * (gluing hyphen-joined parts without leaking the `JOINED` flag), 1/2-word framing, punctuation-weighted cadence,
 * and word/sentence/verse stepping.
 */
import type { TextIndex } from "./textIndex.ts";

export type RsvpChunk = 1 | 2;

/** Minimal book/slice token source (matches `BookText` in `packages/app/src/text.ts`). */
export interface RsvpSource {
  firstPos: number;
  words: readonly string[];
  flags: Uint8Array;
}

/** One displayable word unit: hyphen-joined tokens (`Beth-` + `el`) merge into one unit, while em-dash splits
 *  (`truth—` + `and`) stay separate units with `joinedAfter: true` so they render without an extra space yet still
 *  get a brief pause. */
export interface RsvpUnit {
  text: string;
  firstPos: number;
  lastPos: number;
  startOrd: number;
  endOrd: number;
  slot: number;
  ch: number;
  /** Styling flag bits (with the `joinedBit` cleared so `joinedAfter` is tracked independently). */
  flags: number;
  /** Whether the last token of this unit is joined to the next token with no space (e.g. `truth—` before `and`). */
  joinedAfter: boolean;
  sentenceEnd: boolean;
  clauseEnd: boolean;
}

const SENTENCE_END = /[.!?]["'”’)\]]*$/;
const CLAUSE_END = /[,;:—–]["'”’)\]]*$/;
const LEADING_DASH = /^([—–])(\s*)(.+)$/;
const HYPHEN_END = /[-\u2010\u2011]$/;
const HYPHEN_ALL = /[-\u2010\u2011]/g;
const DEFAULT_JOINED_BIT = 8;

/** Split a single word around its Optimal Recognition Point (ORP) letter, indexing only letters/digits so the
 *  pivot never lands on punctuation, hyphens (`to-day`), or apostrophes (`I'm`). */
export function splitOrp(word: string): { before: string; pivot: string; after: string } {
  const chars = [...word];
  const core: number[] = [];
  for (let i = 0; i < chars.length; i++) if (/[\p{L}\p{N}]/u.test(chars[i]!)) core.push(i);
  const len = core.length;
  if (len === 0) return { before: "", pivot: word, after: "" };
  const offset = len <= 1 ? 0 : len <= 5 ? 1 : len <= 9 ? 2 : len <= 13 ? 3 : 4;
  const idx = core[offset]!;
  return {
    before: chars.slice(0, idx).join(""),
    pivot: chars[idx] ?? "",
    after: chars.slice(idx + 1).join(""),
  };
}

/** Count of letters/digits in a word (used to give long names like Nebuchadnezzar slightly more time). */
export function coreLen(word: string): number {
  let n = 0;
  for (const c of word) if (/[\p{L}\p{N}]/u.test(c)) n++;
  return n;
}

/** Build display units for dense positions `[fromPos, toPos)` inside `src`. */
export function buildRsvpUnits(
  src: RsvpSource,
  index: TextIndex,
  fromPos: number,
  toPos: number,
  joinedBit = DEFAULT_JOINED_BIT,
): RsvpUnit[] {
  const units: RsvpUnit[] = [];
  let p = fromPos;
  while (p < toPos) {
    const startPos = p;
    const startOrd = index.ordAt(startPos);
    const slot = index.slotOf(startOrd);
    const ch = index.chapterOfVerse[slot]!;
    let text = src.words[p - src.firstPos] ?? "";
    let flags = (src.flags[p - src.firstPos] ?? 0) & ~joinedBit;
    // Glue hyphen-joined parts (`Beth-` + `el`) into one word unit, staying within the same verse slot.
    while (
      p + 1 < toPos &&
      ((src.flags[p - src.firstPos] ?? 0) & joinedBit) !== 0 &&
      HYPHEN_END.test(src.words[p - src.firstPos] ?? "") &&
      index.slotOf(index.ordAt(p + 1)) === slot
    ) {
      p++;
      text += src.words[p - src.firstPos] ?? "";
      flags |= (src.flags[p - src.firstPos] ?? 0) & ~joinedBit;
    }
    const lastPos = p;
    const lastOrd = index.ordAt(lastPos);
    const joinedAfter = ((src.flags[lastPos - src.firstPos] ?? 0) & joinedBit) !== 0;
    // Move a leading em/en-dash (`—and`, `– just`) onto the end of the previous unit so RSVP never displays a
    // word starting with a dash and still pauses before the clause that follows.
    const leadingDash = units.length > 0 ? LEADING_DASH.exec(text) : null;
    if (leadingDash && units[units.length - 1]!.ch === ch) {
      const prev = units[units.length - 1]!;
      const [, dash, space, rest] = leadingDash;
      if (!/[—–]$/.test(prev.text)) prev.text += dash!;
      prev.clauseEnd = true;
      if (!space) prev.joinedAfter = true;
      text = rest!;
    }
    units.push({
      text,
      firstPos: startPos,
      lastPos,
      startOrd,
      endOrd: index.after(lastOrd),
      slot,
      ch,
      flags,
      joinedAfter,
      sentenceEnd: SENTENCE_END.test(text),
      clauseEnd: CLAUSE_END.test(text),
    });
    p++;
  }
  return units;
}

/** How many units (1 or 2) are shown together starting at `i` for `chunk`. Never crosses a sentence or chapter
 *  boundary, or glues a very long word to another. */
export function rsvpFrameSize(units: readonly RsvpUnit[], i: number, chunk: RsvpChunk): number {
  if (chunk === 1 || i + 1 >= units.length) return 1;
  const a = units[i]!;
  const b = units[i + 1]!;
  if (a.sentenceEnd || a.ch !== b.ch) return 1;
  if (coreLen(a.text) >= 11 || coreLen(b.text) >= 11) return 1;
  return 2;
}

/** Display duration (ms) for the frame `[i, i + count)`. `ramp` = 0, 1, 2 for the first three frames after resuming. */
export function rsvpFrameDelay(
  units: readonly RsvpUnit[],
  i: number,
  count: number,
  wpm: number,
  cadence: boolean,
  ramp: number,
): number {
  const base = (60_000 / wpm) * count;
  const last = units[i + count - 1]!;
  const next = units[i + count];
  let mult = 1;
  if (cadence) {
    if (next && next.ch !== last.ch) mult = Math.max(mult, 2.4);
    else if (last.sentenceEnd) mult = Math.max(mult, 2.1);
    else if (last.clauseEnd) mult = Math.max(mult, 1.45);
    else if (next && next.slot !== last.slot) mult = Math.max(mult, 1.15);
    let lenMult = 1;
    for (let k = i; k < i + count; k++) {
      const t = units[k]!.text;
      const len = coreLen(t);
      const hyphens = (t.match(HYPHEN_ALL) ?? []).length;
      let m = 1;
      if (len >= 8) m += (len - 7) * 0.11;
      if (hyphens > 0) m += 0.2 + (hyphens - 1) * 0.15;
      lenMult = Math.max(lenMult, Math.min(m, 2.5));
    }
    mult *= lenMult;
  }
  const rampMult = ramp === 0 ? 1.45 : ramp === 1 ? 1.2 : ramp === 2 ? 1.08 : 1;
  return Math.round(base * mult * rampMult);
}

/** Index of the start of the sentence containing `i`. */
export function rsvpSentenceStart(units: readonly RsvpUnit[], i: number): number {
  if (i <= 0) return 0;
  const ch = units[i]!.ch;
  let j = i;
  while (j > 0 && units[j - 1]!.ch === ch && !units[j - 1]!.sentenceEnd) j--;
  return j;
}

/** Index of the first unit of the verse containing `i`. */
export function rsvpVerseStart(units: readonly RsvpUnit[], i: number): number {
  if (i <= 0) return 0;
  const slot = units[i]!.slot;
  let j = i;
  while (j > 0 && units[j - 1]!.slot === slot) j--;
  return j;
}

/** Step back or forward by one sentence within `units`, or signal a book boundary. */
export function rsvpStepSentence(units: readonly RsvpUnit[], i: number, dir: -1 | 1): number | "prev-book" | "next-book" {
  if (!units.length) return dir < 0 ? "prev-book" : "next-book";
  if (dir < 0) {
    const start = rsvpSentenceStart(units, i);
    if (start < i) return start;
    if (start > 0) return rsvpSentenceStart(units, start - 1);
    return "prev-book";
  }
  const ch = units[i]!.ch;
  let j = i;
  while (j < units.length && units[j]!.ch === ch && !units[j]!.sentenceEnd) j++;
  // If the chapter ended without sentence punctuation, `j` is already the first word of the next chapter.
  if (j < units.length && units[j]!.ch !== ch) return j;
  if (j + 1 < units.length) return j + 1;
  return "next-book";
}

/** Step back or forward by one verse within `units`, or signal a book boundary. */
export function rsvpStepVerse(units: readonly RsvpUnit[], i: number, dir: -1 | 1): number | "prev-book" | "next-book" {
  if (!units.length) return dir < 0 ? "prev-book" : "next-book";
  if (dir < 0) {
    const start = rsvpVerseStart(units, i);
    if (start < i) return start;
    if (start > 0) return rsvpVerseStart(units, start - 1);
    return "prev-book";
  }
  const slot = units[i]!.slot;
  let j = i + 1;
  while (j < units.length && units[j]!.slot === slot) j++;
  return j < units.length ? j : "next-book";
}

/** Find the unit covering dense position `pos` (clamped). */
export function rsvpUnitAtPos(units: readonly RsvpUnit[], pos: number): number {
  if (!units.length) return 0;
  let lo = 0;
  let hi = units.length - 1;
  while (lo < hi) {
    const mid = (lo + hi) >>> 1;
    if (units[mid]!.lastPos < pos) lo = mid + 1;
    else hi = mid;
  }
  return lo;
}
