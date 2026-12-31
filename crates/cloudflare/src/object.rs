//! The `Space` Durable Object: one space's SQLite database (`crates/space`, the same SQL as the self-hosted
//! server's `spaces/<id>.sqlite`) and its sync `WebSockets` (`api::protocol`), using the hibernation API so an idle
//! space costs nothing while its sockets stay open.
//!
//! A Durable Object runs one event at a time, and nothing below awaits between reading and writing, so each op (and
//! each replay) is atomic and every socket sees changes in seq order without a hub: a change is sent to every ready
//! socket right after it is stored. Every write runs inside `transactionSync` ([`Space::atomic`]), so a write that
//! fails partway (storage full, a row over the size limit) leaves nothing behind.
//!
//! Only the Worker can reach a Durable Object; it authenticates the session, checks the owner's role in the space
//! (`api::groups`, for an early 403) and passes them in headers; the object checks the role again itself (see
//! `/sync`):
//! ```text
//! GET  /sync   (WebSocket upgrade, x-owner, x-space)   the sync protocol
//! POST /kick?owner=&space=                    close that owner's sockets (their role changed or they left; if
//!                                             they left, their reading history here is deleted)
//! GET  /export?owner=   -> [Row]              an owner's live data (space::export)
//! POST /merge  {owner, from, rows} -> n       copy another owner's exported data in (space::merge)
//! POST /reassign {space, from, to}            `from`'s comments here become `to`'s (space::reassign_author)
//! ```
//!
//! The schema is created by the first write, not when the object starts: every visitor's personal space is opened
//! (its hello read), and an object that never stored anything costs nothing. Until then reads answer as an empty
//! space.

use api::protocol::ServerMsg;
use api::sync::{Answer, First, Next};
use ops::Row;
use serde::{Deserialize, Serialize};
use space::{Db, Value};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use wasm_bindgen::{closure::Closure, JsCast, JsValue};
use worker::{
    durable_object, DurableObject, Env, Request, Response, Result, SqlStorage, SqlStorageValue, State, WebSocket,
    WebSocketIncomingMessage, WebSocketPair,
};

/// Whether this object's SQLite schema exists and has been migrated to [`space::SCHEMA_VERSION`].
#[derive(Clone, Copy, PartialEq, Eq)]
enum Schema {
    /// Not yet checked (or a migration failed and was rolled back; re-checked before answering any request, so a
    /// failed migration never masquerades as an empty space).
    Unknown,
    /// No tables yet (nothing was ever written); reads answer as an empty space without writing.
    Empty,
    /// Schema exists and is at [`space::SCHEMA_VERSION`].
    Ready,
}

#[durable_object]
pub struct Space {
    state: State,
    env: Env,
    db: Sql,
    /// `ctx.storage` and its `transactionSync` (workers-rs doesn't wrap it), for [`Space::atomic`].
    storage: JsValue,
    transaction_sync: js_sys::Function,
    /// Schema state; see [`Schema`] and the module docs.
    schema: Cell<Schema>,
    /// How long changes stay replayable: `space::RETENTION_MS`, or the `RETENTION_MS` var (tests).
    retention_ms: i64,
    /// Clients below this protocol version get `outdated`: `api::protocol::MIN_CLIENT_PROTOCOL`, or the
    /// `MIN_CLIENT_PROTOCOL` var (tests).
    min_client_protocol: u32,
}

/// Per-socket state, kept across hibernation. (Independent flags, so not an enum.)
#[derive(Serialize, Deserialize)]
#[allow(clippy::struct_excessive_bools)]
struct Socket {
    /// Who is connected (the author of their ops).
    owner: String,
    /// This space's id, the data owner of its rows.
    space: String,
    /// May send ops (role edit or admin).
    write: bool,
    /// `hello` was answered: the socket gets live changes.
    ready: bool,
    /// A signed-in account: its reading history is kept here (an anonymous one stays on its device).
    #[serde(default)]
    account: bool,
    /// The client takes `history` messages (`ClientMsg::Hello`).
    #[serde(default)]
    history: bool,
}

