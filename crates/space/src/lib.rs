//! One **space** = one SQLite database = one sync stream: the unit a Durable Object (or the self-hosted server's
//! `spaces/<id>.sqlite`) holds. A personal space has one member; the schema is multi-owner so a shared space
//! (a group) can later use the same tables: every row keeps its `owner_id`, ops only see their own owner's rows
//! (`ops::RowSource` is owner-scoped), ids are unique within the space, and `changes` has ONE `seq` for the whole
//! space (every member's client needs the same total order to rebase).
//!
//! The SQL runs over the small [`Db`] trait so the same statements serve rusqlite and Durable Object storage.
//! Callers wrap [`apply`] in a transaction (on Durable Objects, one synchronous call is atomic). `apply` does all its
//! checks before its first write, so a failed op writes nothing even without a rollback.
//!
//! **Retention**: [`prune`] blanks the payload of changes older than the retention period, oldest first, a bounded
//! batch per call (servers call it after each applied op, so pruning keeps up without long-running work). A pruned
//! change keeps its row (seq, author, op id), so a re-sent op is still recognized as a duplicate forever; it just
//! can no longer be replayed or reverted. `meta.pruned_through` is the last pruned seq: a client whose last seq is
//! older gets a [`reset`] (every row) instead of a replay.
//!
//! **Collection**: each row records the seq of the last change that wrote it (`changed_seq`). Once that change is
//! pruned nothing can revert the row, so a deleted row nothing refers to (no comment on a tagging, no tagging merged
//! into it, no tagging of a tag) is deleted outright when its change is pruned ([`prune`] does it). Such a row only
//! ever mattered to undo; clients drop it by the same rule (`packages/scripture/src/syncState.ts`, `collect`). Change
//! rows themselves (kept after pruning so a re-sent op is still a duplicate) are deleted after [`OP_ID_KEEP_MS`].

mod history;
pub use history::{forget_history, history, merge as merge_history, put_history, HistoryEntry, Pos, HISTORY_KEEP};

use ops::{effect, Change, CommentRow, Intent, Op, OpError, PaletteRow, Row, RowSource, TagRow, TaggingRow};
use std::cell::RefCell;

/// A SQLite value (the subset this schema uses).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Null,
    Int(i64),
    Text(String),
}

impl From<&str> for Value {
    fn from(s: &str) -> Self {
        Value::Text(s.to_string())
    }
}
impl From<String> for Value {
    fn from(s: String) -> Self {
        Value::Text(s)
    }
}
impl From<&String> for Value {
    fn from(s: &String) -> Self {
        Value::Text(s.clone())
    }
}
impl From<i64> for Value {
    fn from(n: i64) -> Self {
        Value::Int(n)
    }
}
impl From<u32> for Value {
    fn from(n: u32) -> Self {
        Value::Int(i64::from(n))
    }
}
impl From<u64> for Value {
    fn from(n: u64) -> Self {
        Value::Int(i64::try_from(n).unwrap_or(i64::MAX))
    }
}
impl<T: Into<Value>> From<Option<T>> for Value {
    fn from(v: Option<T>) -> Self {
        v.map_or(Value::Null, Into::into)
    }
}

/// A storage failure. Most callers only log it; [`Error::Constraint`] says a write broke a uniqueness or foreign-key
/// constraint, which (since every op is checked first) means another write raced it: retrying sees that write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    Constraint(String),
    Storage(String),
}

impl Error {
    /// Classify an SQLite error message (Durable Objects and D1 give only text): `... constraint failed ...`.
    #[must_use]
    pub fn from_message(message: String) -> Self {
        if message.contains("constraint failed") {
            Error::Constraint(message)
        } else {
            Error::Storage(message)
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Constraint(m) | Error::Storage(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for Error {}

impl From<String> for Error {
    fn from(e: String) -> Self {
        Error::Storage(e)
    }
}

impl From<&str> for Error {
    fn from(e: &str) -> Self {
        Error::Storage(e.to_string())
    }
}

impl From<Error> for String {
    fn from(e: Error) -> Self {
        e.to_string()
    }
}

/// Synchronous SQL with positional `?` parameters.
pub trait Db {
    /// # Errors
    /// On SQL failure.
    fn exec(&self, sql: &str, params: &[Value]) -> Result<(), Error>;
    /// # Errors
    /// On SQL failure.
    fn query(&self, sql: &str, params: &[Value]) -> Result<Vec<Vec<Value>>, Error>;
}

/// Run once per database open (idempotent). No PRAGMAs: Durable Objects reject most of them; the self-hosted
/// server sets its own.
pub const SCHEMA: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)",
    "INSERT OR IGNORE INTO meta (key, value) VALUES ('schema', '1')",
    "CREATE TABLE IF NOT EXISTS members (owner_id TEXT PRIMARY KEY, created_at INTEGER NOT NULL)",
    "CREATE TABLE IF NOT EXISTS tags (
      id TEXT PRIMARY KEY,
      owner_id TEXT NOT NULL REFERENCES members(owner_id),
      name TEXT NOT NULL,
      color TEXT NOT NULL,
      description TEXT,
      created_at INTEGER NOT NULL,
      updated_at INTEGER NOT NULL,
      deleted_at INTEGER,
      UNIQUE (owner_id, id)
    )",
    // Backstop only (ASCII lower()); the real rule (Unicode case-insensitive) is enforced by ops::effect.
    "CREATE UNIQUE INDEX IF NOT EXISTS tags_live_name ON tags (owner_id, lower(name)) WHERE deleted_at IS NULL",
    "CREATE TABLE IF NOT EXISTS taggings (
      id TEXT PRIMARY KEY,
      owner_id TEXT NOT NULL,
      tag_id TEXT NOT NULL,
      text_id TEXT NOT NULL,
      start_ord INTEGER NOT NULL,
      end_ord INTEGER NOT NULL,
      created_at INTEGER NOT NULL,
      deleted_at INTEGER,
      merged_into TEXT,
      FOREIGN KEY (owner_id, tag_id) REFERENCES tags (owner_id, id),
      CHECK (start_ord < end_ord)
    )",
    "CREATE INDEX IF NOT EXISTS taggings_live ON taggings (owner_id, tag_id, text_id, start_ord)
      WHERE deleted_at IS NULL",
    "CREATE TABLE IF NOT EXISTS palettes (
      owner_id TEXT PRIMARY KEY REFERENCES members(owner_id),
      tags TEXT NOT NULL,
      updated_at INTEGER NOT NULL
    )",
    // Ownership of `tagging_id` is checked by ops::effect (owner-scoped reads); the FK is a backstop.
    "CREATE TABLE IF NOT EXISTS comments (
      id TEXT PRIMARY KEY,
      owner_id TEXT NOT NULL REFERENCES members(owner_id),
      tagging_id TEXT NOT NULL REFERENCES taggings(id),
      body TEXT NOT NULL,
      created_at INTEGER NOT NULL,
      edited_at INTEGER,
      deleted_at INTEGER
    )",
    "CREATE INDEX IF NOT EXISTS comments_by_tagging ON comments (owner_id, tagging_id)",
    // Further tables and indexes come from `MIGRATIONS`.
    // Each member's reading history (`history`): not part of the change log.
    "CREATE TABLE IF NOT EXISTS history (
      owner_id TEXT NOT NULL,
      id TEXT NOT NULL,
      anchor_ord INTEGER NOT NULL,
      anchor_at INTEGER NOT NULL,
      last_ord INTEGER NOT NULL,
      last_at INTEGER NOT NULL,
      gone INTEGER NOT NULL DEFAULT 0,
      PRIMARY KEY (owner_id, id)
    )",
    // `owner_id` = the op's author. `seq` is per space.
    "CREATE TABLE IF NOT EXISTS changes (
      seq INTEGER PRIMARY KEY,
      owner_id TEXT NOT NULL,
      op_id TEXT NOT NULL,
      kind TEXT NOT NULL,
      payload TEXT NOT NULL,
      created_at INTEGER NOT NULL,
      UNIQUE (owner_id, op_id)
    )",
];

