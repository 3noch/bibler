# Review: security, code quality, speed

Reviewed 2026-11-14 at commit `88363aa`. Each finding has an id, a severity, where it is, what goes wrong, and a
suggested fix. Tick the box when it is dealt with (fixed, or decided against).

**How it was checked.** Read in full: `crates/api`, `crates/space`, `crates/ops`, `crates/normalize`,
`crates/server` (except `legacy.rs`), `crates/cloudflare`, and the client's `store.ts`, `syncState.ts`, `ops.ts`
(MemRows), `sw.js`, `Verse.tsx`, `localServer.ts`, `vite.config.ts`, plus the Makefile, `wrangler.toml`, `ci.sh` and
the Pages workflow. Only skimmed or grepped: `text-build`, `App.tsx`, `Bible.tsx`, `Search.tsx`, `Menu.tsx`,
`Groups.tsx`, the tests. One finding (S1) was reproduced against a throwaway local server; **everything else is from
reading the code and was not run**. No `cargo audit` / `npm audit` was run (the tools aren't installed here).

Severity: **High** = fix before production; **Medium** = fix before groups or licensed texts go public, or before
real load; **Low** = hardening or cleanup.

## Start here

| Id | Severity | Finding |
|----|----------|---------|
| S1 | High | A licensed text's book files can be downloaded whole from the self-hosted server (reproduced) |
| S2 | High | The GitHub Pages build publishes licensed texts' book files with no guard at all |
| S3 | Medium | On Cloudflare a failed write mid-op leaves rows changed with no change logged (no rollback) |
| S4 | Medium | Client-supplied `now` is never checked; it decides merge survivors and is stored as-is |
| S5 | Medium | Every group member, including anonymous view-only joiners, sees every member's email |
| S6 | Medium | Sessions never expire on the server |
| P1 | Medium | Every Durable Object loads and holds its own copy of every text's index |
| P2 | Medium | A page of a licensed text re-reads and re-parses the whole book per request, unauthenticated |
| P3 | Medium | The client clones and replays its whole state on every change (quadratic catch-up) |

What looked sound and needs nothing: session tokens (256-bit, only the hash stored, rotated on sign-in), the OAuth
flow (state + PKCE, fragment-only return), owner always taken from the session, SQL always parameterized, ids bounded
before they name files, ordinals checked against the index, the role re-check after subscribing, and no HTML
injection sinks in the client (no `innerHTML`; tag colors are validated as `#rrggbb` before they reach a style).

---

## Security

### - [x] S1 (High) Licensed book files bypass the `/text` guard on the self-hosted server

`crates/server/src/texts.rs:100` (`guard`).

The guard compares the raw request path with the limited text ids, but `ServeDir` behind it percent-decodes the path
and skips `.` segments. So a path the guard doesn't recognize still resolves to the limited text's directory. The
book file names are listed in `manifest.json`, which is served.

Reproduced on a release build with `--text build/text`:

```
/text/bsb-restricted-v1/02-GEN.abe9f27d5f81a62f.json      -> 404
/text/bsb-restricted%2Dv1/02-GEN.abe9f27d5f81a62f.json    -> 200, 322,505 bytes
/text/./bsb-restricted-v1/02-GEN.abe9f27d5f81a62f.json    -> 200, 322,505 bytes   (curl --path-as-is)
```

Harmless today (BSB-R is the public-domain BSB), but it defeats the mechanism before any licensed text uses it.

Fix: don't put limited texts' book files under the served directory at all. Either have `text-build` write them to a
separate tree (`build/text-private/<id>/`) that only the `page` handler reads, or serve `/text` from an explicit
allowlist of files built at startup instead of a deny rule in front of `ServeDir`. Add a test with the two paths above.

**Done:** `/text` now serves only an allowlist of exact paths built at startup (every file under the text directory
except limited texts' book files), compared undecoded, so no other spelling reaches a file. Tested in
`tests/router.rs` with five spellings (mutation-checked: the old guard fails it) and against the real build.

### - [x] S2 (High) The offline-only build ships limited texts' book files

`Makefile:94` (`cp -R build/text build/pages/text`), deployed by `.github/workflows/pages.yml`.

The client hides limited texts in the local-only build (`loadCatalog` filters them), but the files are still copied
and GitHub Pages serves everything. A licensed text added to `SOURCES` would be published whole on the next push to
`main`.

Fix: the same separation as S1 solves this (a private tree is never copied). Until then, have `make pages` copy only
texts without `limits`, and fail if a limited text's book file is in `build/pages`.

**Done:** `make pages` copies texts through `scripts/public-texts.mjs`: only texts without `limits`, a `texts.json`
without them, and a failure if a limited text's directory ends up in the output.

### - [x] S2b (Medium, unverified) Check the same bypass on Cloudflare

`crates/cloudflare/wrangler.toml:31` (`run_worker_first`), `crates/cloudflare/src/lib.rs:485`.

The book files are in the static assets; only the `run_worker_first` pattern keeps them from being served directly.
I could not run wrangler here, so I don't know whether `/text/bsb-restricted%2Dv1/<file>` matches that pattern or
falls through to the asset. Test it on QA (`curl --path-as-is`), and add the case to `test/pages.mjs`. Also: the
pattern list is hand-maintained per text, so a new limited text that isn't added there is served whole. The S1 fix
(book files outside the assets directory, read by the Worker from somewhere else, e.g. R2 or bundled) removes both
risks; at least make `cloudflare-assets` fail when a limited text in `texts.json` has no `run_worker_first` line.

**Done:** checked under local `wrangler dev` (the same asset router): every other spelling (`%2D`, `%2d`, `//`,
`%2F`) is a 307 to the canonical path, which reaches the Worker's 404; `.` and `..` segments 404 directly. Those
cases are now in `test/pages.mjs`. `make cloudflare-assets` runs `scripts/check-limited-routes.mjs`, which fails if a
limited text lacks its `run_worker_first` line. Not tried on the real edge (QA) yet.

### - [x] S3 (Medium) No rollback on Durable Objects: a storage failure mid-op diverges the space

`crates/cloudflare/src/object.rs:301` (`op`), `crates/space/src/lib.rs:245-249`.

`apply_by` checks everything before its first write, which covers invalid ops, but not a write that fails partway:
`write_row` for each row, then `insert_change`. The error is caught and turned into `close(ws, "storage error")`, so
nothing is rolled back. Rows are then changed with no entry in `changes`: no client is told, and the retried op is
computed against the half-written state (often rejected, e.g. `tag_deleted`).

The realistic trigger is size. `tag_delete` puts a `{before, after}` pair for every live tagging of the tag in one
change (`crates/ops/src/lib.rs:420`); a few thousand taggings exceed Durable Objects' 2 MB row limit, and the
`INSERT INTO changes` fails after every tagging was already tombstoned. `merge` and `reassign_author` have the same
shape.

Fix: run each op inside the storage's synchronous transaction (`ctx.storage.transactionSync`; workers-rs 0.8.7
doesn't wrap it, so call it through `js-sys`), which does roll back. Independently, bound a change's size: split
`tag_delete` so taggings are tombstoned implicitly by the tag's deletion (readers already hide taggings of deleted
tags), or reject ops whose change would exceed a limit before writing.

**Done:** every Durable Object write (ops, pruning, schema, merge, reassign, history) runs in `transactionSync`
(`Space::atomic`, called through `js-sys`). Checked under `wrangler dev` by failing an op after all its writes (on a
copy): nothing remained. `space::apply_by` refuses a change over `MAX_CHANGE_BYTES` (900 KB, about 2,600 taggings
in one `tag_delete`) as `too_large` before writing; tested in `tests/retention.rs`. **Still open:** deleting such a
tag is now refused rather than possible; making `tag_delete` not list every tagging would lift that (a fixtures and
ops change).

**Then (2026-11-15):** the `too_large` refusal no longer stops deleting a big tag: the client deletes a tag with more
than 1,000 live taggings as erases of at most 1,000 each (within one text and book) followed by `tag_delete`, all one
undo step (`deleteTagIntents` in `ops.ts`; tested in TS with 2,600 taggings, delete then undo, and in `space` that
1,000-tagging erases fit under the cap).

### - [x] S4 (Medium) Client timestamps are trusted

`crates/api/src/check.rs:158` (`check_op` never looks at `now`); used throughout `crates/ops`.

Every op carries a client `now` (any `i64`) that becomes `created_at`, `updated_at`, `deleted_at`, `edited_at`, and
`created_at` picks the survivor of a merge. In a group, a member can send `now` far in the past so their tagging
always survives merges, forge comment times, or send a value above 2^53, which other members' browsers read
imprecisely (their copy of the row then differs from the server's, so reverts of it conflict).

Fix: in `check_op`, require `0 <= now <= server_now + some slack` (an hour, as `check_history` does). A lower bound
can't be strict (offline edits arrive late), but 0 and the upper bound cost nothing. Mirror it in `check.ts`.

**Done:** both servers clamp `now` into `[server time - 1 year, server time]` before applying (`api::check::clamp_time`), rather than rejecting: a device whose clock is off keeps its edits, and its optimistic copy is corrected by the change it gets back. Not mirrored in `check.ts`: the offline-only build's server runs on the same clock as its client.

### - [x] S5 (Medium) Member emails are visible to every member

`crates/api/src/groups.rs:329` (`detail`).

`GET /api/groups/:id` returns each member's name and email to any member, and anyone with a view-only invite link
can join anonymously. So a read link is also a way to list the group's email addresses.

Fix: return emails to admins only (others get the name, or "Anonymous"). Decide together with the open TODO on
anonymous joins and write-enabled links.

**Done:** `GET /api/groups/:id` gives emails to admins only; others see names (tested in `tests/groups.rs`).

### - [x] S6 (Medium) Sessions and anonymous owners live forever

`crates/api/src/accounts.rs` (`SESSION_OWNER`), `crates/api/src/session.rs:52`.

The cookie lasts a year, but the server accepts a token for as long as its row exists, and nothing deletes rows:
a leaked token works indefinitely, and there is no "sign out everywhere". Separately, every cookieless
`POST /api/session` writes an owner and a session (two D1 writes) that are never removed, so bots grow the accounts
database without bound.

Fix: check `created_at` in `SESSION_OWNER` (e.g. reject after 400 days, and refresh the cookie and row when older
than 30), delete expired rows opportunistically, and on sign-out offer deleting all of the owner's sessions. For
anonymous visitors, consider not creating the owner until the first write (or until a group is joined).

**Done:** sessions expire 400 days after last use (`SESSION_MAX_AGE_MS`); `POST /api/session` (every app start) renews one over 30 days old and re-sends its cookie; each new session deletes up to 100 expired ones (index on `created_at`). Imported pre-spaces sessions count as renewed. Tested: `sessions_expire_unless_used_and_use_renews_them`. Then (2026-11-15): **sign out everywhere** (`POST /api/logout?everywhere=1`, `api::accounts::logout_everywhere`;
"Sign out everywhere" on the account card) deletes every session of the account and closes its sockets in its
personal space and each group; another device then can't reconnect, and starts anonymous on its next load. Tested in
`api/tests/accounts.rs`, the server's auth test and Cloudflare's `auth.mjs` (part 5: the other device's open socket
is closed). **Decided against:** creating anonymous owners lazily. An owner is one small row whose id names its
personal space before anything is written, and its session expires; it isn't worth a second kind of owner.

### - [x] S7 (Low) No limits on what a space or owner can store

`crates/space`, `crates/api/src/groups.rs:206`.

Beyond per-field sizes there are no quotas: tags, taggings and comments per space, groups per owner, members per
group. Rate limits are already on your list; quotas are the other half (a slow client can still fill a Durable
Object or D1). Suggest generous caps checked in `apply_by` / `handle` (e.g. 5,000 tags, 200,000 live taggings,
100 groups created per owner).

**Partly done:** 5,000 live tags per owner (`space::MAX_TAGS`, refused as `too_many_tags`), 100 groups created per owner (`too_many_groups`), 1,000 members per group (`group_full`); tested. Then (2026-11-15): 200,000 live taggings and 50,000 live comments per owner (`space::MAX_TAGGINGS`,
`MAX_COMMENTS`; `too_many_taggings`, `too_many_comments`). Rather than counting rows per op, each member's row keeps
its live counts (schema v4, counted once by the migration and after an import), moved by each change's delta in
`apply_by`; a change that adds none (a paint that only merges) is never refused. Tested: the fixture runner checks
the kept counts against the rows after every applied fixture op, and a cap test; mutation-checked (6/6).

### - [x] S8 (Low) Merge chains make one op cost up to 10,000 queries

`crates/ops/src/lib.rs:262` (`resolve_tagging`, `MAX_CHAIN`).

A chain grows by one each time a survivor is itself merged into an older tagging, and "older" is client-chosen
(S4). After building a long chain, every `comment_create` on its first link walks it one SQL query per step. Bounded
`now` (S4) plus a much lower `MAX_CHAIN` (a real user never gets near 100), or the quota in S7, closes it.

**Done:** `MAX_CHAIN` is 1,000 in both languages, and S4 bounds the times a chain could be built from.

### - [x] S9 (Low) Reverting a `reassign` change desynchronizes the log and the table

`crates/space/src/lib.rs:525` (`write_row` for comments), `:427` (`reassign_author`).

A `reassign-…` change is revertible like any other (its op id passes `valid_id`). The revert's change says the
author went back, but `write_row`'s `ON CONFLICT` clause doesn't update `author_id`, so the table and the change log
disagree. Only the account itself can do it, and only to its own comments. Simplest: refuse `revert` when the
target's kind is `reassign`.

**Done:** refused as `conflict` in both languages; tested in `tests/reassign.rs`.

### - [x] S10 (Low) Group administration isn't transactional

`crates/api/src/groups.rs:254-273`, `:303`.

"Is this the last admin?" is a read followed by a separate write. Two admins demoting each other at the same moment
leave a group with none. Also, when the last member leaves, the invites are deleted but the `groups` row and the
space's data stay forever. Fix with a single conditional statement (`UPDATE … WHERE (SELECT COUNT(*) …) > 1`) and
decide what deleting a group means (already on your "Not yet" list).

**Done:** demotion and removal are single conditional statements, checked afterwards (tested: two admins, one may step down, then the other may not). **Still open:** what deleting a group means.

### - [x] S11 (Low) Missing response headers

`crates/cloudflare/_headers`, `crates/server/src/lib.rs:121`.

No `Content-Security-Policy`, `X-Content-Type-Options: nosniff`, `Referrer-Policy` or `frame-ancestors`. The client
has no injection sinks today, so this is defense in depth for an app that shows other people's text (group comments,
tag names). A strict policy is cheap here: everything is same-origin (`default-src 'self'; style-src 'self'
'unsafe-inline'; connect-src 'self' wss:; frame-ancestors 'none'`).

**Done:** both servers send `nosniff`, `X-Frame-Options: DENY`, `Referrer-Policy` and a CSP (`api::SECURITY_HEADERS`, `content_security_policy`; `_headers` for Cloudflare's assets). Browser-checked on both (wrangler dev): no violations, sync connects, the service worker installs.

### - [x] S12 (Low) Self-hosted server behind a proxy, and missing timeouts

- `crates/server/src/main.rs:64`: cookies are `Secure` only with `--tls-cert`. Behind a TLS-terminating proxy they
  are not, and the OAuth callback is built with `http://` unless `--public-url` is set. Derive both from
  `--public-url` when it starts with `https://`.
- `crates/server/src/sync.rs:257`: a socket that never sends `hello` is held forever, and there is no server ping or
  idle timeout, so half-open connections accumulate. Add a hello deadline (10 s) and a periodic ping.
- `crates/server/src/auth.rs:85`: the token exchange has no timeout set; a stalled Google call holds a blocking
  thread.
- No per-request timeout on the HTTP listener (slow-request connections are free to hold).

**Partly done:** `--public-url https://…` now makes cookies `Secure`; a socket must say hello within 15 s (checked: closed after 15 s); the server pings every 30 s and closes a socket silent for 90 s; the token exchange has a 15 s timeout. Then (2026-11-15): a connection must finish its request headers within 30 s (hyper's header-read timeout, which
needs the timer `bounded` sets), and an API request, body included, gets `408` after 30 s (`TimeoutLayer`; a sync
socket's upgrade answers at once, so sockets aren't affected). Checked on a throwaway server with a raw socket: both
close at 30.0 s. A sign-in whose merge takes longer gets a 408 but the merge finishes (it's idempotent: signing in again
completes).

### - [x] S13 (Low) Internal URLs built without encoding

`crates/cloudflare/src/lib.rs:267`, `:308`.

`format!("https://space/kick?owner={who}&space={space}")` puts a URL path segment into a query string. It is safe
today only because `who` must already be a member id (hex). Encode it (`api::google::enc`) so the safety doesn't
depend on a check elsewhere.

**Done:** the kick, export and reassign URLs encode their values.

### - [x] S14 (Low) Build pipeline pins

- `crates/cloudflare/ci.sh:21` pipes `sh.rustup.rs` into a shell on every deploy build.
- `.github/workflows/pages.yml:23-45` pins actions by tag, not commit SHA; the job has `pages: write` and
  `id-token: write`.
- `packages/app/vite.config.ts:77` ships source maps to production (fine if the repo is public; a choice otherwise).
- Add `cargo audit` (or `cargo deny`) and `npm audit` to `make check`; neither has been run.

**Partly done:** the Pages workflow's actions are pinned to commit SHAs (tag noted beside each). `make audit` runs
`cargo audit` (installed into `build/tools`) and `npm audit`; their first run found 8 Rust advisories (libsqlite3-sys
via SQLite CVE-2026-119375, four in rustls, rustls-webpki, webpki-roots, tokio) and one npm (seroval, via Solid), all
fixed by updates: rusqlite 0.40 -> 0.42 (the only breaking bump; no code changes needed), the rest in-range, plus
`npm audit fix` (default.nix `npmDepsHash` updated; `nix-build -A client` checked). Both audits now report nothing.
Not added to `make check`, which shouldn't fail on a new advisory unrelated to the change being checked.
`ci.sh` now downloads `rustup-init` 1.29.3 for the build machine's architecture and checks its sha256 (pinned in the
script, computed from the binaries) before running it; checked on macOS with coreutils (a good and a wrong
checksum), not yet in the Linux build image. Source maps keep shipping: the repository is public, so they reveal
nothing the source doesn't.

---

## Speed

### - [x] P1 (Medium) Each Durable Object fetches and keeps every text's index

`crates/cloudflare/src/object.rs:91`, `:399` (`load_texts`).

The constructor blocks every event until it has fetched `texts.json` plus a manifest and an index per text: 9 asset
fetches and about 930 KB today (4 texts × 232 KB), on every wake, including a visitor's read-only `hello`. Each
object then keeps its own parsed copy (about 150 KB per text). Objects of one class share an isolate's 128 MB, so a
few hundred awake spaces holding 600 KB each is a real ceiling, and all of it grows with every translation added.

Fix: share one copy per isolate (a `thread_local` `Rc<Texts>`, as `lib.rs` already does for the Worker), and load
lazily: only on the first `paint`/`erase`, only the text that op names, inside `block_concurrency_while` so op order
is kept. A `hello` then needs no assets at all.

**Done:** `crates/cloudflare/src/texts.rs` holds one copy per isolate, shared by the Worker and every Durable Object; a text is loaded the first time an op or page names it (inside `block_concurrency_while`, so op order is kept), and a `hello` loads nothing. A failed load now closes the socket (the client re-sends) instead of rejecting the op as `bad_text`, which dropped it for good.

### - [x] P2 (Medium) Licensed pages parse a whole book per request

`crates/server/src/texts.rs:79`, `crates/cloudflare/src/lib.rs:456`.

Each `/api/text/<id>/page` reads the book file (up to 476 KB for Psalms), parses it into a `serde_json::Value`,
slices a few verses and throws the rest away; the Worker also re-fetches and re-parses the manifest. The route needs
no session, so it is also the cheapest way to burn CPU (on Workers' free plan, a 10 ms budget per request).

Fix: have `text-build` write limited texts pre-split (one file per chapter, or per page chunk), so the server only
concatenates; or cache parsed books in memory (an LRU of a few). Require a session on the route so the planned
per-owner rate limit applies.

**Done:** both servers keep the last four parsed book files (`parsed_book`, `texts::book`), so a page no longer re-reads and re-parses its book or the manifest. **Not done:** requiring a session on the route (a first visit can read a page before its session exists); worth doing together with rate limits.

### - [x] P3 (Medium) The client rebuilds its whole state for every change

`packages/scripture/src/syncState.ts:308` (`rebuild`), `:137` (`submit`), `packages/scripture/src/ops.ts:415`, `:463`.

- `rebuild()` runs on every server `change`: it copies all four maps (rows and up to every change held) and replays
  every pending op. A replay of N changes is N full copies; near `REPLAY_LIMIT` (10,000) with a large space that is
  seconds of blocked main thread. Batch: apply all changes that arrive in one task, then rebuild once (or rebuild
  only when a pending op exists, since without one `view` can be `base`).
- `submit()` copies the whole view per edit, and `liveTaggingsOfTag` / `taggingsNear` scan every tagging (every
  tag's, tombstones included) per paint. This is the paint path. `CLAUDE.md` plans per-tag sorted interval arrays;
  until then a `Map<tag, TaggingRow[]>` of live taggings in `MemRows` removes the scan.
- `store.ts:518`, `:526`, `Bible.tsx:713`: `[...(m.get(k) ?? []), t]` inside loops is quadratic per key; push into
  the array instead. Each rendered chapter (up to 9) also walks every visible tagging on every change.

None of this hurts at hundreds of taggings; it will at tens of thousands, and tombstones never go away (Q3).

**Done:** during a replay (before `ready`) a change only reaches `base`; the view is rebuilt once, at `ready` or when
first read (`view` and `pending` are getters that bring it up to date), and nobody is notified per change. With no
pending ops the view is the base itself, with no copy. The four copy-per-push loops now push. Tested (mutation-checked):
300 replayed changes notify nobody until `ready`, and reading `view` mid-replay sees them. **Not done:** a per-tag
index in `MemRows` (the scan per paint is as costly as the copy `submit` already makes; both want copy-on-write rows).

### - [x] P4 (Medium) The whole base is rewritten to localStorage after every edit

`packages/app/src/store.ts:238` (`saveNow`); `packages/app/src/localServer.ts` does the same per op.

200 ms after each change the client serializes every row, up to 1,000 changes and 2,000 op ids synchronously, and
localStorage holds about 5 MB per origin for all spaces together. A heavy user hits the quota (the "Could not save
locally" notice) and pays a growing pause per edit before that. Move the base cache to IndexedDB with one record per
row (write only what a change touched); keep localStorage for the small keys. Already noted for the local-only build
in `packages/app/CLAUDE.md`; it applies to the synced build too.

**Partly done:** the base is written only when its seq (or its last op, at the same seq) changes, decided from a small
side key `<base key>:seq` instead of parsing the stored base; an edit alone now writes only the outbox and undo.
Browser-checked on a throwaway server: an offline paint wrote only `outbox` and `undo`, and synced after a reload.
Then (2026-11-15): the base lives in IndexedDB (`packages/app/src/idb.ts`, one record per space, written as a
structured clone, no JSON string), out of localStorage's 5 MB. Its asynchronous write is fine on `pagehide`: the base
is only a cache (a lost write means a longer replay), while the outbox of unsent ops stays in localStorage, written
synchronously. "Never to a lower seq" is decided inside the write's transaction, so tabs can't interleave. A base
left in localStorage by an older build is read once and removed after the first write to IndexedDB; signing out
clears IndexedDB too. Opening a space now awaits its base (`switchSpace` is async; a switch overtaken by another is
dropped). The snapshot's tombstone seqs (`dead`, Q3) are now persisted with it. Browser-checked on a throwaway
server: the base written at each new seq, an offline reload showing tags from IndexedDB, a localStorage base from
an older build loaded offline and then moved, switching to a group and back (each space its own record), and "Sign
out everywhere" (the account's sessions gone on the server, every cached base cleared, the page anonymous). Not
done: one record per row (writing only what a change touched); the whole base is still cloned at each new seq.

### - [x] P5 (Low) `taggings_near` scans a tag's taggings up to the paint

`crates/space/src/lib.rs:682`.

`start_ord <= ? AND end_ord >= ?` can only use the index for the first condition, so a paint near the end of the
Bible reads every earlier tagging of that tag. Because a tag's taggings are disjoint, at most one of them starts
before `start` and reaches it: query `start_ord BETWEEN ?start AND ?end` and union the single row
`start_ord < ?start ORDER BY start_ord DESC LIMIT 1` (kept if its end reaches `start`).

**Done:** two index ranges joined by `UNION ALL` (query plan checked: both use `taggings_live`; mutation-checked by the fixtures). The 3,000-tagging test went from 1.1 s to 0.3 s.

### - [x] P6 (Low) Self-hosted store thrashes past 256 spaces, and opens connections freely

`crates/server/src/store.rs:140`, `:236-263`.

- At 256 open spaces the writer drops all connections, and each reopen runs the 12 schema statements. With more
  than 256 active spaces every op pays that. Use an LRU.
- Reads keep at most 4 pooled connections per database; beyond that every read (including the session lookup on
  each request) opens a new SQLite connection and sets three pragmas.
- A read of a space with no file builds an in-memory database with the full schema each time, three times per new
  visitor's `hello`. Answer "empty" directly, as the Durable Object does with `created`.
- One writer thread serves every space and the accounts database, so a long merge blocks all writes. Fine at
  self-hosted scale; worth knowing.

**Done:** the writer evicts the least recently used connection; empty-space readers are pooled; accounts keep up to 16 pooled readers. The single writer thread is unchanged.

### - [x] P7 (Low) The accounts schema runs on every isolate start

`crates/cloudflare/src/lib.rs:85`.

Each new Worker isolate sends the whole `CREATE … IF NOT EXISTS` batch to D1 before its first request. Move the
schema to wrangler D1 migrations run at deploy.

**Done:** `crates/cloudflare/migrations/0001_accounts.sql`; `ci.sh deploy` (unless `--dry-run`), `make cloudflare-qa`
and `make cloudflare-deploy` run `wrangler d1 migrations apply ACCOUNTS --remote` (with the same `--env`) first;
`make cloudflare-dev` and `test/run.sh` apply them locally. The Worker no longer sends the schema. `api/tests/
d1_migrations.rs` applies the migrations and `api::accounts::schema_statements` to empty databases and requires the
same tables and indexes, so the self-hosted schema and D1's can't drift (a new schema change needs both: a statement
in `SCHEMA` and a new migration file). Checked: `make cloudflare-test` (schema from migrations only) and `ci.sh`'s
`--env` handling; not yet run against a real D1.

### - [x] P8 (Low) Sign-in merge is quadratic and unbounded

`crates/space/src/lib.rs:809` (a linear search of all rows per comment), `crates/cloudflare/src/lib.rs:276`.

On Cloudflare the anonymous space's export travels as one JSON body and is applied as thousands of statements in one
Durable Object request. Index the taggings by id once; consider chunking the merge (it is already idempotent).

**Done:** taggings are indexed by id once, and on Cloudflare the merge runs in one transaction (S3). Not chunked.

---

## Code quality

### - [x] Q1 A failed `hello` on Cloudflare leaves the socket open and silent

`crates/cloudflare/src/object.rs:207-240`.

Storage errors in the hello branch propagate with `?` out of `websocket_message`; the socket stays open, never gets
`ready`, and the client shows "syncing" until the user leaves and returns (it only pings after 30 s hidden).
Close the socket on error (as `op` does), and give the client a deadline for `ready` after which it reconnects.

**Done:** the Durable Object closes the socket on any error handling a message (`Space::on_message`). The client
replaces a socket that goes 20 s without a message before `ready` (`READY_QUIET_MS`; each message resets it, so a
long replay is fine); browser-checked against a proxy whose socket never speaks: replaced at 20 s.

### - [x] Q2 The two servers duplicate their flows

`crates/server/src/auth.rs` and `crates/cloudflare/src/lib.rs` each implement the callback, `sign_in`,
`carry_groups`, `session`, `logout`; `sync.rs` and `object.rs` each implement hello/reset/replay/op/history.
`api::groups` shows the pattern that avoids this (logic over an `AccountsDb` trait). The sign-in sequence and the
socket state machine are the parts where a drift would be a security bug, so they are worth lifting into `api` the
same way, with the servers supplying only I/O.

**Done:** `api::sync` holds the socket's decisions: reading a frame before and after `ready` (`first`, `next`: frame
size, protocol version, hello's pending cap), answering a hello (`catch_up`: reset or replay, then `ready`, in one read
transaction on the server and one event in the Durable Object), the checks before an op (`admit`: role, text,
clamped time) and what its result tells the client (`answer`: ack, reject, or close on a storage error). The
`api::accounts` flows hold sessions and signing in over `AccountsDb` (`session_owner`, `open_session`, `logout`,
`sign_in_with` with a small `Spaces` trait for merging and reassigning), so the store lost its eight session and
identity methods and the Worker its D1 helpers. What's left in each server is I/O: sockets, the hub or broadcast,
fetches to Durable Objects, cookies and redirects. A side effect: the self-hosted server's replay is now one read
transaction (it read page by page before, and recovered when pruning landed in between), and a gap in its live
stream closes the socket instead of refilling it (the client replays on reconnecting). Tested by the existing server
and Cloudflare suites, plus `api/tests/accounts.rs` (sessions, linking, merging with groups, the race in Q5).

### - [x] Q3 Tombstones and pruned changes are never collected

`crates/space/src/lib.rs:376` (`reset` sends every row, deleted ones included), `:314`.

Every merge and erase leaves a tombstone, kept forever and sent in every `reset` and held in every client's base.
Pruned changes keep their rows too. A long-lived space only grows. Once a tombstone is older than the retention
window nothing can revert it; those can be deleted (keeping merged ones that live comments still point through), and
`reset` can skip them.

**Done:** every tag, tagging and comment row records the seq of the change that last wrote it (`changed_seq`, schema
v3; existing rows get theirs from the changes not yet pruned). When `prune` blanks a range of changes it deletes the
deleted rows last written in that range that nothing refers to (a comment on a tagging, a tagging merged into it, a
tagging of a tag), then what deleting those frees. So a merged tombstone stays while a comment is reached through it,
and a hidden comment keeps its erased tagging. Pruned change rows (kept so a re-sent op is a duplicate) are deleted
after a year (`OP_ID_KEEP_MS`), always keeping the last one, which holds the seq; an op re-sent after that is applied
again. `ready` now says `pruned_through`, and the client drops rows by the same rule (`collect` in `syncState.ts`; it
tracks each tombstone's last seq, persisted in the snapshot, and guesses the reset's or snapshot's seq when it
doesn't know, which only delays dropping a row). Both servers call `space::upkeep` after each op. Tested:
`space/tests/collect.rs` (9) and TS `collect` + sync tests; mutation-checked on a copy (Rust 6/6, TS 5/6; the
survivor is equivalent: a live row's stale seq is harmless because `collect` also checks `deleted_at`).

### - [x] Q4 `same_origin` ignores the scheme and trusts `Host`

`crates/api/src/session.rs:44`.

It accepts any scheme (`http://host` passes on an HTTPS site) and, on the self-hosted server, compares with the
`Host` header, which a proxy may rewrite. Compare with `--public-url` when it is set, and require the scheme to
match. Also consider rejecting a missing `Origin` on the WebSocket upgrade (browsers always send it).

**Done:** Cloudflare compares the whole origin with the request's (`exact_origin`); the self-hosted server does
when `--public-url` is set, else the host as before. A missing `Origin` is still accepted: browsers always send it,
so refusing it would only stop non-browser clients.

### - [x] Q5 Errors are strings

`Result<_, String>` runs through `space`, `api::groups` and the store, so callers can't tell a constraint failure
from an I/O error (e.g. two concurrent first sign-ins of one identity surface as "internal"). A small error enum in
`space` would let the servers answer precisely.

**Done:** `space::Error` (`Constraint` or `Storage`) is the error of the `Db` trait, every `space` function,
`AccountsDb`, `api::groups`, `api::accounts` and the self-hosted store; rusqlite errors are classified by code,
Durable Object and D1 errors by message. The concurrent first sign-in now works: the second insert of the identity
breaks its key, and `sign_in_with` decides once more and finds the first's account (tested by injecting the race).

### - [x] Q6 Small things

- `crates/api/src/groups.rs:103` and `:281`: `role_of` and `membership` are the same query; `:202` treats an
  unparseable body as `null` (a malformed request then reports `bad_name` rather than 400).
- `crates/api/src/protocol.rs:139`: `ServerMsg::json` returns `""` if serialization fails; an empty frame would
  make clients throw in `JSON.parse`. It can't fail for these types, so `expect` would be more honest.
- `crates/space/src/lib.rs:81`, `:157`: the schema version is a string compared with `"1"`; the next migration will
  want an integer and a loop.
- `packages/app/src/store.ts:795`: `JSON.parse` on a socket frame is unguarded; one bad frame throws inside
  `onmessage` and the socket stays open.
- `crates/server/src/sync.rs:346`: history events go to every socket in the space and are filtered by the receiver;
  fine, but every member's scroll wakes every socket.
- Tag and group names accept control and bidi characters (`check_name` only trims). Rendering is safe; lists can
  be made confusing. Reject `char::is_control`.

**Partly done:** `role_of` reuses `membership`; an unparseable groups body is `400 bad_request`; `ServerMsg::json`
`expect`s (documented as unreachable); the client closes the socket on a frame it can't parse; tag and group names
refuse control characters (Unicode Cc) in both languages, with four new fixture cases. The schema version is now an integer with one migration per version (`space::migrate`). Then (2026-11-15): the hub
gives each member its own channel for kicks and history, beside the space's for changes, so one member's scrolling
wakes only their own sockets (hub tests; the Durable Object already sent history by socket tag). Names also refuse
the bidi embedding, override and isolate controls (U+202A-202E, U+2066-2069), in both languages and for groups;
zero-width joiners and other format characters stay allowed (some scripts need them). Three new fixture cases (85);
mutation-checked in both languages.

---

## Not covered

- `crates/text-build` (a build tool over trusted, frozen input) and `crates/server/src/legacy.rs` (one-time import).
- The UI components beyond a search for injection sinks; no browser testing was done for this review.
- Dependency advisories (run `cargo audit` and `npm audit`).
- Anything on a real Cloudflare deployment, in particular S2b.