// No awaits in the socket handlers is the point: each event is atomic.
#[allow(clippy::unused_async_trait_impl)]
impl DurableObject for Space {
    fn new(state: State, env: Env) -> Self {
        let raw = state._inner();
        let storage: JsValue = raw.storage().map_or(JsValue::UNDEFINED, Into::into);
        let transaction_sync = js_sys::Reflect::get(&storage, &JsValue::from_str("transactionSync"))
            .ok()
            .and_then(|f| f.dyn_into::<js_sys::Function>().ok())
            .unwrap_or_else(|| js_sys::Function::new_no_args("throw new Error('no transactionSync')"));
        let state = State::from(raw);
        let db = Sql(state.storage().sql());
        let retention_ms =
            env.var("RETENTION_MS").ok().and_then(|v| v.to_string().parse().ok()).unwrap_or(space::RETENTION_MS);
        // The runtime answers pings without waking the object; the answer is fixed per deploy (`client`).
        let pong = ServerMsg::Pong { client: client() }.json();
        match worker::WebSocketRequestResponsePair::new(api::protocol::PING, &pong) {
            Ok(pair) => state.set_websocket_auto_response(&pair),
            Err(e) => worker::console_error!("ping auto-response: {e:?}"),
        }
        let min_client_protocol = env
            .var("MIN_CLIENT_PROTOCOL")
            .ok()
            .and_then(|v| v.to_string().parse().ok())
            .unwrap_or(api::protocol::MIN_CLIENT_PROTOCOL);
        let space = Space {
            state,
            env,
            db,
            storage,
            transaction_sync,
            schema: Cell::new(Schema::Unknown),
            retention_ms,
            min_client_protocol,
        };
        if let Err(e) = space.probe() {
            worker::console_error!("space schema: {e}");
        }
        space
    }

    async fn fetch(&self, mut req: Request) -> Result<Response> {
        let url = req.url()?;
        match url.path() {
            "/sync" => {
                let h = req.headers();
                let (Some(owner), Some(space)) = (h.get("x-owner")?, h.get("x-space")?) else {
                    return Response::error("no owner", 400);
                };
                let account = h.get("x-account")?.is_some();
                // The Worker checked the role, but a removal or role change may have landed since, and its kick
                // found no socket to close. Check again while no other event runs: a later kick finds this socket.
                let (env, o, s) = (self.env.clone(), owner.clone(), space.clone());
                let role = self
                    .state
                    .block_concurrency_while(async move {
                        let db = crate::D1Accounts(env.d1("ACCOUNTS")?);
                        api::groups::role_of(&db, &s, &o).await.map_err(rust)
                    })
                    .await?;
                let Some(role) = role else { return Response::error("not a member", 403) };
                let write = role.can_write();
                let pair = WebSocketPair::new()?;
                self.state.accept_websocket_with_tags(&pair.server, &[&owner]);
                pair.server.serialize_attachment(Socket {
                    owner,
                    space,
                    write,
                    ready: false,
                    account,
                    history: false,
                })?;
                Response::from_websocket(pair.client)
            }
            "/export" => {
                let owner = url.query_pairs().find(|(k, _)| k == "owner").map(|(_, v)| v.into_owned());
                let Some(owner) = owner else { return Response::error("no owner", 400) };
                if !self.probe().map_err(rust)? {
                    return Response::from_json(&Vec::<Row>::new());
                }
                Response::from_json(&space::export(&self.db, &owner).map_err(rust)?)
            }
            "/kick" => {
                let owner = url.query_pairs().find(|(k, _)| k == "owner").map(|(_, v)| v.into_owned());
                let owner = owner.unwrap_or_default();
                for ws in self.state.get_websockets_with_tag(&owner) {
                    let _ = close(&ws, "membership changed; reconnect");
                }
                // Left the group: their reading history here goes too.
                let space = url.query_pairs().find(|(k, _)| k == "space").map(|(_, v)| v.into_owned());
                if let Some(space) = space {
                    if self.probe().map_err(rust)? {
                        let db = crate::D1Accounts(self.env.d1("ACCOUNTS")?);
                        if api::groups::role_of(&db, &space, &owner).await.map_err(rust)?.is_none() {
                            space::forget_history(&self.db, &owner).map_err(rust)?;
                        }
                    }
                }
                Response::ok("")
            }
            "/reassign" => {
                let r: Reassign = req.json().await?;
                if !self.probe().map_err(rust)? {
                    return Response::ok(""); // no comments to reassign
                }
                let now = now_ms();
                let change =
                    self.atomic(move |db| space::reassign_author(db, &r.space, &r.from, &r.to, now)).map_err(rust)?;
                if let Some(c) = &change {
                    self.broadcast(&ServerMsg::Change { change: c }.json());
                }
                Response::ok("")
            }
            "/merge" => {
                let m: Merge = req.json().await?;
                self.create()?;
                let now = now_ms();
                let changes = self.atomic(move |db| space::merge(db, &m.owner, &m.from, &m.rows, now)).map_err(rust)?;
                for c in &changes {
                    self.broadcast(&ServerMsg::Change { change: c }.json());
                }
                Response::from_json(&changes.len())
            }
            _ => Response::error("not found", 404),
        }
    }