/// The schema version [`init`] brings a database to. [`SCHEMA`] is version 1; [`migrate`] takes it from there.
pub const SCHEMA_VERSION: i64 = 4;

/// Create the tables if needed and bring them to [`SCHEMA_VERSION`], one version at a time.
///
/// # Errors
/// On SQL failure, or a database newer than this code.
pub fn init(db: &impl Db) -> Result<(), Error> {
    SCHEMA.iter().try_for_each(|s| db.exec(s, &[]))?;
    let version = db.query("SELECT value FROM meta WHERE key = 'schema'", &[])?;
    let version: i64 = match version.first().map(|r| &r[0]) {
        Some(Value::Text(v)) => v.parse().map_err(|e| format!("schema version {v:?}: {e}"))?,
        v => return Err(format!("schema version: {v:?}").into()),
    };
    if version > SCHEMA_VERSION {
        return Err(format!("the space's schema is version {version}; this server knows up to {SCHEMA_VERSION}").into());
    }
    for to in version + 1..=SCHEMA_VERSION {
        migrate(db, to)?;
        db.exec("UPDATE meta SET value = ? WHERE key = 'schema'", &[to.to_string().into()])?;
    }
    Ok(())
}

/// Take a database from version `to - 1` to `to` (in the caller's transaction). Append only.
fn migrate(db: &impl Db, to: i64) -> Result<(), Error> {
    match to {
        // Comment authors (shared spaces show who wrote what).
        2 => db.exec("ALTER TABLE comments ADD COLUMN author_id TEXT", &[]),
        // The seq of the last change that wrote each row, so deleted rows can be collected once it is pruned.
        3 => {
            for table in ["tags", "taggings", "comments"] {
                db.exec(&format!("ALTER TABLE {table} ADD COLUMN changed_seq INTEGER NOT NULL DEFAULT 0"), &[])?;
                let dead = format!(
                    "CREATE INDEX IF NOT EXISTS {table}_dead ON {table} (changed_seq) WHERE deleted_at IS NOT NULL"
                );
                db.exec(&dead, &[])?;
            }
            db.exec("CREATE INDEX IF NOT EXISTS taggings_by_tag ON taggings (owner_id, tag_id)", &[])?;
            db.exec(
                "CREATE INDEX IF NOT EXISTS taggings_merged ON taggings (merged_into) WHERE merged_into IS NOT NULL",
                &[],
            )?;
            mark_changed_rows(db)
        }
        // Each member's live taggings and comments, kept by `apply_by` (quotas without counting rows per op).
        4 => {
            db.exec("ALTER TABLE members ADD COLUMN live_taggings INTEGER NOT NULL DEFAULT 0", &[])?;
            db.exec("ALTER TABLE members ADD COLUMN live_comments INTEGER NOT NULL DEFAULT 0", &[])?;
            recount(db)
        }
        _ => Err(format!("no migration to schema version {to}").into()),
    }
}

/// v3's data step: give rows written by changes that aren't pruned their seq (the others keep 0: their last change is
/// gone), then collect what that already allows. Reads changes in pages so a large space doesn't load every payload
/// at once.
fn mark_changed_rows(db: &impl Db) -> Result<(), Error> {
    const PAGE: usize = 256;
    let through = pruned_through(db)?;
    let mut after = through;
    loop {
        let rows = db.query(
            "SELECT seq, payload FROM changes WHERE seq > ? ORDER BY seq LIMIT ?",
            &[after.into(), (PAGE as u64).into()],
        )?;
        for r in &rows {
            let seq = u64::try_from(int(&r[0])?).map_err(|e| e.to_string())?;
            let change = parse_change(text(&r[1])?)?;
            for rc in &change.rows {
                if let Some((table, id)) = table_and_id(&rc.after) {
                    db.exec(&format!("UPDATE {table} SET changed_seq = ? WHERE id = ?"), &[seq.into(), id.into()])?;
                }
            }
            after = seq;
        }
        if rows.len() < PAGE {
            break;
        }
    }
    collect(db, -1, i64::try_from(through).map_err(|e| e.to_string())?)
}

