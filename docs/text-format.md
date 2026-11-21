# Scripture text: tokenizer spec and build artifacts

Status: **frozen for `kjv-1769-v2`, `bsb-2026-v1` and `net-2026-v1`** once any user has taggings (golden files
`fixtures/text/<text_id>.golden.json`). Changing anything below that affects a text's ordinals then requires a new
`text_id` and a remap. (`kjv-1769-v1` numbered words by their position in the book and kept hyphenated words whole;
it was replaced on 2026-10-12, before anyone had data, with no migration.)

## Input

Each text (`text_build::SOURCES`: id, directory, name, rights line) is `data/source/<dir>/*.usfm` (see its
`SOURCE.md`): KJV = `eng-kjv2006`, BSB (Berean Standard Bible, added 2026-10-23) = `engbsb`, NET (NET Bible, added
2026-11-07; copyrighted, quoted under its non-commercial terms, without its notes) = `engnet`, all eBible.org USFM.
A text's `fixes` correct known mistakes in its files as they are read (the files stay verbatim): each names its
file, the exact text, which must occur once or the build fails, and its replacement. The NET's (`text-build`'s
`src/net_fixes.rs`): Ecclesiastes 2:1's first words sit on its heading's line, and (2026-11-21) 32 verses where the
export dropped text at a map-linked place name (Matthew 2:1 stopped at "Bethlehem"; Matthew 15:21's "Tyre and
Sidon" was "Tyre"), restored from the NET's second edition; how they were found is in that file.
66 books, one file per book, canonical order = filename order (`02-GEN` … `96-REV`). Each file is parsed on its own.

## Verse slots

The unit of the index is the **verse slot**. Every chapter has slots `0..=n`, where `n` is the last verse:

- Slot 0 holds the chapter title (Psalm superscription, USFM `\d`) and is empty otherwise.
  116 Psalms have titles (1,034 tokens). Habakkuk 3:1 and 3:19 are ordinary verses (in the source too).
- Verse numbers must increase. A number skipped (a verse the translation leaves out: 16 in the BSB, e.g. Matthew
  17:21, listed in its `SOURCE.md`) is an **empty slot**, so texts with the same versification have the same slots.
  So is a verse whose only content is the NET's placeholder note `\f + \fr 17:21 \ft [[EMPTY]]\f*` (no note is
  kept), except at the end of a book, where an empty slot would have no next verse to start at: there it is no slot
  (NET 2 Corinthians 13:14; its 13:13 is the KJV's 13:14). A repeat or a step back fails the build.
- A `\v` line with no text (the NET's `\v 15` then `\p The Israelite foremen …`) takes its words from the lines
  after it; if none come before the next verse, it fails the build.

Slots are numbered globally in canonical order (Gen 1:0 = slot 0, Gen 1:1 = slot 1, …). For KJV:
1,189 chapters, 31,102 verses, 32,291 slots. The BSB has the same slots (tested: `bsb_shares_kjv_versification`),
so a verse's address is the same in both and reading history, links and future cross-text tags can go by verse. The
NET has them too except 2 Corinthians 13:14 (32,290 slots), so its 13:13 is the others' 13:14.

## Tokens (ordinals)

Ordinals are **addresses**, one byte per field: `ord = bookId * 2^24 + chapter * 2^16 + verse * 2^8 + word`, with
chapter and verse as printed (verse 0 = the title slot) and `word` the 0-based position in the verse (Gen 1:1 "In"
= `0x02010100`). Book ids are stable and come from the source's file-number prefix: OT `02-GEN` … `40-MAL`, NT
`70-MAT` … `96-REV`; `41`…`69` are the deuterocanonical books' numbers in the same scheme (`41-TOB` … `58-2ES`),
i.e. between the Testaments where the 1611 KJV printed them. Decided 2026-10-12 (replacing book-local word
counts) so that other translations can share verse addresses and be indexed without their full text in hand.
Consequences:
- Adding a book shifts no existing ordinal, and a correction inside one verse only moves that verse's words.
- The same verse has the same ordinals in every text with the same versification; only the word field differs.
- Ordinals are sparse: within a book, only `slotWords[slot]` of each verse's 256 values are words. Never count
  words by subtracting ordinals (use `TextIndex.pos` / `wordCount`) and never walk ordinals one by one.
- Limits (the build refuses more): 255 chapters per book, verse numbers up to 255, 255 words per verse (KJV
  maxima: 150, 176, 90 in Esther 8:9). Ids >= 128 exceed int32, so JS must use `bookIdOf`/`makeOrd`, never `>>`.

**Intervals tile the line.** All intervals are half-open, and a word owns the ordinals from itself up to the next
word of its book (a book's last word owns only itself). So an interval **ends at the ordinal of the word after its
last word**, or at the book's end (last word + 1), never at `last + 1` inside a book: `TextIndex.after(ord)` gives
the end. A tagging stays within one book (the server rejects an end in another book). That keeps "abutting"
meaningful across verses (painting the end of one verse and then the start of the
next merges, exactly as before), and the server rejects any end that is neither a word nor a book end
(`api::check`, `bad_text`). A verse's interval is `[its first word, the next verse's first word)`; an empty title
slot starts where the next slot with words starts. Taggings at the end of one book and the start of the next never
abut.

Tokenizing a `\v N` / `\d` line, or the text after a paragraph or poetry marker (below), which continues the
current verse:
1. Remove footnotes `\f … \f*` entirely (kept separately as notes, below).
2. Remove `\w`/`\+w` attributes (`|strong="…"`).
3. Remove character markers. An **opening** marker (`\add `, `\+add `, `\nd `, `\+nd `, `\wj `, `\it `, `\w `, `\+w `)
   consumes exactly one following space. A **closing** marker (`\add*`, …) consumes nothing. So
   `\w heaven|strong="H8064"\w*,` becomes `heaven,`.
4. Remove `¶` (recorded as the slot's pilcrow flag; it only ever appears before the verse's first token).
5. Split on whitespace and **after each hyphen** (decided 2026-10-12, so either half of `Beth-el` can be tagged):
   `Beth-el` = `Beth-` + `el`, and `Beth-` is flagged `joined` (displayed with no space after it). Every non-empty
   piece is one token, punctuation attached (`heaven,` `LORD’s` `sin—;` `(for`). An **em dash between words** splits
   too (2026-11-21; the BSB's `truth—and`, 2 John 1): when a letter, digit or opening mark `“ ‘ ( [` follows it
   directly, the dash ends the token before, flagged `joined` like a hyphen (`truth—` + `and`); followed by a space
   or closing punctuation it stays in its word (`sin—;`, `said—”`). A
   token needs a letter or digit (the BSB writes numbers as numerals: `130`), and a hyphen must be followed by more
   of the word (both checked by the build). KJV has 785 hyphenated words, which become 1,593 tokens. Two kinds of
   punctuation-only piece are joined to a word instead (none occur in the KJV): right after a footnote that
   followed a space (`Sea \f …\f*).` = `Sea).`, 48 in the BSB), to the word before; opening a verse
   (`... for`, BSB Ephesians 3:14 only), to the next (`...for`). For the NET (2026-11-07; none occur in the KJV or
   BSB): a spaced en or em dash stays with the word before, space included (`land –`), or opening a verse with the
   word after (`– just`); its export's stray spaces inside punctuation are closed up: opening marks `“ ‘ ( [` join
   the next word, even on a later line or in the next verse (`\p (` ending 2 Kings 14:14 opens 14:15), and
   closing ones (any of `” ’ ) ] , . : ; ? ! *`) join the word before (`happened )` = `happened)`). Any other is a
   build error.
6. Token text is stored exactly as in the source (U+2019 `’`, U+00E6 `æ`, U+2014 `—` kept). Case-folding and
   apostrophe normalization are a search concern, not a tokenizer concern.

Any other marker inside a verse is a build error, so source surprises surface instead of silently shifting ordinals.

### Per-token flags (stored as half-open ordinal runs)

- `italic`: any letter inside `\add` / `\+add` (KJV supplied words) or `\it` (BSB Habakkuk 3:19's last line).
- `divine_name`: inside `\nd` / `\+nd` (LORD/GOD in small caps), or `\sc` (small capitals; the NET's "sovereign
  \sc Lord\sc*").
- No flag but must balance: `\bd` (bold) and `\qt` (the NET's Old Testament quotations in the New).
- `words_of_jesus`: inside `\wj`.
- `joined` (a list of ordinals, not runs): the token ends with a hyphen or an em dash and is followed by no space.

Verified on the source: no markup boundary falls between two letters of one token, so the flags are exact for
letters. (360 italic spans include trailing punctuation; the flag ignores punctuation.)

### Layout

- `pilcrow` (per slot): the KJV's own paragraph mark `¶` (2,970; the KJV stops using them after Acts 20).
- `break` (before a word; since 2026-10-23, when the BSB's poetry needed breaks inside verses): a line marker
  `\p` `\m` `\pmo` `\pc` `\pi1` (paragraphs: indented, flush, embedded, centered, indented further), `\b` (blank line), `\q1` `\q2` `\qr`
  (poetry lines, the last right-aligned), `\li1` `\li2` (list items), anchored at the next word emitted. Text after
  the marker on its line continues the current verse (an error outside a verse). The KJV's are the CrossWire
  editors' layout, not the 1769 text, and always fall at a verse's first word.

## Non-token material (no ordinals)

- Book titles: `\mt1` (+ `\mt2` for 1–2 Kings), names from `\toc1` (long), `\toc2` (short), `\toc3` (abbr).
- Headings, with their marker as `kind`: `\s1` sections, `\s2` subsections (in the Song of Songs a speaker, inside
  a verse), `\r` parallel passages, `\ms1` + `\mr` (or the NET's `\ms2`) the five books of Psalms and their ranges,
  `\qa` acrostic letters. An empty heading (the NET's `\s1` before Psalms' "Book 1") is ignored.
  Anchored **before** the next word emitted (so possibly inside a verse); headings with no word after them in
  their book (the KJV's 14 epistle subscriptions) are anchored **after** the book's last word. KJV: 22 Psalm 119
  letter headings (`\s1`, `\tl` letter + name) + the subscriptions. Word attributes are removed from heading text.
- An empty `\d` (BSB Zechariah 12) is ignored.
- Notes (KJV marginal notes, `\f + \fr c.v \ft text\f*`, 6,959): anchored **after** the last token emitted before
  the note (ordinal), with the `\ft` text. The NET labels its notes and the translations they cite (`\fl
  Translator's Note`, `\+fl KJV`): the label is not part of the reference. A text whose license excludes its notes
  (`Source.notes` false: the NET) still has them placed in the build, but its book files list none; notes never
  affect ordinals, so publishing them later needs no new `text_id`.

## Artifacts (`text-build` output, `build/text/<text_id>/`)

All multi-byte integers little-endian. File names carry a 16-hex content hash (sha256 prefix).

`index.<hash>.bin`:
```
magic "BTIX"  u32 version=3
u32 nBooks  u32 nChapters  u32 nSlots  u32 nTokens      // nTokens = word count, not the ordinal range
u32 verseStart[nSlots + 1]          // first ordinal of each slot (empty: the next non-empty slot's); sentinel = last book's end
u32 bookEnd[nBooks]                 // end ordinal (exclusive) of each book
u32 chapterFirstVerse[nChapters + 1]// first slot (= slot 0) of each chapter; sentinel = nSlots
u16 chapterOfVerse[nSlots]
u16 bookFirstChapter[nBooks + 1]    // sentinel = nChapters
u8  bookOfChapter[nChapters]
u8  bookId[nBooks]                  // book index -> stable id
u8  slotWords[nSlots]               // words in each slot: its words are verseStart[slot] + 0 .. + slotWords - 1
```
The index holds no text, so it can be built for a text whose words cannot be redistributed.
- ord → ref: `book = bookIndexOfId[floor(ord / 2^24)]` (reject if absent, before the book's first word or
  `ord >= bookEnd[book]`), then
  `slot = upperBound(verseStart, ord) - 1` over that book's slots (an empty slot 0 shares its start with slot 1,
  and upperBound skips it; a gap ordinal lands in the slot of the word owning it), `ch = chapterOfVerse[slot]`,
  `verse = slot - chapterFirstVerse[ch]`,
  `chapterNumber = ch - bookFirstChapter[book] + 1`.
- ref → interval: slot = `chapterFirstVerse[ch] + verse`; `[verseStart[slot], slotEnd(slot))`, where `slotEnd`
  is `verseStart[slot + 1]` except for a book's last slot, which ends at `bookEnd[book]` (not the next book).

`<NN>-<CODE>.<hash>.json` (one per book):
```
{ "book": "GEN", "id": 2, "first_ord": 33620224, "first_slot": 0,      // first_ord = the book's first word
  "words": ["In", "the", …],                    // reading order; ordinals come from the index (slot starts + i)
  "italic": [[s, e], …], "divine_name": [[s, e], …], "words_of_jesus": [[s, e], …],   // ord intervals (tiling)
  "joined": [ord, …],                                                                  // `Beth-` of `Beth-el`
  "pilcrow": [slot, …],                                                                // global slots
  "breaks": [[ord, "p"|"m"|"q1"|"b"|…], …],                                           // before the word at ord
  "headings": [{ "at": ord, "pos": "before"|"after", "kind": "s1"|"s2"|"r"|…, "text": "…" }],
  "notes": [{ "after": ord, "ref": "1.4", "text": "…" }] }
```

`build/text/texts.json` (not hashed): the texts built, `[{id, abbr, name, rights}]` in `SOURCES` order: what the
client offers and the Cloudflare Worker loads (the self-hosted server reads every `<text_id>/manifest.json`).

`manifest.json` (not hashed; the entry point): `text_id`, `abbr`, `name`, `rights`, source info, `index` file name, `book_shift` (24), and for
each book its code, id, first word's ordinal, names, chapter count, token count and file name. Both may carry
`limits` (below) and `link`: the publisher's page the translation's name must link to (the NET's terms: "NET"
hyperlinked to netbible.org), so the reader always shows that text's abbreviation at the top, linked there; and
`no_notes: true` when its notes are left out (`Source.notes` false), which the menu says.

## Texts a license limits (2026-11-01)

A `Source` may carry `limits: {verses, book_percent}` (the ESV API's terms: 500 verses or half a book, whichever is
less, may be shown or kept on a device at once). Its `manifest.json` and `texts.json` entry carry them. Such a text
is never served whole: both servers serve its manifest and index (no words) but not its book files, and hand out
pages through `GET /api/text/<id>/page?from=<slot>&to=<slot>` (`api::pages`): slots `from..=to` sliced from the book
files in the same JSON format (`first_ord`/`first_slot` the page's, runs clipped to it, anchored things filtered),
`no-store`, refused (403) unless the page's verses (slots with words) are within `book_percent` of each book it
touches and `verses` in all. The client cuts each chapter into pages that fit with a context verse on either side
(`packages/scripture` `limits.ts`: `chunksOf`, `pageSlots`, `fits`). `bsb-restricted-v1` is the BSB built under
the ESV's limits, to try this before any licensed text exists.

## Golden checks

Each text's `fixtures/text/<text_id>.golden.json` is **per book** (so adding a book only appends entries): code, id, chapters,
slots, tokens, sha256 of the book's tokens joined by `\n`, sha256 of its words as displayed (hyphen-joined parts put
back together; this equals v1's token hash, so the text itself did not change), sha256 of its verse starts
without the book id bits (with address ordinals this only pins which slots are empty), and sha256 of its words per
slot (one byte each; this pins where verses split the word stream, hence every word's ordinal: added 2026-10-17
after a review showed a word moving into the next verse passed every other check). `cargo test -p text-build` rebuilds from
the vendored source and fails on any difference. `text-build --id <text_id> --write-golden` regenerates it (only legitimate before
any user has taggings).