    async fn websocket_message(&self, ws: WebSocket, message: WebSocketIncomingMessage) -> Result<()> {
        // An error (storage, a send) must not leave the socket open and silent: the client would wait for `ready`
        // forever. Closing makes it reconnect.
        if let Err(e) = self.on_message(&ws, message).await {
            worker::console_error!("socket message: {e}");
            let _ = close(&ws, "server error; reconnect");
        }
        Ok(())
    }

    async fn websocket_close(&self, ws: WebSocket, code: usize, _reason: String, _clean: bool) -> Result<()> {
        // 1005/1006 mean "no status"; they may not be sent back.
        let code = u16::try_from(code).ok().filter(|c| !matches!(c, 1005 | 1006)).unwrap_or(1000);
        let _ = ws.close(Some(code), Some("bye"));
        Ok(())
    }

    async fn websocket_error(&self, _ws: WebSocket, _error: worker::Error) -> Result<()> {
        Ok(())
    }
}

#[derive(Deserialize)]
struct Reassign {
    space: String,
    from: String,
    to: String,
}

#[derive(Deserialize)]
struct Merge {
    owner: String,
    from: String,
    rows: Vec<Row>,
}

impl Space {
    async fn on_message(&self, ws: &WebSocket, message: WebSocketIncomingMessage) -> Result<()> {
        let WebSocketIncomingMessage::String(text) = message else { return Ok(()) };
        let Some(mut socket) = ws.deserialize_attachment::<Socket>()? else { return close(ws, "no session") };
        if !socket.ready {
            return match api::sync::first(&text, self.min_client_protocol) {
                First::Hello(hello) => {
                    // One event: nothing else runs between deciding on a reset and replaying (`api::sync::catch_up`).
                    let mut delivered = Ok(());
                    let db = self.probe().map_err(rust)?.then_some(&self.db);
                    api::sync::catch_up(db, &socket.space, &hello, client(), |frame| {
                        if delivered.is_ok() {
                            delivered = ws.send_with_str(frame);
                        }
                    })
                    .map_err(rust)?;
                    delivered?;
                    if socket.account && hello.history {
                        let entries = match db {
                            Some(db) => space::history(db, &socket.owner).map_err(rust)?,
                            None => vec![],
                        };
                        ws.send_with_str(ServerMsg::History { entries: &entries }.json())?;
                    }
                    socket.ready = true;
                    socket.history = hello.history;
                    ws.serialize_attachment(socket)
                }
                // Normally the auto-response's (a ping spelled differently arrives here).
                First::Ping => ws.send_with_str(ServerMsg::Pong { client: client() }.json()),
                First::Outdated => {
                    ws.send_with_str(ServerMsg::Outdated { client: client() }.json())?;
                    ws.close(Some(1000), Some("outdated"))
                }
                First::Close(message) => close(ws, message),
            };
        }
        match api::sync::next(&text) {
            Next::Op(op) => {
                // A text is loaded the first time an op names it. No other event runs meanwhile, so ops are still
                // checked and applied in the order they arrived.
                if let ops::Intent::Paint { text_id, .. } | ops::Intent::Erase { text_id, .. } = &op.intent {
                    if !crate::texts::loaded(text_id) {
                        let (env, id) = (self.env.clone(), text_id.clone());
                        let load =
                            self.state.block_concurrency_while(async move { crate::texts::ensure(&env, &id).await });
                        if let Err(e) = load.await {
                            // Not the op's fault: closing (rather than rejecting) makes the client send it again.
                            worker::console_error!("loading text {text_id}: {e}");
                            return close(ws, "texts unavailable; reconnect");
                        }
                    }
                }
                self.op(ws, &socket, &op)
            }
            Next::History(entries) => self.history(&socket, entries),
            Next::Ping => ws.send_with_str(ServerMsg::Pong { client: client() }.json()),
            Next::Close(message) => close(ws, message),
        }
    }