#[derive(Debug)]
pub enum ApplyError {
    /// The op is invalid against the owner's rows (a stable code the client understands).
    Op(OpError),
    /// Not allowed (nothing was written): `not_author` (editing someone else's comment), `too_large` (its change
    /// would exceed [`MAX_CHANGE_BYTES`]), `too_many_tags` ([`MAX_TAGS`]), `too_many_taggings` ([`MAX_TAGGINGS`]) or
    /// `too_many_comments` ([`MAX_COMMENTS`]).
    Refused(&'static str),
    /// Storage failure; the op had no effect.
    Internal(Error),
}

impl From<Error> for ApplyError {
    fn from(e: Error) -> Self {
        ApplyError::Internal(e)
    }
}

impl From<String> for ApplyError {
    fn from(e: String) -> Self {
        ApplyError::Internal(Error::Storage(e))
    }
}

#[derive(Debug, Clone)]
pub struct Applied {
    pub change: Change,
    /// The op id was already applied by this owner; `change` is the original result.
    pub duplicate: bool,
}

/// The largest change (its stored JSON) an op may make. A Durable Object row holds at most 2 MB and every change is
/// also sent whole to each socket, so a bigger one (deleting a tag with a few thousand taggings) is refused before
/// anything is written, rather than failing halfway.
pub const MAX_CHANGE_BYTES: usize = 900 * 1024;

/// Live tags an owner may have (a quota: nobody needs more, and it bounds what one client can store).
pub const MAX_TAGS: i64 = 5_000;
/// Live taggings an owner may have (a whole Bible painted verse by verse in seven tags is about this many).
pub const MAX_TAGGINGS: i64 = 200_000;
/// Live comments an owner may have.
pub const MAX_COMMENTS: i64 = 50_000;

/// Set every member's live counts from the rows (a migration, or after an import).
fn recount(db: &impl Db) -> Result<(), Error> {
    db.exec(
        "UPDATE members SET
           live_taggings = (SELECT COUNT(*) FROM taggings t WHERE t.owner_id = members.owner_id AND t.deleted_at IS NULL),
           live_comments = (SELECT COUNT(*) FROM comments c WHERE c.owner_id = members.owner_id AND c.deleted_at IS NULL)",
        &[],
    )
}

/// How a change moves the live taggings and comments: `(taggings, comments)`.
fn live_delta(change: &Change) -> (i64, i64) {
    let live = |r: Option<&Row>| match r {
        Some(Row::Tagging(t)) => (i64::from(t.deleted_at.is_none()), 0),
        Some(Row::Comment(c)) => (0, i64::from(c.deleted_at.is_none())),
        _ => (0, 0),
    };
    change.rows.iter().fold((0, 0), |(t, c), rc| {
        let (a, b) = (live(Some(&rc.after)), live(rc.before.as_ref()));
        (t + a.0 - b.0, c + a.1 - b.1)
    })
}

/// The message for an [`ApplyError::Refused`] code.
#[must_use]
pub fn refused_message(code: &str) -> &'static str {
    match code {
        "not_author" => "only its author can change a comment",
        "too_large" => "this change is too large to save at once",
        "too_many_tags" => "that's as many tags as one space can hold",
        "too_many_taggings" => "that's as much tagging as one space can hold",
        "too_many_comments" => "that's as many comments as one space can hold",
        _ => "not allowed",
    }
}

/// Apply `owner`'s op exactly once (by `(owner, op_id)`), assigning the space's next seq.
///
/// # Errors
/// `ApplyError::Op` if the op is invalid (nothing was written); `ApplyError::Internal` on storage failure.
pub fn apply(db: &impl Db, owner: &str, op: &Op, now: i64) -> Result<Applied, ApplyError> {
    apply_by(db, owner, owner, op, now)
}

/// Apply an op to `owner`'s rows on behalf of `author`, a member of a shared space whose rows all belong to one
/// data owner (the space). New comments are stamped with `author`, and a change may only modify comments that
/// `author` wrote.
///
/// # Errors
/// As [`apply`], plus `ApplyError::Refused("not_author")`.
pub fn apply_by(db: &impl Db, owner: &str, author: &str, op: &Op, now: i64) -> Result<Applied, ApplyError> {
    let existing = db.query(
        "SELECT payload, seq, kind FROM changes WHERE owner_id = ? AND op_id = ?",
        &[owner.into(), (&op.op_id).into()],
    )?;
    if let Some(row) = existing.first() {
        let change = if text(&row[0])? == PRUNED {
            // Applied long ago: only its seq is left (enough to confirm it).
            let seq = u64::try_from(int(&row[1])?).map_err(|e| e.to_string())?;
            Change { seq, op_id: op.op_id.clone(), kind: text(&row[2])?.to_string(), rows: vec![] }
        } else {
            parse_change(text(&row[0])?)?
        };
        return Ok(Applied { change, duplicate: true });
    }
    if matches!(op.intent, Intent::TagCreate { .. }) {
        let n = db.query("SELECT COUNT(*) FROM tags WHERE owner_id = ? AND deleted_at IS NULL", &[owner.into()])?;
        if int(&n[0][0])? >= MAX_TAGS {
            return Err(ApplyError::Refused("too_many_tags"));
        }
    }
    let mut change = {
        let src = Rows { db, owner, err: RefCell::new(None) };
        let result = effect(&src, op);
        if let Some(e) = src.err.into_inner() {
            return Err(e.into()); // a failed read: the computed effect cannot be trusted
        }
        result.map_err(ApplyError::Op)?
    };
    for rc in &mut change.rows {
        if let Row::Comment(after) = &mut rc.after {
            match &rc.before {
                None => after.author = Some(author.to_string()),
                Some(Row::Comment(b)) if b.author.as_deref().is_some_and(|a| a != author) => {
                    return Err(ApplyError::Refused("not_author"));
                }
                _ => {}
            }
        }
    }
    for rc in &change.rows {
        if let Some(other) = owner_of(db, &rc.after)? {
            if other != owner {
                return Err(ApplyError::Op(OpError::IdExists)); // the id belongs to another member
            }
        }
    }
    let seq = db.query("SELECT COALESCE(MAX(seq), 0) + 1 FROM changes", &[])?;
    change.seq = u64::try_from(int(&seq[0][0])?).map_err(|e| e.to_string())?;
    let payload = serde_json::to_string(&change).map_err(|e| e.to_string())?;
    if payload.len() > MAX_CHANGE_BYTES {
        return Err(ApplyError::Refused("too_large"));
    }
    let (taggings, comments) = live_delta(&change);
    if taggings > 0 || comments > 0 {
        let have = db.query("SELECT live_taggings, live_comments FROM members WHERE owner_id = ?", &[owner.into()])?;
        let (t, c) = match have.first() {
            Some(r) => (int(&r[0])?, int(&r[1])?),
            None => (0, 0),
        };
        if taggings > 0 && t + taggings > MAX_TAGGINGS {
            return Err(ApplyError::Refused("too_many_taggings"));
        }
        if comments > 0 && c + comments > MAX_COMMENTS {
            return Err(ApplyError::Refused("too_many_comments"));
        }
    }
    join(db, owner, now)?;
    db.exec(
        "UPDATE members SET live_taggings = live_taggings + ?, live_comments = live_comments + ? WHERE owner_id = ?",
        &[taggings.into(), comments.into(), owner.into()],
    )?;
    for rc in &change.rows {
        write_row(db, owner, &rc.after, change.seq)?;
    }
    insert_payload(db, owner, &change, payload, now)?;
    Ok(Applied { change, duplicate: false })
}

/// Changes with `seq > after`, oldest first, at most `limit`. Check [`pruned_through`] first: replaying from before
/// it is an error (send a [`reset`] instead).
///
/// # Errors
/// On storage failure, or if a requested change was pruned.
pub fn changes_since(db: &impl Db, after: u64, limit: usize) -> Result<Vec<Change>, Error> {
    let rows = db.query(
        "SELECT payload FROM changes WHERE seq > ? ORDER BY seq LIMIT ?",
        &[after.into(), (limit as u64).into()],
    )?;
    rows.iter()
        .map(|r| match text(&r[0])? {
            PRUNED => Err(format!("changes after {after} were pruned").into()),
            payload => parse_change(payload),
        })
        .collect()
}

