import assert from "node:assert/strict";
import test from "node:test";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import {
  buildRsvpUnits,
  rsvpFrameDelay,
  rsvpFrameSize,
  rsvpSentenceStart,
  rsvpStepSentence,
  rsvpStepVerse,
  rsvpUnitAtPos,
  rsvpVerseStart,
  splitOrp,
  TextIndex,
  type RsvpUnit,
} from "../src/index.ts";

const TEXT_DIR = resolve(import.meta.dirname, "../../../build/text/kjv-1769-v2");
const manifest = JSON.parse(readFileSync(resolve(TEXT_DIR, "manifest.json"), "utf8")) as { index: string };
const rawIdx = readFileSync(resolve(TEXT_DIR, manifest.index));
const index = new TextIndex(rawIdx.buffer.slice(rawIdx.byteOffset, rawIdx.byteOffset + rawIdx.byteLength));

test("splitOrp anchors the pivot letter while preserving leading and trailing punctuation", () => {
  assert.deepEqual(splitOrp("I"), { before: "", pivot: "I", after: "" });
  assert.deepEqual(splitOrp("God"), { before: "G", pivot: "o", after: "d" });
  assert.deepEqual(splitOrp("“God,”"), { before: "“G", pivot: "o", after: "d,”" });
  assert.deepEqual(splitOrp("begotten"), { before: "be", pivot: "g", after: "otten" });
  assert.deepEqual(splitOrp("righteousness."), { before: "rig", pivot: "h", after: "teousness." });
  assert.deepEqual(splitOrp("Nebuchadnezzar"), { before: "Nebu", pivot: "c", after: "hadnezzar" });
  assert.deepEqual(splitOrp("to-day"), { before: "t", pivot: "o", after: "-day" });
  assert.deepEqual(splitOrp("to-morrow"), { before: "to-", pivot: "m", after: "orrow" });
  assert.deepEqual(splitOrp("I'm"), { before: "I'", pivot: "m", after: "" });
  assert.deepEqual(splitOrp("—"), { before: "", pivot: "—", after: "" });
});

test("buildRsvpUnits glues hyphenated words without leaking JOINED, and keeps em-dash splits separate", () => {
  const JOINED = 8;
  const ITALIC = 1;
  // Use the first 6 positions of Genesis 1:1 (all in the same verse slot).
  const firstPos = 0;
  const words = ["In", "Beth-", "el", "was", "truth—", "and"];
  const flags = new Uint8Array([0, JOINED | ITALIC, 0, 0, JOINED, 0]);
  const units = buildRsvpUnits({ firstPos, words, flags }, index, 0, words.length, JOINED);

  assert.equal(units.length, 5);
  assert.equal(units[0]!.text, "In");
  assert.equal(units[0]!.joinedAfter, false);

  // `Beth-` + `el` merged into one unit; styling flag kept, JOINED NOT leaked onto `joinedAfter` or `flags`.
  assert.equal(units[1]!.text, "Beth-el");
  assert.equal(units[1]!.firstPos, 1);
  assert.equal(units[1]!.lastPos, 2);
  assert.equal(units[1]!.flags, ITALIC);
  assert.equal(units[1]!.joinedAfter, false);

  assert.equal(units[2]!.text, "was");
  assert.equal(units[2]!.joinedAfter, false);

  // `truth—` stays separate from `and`, with `joinedAfter: true` and `clauseEnd: true`.
  assert.equal(units[3]!.text, "truth—");
  assert.equal(units[3]!.joinedAfter, true);
  assert.equal(units[3]!.clauseEnd, true);
  assert.equal(units[4]!.text, "and");
  assert.equal(units[4]!.joinedAfter, false);

  // Binary search finds the merged unit for both of its original dense positions.
  assert.equal(rsvpUnitAtPos(units, 1), 1);
  assert.equal(rsvpUnitAtPos(units, 2), 1);
  assert.equal(rsvpUnitAtPos(units, 3), 2);
});

test("buildRsvpUnits moves a leading em/en-dash onto the end of the previous unit", () => {
  const words = ["person", "—and", "children", "– just", "as"];
  const flags = new Uint8Array(words.length);
  const units = buildRsvpUnits({ firstPos: 0, words, flags }, index, 0, words.length);

  assert.equal(units.length, 5);
  assert.equal(units[0]!.text, "person—");
  assert.equal(units[0]!.clauseEnd, true);
  assert.equal(units[0]!.joinedAfter, true);
  assert.equal(units[1]!.text, "and");

  assert.equal(units[2]!.text, "children–");
  assert.equal(units[2]!.clauseEnd, true);
  assert.equal(units[2]!.joinedAfter, false);
  assert.equal(units[3]!.text, "just");
});