    /// Whether this object has a schema, migrating an older one atomically if it does. Leaves `schema` as
    /// `Unknown` on failure, so a failed migration is retried (or surfaces as an error) instead of looking empty.
    fn probe(&self) -> std::result::Result<bool, space::Error> {
        match self.schema.get() {
            Schema::Ready => Ok(true),
            Schema::Empty => Ok(false),
            Schema::Unknown => {
                if !has_schema(&self.db)? {
                    self.schema.set(Schema::Empty);
                    return Ok(false);
                }
                self.atomic(space::init)?;
                self.schema.set(Schema::Ready);
                Ok(true)
            }
        }
    }

    /// Create (or migrate) the schema before the first write.
    fn create(&self) -> Result<()> {
        if self.schema.get() != Schema::Ready {
            self.atomic(space::init).map_err(rust)?;
            self.schema.set(Schema::Ready);
        }
        Ok(())
    }

    /// Run `f`'s writes as one transaction (`ctx.storage.transactionSync`): if it fails, they are all undone (a
    /// Durable Object otherwise keeps whatever was written before an error).
    fn atomic<T: 'static, E: From<String> + 'static>(
        &self,
        f: impl FnOnce(&Sql) -> std::result::Result<T, E> + 'static,
    ) -> std::result::Result<T, E> {
        let out: Rc<RefCell<Option<std::result::Result<T, E>>>> = Rc::new(RefCell::new(None));
        let (slot, db) = (out.clone(), self.db.clone());
        let run = Closure::once(move || -> std::result::Result<(), JsValue> {
            let r = f(&db);
            let failed = r.is_err();
            *slot.borrow_mut() = Some(r);
            // Throwing is what makes transactionSync roll back.
            if failed {
                Err(JsValue::from_str("rolled back"))
            } else {
                Ok(())
            }
        });
        let called = self.transaction_sync.call1(&self.storage, run.as_ref().unchecked_ref());
        let result = out.borrow_mut().take();
        match result {
            Some(r) => r,
            None => Err(E::from(format!("transaction: {called:?}"))),
        }
    }

    fn op(&self, ws: &WebSocket, socket: &Socket, op: &ops::Op) -> Result<()> {
        let now = now_ms();
        let op2 = match crate::texts::with(|t| api::sync::admit(t, socket.write, op, now)) {
            Ok(op) => op,
            Err(reject) => return ws.send_with_str(reject),
        };
        self.create()?;
        let (space_id, author) = (socket.space.clone(), socket.owner.clone());
        let result = self.atomic(move |db| space::apply_by(db, &space_id, &author, &op2, now));
        if let Ok(applied) = &result {
            if !applied.duplicate {
                self.broadcast(&ServerMsg::Change { change: &applied.change }.json());
                // A little upkeep per op keeps up without long-running work.
                let retention_ms = self.retention_ms;
                if let Err(e) = self.atomic(move |db| space::upkeep(db, now, retention_ms)) {
                    worker::console_error!("upkeep: {e}");
                }
            }
        }
        match api::sync::answer(&op.op_id, &result) {
            Answer::Send(frame) => ws.send_with_str(frame),
            Answer::Close(message, e) => {
                worker::console_error!("apply {}: {e}", op.op_id);
                close(ws, message)
            }
        }
    }

