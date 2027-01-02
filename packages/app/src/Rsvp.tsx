// Speed-reader (RSVP: Rapid Serial Visual Presentation) overlay.
//
// Shows one or two words at a time at a chosen WPM pace. Tapping anywhere (or Space) pauses and resumes.
// While paused, shows the current verse as dimmed context (tap any word to reposition) and lets you step
// back or forward by word, sentence, or verse. Exiting returns the main reader to the exact verse reached.
import { createEffect, createMemo, createSignal, For, onCleanup, onMount, Show } from "solid-js";
import {
  BOOKS,
  buildRsvpUnits,
  chunkAt,
  pageSlots,
  rsvpFrameDelay,
  rsvpFrameSize,
  rsvpSentenceStart,
  rsvpStepSentence,
  rsvpStepVerse,
  rsvpUnitAtPos,
  rsvpVerseStart,
  splitOrp,
  type RsvpUnit,
  type TextIndex,
} from "@bible-tags/scripture";
import { DIVINE_NAME, ITALIC, JOINED, loadBook, loadPage, WORDS_OF_JESUS, type Text } from "./text.ts";
import type { Tag, TagStore } from "./store.ts";
import { segStyle } from "./Verse.tsx";
import { rsvpPrefs, setRsvpPrefs, showRsvpButton } from "./reading.ts";
import { pokeAwake } from "./wake.ts";
import { CloseIcon, Next2Icon, NextIcon, PauseIcon, PlayIcon, Prev2Icon, PrevIcon, SkipBackIcon, SkipForwardIcon, SlidersIcon } from "./icons.tsx";

type BookTarget = number | "start" | "end" | "last-sentence" | "last-verse";

function refLabel(index: TextIndex, slot: number): string {
  const loc = index.locateSlot(slot);
  const name = BOOKS[loc.book]!.name;
  if (loc.verse === 0) return `${name} ${loc.chapter} (title)`;
  return `${name} ${loc.chapter}:${loc.verse}`;
}

