//! Persistence for the self-hosted server, laid out like the Cloudflare deployment so both run the same SQL:
//! - `accounts.sqlite`: owners and sessions (D1 there).
//! - `spaces/<space>.sqlite`: one database per space (a Durable Object there), schema and ops in the `space` crate.
//!   A personal space's id is its owner's id.
//!
//! One writer thread owns every write connection (ops are serialized, so each space's `seq` is trivially ordered and
//! the commit listener sees changes in seq order); reads use small per-space pools of extra connections (WAL).

use ops::{Change, Op, Row};
use rusqlite::{params, Connection};
use space::{Applied, ApplyError, Db, HistoryEntry, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};

pub type OwnerId = String;

/// Called on the writer thread after each commit, in seq order: `(space, change)`.
pub type CommitListener = Box<dyn Fn(&str, &Change) + Send + Sync>;

/// Blocking interface (call it from `spawn_blocking`).
pub trait Store: Send + Sync {
    /// Apply `author`'s op to `space`'s rows exactly once (by `op_id`). The space is the data owner (a personal
    /// space's id is its owner's), so a group's members share its rows (`space::apply_by`).
    ///
    /// # Errors
    /// `ApplyError::Op`/`Refused` if the op is invalid or not allowed; `ApplyError::Internal` on storage failure.
    fn apply(&self, space: &str, author: &str, op: &Op, now: i64) -> Result<Applied, ApplyError>;
    /// Run a statement on the accounts database (`api::groups`).
    ///
    /// # Errors
    /// On SQL failure.
    fn accounts_exec(&self, sql: &str, params: Vec<Value>) -> Result<(), space::Error>;
    /// # Errors
    /// On SQL failure.
    fn accounts_query(&self, sql: &str, params: Vec<Value>) -> Result<Vec<Vec<Value>>, space::Error>;
    /// Answer a socket's hello (`api::sync::catch_up`, in one read transaction): the frames to send, in order, and
    /// the seq they bring the client to.
    ///
    /// # Errors
    /// On storage failure.
    fn catch_up(
        &self,
        space: &str,
        hello: &api::sync::Hello,
        client: Option<&str>,
    ) -> Result<(Vec<String>, u64), space::Error>;
    /// Make `to` the author of `from`'s comments in group `space` (`space::reassign_author`), publishing the change.
    ///
    /// # Errors
    /// On storage failure.
    fn reassign_author(&self, space: &str, from: &str, to: &str, now: i64) -> Result<(), space::Error>;
    /// Copy `from`'s live data (in space `from_space`) into `into`'s (in `into_space`), see `space::merge`.
    /// Returns the number of new changes.
    ///
    /// # Errors
    /// On storage failure.
    fn merge(
        &self,
        from_space: &str,
        from: &str,
        into_space: &str,
        into: &str,
        now: i64,
    ) -> Result<usize, space::Error>;
    /// `owner`'s reading history in `space` (`space::history`).
    ///
    /// # Errors
    /// On storage failure.
    fn history(&self, space: &str, owner: &str) -> Result<Vec<HistoryEntry>, space::Error>;
    /// Merge entries into `owner`'s history in `space`; returns those that changed (`space::put_history`).
    ///
    /// # Errors
    /// On storage failure.
    fn put_history(
        &self,
        space: &str,
        owner: &str,
        entries: Vec<HistoryEntry>,
    ) -> Result<Vec<HistoryEntry>, space::Error>;
    /// Delete `owner`'s history in `space` (they left the group).
    ///
    /// # Errors
    /// On storage failure.
    fn forget_history(&self, space: &str, owner: &str) -> Result<(), space::Error>;
}

pub use api::Identity;

use api::accounts as sql;

fn connect(path: &Path) -> Result<Connection, space::Error> {
    let conn = Connection::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    conn.busy_timeout(std::time::Duration::from_secs(5)).map_err(|e| e.to_string())?;
    conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON; PRAGMA synchronous = NORMAL;")
        .map_err(|e| e.to_string())?;
    Ok(conn)
}