/// A pruned change's payload.
const PRUNED: &str = "";

/// How long changes stay replayable (and revertible): 30 days.
pub const RETENTION_MS: i64 = 30 * 24 * 60 * 60 * 1000;
/// Changes pruned per [`prune`] call at most (each call does a little, so no request runs long).
pub const PRUNE_BATCH: usize = 64;

/// The last pruned seq (0: nothing pruned). Changes up to it can't be replayed.
///
/// # Errors
/// On storage failure.
pub fn pruned_through(db: &impl Db) -> Result<u64, Error> {
    let r = db.query("SELECT value FROM meta WHERE key = 'pruned_through'", &[])?;
    r.first().map_or(Ok(0), |r| text(&r[0])?.parse().map_err(|e| format!("pruned_through: {e}").into()))
}

/// Blank the payload of up to `limit` of the oldest changes created before `before` (ms), continuing where the last
/// call stopped. Pruning stops at the first change that is too new, so everything up to [`pruned_through`] is pruned
/// and everything after it is intact. Returns how many were pruned.
///
/// # Errors
/// On storage failure.
pub fn prune(db: &impl Db, before: i64, limit: usize) -> Result<usize, Error> {
    let from = pruned_through(db)?;
    let rows = db.query(
        "SELECT seq, created_at FROM changes WHERE seq > ? ORDER BY seq LIMIT ?",
        &[from.into(), (limit as u64).into()],
    )?;
    let mut last = None;
    for r in &rows {
        if int(&r[1])? >= before {
            break;
        }
        last = Some(int(&r[0])?);
    }
    let Some(last) = last else { return Ok(0) };
    // Record first: if blanking then fails (Durable Objects have no rollback), clients near the boundary just get a
    // reset they didn't need, instead of a replay that can never succeed.
    db.exec(
        "INSERT INTO meta (key, value) VALUES ('pruned_through', ?) ON CONFLICT (key) DO UPDATE SET value = excluded.value",
        &[last.to_string().into()],
    )?;
    db.exec("UPDATE changes SET payload = ? WHERE seq > ? AND seq <= ?", &[PRUNED.into(), from.into(), last.into()])?;
    collect(db, i64::try_from(from).map_err(|e| e.to_string())?, last)?;
    Ok(rows.iter().take_while(|r| int(&r[0]).is_ok_and(|s| s <= last)).count())
}

/// Delete the deleted rows whose last change is in seqs `(after, through]` (just pruned) and that nothing refers to,
/// then whatever deleting them frees (a tagging's tag, the tagging it merged into, a comment's tagging), as long as
/// those are deleted and their last change is pruned too. Everything up to `through` must be pruned.
fn collect(db: &impl Db, after: i64, through: i64) -> Result<(), Error> {
    let range = [after.into(), through.into()];
    let ids = |sql: &str, params: &[Value]| -> Result<Vec<String>, Error> {
        db.query(sql, params)?.iter().map(|r| text(&r[0]).map(str::to_string)).collect()
    };
    // Deleted comments refer to nothing that matters; their taggings may be freed.
    let mut taggings = ids(
        "SELECT DISTINCT tagging_id FROM comments WHERE deleted_at IS NOT NULL AND changed_seq > ? AND changed_seq <= ?",
        &range,
    )?;
    db.exec("DELETE FROM comments WHERE deleted_at IS NOT NULL AND changed_seq > ? AND changed_seq <= ?", &range)?;
    taggings.extend(ids(
        "SELECT id FROM taggings WHERE deleted_at IS NOT NULL AND changed_seq > ? AND changed_seq <= ?",
        &range,
    )?);
    let mut tags =
        ids("SELECT id FROM tags WHERE deleted_at IS NOT NULL AND changed_seq > ? AND changed_seq <= ?", &range)?;
    while let Some(id) = taggings.pop() {
        let r = db.query(
            "SELECT owner_id, tag_id, merged_into FROM taggings t WHERE id = ?1 AND deleted_at IS NOT NULL
               AND changed_seq <= ?2
               AND NOT EXISTS (SELECT 1 FROM comments c WHERE c.owner_id = t.owner_id AND c.tagging_id = t.id)
               AND NOT EXISTS (SELECT 1 FROM taggings m WHERE m.merged_into = t.id)",
            &[(&id).into(), through.into()],
        )?;
        let Some(r) = r.first() else { continue };
        db.exec("DELETE FROM taggings WHERE id = ?", &[(&id).into()])?;
        tags.push(text(&r[1])?.to_string());
        if let Some(into) = opt_text(&r[2])? {
            taggings.push(into);
        }
    }
    tags.sort();
    tags.dedup();
    for id in tags {
        db.exec(
            "DELETE FROM tags WHERE id = ?1 AND deleted_at IS NOT NULL AND changed_seq <= ?2
               AND NOT EXISTS (SELECT 1 FROM taggings t WHERE t.owner_id = tags.owner_id AND t.tag_id = tags.id)",
            &[id.into(), through.into()],
        )?;
    }
    Ok(())
}

/// How long a change's row (seq, op id) is kept after its payload is pruned, so that an op re-sent by a client that
/// never heard it was applied is still recognized: a year. An op re-sent later than that is applied again.
pub const OP_ID_KEEP_MS: i64 = 365 * 24 * 60 * 60 * 1000;

/// The upkeep both servers do after each applied op: [`prune`] changes older than `retention_ms` (collecting the
/// deleted rows that frees), and delete pruned change rows older than [`OP_ID_KEEP_MS`] (or the retention, if
/// longer), a batch each. The space's last change is always kept (it holds the seq).
///
/// # Errors
/// On storage failure.
pub fn upkeep(db: &impl Db, now: i64, retention_ms: i64) -> Result<(), Error> {
    let before = now.saturating_sub(retention_ms);
    prune(db, before, PRUNE_BATCH)?;
    let forget = before.min(now.saturating_sub(OP_ID_KEEP_MS));
    db.exec(
        "DELETE FROM changes WHERE seq IN (SELECT seq FROM changes WHERE seq <= ? AND created_at < ?
           AND seq < (SELECT MAX(seq) FROM changes) ORDER BY seq LIMIT ?)",
        &[pruned_through(db)?.into(), forget.into(), (PRUNE_BATCH as u64).into()],
    )
}

/// How much a client may be sent as a replay; past either bound it gets a [`reset`] (usually smaller: one row per
/// row instead of every change to it), so a client far behind can't make a server queue a huge replay at once.
#[derive(Debug, Clone, Copy)]
pub struct ReplayLimit {
    pub changes: u64,
    /// Payload bytes.
    pub bytes: u64,
}

/// The limit both servers use.
pub const REPLAY_LIMIT: ReplayLimit = ReplayLimit { changes: 10_000, bytes: 4 << 20 };