export function RsvpReader(props: {
  text: Text;
  store: TagStore;
  /** Ordinal to begin at (usually the verse at the top of the reader). */
  startOrd: number;
  /** Close speed-reader mode, returning the ordinal reached so the main reader can scroll there. */
  onExit: (ord: number) => void;
}) {
  const index = props.text.index;
  const limits = props.text.info.limits;

  /** Loaded stream of units for the current book (or current page, for a limited text). */
  const [units, setUnits] = createSignal<RsvpUnit[]>([]);
  /** Index of the current unit in `units()`. */
  const [cursor, setCursor] = createSignal(0);
  /** Book index (unrestricted) or page chunk end slot (limited). */
  const [loadedBook, setLoadedBook] = createSignal<number>(-1);
  const [pageEndSlot, setPageEndSlot] = createSignal<number | null>(null);
  const [loading, setLoading] = createSignal(true);
  const [error, setError] = createSignal<string | null>(null);
  const [playing, setPlaying] = createSignal(false);
  const [atEnd, setAtEnd] = createSignal(false);
  const [settingsOpen, setSettingsOpen] = createSignal(false);

  /** Ramp counter after hitting Play (gives the first 3 frames a gentle ease-in). */
  let ramp = 0;
  let loadSeq = 0;

  /** Load book `book` (unrestricted text) and position cursor at `target` inside the `loadSeq` guard. */
  const openBook = async (book: number, target: BookTarget) => {
    const seq = ++loadSeq;
    setLoading(true);
    setError(null);
    setAtEnd(false);
    try {
      const bt = await loadBook(props.text, book);
      if (seq !== loadSeq) return;
      const list = buildRsvpUnits(bt, index, bt.firstPos, bt.firstPos + bt.words.length, JOINED);
      setUnits(list);
      setLoadedBook(book);
      const last = Math.max(0, list.length - 1);
      if (target === "start") setCursor(0);
      else if (target === "end") setCursor(last);
      else if (target === "last-sentence") setCursor(list.length ? rsvpSentenceStart(list, last) : 0);
      else if (target === "last-verse") setCursor(list.length ? rsvpVerseStart(list, last) : 0);
      else setCursor(rsvpUnitAtPos(list, target));
      // Warm the next book in the background once we're reading this one.
      if (book + 1 < index.books) void loadBook(props.text, book + 1).catch(() => {});
    } catch {
      if (seq === loadSeq) {
        setPlaying(false);
        setError("Couldn't load this book (offline?).");
      }
    } finally {
      if (seq === loadSeq) setLoading(false);
    }
  };

  /** Load the licensed-text page holding `slot` (only its own slots, excluding dimmed context). */
  const openLimitedPage = async (slot: number, targetPos?: number) => {
    if (!limits) return;
    const seq = ++loadSeq;
    setLoading(true);
    setError(null);
    setAtEnd(false);
    try {
      const ch = index.chapterOfVerse[slot]!;
      const { chunk } = chunkAt(index, ch, slot, limits);
      const [from, to] = pageSlots(index, chunk);
      const loaded = await loadPage(props.text, from, to);
      if (seq !== loadSeq) return;
      const list: RsvpUnit[] = [];
      for (let s = chunk.from; s <= chunk.to; s++) {
        if (index.slotWords[s] === 0) continue;
        const book = index.bookOfChapter[index.chapterOfVerse[s]!]!;
        const bt = loaded.get(book);
        if (!bt) continue;
        list.push(...buildRsvpUnits(bt, index, index.slotPos[s]!, index.slotPos[s + 1]!, JOINED));
      }
      setUnits(list);
      setPageEndSlot(chunk.to + 1);
      setCursor(targetPos !== undefined ? rsvpUnitAtPos(list, targetPos) : 0);
    } catch {
      if (seq === loadSeq) {
        setPlaying(false);
        setError("Couldn't load this page (offline?).");
      }
    } finally {
      if (seq === loadSeq) setLoading(false);
    }
  };

  onMount(() => {
    const startPos = index.pos(props.startOrd);
    const startSlot = index.slotOf(props.startOrd);
    if (limits) void openLimitedPage(startSlot, startPos);
    else void openBook(index.bookOf(props.startOrd), startPos);
  });

  const currentUnit = createMemo(() => units()[cursor()]);
  const currentCount = createMemo(() => rsvpFrameSize(units(), cursor(), rsvpPrefs().chunk));
  const currentFrame = createMemo(() => units().slice(cursor(), cursor() + currentCount()));
  const currentSlot = createMemo(() => currentUnit()?.slot ?? index.slotOf(props.startOrd));
  const currentOrd = () => currentUnit()?.startOrd ?? props.startOrd;

  /** Progress (0..1) through the current chapter. */
  const chapterProgress = createMemo(() => {
    const u = currentUnit();
    if (!u) return 0;
    const ch = u.ch;
    const firstPos = index.slotPos[index.chapterFirstVerse[ch]!]!;
    const endPos = index.slotPos[index.chapterFirstVerse[ch + 1]!]!;
    if (endPos <= firstPos) return 0;
    return Math.min(1, Math.max(0, (u.lastPos - firstPos + 1) / (endPos - firstPos)));
  });

  /** Visible taggings overlapping the current verse (recomputed per verse, not per word). */
  const verseTaggings = createMemo(() => {
    if (!rsvpPrefs().showTags) return [];
    const [vs, ve] = index.slotInterval(currentSlot());
    return props.store.visibleTaggings().filter((t) => t.start < ve && vs < t.end);
  });

  /** Visible tags covering the current frame (in palette order, then name). */
  const activeTags = createMemo((): Tag[] => {
    const list = verseTaggings();
    const frame = currentFrame();
    if (!list.length || !frame.length) return [];
    const lo = frame[0]!.startOrd;
    const hi = frame[frame.length - 1]!.endOrd;
    const seen = new Set<string>();
    for (const t of list) {
      if (t.start < hi && lo < t.end) seen.add(t.tag);
    }
    if (!seen.size) return [];
    const pal = props.store.palette().map((t) => t.id);
    const rank = (id: string) => (pal.includes(id) ? pal.indexOf(id) : 100);
    return [...seen]
      .map((id) => props.store.tagById().get(id))
      .filter((t): t is Tag => !!t)
      .sort((a, b) => rank(a.id) - rank(b.id) || a.name.localeCompare(b.name));
  });

  /** Visible tags covering each unit in the current verse (for highlights while paused). */
  const unitTags = (u: RsvpUnit): Tag[] => {
    const list = verseTaggings();
    if (!list.length) return [];
    const tagById = props.store.tagById();
    const seen = new Set<string>();
    const out: Tag[] = [];
    for (const t of list) {
      if (t.start < u.endOrd && u.startOrd < t.end && !seen.has(t.tag)) {
        seen.add(t.tag);
        const tag = tagById.get(t.tag);
        if (tag) out.push(tag);
      }
    }
    return out.sort((a, b) => (a.id < b.id ? -1 : 1));
  };
  const sharedTags = (a: Tag[], b: Tag[]): Tag[] => {
    if (!a.length || !b.length) return [];
    const ids = new Set(b.map((t) => t.id));
    return a.filter((t) => ids.has(t.id));
  };

  /** All units in the current verse, for the dimmed context peek while paused. */
  const verseUnits = createMemo(() => {
    const list = units();
    const i = cursor();
    if (!list.length) return { start: 0, items: [] as RsvpUnit[] };
    const start = rsvpVerseStart(list, i);
    const slot = list[i]!.slot;
    let end = i + 1;
    while (end < list.length && list[end]!.slot === slot) end++;
    return { start, items: list.slice(start, end) };
  });

  /** Current verse's units grouped into contiguous tag runs (matching `Verse.tsx`) so highlights and overlap
   *  stripes flow seamlessly across words and spaces at one uniform height. Skipped while playing. */
  const verseSegments = createMemo(() => {
    if (playing()) return [];
    const { start, items } = verseUnits();
    const out: { tags: Tag[]; items: { u: RsvpUnit; absIdx: number }[] }[] = [];
    let key = "";
    for (let i = 0; i < items.length; i++) {
      const u = items[i]!;
      const tags = unitTags(u);
      const k = tags.map((t) => t.id).join(",");
      if (out.length && k === key) out[out.length - 1]!.items.push({ u, absIdx: start + i });
      else out.push({ tags, items: [{ u, absIdx: start + i }] });
      key = k;
    }
    return out;
  });

  /** Playback timer loop. */
  let timer = 0;
  const clearTimer = () => {
    clearTimeout(timer);
    timer = 0;
  };
  onCleanup(clearTimer);

  const pause = () => {
    clearTimer();
    setPlaying(false);
  };

  const togglePlay = () => {
    if (loading() || error()) return;
    if (playing()) {
      pause();
      return;
    }
    // Clear focus from paused controls so stray Enter presses while playing can't activate a hidden button.
    (document.activeElement as HTMLElement | null)?.blur?.();
    setSettingsOpen(false);
    if (atEnd()) setAtEnd(false);
    ramp = 0;
    setPlaying(true);
  };

  createEffect(() => {
    clearTimer();
    if (!playing()) return;
    const list = units();
    const i = cursor();
    if (!list.length || i >= list.length) {
      setPlaying(false);
      return;
    }
    pokeAwake();
    const prefs = rsvpPrefs();
    const count = rsvpFrameSize(list, i, prefs.chunk);
    const ms = rsvpFrameDelay(list, i, count, prefs.wpm, prefs.cadence, ramp);
    timer = window.setTimeout(() => {
      if (!playing()) return;
      ramp = Math.min(ramp + 1, 4);
      const next = i + count;
      if (next < list.length) {
        setCursor(next);
        return;
      }
      // Reached end of loaded book or page.
      if (!limits && loadedBook() + 1 < index.books) {
        void openBook(loadedBook() + 1, "start").then(() => {
          if (playing()) ramp = 0;
        });
      } else {
        setPlaying(false);
        setAtEnd(true);
      }
    }, ms);
  });

  // --- stepping (word / sentence / verse) ---------------------------------------------------------------
  const stepWord = (dir: -1 | 1) => {
    pause();
    setAtEnd(false);
    const list = units();
    if (!list.length) return;
    const i = cursor();
    if (dir < 0) {
      if (i > 0) setCursor(i - 1);
      else if (!limits && loadedBook() > 0) void openBook(loadedBook() - 1, "end");
    } else {
      const next = i + (rsvpPrefs().chunk === 2 ? rsvpFrameSize(list, i, 2) : 1);
      if (next < list.length) setCursor(next);
      else if (!limits && loadedBook() + 1 < index.books) void openBook(loadedBook() + 1, "start");
      else setAtEnd(true);
    }
  };

  const stepSentence = (dir: -1 | 1) => {
    pause();
    setAtEnd(false);
    const res = rsvpStepSentence(units(), cursor(), dir);
    if (typeof res === "number") setCursor(res);
    else if (res === "prev-book" && !limits && loadedBook() > 0) void openBook(loadedBook() - 1, "last-sentence");
    else if (res === "next-book") {
      if (!limits && loadedBook() + 1 < index.books) void openBook(loadedBook() + 1, "start");
      else setAtEnd(true);
    }
  };

  const stepVerse = (dir: -1 | 1) => {
    pause();
    setAtEnd(false);
    const res = rsvpStepVerse(units(), cursor(), dir);
    if (typeof res === "number") setCursor(res);
    else if (res === "prev-book" && !limits && loadedBook() > 0) void openBook(loadedBook() - 1, "last-verse");
    else if (res === "next-book") {
      if (!limits && loadedBook() + 1 < index.books) void openBook(loadedBook() + 1, "start");
      else setAtEnd(true);
    }
  };

  const nextLimitedPage = () => {
    const endSlot = pageEndSlot();
    if (limits && endSlot !== null && endSlot < index.slots) {
      void openLimitedPage(endSlot);
    }
  };

  const exit = () => {
    pause();
    props.onExit(currentOrd());
  };

  // --- keyboard controls --------------------------------------------------------------------------------
  const onKey = (e: KeyboardEvent) => {
    if (e.metaKey || e.ctrlKey) return;
    const t = e.target as HTMLElement | null;
    const isRange = t?.tagName === "INPUT" && (t as HTMLInputElement).type === "range";
    if (e.key === "Escape") {
      e.preventDefault();
      if (settingsOpen()) setSettingsOpen(false);
      else exit();
      return;
    }
    if (e.key === " ") {
      if (t?.tagName === "INPUT" && (t as HTMLInputElement).type === "checkbox") return;
      e.preventDefault();
      togglePlay();
      return;
    }
    if (isRange) return;
    if (e.key === "ArrowLeft") {
      e.preventDefault();
      if (e.altKey) stepVerse(-1);
      else if (e.shiftKey) stepSentence(-1);
      else stepWord(-1);
    } else if (e.key === "ArrowRight") {
      e.preventDefault();
      if (e.altKey) stepVerse(1);
      else if (e.shiftKey) stepSentence(1);
      else stepWord(1);
    } else if (e.key === "ArrowUp") {
      e.preventDefault();
      stepSentence(-1);
    } else if (e.key === "ArrowDown") {
      e.preventDefault();
      stepSentence(1);
    } else if (e.key === "[") {
      e.preventDefault();
      stepVerse(-1);
    } else if (e.key === "]") {
      e.preventDefault();
      stepVerse(1);
    } else if (e.key === "+" || e.key === "=") {
      e.preventDefault();
      setRsvpPrefs({ wpm: rsvpPrefs().wpm + 25 });
    } else if (e.key === "-" || e.key === "_") {
      e.preventDefault();
      setRsvpPrefs({ wpm: rsvpPrefs().wpm - 25 });
    } else if (e.key === "1") {
      setRsvpPrefs({ chunk: 1 });
    } else if (e.key === "2") {
      setRsvpPrefs({ chunk: 2 });
    }
  };
  onMount(() => {
    const onHide = () => {
      if (document.hidden) pause();
    };
    window.addEventListener("keydown", onKey);
    document.addEventListener("visibilitychange", onHide);
    onCleanup(() => {
      window.removeEventListener("keydown", onKey);
      document.removeEventListener("visibilitychange", onHide);
    });
  });

  const isOrpMode = () => rsvpPrefs().chunk === 1 && rsvpPrefs().orp && currentFrame().length === 1;

  /** Scale the focal word's font down when a long word/frame wouldn't otherwise fit (never truncate with `...`). */
  let focalEl: HTMLDivElement | undefined;
  const [fitTrigger, setFitTrigger] = createSignal(0);
  const fitFocal = () => {
    const el = focalEl;
    if (!el) return;
    el.style.setProperty("--rsvp-fit", "1");
    let ratio = 1;
    const grid = el.querySelector<HTMLElement>(".rsvp-orp-grid");
    if (grid) {
      const before = grid.querySelector<HTMLElement>(".rsvp-orp-before");
      const after = grid.querySelector<HTMLElement>(".rsvp-orp-after");
      if (before && before.scrollWidth > before.clientWidth && before.clientWidth > 0) {
        ratio = Math.min(ratio, (before.clientWidth / before.scrollWidth) * 0.96);
      }
      if (after && after.scrollWidth > after.clientWidth && after.clientWidth > 0) {
        ratio = Math.min(ratio, (after.clientWidth / after.scrollWidth) * 0.96);
      }
    } else {
      const words = el.querySelector<HTMLElement>(".rsvp-words");
      if (words && words.scrollWidth > words.clientWidth && words.clientWidth > 0) {
        ratio = Math.min(ratio, (words.clientWidth / words.scrollWidth) * 0.96);
      }
    }
    if (ratio < 1) el.style.setProperty("--rsvp-fit", String(Math.max(0.45, ratio)));
  };
  createEffect(() => {
    currentFrame();
    isOrpMode();
    loading();
    error();
    fitTrigger();
    fitFocal();
  });
  onMount(() => {
    if (!focalEl || typeof ResizeObserver === "undefined") return;
    const ro = new ResizeObserver(() => setFitTrigger((n) => n + 1));
    ro.observe(focalEl);
    onCleanup(() => ro.disconnect());
  });

  const wordClasses = (flags: number) => ({
    it: (flags & ITALIC) !== 0,
    dn: (flags & DIVINE_NAME) !== 0,
    wj: (flags & WORDS_OF_JESUS) !== 0,
  });

  return (
    <div
      class="rsvp"
      classList={{ playing: playing() }}
      role="dialog"
      aria-modal="true"
      aria-label="Speed reader"
      onClick={() => {
        // While playing, tapping anywhere on screen pauses immediately.
        if (playing()) pause();
      }}
    >
      <header class="rsvp-top" onClick={(e) => { if (!playing()) e.stopPropagation(); }}>
        <button class="icon rsvp-exit" onClick={exit} aria-label="Exit speed reader" title="Exit speed reader (Esc)">
          <CloseIcon />
        </button>
        <div class="rsvp-loc">
          <span class="rsvp-ref">{refLabel(index, currentSlot())}</span>
          <Show
            when={props.text.info.link}
            fallback={<span class="rsvp-abbr muted">{props.text.info.abbr}</span>}
          >
            {(href) => (
              <a class="rsvp-abbr muted" href={href()} target="_blank" rel="noopener" onClick={(e) => e.stopPropagation()}>
                {props.text.info.abbr}
              </a>
            )}
          </Show>
        </div>
        <div class="rsvp-top-right">
          <button
            class="icon"
            classList={{ on: settingsOpen() }}
            onClick={() => setSettingsOpen((o) => !o)}
            aria-label="Speed reader options"
            aria-expanded={settingsOpen()}
            title="Speed reader options"
          >
            <SlidersIcon />
          </button>
        </div>
        <div class="rsvp-progress" aria-hidden="true">
          <div class="rsvp-progress-bar" style={{ width: `${(chapterProgress() * 100).toFixed(1)}%` }} />
        </div>
        <Show when={settingsOpen() && !playing()}>
          <div class="rsvp-popover" onClick={(e) => e.stopPropagation()}>
            <label class="rsvp-toggle">
              <input
                type="checkbox"
                checked={rsvpPrefs().orp}
                onChange={(e) => setRsvpPrefs({ orp: e.currentTarget.checked })}
              />
              <span>
                Focus letter (ORP)
                <small class="muted">Anchor the pivot letter in 1-word mode</small>
              </span>
            </label>
            <label class="rsvp-toggle">
              <input
                type="checkbox"
                checked={rsvpPrefs().cadence}
                onChange={(e) => setRsvpPrefs({ cadence: e.currentTarget.checked })}
              />
              <span>
                Punctuation pauses
                <small class="muted">Slow slightly at commas, periods and long words</small>
              </span>
            </label>
            <label class="rsvp-toggle">
              <input
                type="checkbox"
                checked={rsvpPrefs().showTags}
                onChange={(e) => setRsvpPrefs({ showTags: e.currentTarget.checked })}
              />
              <span>
                Show tags
                <small class="muted">Indicate your visible tags on each word</small>
              </span>
            </label>
            <label class="rsvp-toggle">
              <input
                type="checkbox"
                checked={showRsvpButton()}
                onChange={(e) => setRsvpPrefs({ showButton: e.currentTarget.checked })}
              />
              <span>
                Show button in top bar
                <small class="muted">Quick access from the reading bar</small>
              </span>
            </label>
          </div>
        </Show>
      </header>

      <main
        class="rsvp-stage"
        onClick={(e) => {
          if (playing()) return; // bubbles to root -> pause()
          e.stopPropagation();
          if (settingsOpen()) {
            setSettingsOpen(false);
            return;
          }
          // Clicking anywhere on the stage while paused resumes (unless clicking a word in the verse context).
          if ((e.target as HTMLElement).closest(".rsvp-ctx-word")) return;
          togglePlay();
        }}
      >
        <div class="rsvp-context-slot">
          <Show when={!playing() && !loading() && !error() && verseUnits().items.length > 0}>
            <div class="rsvp-context" aria-label="Current verse context">
              <span class="rsvp-ctx-vnum">{index.locateSlot(currentSlot()).verse || ""}</span>
              <For each={verseSegments()}>
                {(seg, segIdx) => {
                  const lastItem = () => seg.items[seg.items.length - 1]!;
                  const nextSeg = () => verseSegments()[segIdx() + 1];
                  const bridgeTags = () => (nextSeg() ? sharedTags(seg.tags, nextSeg()!.tags) : []);
                  return (
                    <>
                      <span class="seg" style={segStyle(seg.tags)}>
                        <For each={seg.items}>
                          {({ u, absIdx }, j) => (
                            <>
                              {j() > 0 && !seg.items[j() - 1]!.u.joinedAfter ? " " : ""}
                              <button
                                type="button"
                                class="rsvp-ctx-word"
                                classList={{
                                  ...wordClasses(u.flags),
                                  active: absIdx >= cursor() && absIdx < cursor() + currentCount(),
                                  tagged: seg.tags.length > 0,
                                }}
                                onClick={(e) => {
                                  e.stopPropagation();
                                  setAtEnd(false);
                                  setCursor(absIdx);
                                }}
                              >
                                {u.text}
                              </button>
                            </>
                          )}
                        </For>
                      </span>
                      <Show when={nextSeg() && !lastItem().u.joinedAfter}>
                        <Show when={bridgeTags().length > 0} fallback=" ">
                          <span class="seg" style={segStyle(bridgeTags())}>{" "}</span>
                        </Show>
                      </Show>
                    </>
                  );
                }}
              </For>
            </div>
          </Show>
        </div>

        <div class="rsvp-focal" ref={focalEl} classList={{ orp: isOrpMode() }}>
          <div class="rsvp-guide rsvp-guide-top" aria-hidden="true" />
          <Show when={!loading()} fallback={<div class="rsvp-status muted">Loading…</div>}>
            <Show when={!error()} fallback={<div class="rsvp-status muted">{error()}</div>}>
              <Show
                when={isOrpMode()}
                fallback={
                  <div class="rsvp-words" aria-live="off">
                    <For each={currentFrame()}>
                      {(u, idx) => (
                        <>
                          {idx() > 0 && !currentFrame()[idx() - 1]!.joinedAfter ? " " : ""}
                          <span classList={wordClasses(u.flags)}>{u.text}</span>
                        </>
                      )}
                    </For>
                  </div>
                }
              >
                {(() => {
                  const u = () => currentFrame()[0];
                  const parts = createMemo(() => splitOrp(u()?.text ?? ""));
                  return (
                    <div class="rsvp-orp-grid" classList={wordClasses(u()?.flags ?? 0)} aria-live="off">
                      <span class="rsvp-orp-before">{parts().before}</span>
                      <span class="rsvp-orp-pivot">{parts().pivot}</span>
                      <span class="rsvp-orp-after">{parts().after}</span>
                    </div>
                  );
                })()}
              </Show>
            </Show>
          </Show>
          <div class="rsvp-guide rsvp-guide-bot" aria-hidden="true" />
        </div>

        <div class="rsvp-below">
          <div class="rsvp-tags" aria-hidden={activeTags().length === 0}>
            <For each={activeTags()}>
              {(tag) => (
                <span class="rsvp-tag-pill" style={{ "--c": tag.color }}>
                  <span class="rsvp-tag-dot" />
                  <Show when={!playing()}>
                    <span>{tag.name}</span>
                  </Show>
                </span>
              )}
            </For>
          </div>

          <Show when={!playing() && !loading() && !error()}>
            <Show
              when={atEnd() && limits && pageEndSlot() !== null && pageEndSlot()! < index.slots}
              fallback={
                <p class="rsvp-hint muted">
                  {atEnd() ? "End of passage" : "Tap anywhere or press Space to play"}
                </p>
              }
            >
              <button
                class="rsvp-next-page"
                onClick={(e) => {
                  e.stopPropagation();
                  nextLimitedPage();
                }}
              >
                Load next page <NextIcon />
              </button>
            </Show>
          </Show>
        </div>
      </main>

      <footer class="rsvp-foot" onClick={(e) => e.stopPropagation()}>
        <Show when={playing()}>
          <div class="rsvp-playing-bar muted">
            {rsvpPrefs().wpm} wpm · {rsvpPrefs().chunk === 1 ? "1 word" : "2 words"} · tap anywhere to pause
          </div>
        </Show>
        {/* Kept mounted with visibility:hidden + inert while playing so the footer height never changes (focal word
            stays at the exact same pixel) and hidden controls cannot receive focus or Enter presses. */}
        <div class="rsvp-controls" aria-hidden={playing()} inert={playing()}>
          <div class="rsvp-nav">
            <div class="rsvp-step-group" role="group" aria-label="Step back">
              <button class="rsvp-step" onClick={() => stepVerse(-1)} title="Previous verse ([)">
                <SkipBackIcon />
                <span>Verse</span>
              </button>
              <button class="rsvp-step" onClick={() => stepSentence(-1)} title="Previous sentence (Shift+←)">
                <Prev2Icon />
                <span>Sentence</span>
              </button>
              <button class="rsvp-step" onClick={() => stepWord(-1)} title="Previous word (←)">
                <PrevIcon />
                <span>Word</span>
              </button>
            </div>

            <button
              class="rsvp-play"
              onClick={(e) => {
                e.stopPropagation();
                togglePlay();
              }}
              disabled={loading() || !!error()}
              aria-label={playing() ? "Pause" : "Play"}
              title="Play (Space)"
            >
              <Show when={playing()} fallback={<PlayIcon />}>
                <PauseIcon />
              </Show>
            </button>

            <div class="rsvp-step-group" role="group" aria-label="Step forward">
              <button class="rsvp-step" onClick={() => stepWord(1)} title="Next word (→)">
                <NextIcon />
                <span>Word</span>
              </button>
              <button class="rsvp-step" onClick={() => stepSentence(1)} title="Next sentence (Shift+→)">
                <Next2Icon />
                <span>Sentence</span>
              </button>
              <button class="rsvp-step" onClick={() => stepVerse(1)} title="Next verse (])">
                <SkipForwardIcon />
                <span>Verse</span>
              </button>
            </div>
          </div>

          <div class="rsvp-pace">
            <div class="rsvp-wpm">
              <button
                class="rsvp-wpm-btn"
                disabled={rsvpPrefs().wpm <= 100}
                onClick={() => setRsvpPrefs({ wpm: rsvpPrefs().wpm - 25 })}
                aria-label="Slower"
                title="Slower (-)"
              >
                −
              </button>
              <span class="rsvp-wpm-val">{rsvpPrefs().wpm} <small class="muted">wpm</small></span>
              <button
                class="rsvp-wpm-btn"
                disabled={rsvpPrefs().wpm >= 900}
                onClick={() => setRsvpPrefs({ wpm: rsvpPrefs().wpm + 25 })}
                aria-label="Faster"
                title="Faster (+)"
              >
                +
              </button>
            </div>
            <input
              class="rsvp-slider"
              type="range"
              min="100"
              max="900"
              step="25"
              value={rsvpPrefs().wpm}
              aria-label="Words per minute"
              onInput={(e) => setRsvpPrefs({ wpm: Number(e.currentTarget.value) })}
            />
            <div class="rsvp-chunk" role="group" aria-label="Words at a time">
              <button
                aria-pressed={rsvpPrefs().chunk === 1}
                onClick={() => setRsvpPrefs({ chunk: 1 })}
                title="One word at a time (1)"
              >
                1w
              </button>
              <button
                aria-pressed={rsvpPrefs().chunk === 2}
                onClick={() => setRsvpPrefs({ chunk: 2 })}
                title="Two words at a time (2)"
              >
                2w
              </button>
            </div>
          </div>
        </div>
      </footer>
    </div>
  );
}