const mkUnit = (text: string, slot: number, ch: number, i: number): RsvpUnit => ({
  text,
  firstPos: i,
  lastPos: i,
  startOrd: i,
  endOrd: i + 1,
  slot,
  ch,
  flags: 0,
  joinedAfter: false,
  sentenceEnd: /[.!?]["'”’)\]]*$/.test(text),
  clauseEnd: /[,;:—–]["'”’)\]]*$/.test(text),
});

test("rsvpFrameSize pairs short words in 2w mode but stops at sentence, chapter, and long-word boundaries", () => {
  const units = [
    mkUnit("In", 1, 0, 0),
    mkUnit("the", 1, 0, 1),
    mkUnit("end.", 1, 0, 2),
    mkUnit("Now", 2, 0, 3),
    mkUnit("Nebuchadnezzar", 2, 0, 4),
    mkUnit("came", 2, 0, 5),
    mkUnit("Next", 3, 1, 6),
  ];
  assert.equal(rsvpFrameSize(units, 0, 1), 1);
  assert.equal(rsvpFrameSize(units, 0, 2), 2); // "In the"
  assert.equal(rsvpFrameSize(units, 2, 2), 1); // "end." stops at sentence end
  assert.equal(rsvpFrameSize(units, 3, 2), 1); // next word is 14 chars
  assert.equal(rsvpFrameSize(units, 4, 2), 1); // current word is 14 chars
  assert.equal(rsvpFrameSize(units, 5, 2), 1); // chapter boundary before "Next"
});

test("rsvpStepSentence handles mid-sentence, sentence starts, and chapters ending without punctuation", () => {
  const units = [
    mkUnit("First", 1, 0, 0),
    mkUnit("sentence.", 1, 0, 1),
    mkUnit("Second", 1, 0, 2),
    mkUnit("without", 2, 0, 3),
    mkUnit("period", 2, 0, 4), // chapter 0 ends with no sentence punctuation
    mkUnit("Chapter", 3, 1, 5), // first word of chapter 1
    mkUnit("two.", 3, 1, 6),
  ];
  // Stepping forward from ch 0 lands on word 1 of ch 1 (index 5), never skipping it.
  assert.equal(rsvpStepSentence(units, 0, 1), 2);
  assert.equal(rsvpStepSentence(units, 2, 1), 5);
  assert.equal(rsvpStepSentence(units, 4, 1), 5);
  assert.equal(rsvpStepSentence(units, 5, 1), "next-book");

  // Stepping back mid-sentence goes to the start of the current sentence; at start, goes to previous.
  assert.equal(rsvpSentenceStart(units, 4), 2);
  assert.equal(rsvpStepSentence(units, 4, -1), 2);
  assert.equal(rsvpStepSentence(units, 2, -1), 0);
  assert.equal(rsvpStepSentence(units, 0, -1), "prev-book");
  assert.equal(rsvpStepSentence(units, 6, -1), 5);
  assert.equal(rsvpStepSentence(units, 5, -1), 2);
});

test("rsvpStepVerse steps verse by verse and signals book boundaries", () => {
  const units = [
    mkUnit("A", 10, 0, 0),
    mkUnit("B", 10, 0, 1),
    mkUnit("C", 11, 0, 2),
    mkUnit("D", 11, 0, 3),
  ];
  assert.equal(rsvpVerseStart(units, 1), 0);
  assert.equal(rsvpStepVerse(units, 1, -1), 0);
  assert.equal(rsvpStepVerse(units, 0, -1), "prev-book");
  assert.equal(rsvpStepVerse(units, 2, -1), 0);
  assert.equal(rsvpStepVerse(units, 3, -1), 2);
  assert.equal(rsvpStepVerse(units, 0, 1), 2);
  assert.equal(rsvpStepVerse(units, 2, 1), "next-book");
});

test("rsvpFrameDelay weights punctuation, chapter breaks, long/hyphenated words, and resume ramp-in", () => {
  const units = [
    mkUnit("word", 1, 0, 0),
    mkUnit("pause,", 1, 0, 1),
    mkUnit("stop.", 1, 0, 2),
    mkUnit("Next", 2, 1, 3),
    mkUnit("Syrophoenician", 2, 1, 4),
    mkUnit("Beth-el", 2, 1, 5),
    mkUnit("Maher-shalal-hash-baz", 2, 1, 6),
  ];
  // Steady state (ramp >= 3) at 300 wpm = 200 ms base.
  assert.equal(rsvpFrameDelay(units, 0, 1, 300, false, 3), 200);
  assert.equal(rsvpFrameDelay(units, 0, 1, 300, true, 3), 200);
  assert.ok(rsvpFrameDelay(units, 1, 1, 300, true, 3) > 250, "comma pauses longer");
  assert.ok(rsvpFrameDelay(units, 2, 1, 300, true, 3) > 400, "chapter break pauses longer");
  assert.ok(rsvpFrameDelay(units, 4, 1, 300, true, 3) >= 320, "long name like Syrophoenician gets substantial extra time");
  assert.ok(rsvpFrameDelay(units, 5, 1, 300, true, 3) > 220, "hyphenated word gets extra time");
  assert.ok(rsvpFrameDelay(units, 6, 1, 300, true, 3) > rsvpFrameDelay(units, 4, 1, 300, true, 3), "very long hyphenated name gets even more time");
  assert.ok(rsvpFrameDelay(units, 0, 1, 300, false, 0) > 200, "ramp-in starts slower on resume");
});