/// Whether a client that holds every change through seq `after` (the last one being op `last_op`, if it says) must
/// get a [`reset`] instead of a replay: the space has no change `after` or a different one there (it was restored
/// from an older backup or lost its storage: replaying would skip changes the client wrongly thinks it has),
/// changes after `after` were pruned, or the replay would exceed `limit`. Reads at most `limit.changes + 1` changes.
///
/// # Errors
/// On storage failure.
pub fn needs_reset(db: &impl Db, after: u64, last_op: Option<&str>, limit: ReplayLimit) -> Result<bool, Error> {
    if after > 0 {
        let at = db.query("SELECT op_id FROM changes WHERE seq = ?", &[after.into()])?;
        let Some(row) = at.first() else { return Ok(true) };
        if last_op.is_some_and(|op| text(&row[0]).is_ok_and(|have| have != op)) {
            return Ok(true);
        }
    }
    if after < pruned_through(db)? {
        return Ok(true);
    }
    let backlog = db.query(
        "SELECT COUNT(*), COALESCE(SUM(length(CAST(payload AS BLOB))), 0) \
         FROM (SELECT payload FROM changes WHERE seq > ? ORDER BY seq LIMIT ?)",
        &[after.into(), (limit.changes + 1).into()],
    )?;
    let r = backlog.first().ok_or("no backlog row")?;
    let n = |v| int(v).and_then(|n| u64::try_from(n).map_err(|e| e.to_string().into()));
    Ok(n(&r[0])? > limit.changes || n(&r[1])? > limit.bytes)
}

/// What a client that can't be replayed to gets instead: the space's current state.
#[derive(Debug, Clone, PartialEq)]
pub struct Reset {
    /// The space's last seq.
    pub seq: u64,
    /// The op of the change at `seq` (none in an empty space), for the client's next `hello`.
    pub last_op: Option<String>,
    /// Every row of the data owner, deleted ones included (comments on merged taggings follow tombstones).
    pub rows: Vec<Row>,
    /// Which of the op ids the client still holds (its `hello.pending`) are already applied, so it can drop them
    /// silently instead of replaying them onto `rows`.
    pub applied: Vec<String>,
}

/// The data owner's whole state, for a client holding unconfirmed ops `pending`. Read it in one transaction.
///
/// # Errors
/// On storage failure.
pub fn reset(db: &impl Db, owner: &str, pending: &[String]) -> Result<Reset, Error> {
    let last = db.query("SELECT seq, op_id FROM changes ORDER BY seq DESC LIMIT 1", &[])?;
    let (seq, last_op) = match last.first() {
        Some(r) => (u64::try_from(int(&r[0])?).map_err(|e| e.to_string())?, Some(text(&r[1])?.to_string())),
        None => (0, None),
    };
    let src = Rows { db, owner, err: RefCell::new(None) };
    let mut rows: Vec<Row> = vec![];
    let tags = format!("SELECT {TAG_COLS} FROM tags WHERE owner_id = ? ORDER BY id");
    rows.extend(src.list(&tags, &[owner.into()], tag_row).into_iter().map(Row::Tag));
    let taggings = format!("SELECT {TAGGING_COLS} FROM taggings WHERE owner_id = ? ORDER BY id");
    rows.extend(src.list(&taggings, &[owner.into()], tagging_row).into_iter().map(Row::Tagging));
    let comments = format!("SELECT {COMMENT_COLS} FROM comments WHERE owner_id = ? ORDER BY id");
    rows.extend(src.list(&comments, &[owner.into()], comment_row).into_iter().map(Row::Comment));
    rows.extend(src.palette().map(Row::Palette));
    if let Some(e) = src.err.into_inner() {
        return Err(e);
    }
    let mut applied = vec![];
    for id in pending {
        if !db.query("SELECT 1 FROM changes WHERE owner_id = ? AND op_id = ?", &[owner.into(), id.into()])?.is_empty() {
            applied.push(id.clone());
        }
    }
    Ok(Reset { seq, last_op, rows, applied })
}