/// Space ids name files: the same shape as client ids.
#[must_use]
pub fn valid_space(id: &str) -> bool {
    (1..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Write connections, owned by the writer thread.
struct Writer {
    accounts: Connection,
    /// Open space connections and when each was last used (`uses`), for evicting the least recently used.
    spaces: HashMap<String, (Connection, u64)>,
    uses: u64,
}

/// Open connections kept per kind (each is a few file handles plus page cache).
const MAX_OPEN_SPACES: usize = 256;
const MAX_POOLED_READERS: usize = 4;
/// The accounts database is read by every request (its session), so it keeps more.
const MAX_POOLED_ACCOUNT_READERS: usize = 16;
/// The pool key of in-memory empty spaces (read for spaces with no file yet; no space id contains a space).
const EMPTY: &str = " empty";

impl Writer {
    fn space(&mut self, dir: &Path, id: &str) -> Result<&Connection, space::Error> {
        self.uses += 1;
        if let Some(entry) = self.spaces.get_mut(id) {
            entry.1 = self.uses;
        } else {
            if self.spaces.len() >= MAX_OPEN_SPACES {
                // The least recently used goes (it reopens on demand), rather than every connection at once.
                let oldest = self.spaces.iter().min_by_key(|(_, (_, used))| *used).map(|(k, _)| k.clone());
                if let Some(k) = oldest {
                    self.spaces.remove(&k);
                }
            }
            let conn = open_space(dir, id)?;
            self.spaces.insert(id.to_string(), (conn, self.uses));
        }
        Ok(&self.spaces[id].0)
    }
}

fn space_path(dir: &Path, id: &str) -> Result<PathBuf, space::Error> {
    if !valid_space(id) {
        return Err(format!("bad space id {id:?}").into());
    }
    Ok(dir.join("spaces").join(format!("{id}.sqlite")))
}

fn open_space(dir: &Path, id: &str) -> Result<Connection, space::Error> {
    let conn = connect(&space_path(dir, id)?)?;
    let tx = conn.unchecked_transaction().map_err(space::sqlite_error)?;
    space::init(&*tx)?;
    tx.commit().map_err(space::sqlite_error)?;
    Ok(conn)
}

type Job = Box<dyn FnOnce(&mut Writer) + Send>;

pub struct SqliteStore {
    writer: Mutex<mpsc::Sender<Job>>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    readers: Mutex<HashMap<String, Vec<Connection>>>,
    dir: PathBuf,
    listener: Arc<CommitListener>,
    retention_ms: i64,
}

impl SqliteStore {
    /// Open (creating if needed) the data directory `dir`.
    ///
    /// # Errors
    /// If the databases cannot be opened or migrated.
    pub fn open(dir: &Path, listener: CommitListener) -> Result<Self, space::Error> {
        std::fs::create_dir_all(dir.join("spaces")).map_err(|e| format!("{}: {e}", dir.display()))?;
        let accounts = connect(&dir.join("accounts.sqlite"))?;
        for statement in sql::schema_statements() {
            accounts.execute_batch(statement).map_err(|e| format!("accounts schema: {e}"))?;
        }
        let mut w = Writer { accounts, spaces: HashMap::new(), uses: 0 };
        let (tx, rx) = mpsc::channel::<Job>();
        let thread = std::thread::Builder::new()
            .name("sqlite-writer".into())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    job(&mut w);
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(SqliteStore {
            writer: Mutex::new(tx),
            thread: Mutex::new(Some(thread)),
            readers: Mutex::new(HashMap::new()),
            dir: dir.to_path_buf(),
            listener: Arc::new(listener),
            retention_ms: space::RETENTION_MS,
        })
    }

    /// Keep changes replayable for `ms` (default `space::RETENTION_MS`).
    #[must_use]
    pub fn retention(mut self, ms: i64) -> Self {
        self.retention_ms = ms;
        self
    }

    /// Close every connection and stop the writer thread (later calls fail).
    pub fn close(&self) {
        if let Ok(mut r) = self.readers.lock() {
            r.clear();
        }
        let _ = self.write(|w| w.spaces.clear());
        if let Ok(mut tx) = self.writer.lock() {
            *tx = mpsc::channel().0; // drop the sender: the thread's loop ends
        }
        if let Some(t) = self.thread.lock().ok().and_then(|mut t| t.take()) {
            let _ = t.join();
        }
    }

    fn write<T: Send + 'static>(&self, f: impl FnOnce(&mut Writer) -> T + Send + 'static) -> Result<T, space::Error> {
        let (tx, rx) = mpsc::sync_channel(1);
        let job: Job = Box::new(move |w| {
            let _ = tx.send(f(w));
        });
        self.writer.lock().map_err(|_| "writer lock poisoned")?.send(job).map_err(|_| "writer thread is gone")?;
        rx.recv().map_err(|_| "writer thread dropped the job".into())
    }

    /// Run `f` on a read connection to `key` (a space id, or "" for accounts).
    fn read<T>(&self, key: &str, f: impl FnOnce(&Connection) -> Result<T, space::Error>) -> Result<T, space::Error> {
        // Nothing written to this space yet: read an empty one without creating its file (every new visitor's
        // hello reads one; only the first write creates it, on the writer thread). Empty in-memory databases are
        // pooled like any other, since each one needs the whole schema made.
        let key = if !key.is_empty() && !space_path(&self.dir, key)?.exists() { EMPTY } else { key };
        let pooled = self.readers.lock().map_err(|_| "reader lock poisoned")?.get_mut(key).and_then(Vec::pop);
        let conn = match pooled {
            Some(c) => c,
            None if key.is_empty() => connect(&self.dir.join("accounts.sqlite"))?,
            None if key == EMPTY => {
                let empty = Connection::open_in_memory().map_err(|e| e.to_string())?;
                space::init(&empty)?;
                empty
            }
            None => connect(&space_path(&self.dir, key)?)?,
        };
        let out = f(&conn);
        if let Ok(mut pool) = self.readers.lock() {
            if pool.len() >= MAX_OPEN_SPACES {
                pool.clear();
            }
            let keep = if key.is_empty() { MAX_POOLED_ACCOUNT_READERS } else { MAX_POOLED_READERS };
            let list = pool.entry(key.to_string()).or_default();
            if list.len() < keep {
                list.push(conn);
            }
        }
        out
    }

    /// Load `owner`'s rows and recorded changes into `space` as-is (no `effect`): migrations and imports.
    ///
    /// # Errors
    /// On storage failure, or if an id belongs to another member.
    pub fn import(&self, space: &str, owner: &str, rows: &[Row], changes: &[Change]) -> Result<(), space::Error> {
        let (dir, space, owner, rows, changes) =
            (self.dir.clone(), space.to_string(), owner.to_string(), rows.to_vec(), changes.to_vec());
        self.write(move |w| {
            let conn = w.space(&dir, &space)?;
            let tx = conn.unchecked_transaction().map_err(space::sqlite_error)?;
            space::import(&*tx, &owner, &rows, &changes)?;
            tx.commit().map_err(space::sqlite_error)
        })?
    }

    /// Owners and session hashes, as-is (migrations).
    ///
    /// # Errors
    /// On storage failure.
    pub fn import_accounts(
        &self,
        owners: Vec<(String, i64)>,
        sessions: Vec<(String, String, i64)>,
    ) -> Result<(), space::Error> {
        self.write(move |w| {
            let tx = w.accounts.unchecked_transaction().map_err(space::sqlite_error)?;
            for (id, at) in &owners {
                tx.execute(sql::CREATE_OWNER, params![id, at]).map_err(|e| e.to_string())?;
            }
            for (hash, owner, at) in &sessions {
                tx.execute(sql::CREATE_SESSION, params![hash, owner, at]).map_err(|e| e.to_string())?;
            }
            tx.commit().map_err(space::sqlite_error)
        })?
    }
}

impl Store for SqliteStore {
    fn apply(&self, space: &str, author: &str, op: &Op, now: i64) -> Result<Applied, ApplyError> {
        let (dir, space, author, op, listener) =
            (self.dir.clone(), space.to_string(), author.to_string(), op.clone(), self.listener.clone());
        let retention_ms = self.retention_ms;
        self.write(move |w| {
            let conn = w.space(&dir, &space)?;
            let tx = conn.unchecked_transaction().map_err(space::sqlite_error)?;
            let applied = space::apply_by(&*tx, &space, &author, &op, now)?;
            if !applied.duplicate {
                space::upkeep(&*tx, now, retention_ms)?; // a little per op keeps up
            }
            tx.commit().map_err(space::sqlite_error)?;
            if !applied.duplicate {
                listener(&space, &applied.change);
            }
            Ok(applied)
        })
        .map_err(ApplyError::Internal)?
    }

    fn accounts_exec(&self, sql: &str, params: Vec<Value>) -> Result<(), space::Error> {
        let sql = sql.to_string();
        self.write(move |w| w.accounts.exec(&sql, &params))?
    }

    fn accounts_query(&self, sql: &str, params: Vec<Value>) -> Result<Vec<Vec<Value>>, space::Error> {
        self.read("", |c| c.query(sql, &params))
    }

    fn catch_up(
        &self,
        space: &str,
        hello: &api::sync::Hello,
        client: Option<&str>,
    ) -> Result<(Vec<String>, u64), space::Error> {
        self.read(space, |c| {
            let tx = c.unchecked_transaction().map_err(space::sqlite_error)?; // one snapshot for every read
            let mut frames = vec![];
            let seq = api::sync::catch_up(Some(&*tx), space, hello, client, |f| frames.push(f))?;
            Ok((frames, seq))
        })
    }

    fn reassign_author(&self, space: &str, from: &str, to: &str, now: i64) -> Result<(), space::Error> {
        let (dir, space, from, to, listener) =
            (self.dir.clone(), space.to_string(), from.to_string(), to.to_string(), self.listener.clone());
        self.write(move |w| {
            let conn = w.space(&dir, &space)?;
            let tx = conn.unchecked_transaction().map_err(space::sqlite_error)?;
            let change = space::reassign_author(&*tx, &space, &from, &to, now)?;
            tx.commit().map_err(space::sqlite_error)?;
            if let Some(c) = &change {
                listener(&space, c);
            }
            Ok(())
        })?
    }

    fn history(&self, space: &str, owner: &str) -> Result<Vec<HistoryEntry>, space::Error> {
        self.read(space, |c| space::history(c, owner))
    }

    fn put_history(
        &self,
        space: &str,
        owner: &str,
        entries: Vec<HistoryEntry>,
    ) -> Result<Vec<HistoryEntry>, space::Error> {
        let (dir, space, owner) = (self.dir.clone(), space.to_string(), owner.to_string());
        self.write(move |w| {
            let conn = w.space(&dir, &space)?;
            let tx = conn.unchecked_transaction().map_err(space::sqlite_error)?;
            let changed = space::put_history(&*tx, &owner, &entries)?;
            tx.commit().map_err(space::sqlite_error)?;
            Ok(changed)
        })?
    }

    fn forget_history(&self, space: &str, owner: &str) -> Result<(), space::Error> {
        if !space_path(&self.dir, space)?.exists() {
            return Ok(()); // nothing was ever written there
        }
        let (dir, space, owner) = (self.dir.clone(), space.to_string(), owner.to_string());
        self.write(move |w| space::forget_history(w.space(&dir, &space)?, &owner))?
    }

    fn merge(
        &self,
        from_space: &str,
        from: &str,
        into_space: &str,
        into: &str,
        now: i64,
    ) -> Result<usize, space::Error> {
        let rows = self.read(from_space, |c| space::export(c, from))?;
        if rows.is_empty() {
            return Ok(0);
        }
        let (dir, into_space, into, from, listener) =
            (self.dir.clone(), into_space.to_string(), into.to_string(), from.to_string(), self.listener.clone());
        self.write(move |w| {
            let conn = w.space(&dir, &into_space)?;
            let tx = conn.unchecked_transaction().map_err(space::sqlite_error)?;
            let changes = space::merge(&*tx, &into, &from, &rows, now)?;
            tx.commit().map_err(space::sqlite_error)?;
            for c in &changes {
                listener(&into_space, c);
            }
            Ok(changes.len())
        })?
    }
}