    /// Send to every socket that has finished its replay.
    /// Store a member's history entries (any role; accounts only) and pass what changed to their ready sockets,
    /// the sender's included (merging is idempotent).
    fn history(&self, socket: &Socket, entries: Vec<space::HistoryEntry>) -> Result<()> {
        let entries = api::protocol::check_history(entries, now_ms());
        if !socket.account || entries.is_empty() {
            return Ok(());
        }
        self.create()?;
        let owner = socket.owner.clone();
        let changed = self.atomic(move |db| space::put_history(db, &owner, &entries)).map_err(rust)?;
        if changed.is_empty() {
            return Ok(());
        }
        let json = ServerMsg::History { entries: &changed }.json();
        for ws in self.state.get_websockets_with_tag(&socket.owner) {
            if ws.deserialize_attachment::<Socket>().ok().flatten().is_some_and(|s| s.ready && s.history) {
                let _ = ws.send_with_str(&json);
            }
        }
        Ok(())
    }

    fn broadcast(&self, json: &str) {
        for ws in self.state.get_websockets() {
            if ws.deserialize_attachment::<Socket>().ok().flatten().is_some_and(|s| s.ready) {
                let _ = ws.send_with_str(json);
            }
        }
    }
}

fn close(ws: &WebSocket, message: &str) -> Result<()> {
    let _ = ws.send_with_str(ServerMsg::Error { message }.json());
    ws.close(Some(1008), Some(message))
}

pub(crate) fn now_ms() -> i64 {
    i64::try_from(worker::Date::now().as_millis()).unwrap_or(i64::MAX)
}

/// The client deployed with this Worker (build.rs); none without assets.
fn client() -> Option<&'static str> {
    Some(env!("CLIENT_VERSION")).filter(|v| !v.is_empty())
}

/// Whether this object's storage has the space schema (anything was ever written).
fn has_schema(db: &Sql) -> std::result::Result<bool, space::Error> {
    Ok(!db.query("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'changes'", &[])?.is_empty())
}

/// `space::Db` over Durable Object SQL storage.
#[derive(Clone)]
struct Sql(SqlStorage);

fn bind(params: &[Value]) -> Vec<SqlStorageValue> {
    params
        .iter()
        .map(|v| match v {
            Value::Null => SqlStorageValue::Null,
            Value::Int(n) => SqlStorageValue::Integer(*n),
            Value::Text(s) => SqlStorageValue::String(s.clone()),
        })
        .collect()
}

fn sql_error(e: &worker::Error) -> space::Error {
    space::Error::from_message(e.to_string())
}

/// A storage (or other) error as the Worker's.
pub(crate) fn rust(e: impl std::fmt::Display) -> worker::Error {
    worker::Error::RustError(e.to_string())
}

impl Db for Sql {
    fn exec(&self, sql: &str, params: &[Value]) -> std::result::Result<(), space::Error> {
        let cursor = self.0.exec(sql, bind(params)).map_err(|e| sql_error(&e))?;
        // Run the statement to completion.
        cursor.raw().try_for_each(|r| r.map(drop)).map_err(|e| sql_error(&e))
    }

    fn query(&self, sql: &str, params: &[Value]) -> std::result::Result<Vec<Vec<Value>>, space::Error> {
        let cursor = self.0.exec(sql, bind(params)).map_err(|e| sql_error(&e))?;
        cursor
            .raw()
            .map(|row| {
                row.map_err(|e| sql_error(&e))?
                    .into_iter()
                    .map(|v| match v {
                        SqlStorageValue::Null => Ok(Value::Null),
                        SqlStorageValue::Integer(n) => Ok(Value::Int(n)),
                        SqlStorageValue::String(s) => Ok(Value::Text(s)),
                        other => Err(space::Error::Storage(format!("unexpected SQL value {other:?}"))),
                    })
                    .collect()
            })
            .collect()
    }
}