/// Load `owner`'s rows and recorded changes as-is (no `effect`, seqs kept): fixtures, migrations, imports.
///
/// # Errors
/// On storage failure, or if an id belongs to another member.
pub fn import(db: &impl Db, owner: &str, rows: &[Row], changes: &[Change]) -> Result<(), Error> {
    join(db, owner, 0)?;
    let mut rows = rows.to_vec();
    rows.sort_by(|a, b| a.key().cmp(&b.key())); // tags before the taggings that reference them
                                                // Each row's last change among `changes`, for `changed_seq` (0 if none: nothing can revert it).
    let mut last: std::collections::HashMap<(&'static str, &str), u64> = std::collections::HashMap::new();
    for c in changes {
        for rc in &c.rows {
            if let Some(k) = table_and_id(&rc.after) {
                let e = last.entry(k).or_insert(0);
                *e = (*e).max(c.seq);
            }
        }
    }
    for r in &rows {
        if owner_of(db, r)?.is_some_and(|o| o != owner) {
            return Err(format!("{:?} belongs to another member", r.key()).into());
        }
        let seq = table_and_id(r).and_then(|k| last.get(&k).copied()).unwrap_or(0);
        write_row(db, owner, r, seq)?;
    }
    changes.iter().try_for_each(|c| insert_change(db, owner, c, 0))?;
    recount(db)
}

/// Make `to` the author of every comment `from` wrote in `owner`'s data (signing in merges an anonymous owner into
/// an existing account; in a group the comments stay where they are but must stay editable by their writer). Recorded
/// as an ordinary change (kind `reassign`, op id `reassign-<from>-<seq>`), so open clients receive it like any
/// other. Returns `None` if `from` wrote nothing here.
///
/// # Errors
/// On storage failure.
pub fn reassign_author(db: &impl Db, owner: &str, from: &str, to: &str, now: i64) -> Result<Option<Change>, Error> {
    let src = Rows { db, owner, err: RefCell::new(None) };
    let sql = format!("SELECT {COMMENT_COLS} FROM comments WHERE owner_id = ? AND author_id = ? ORDER BY id");
    let comments = src.list(&sql, &[owner.into(), from.into()], comment_row);
    if let Some(e) = src.err.into_inner() {
        return Err(e);
    }
    if comments.is_empty() {
        return Ok(None);
    }
    let seq = db.query("SELECT COALESCE(MAX(seq), 0) + 1 FROM changes", &[])?;
    let seq = u64::try_from(int(&seq[0][0])?).map_err(|e| e.to_string())?;
    let rows = comments
        .into_iter()
        .map(|before| {
            let after = CommentRow { author: Some(to.to_string()), ..before.clone() };
            ops::RowChange { before: Some(Row::Comment(before)), after: Row::Comment(after) }
        })
        .collect();
    let change = Change { seq, op_id: format!("reassign-{from}-{seq}"), kind: "reassign".into(), rows };
    db.exec(
        "UPDATE comments SET author_id = ?, changed_seq = ? WHERE owner_id = ? AND author_id = ?",
        &[to.into(), seq.into(), owner.into(), from.into()],
    )?;
    insert_change(db, owner, &change, now)?;
    Ok(Some(change))
}

/// The owners whose rows are in this space.
///
/// # Errors
/// On storage failure.
pub fn members(db: &impl Db) -> Result<Vec<String>, Error> {
    db.query("SELECT owner_id FROM members ORDER BY owner_id", &[])?
        .iter()
        .map(|r| text(&r[0]).map(str::to_string))
        .collect()
}

fn join(db: &impl Db, owner: &str, now: i64) -> Result<(), Error> {
    db.exec("INSERT OR IGNORE INTO members (owner_id, created_at) VALUES (?, ?)", &[owner.into(), now.into()])
}

fn insert_change(db: &impl Db, owner: &str, c: &Change, now: i64) -> Result<(), Error> {
    insert_payload(db, owner, c, serde_json::to_string(c).map_err(|e| e.to_string())?, now)
}

fn insert_payload(db: &impl Db, owner: &str, c: &Change, payload: String, now: i64) -> Result<(), Error> {
    db.exec(
        "INSERT INTO changes (seq, owner_id, op_id, kind, payload, created_at) VALUES (?, ?, ?, ?, ?, ?)",
        &[c.seq.into(), owner.into(), (&c.op_id).into(), (&c.kind).into(), payload.into(), now.into()],
    )
}

/// The row's table and id (none for a palette, which is keyed by owner).
fn table_and_id(row: &Row) -> Option<(&'static str, &str)> {
    match row {
        Row::Tag(t) => Some(("tags", &t.id)),
        Row::Tagging(t) => Some(("taggings", &t.id)),
        Row::Comment(c) => Some(("comments", &c.id)),
        Row::Palette(_) => None,
    }
}

/// The member owning the row's id, if it exists.
fn owner_of(db: &impl Db, row: &Row) -> Result<Option<String>, Error> {
    let Some((table, id)) = table_and_id(row) else { return Ok(None) };
    let r = db.query(&format!("SELECT owner_id FROM {table} WHERE id = ?"), &[id.into()])?;
    r.first().map(|r| text(&r[0]).map(str::to_string)).transpose()
}

/// Upsert a row of `owner` (whose id is known not to belong to another member).
fn write_row(db: &impl Db, owner: &str, row: &Row, seq: u64) -> Result<(), Error> {
    match row {
        Row::Tag(t) => db.exec(
            "INSERT INTO tags (id, owner_id, name, color, created_at, updated_at, deleted_at, changed_seq)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT (id) DO UPDATE SET name = excluded.name, color = excluded.color,
               updated_at = excluded.updated_at, deleted_at = excluded.deleted_at, changed_seq = excluded.changed_seq",
            &[
                (&t.id).into(),
                owner.into(),
                (&t.name).into(),
                (&t.color).into(),
                t.created_at.into(),
                t.updated_at.into(),
                t.deleted_at.into(),
                seq.into(),
            ],
        ),
        Row::Tagging(t) => db.exec(
            "INSERT INTO taggings (id, owner_id, tag_id, text_id, start_ord, end_ord, created_at, deleted_at, merged_into,
               changed_seq)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT (id) DO UPDATE SET start_ord = excluded.start_ord, end_ord = excluded.end_ord,
               deleted_at = excluded.deleted_at, merged_into = excluded.merged_into, changed_seq = excluded.changed_seq",
            &[
                (&t.id).into(),
                owner.into(),
                (&t.tag).into(),
                (&t.text_id).into(),
                t.start.into(),
                t.end.into(),
                t.created_at.into(),
                t.deleted_at.into(),
                t.merged_into.as_ref().into(),
                seq.into(),
            ],
        ),
        Row::Comment(c) => db.exec(
            "INSERT INTO comments (id, owner_id, tagging_id, body, created_at, edited_at, deleted_at, author_id,
               changed_seq)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT (id) DO UPDATE SET body = excluded.body, edited_at = excluded.edited_at,
               deleted_at = excluded.deleted_at, changed_seq = excluded.changed_seq",
            &[
                (&c.id).into(),
                owner.into(),
                (&c.tagging).into(),
                (&c.body).into(),
                c.created_at.into(),
                c.edited_at.into(),
                c.deleted_at.into(),
                c.author.as_ref().into(),
                seq.into(),
            ],
        ),
        Row::Palette(p) => db.exec(
            "INSERT INTO palettes (owner_id, tags, updated_at) VALUES (?, ?, ?)
             ON CONFLICT (owner_id) DO UPDATE SET tags = excluded.tags, updated_at = excluded.updated_at",
            &[owner.into(), serde_json::to_string(&p.tags).map_err(|e| e.to_string())?.into(), p.updated_at.into()],
        ),
    }
}

fn parse_change(payload: &str) -> Result<Change, Error> {
    serde_json::from_str(payload).map_err(|e| format!("stored change: {e}").into())
}

fn text(v: &Value) -> Result<&str, Error> {
    match v {
        Value::Text(s) => Ok(s),
        v => Err(format!("expected text, got {v:?}").into()),
    }
}

fn opt_text(v: &Value) -> Result<Option<String>, Error> {
    match v {
        Value::Null => Ok(None),
        v => text(v).map(|s| Some(s.to_string())),
    }
}

fn int(v: &Value) -> Result<i64, Error> {
    match v {
        Value::Int(n) => Ok(*n),
        v => Err(format!("expected an integer, got {v:?}").into()),
    }
}

fn opt_int(v: &Value) -> Result<Option<i64>, Error> {
    match v {
        Value::Null => Ok(None),
        v => int(v).map(Some),
    }
}

fn ord(v: &Value) -> Result<u32, Error> {
    u32::try_from(int(v)?).map_err(|e| e.to_string().into())
}

/// `RowSource` over a [`Db`], scoped to one owner. The trait is infallible, so the first error is recorded and
/// the caller discards the effect.
struct Rows<'a, D: Db> {
    db: &'a D,
    owner: &'a str,
    err: RefCell<Option<Error>>,
}

const TAG_COLS: &str = "id, name, color, created_at, updated_at, deleted_at";
const TAGGING_COLS: &str = "id, tag_id, text_id, start_ord, end_ord, created_at, deleted_at, merged_into";
const COMMENT_COLS: &str = "id, tagging_id, body, created_at, edited_at, deleted_at, author_id";

fn tag_row(r: &[Value]) -> Result<TagRow, Error> {
    Ok(TagRow {
        id: text(&r[0])?.to_string(),
        name: text(&r[1])?.to_string(),
        color: text(&r[2])?.to_string(),
        created_at: int(&r[3])?,
        updated_at: int(&r[4])?,
        deleted_at: opt_int(&r[5])?,
    })
}

fn tagging_row(r: &[Value]) -> Result<TaggingRow, Error> {
    Ok(TaggingRow {
        id: text(&r[0])?.to_string(),
        tag: text(&r[1])?.to_string(),
        text_id: text(&r[2])?.to_string(),
        start: ord(&r[3])?,
        end: ord(&r[4])?,
        created_at: int(&r[5])?,
        deleted_at: opt_int(&r[6])?,
        merged_into: opt_text(&r[7])?,
    })
}

fn comment_row(r: &[Value]) -> Result<CommentRow, Error> {
    Ok(CommentRow {
        id: text(&r[0])?.to_string(),
        tagging: text(&r[1])?.to_string(),
        body: text(&r[2])?.to_string(),
        created_at: int(&r[3])?,
        edited_at: opt_int(&r[4])?,
        deleted_at: opt_int(&r[5])?,
        author: opt_text(&r[6])?,
    })
}

impl<D: Db> Rows<'_, D> {
    fn ok<T: Default>(&self, r: Result<T, Error>) -> T {
        r.unwrap_or_else(|e| {
            self.err.borrow_mut().get_or_insert(e);
            T::default()
        })
    }

    fn list<T>(&self, sql: &str, params: &[Value], f: fn(&[Value]) -> Result<T, Error>) -> Vec<T> {
        let r = self.db.query(sql, params).and_then(|rows| rows.iter().map(|r| f(r)).collect());
        self.ok(r)
    }

    fn one<T>(&self, sql: &str, params: &[Value], f: fn(&[Value]) -> Result<T, Error>) -> Option<T> {
        self.list(sql, params, f).into_iter().next()
    }
}

impl<D: Db> RowSource for Rows<'_, D> {
    fn tag(&self, id: &str) -> Option<TagRow> {
        let sql = format!("SELECT {TAG_COLS} FROM tags WHERE owner_id = ? AND id = ?");
        self.one(&sql, &[self.owner.into(), id.into()], tag_row)
    }

    fn tagging(&self, id: &str) -> Option<TaggingRow> {
        let sql = format!("SELECT {TAGGING_COLS} FROM taggings WHERE owner_id = ? AND id = ?");
        self.one(&sql, &[self.owner.into(), id.into()], tagging_row)
    }

    fn palette(&self) -> Option<PaletteRow> {
        let sql = "SELECT tags, updated_at FROM palettes WHERE owner_id = ?";
        self.one(sql, &[self.owner.into()], |r| {
            let tags = serde_json::from_str(text(&r[0])?).map_err(|e| e.to_string())?;
            Ok(PaletteRow { tags, updated_at: int(&r[1])? })
        })
    }

    fn comment(&self, id: &str) -> Option<CommentRow> {
        let sql = format!("SELECT {COMMENT_COLS} FROM comments WHERE owner_id = ? AND id = ?");
        self.one(&sql, &[self.owner.into(), id.into()], comment_row)
    }

    fn live_tag_named(&self, name: &str) -> Option<TagRow> {
        // Unicode case-insensitive, matching the TS implementation; an owner has few tags.
        let sql = format!("SELECT {TAG_COLS} FROM tags WHERE owner_id = ? AND deleted_at IS NULL");
        let wanted = name.to_lowercase();
        self.list(&sql, &[self.owner.into()], tag_row).into_iter().find(|t| t.name.to_lowercase() == wanted)
    }

    fn taggings_near(&self, tag: &str, text_id: &str, start: u32, end: u32) -> Vec<TaggingRow> {
        // Those starting in [start, end], plus the one before that reaches `start`: a tag's live taggings in a text
        // are disjoint, so at most one that starts earlier can. Both parts are ranges of the `taggings_live` index;
        // `start_ord <= end AND end_ord >= start` alone read every earlier tagging of the tag.
        let sql = format!(
            "SELECT {TAGGING_COLS} FROM taggings WHERE owner_id = ?1 AND tag_id = ?2 AND text_id = ?3
               AND deleted_at IS NULL AND start_ord BETWEEN ?4 AND ?5
             UNION ALL
             SELECT * FROM (SELECT {TAGGING_COLS} FROM taggings WHERE owner_id = ?1 AND tag_id = ?2 AND text_id = ?3
               AND deleted_at IS NULL AND start_ord < ?4 ORDER BY start_ord DESC LIMIT 1) WHERE end_ord >= ?4"
        );
        self.list(&sql, &[self.owner.into(), tag.into(), text_id.into(), start.into(), end.into()], tagging_row)
    }

    fn live_taggings_of_tag(&self, tag: &str) -> Vec<TaggingRow> {
        let sql =
            format!("SELECT {TAGGING_COLS} FROM taggings WHERE owner_id = ? AND tag_id = ? AND deleted_at IS NULL");
        self.list(&sql, &[self.owner.into(), tag.into()], tagging_row)
    }

    fn change(&self, op_id: &str) -> Option<Change> {
        // A pruned change can't be reverted (the op fails with `unknown_op`).
        let sql = "SELECT payload FROM changes WHERE owner_id = ? AND op_id = ? AND payload <> ''";
        self.one(sql, &[self.owner.into(), op_id.into()], |r| parse_change(text(&r[0])?))
    }
}

/// `owner`'s live data, ready to copy into another space with [`merge`]: live tags, their live taggings, live
/// comments (re-pointed to the live end of their tagging's merge chain), and the palette.
///
/// # Errors
/// On storage failure.
pub fn export(db: &impl Db, owner: &str) -> Result<Vec<Row>, Error> {
    let src = Rows { db, owner, err: RefCell::new(None) };
    let tags = src.list(
        &format!("SELECT {TAG_COLS} FROM tags WHERE owner_id = ? AND deleted_at IS NULL ORDER BY created_at, id"),
        &[owner.into()],
        tag_row,
    );
    let mut rows: Vec<Row> = vec![];
    for t in &tags {
        let mut taggings = src.live_taggings_of_tag(&t.id);
        taggings.sort_by(|a, b| (&a.text_id, a.start).cmp(&(&b.text_id, b.start)));
        rows.push(Row::Tag(t.clone()));
        rows.extend(taggings.into_iter().map(Row::Tagging));
    }
    let comments = src.list(
        &format!(
            "SELECT {COMMENT_COLS} FROM comments WHERE owner_id = ? AND deleted_at IS NULL ORDER BY created_at, id"
        ),
        &[owner.into()],
        comment_row,
    );
    let live_tags: std::collections::HashSet<&str> = tags.iter().map(|t| t.id.as_str()).collect();
    for mut c in comments {
        // Hidden comments (on erased taggings or deleted tags) stay behind, as they would in the UI.
        if let Ok(t) = ops::resolve_tagging(&src, &c.tagging) {
            if live_tags.contains(t.tag.as_str()) {
                c.tagging = t.id;
                rows.push(Row::Comment(c));
            }
        }
    }
    if let Some(p) = src.palette() {
        rows.push(Row::Palette(p));
    }
    match src.err.into_inner() {
        Some(e) => Err(e),
        None => Ok(rows),
    }
}

/// Copy rows [`export`]ed from owner `from` into `owner`'s data, as ordinary ops (so open clients receive them as
/// changes): a tag with the same name (case-insensitive) as one of `owner`'s live tags is combined with it
/// (taggings painted onto it, so overlaps merge), others are created with their ids and colors; comments follow
/// their taggings; palette tags are appended while there is room. Original timestamps are kept. Idempotent: op ids
/// derive from `from` and the row ids, so a repeated or interrupted merge never duplicates anything.
/// Returns the new changes.
///
/// # Errors
/// On storage failure (ops that are invalid here are skipped).
pub fn merge(db: &impl Db, owner: &str, from: &str, rows: &[Row], now: i64) -> Result<Vec<Change>, Error> {
    let mut out = vec![];
    let mut run = |intent: Intent, key: &str| -> Result<Option<Change>, Error> {
        let op = Op { op_id: format!("merge-{from}-{key}"), intent };
        match apply(db, owner, &op, now) {
            Ok(a) if !a.duplicate => {
                out.push(a.change.clone());
                Ok(Some(a.change))
            }
            Ok(a) => Ok(Some(a.change)),
            Err(ApplyError::Op(_) | ApplyError::Refused(_)) => Ok(None),
            Err(ApplyError::Internal(e)) => Err(e),
        }
    };
    let mut tag_ids: std::collections::HashMap<&str, String> = std::collections::HashMap::new();
    let taggings: std::collections::HashMap<&str, &TaggingRow> = rows
        .iter()
        .filter_map(|r| match r {
            Row::Tagging(t) => Some((t.id.as_str(), t)),
            _ => None,
        })
        .collect();
    for r in rows {
        match r {
            Row::Tag(t) => {
                let src = Rows { db, owner, err: RefCell::new(None) };
                let mine = src.tag(&t.id).filter(|m| m.deleted_at.is_none());
                let target = if let Some(existing) = mine.or_else(|| src.live_tag_named(&t.name)) {
                    existing.id
                } else {
                    let intent = Intent::TagCreate {
                        id: t.id.clone(),
                        name: t.name.clone(),
                        color: t.color.clone(),
                        now: t.created_at,
                    };
                    run(intent, &t.id)?;
                    t.id.clone()
                };
                if let Some(e) = src.err.into_inner() {
                    return Err(e);
                }
                tag_ids.insert(&t.id, target);
            }
            Row::Tagging(t) => {
                let Some(tag) = tag_ids.get(t.tag.as_str()) else { continue };
                let intent = Intent::Paint {
                    tag: tag.clone(),
                    text_id: t.text_id.clone(),
                    start: t.start,
                    end: t.end,
                    new_id: t.id.clone(),
                    now: t.created_at,
                };
                run(intent, &t.id)?;
            }
            Row::Comment(c) => {
                // The tagging was painted with its own id; if it merged into an existing tagging, the new id is
                // never created, so attach to whichever live tagging of that tag now covers it.
                let Some(t) = taggings.get(c.tagging.as_str()) else { continue };
                let Some(tag) = tag_ids.get(t.tag.as_str()) else { continue };
                let src = Rows { db, owner, err: RefCell::new(None) };
                let target = src
                    .taggings_near(tag, &t.text_id, t.start, t.end)
                    .into_iter()
                    .find(|x| x.start <= t.start && x.end >= t.end)
                    .map(|x| x.id);
                if let Some(e) = src.err.into_inner() {
                    return Err(e);
                }
                let Some(tagging) = target else { continue };
                let intent =
                    Intent::CommentCreate { id: c.id.clone(), tagging, body: c.body.clone(), now: c.created_at };
                run(intent, &c.id)?;
            }
            Row::Palette(p) => {
                let src = Rows { db, owner, err: RefCell::new(None) };
                let mut tags = src.palette().map_or_default(|p| p.tags);
                if let Some(e) = src.err.into_inner() {
                    return Err(e);
                }
                for t in p.tags.iter().filter_map(|t| tag_ids.get(t.as_str())) {
                    if tags.len() < ops::MAX_PALETTE && !tags.contains(t) {
                        tags.push(t.clone());
                    }
                }
                run(Intent::PaletteSet { tags, now }, "palette")?;
            }
        }
    }
    Ok(out)
}

#[cfg(feature = "rusqlite")]
pub use sqlite::err as sqlite_error;

#[cfg(feature = "rusqlite")]
mod sqlite {
    use super::{Db, Error, Value};
    use rusqlite::types::{Value as V, ValueRef};

    /// `rusqlite`'s error as an [`Error`], constraint failures told apart.
    #[must_use]
    #[allow(clippy::needless_pass_by_value)] // for `map_err(err)`
    pub fn err(e: rusqlite::Error) -> Error {
        match e.sqlite_error_code() {
            Some(rusqlite::ErrorCode::ConstraintViolation) => Error::Constraint(e.to_string()),
            _ => Error::Storage(e.to_string()),
        }
    }

    fn bind(params: &[Value]) -> Vec<V> {
        params
            .iter()
            .map(|p| match p {
                Value::Null => V::Null,
                Value::Int(n) => V::Integer(*n),
                Value::Text(s) => V::Text(s.clone()),
            })
            .collect()
    }

    impl Db for rusqlite::Connection {
        fn exec(&self, sql: &str, params: &[Value]) -> Result<(), Error> {
            let mut stmt = self.prepare_cached(sql).map_err(err)?;
            stmt.execute(rusqlite::params_from_iter(bind(params))).map(|_| ()).map_err(err)
        }

        fn query(&self, sql: &str, params: &[Value]) -> Result<Vec<Vec<Value>>, Error> {
            let mut stmt = self.prepare_cached(sql).map_err(err)?;
            let n = stmt.column_count();
            let rows = stmt
                .query_map(rusqlite::params_from_iter(bind(params)), |r| {
                    (0..n)
                        .map(|i| {
                            Ok(match r.get_ref(i)? {
                                ValueRef::Null => Value::Null,
                                ValueRef::Integer(n) => Value::Int(n),
                                ValueRef::Text(t) => Value::Text(String::from_utf8_lossy(t).into_owned()),
                                ValueRef::Real(_) | ValueRef::Blob(_) => {
                                    return Err(rusqlite::Error::InvalidColumnType(
                                        i,
                                        "unsupported".into(),
                                        rusqlite::types::Type::Blob,
                                    ))
                                }
                            })
                        })
                        .collect()
                })
                .map_err(err)?;
            rows.collect::<Result<_, _>>().map_err(err)
        }
    }
}
