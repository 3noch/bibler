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

use api::check::Texts;
use api::protocol::{ClientMsg, ServerMsg, MAX_FRAME, MAX_HELLO_PENDING, REPLAY_PAGE};
use ops::Row;
use serde::{Deserialize, Serialize};
use space::{ApplyError, Db, Value};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use wasm_bindgen::{closure::Closure, JsCast, JsValue};
use worker::{
    durable_object, DurableObject, Env, Request, Response, Result, SqlStorage, SqlStorageValue, State, WebSocket,
    WebSocketIncomingMessage, WebSocketPair,
};

#[durable_object]
pub struct Space {
    state: State,
    env: Env,
    db: Sql,
    /// `ctx.storage` and its `transactionSync` (workers-rs doesn't wrap it), for [`Space::atomic`].
    storage: JsValue,
    transaction_sync: js_sys::Function,
    /// The schema exists (something was written); see the module docs.
    created: Cell<bool>,
    texts: Rc<RefCell<Texts>>,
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
        let created = match has_schema(&db) {
            // Run it anyway: it migrates an older schema.
            Ok(true) => space::init(&db).map(|()| true),
            other => other,
        };
        let created = Cell::new(created.unwrap_or_else(|e| {
            worker::console_error!("space schema: {e}");
            false
        }));
        // Events wait until the texts are loaded, so ops are checked (and applied) in arrival order.
        let texts = Rc::new(RefCell::new(Texts::default()));
        let (slot, assets) = (texts.clone(), env.clone());
        drop(state.block_concurrency_while(async move {
            match load_texts(&assets).await {
                Ok(t) => *slot.borrow_mut() = t,
                Err(e) => worker::console_error!("loading texts: {e}"),
            }
            Ok(())
        }));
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
        Space { state, env, db, storage, transaction_sync, created, texts, retention_ms, min_client_protocol }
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
                        api::groups::role_of(&db, &s, &o).await.map_err(worker::Error::RustError)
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
                if !self.created.get() {
                    return Response::from_json(&Vec::<Row>::new());
                }
                Response::from_json(&space::export(&self.db, &owner).map_err(worker::Error::RustError)?)
            }
            "/kick" => {
                let owner = url.query_pairs().find(|(k, _)| k == "owner").map(|(_, v)| v.into_owned());
                let owner = owner.unwrap_or_default();
                for ws in self.state.get_websockets_with_tag(&owner) {
                    let _ = close(&ws, "membership changed; reconnect");
                }
                // Left the group: their reading history here goes too.
                let space = url.query_pairs().find(|(k, _)| k == "space").map(|(_, v)| v.into_owned());
                if let (Some(space), true) = (space, self.created.get()) {
                    let db = crate::D1Accounts(self.env.d1("ACCOUNTS")?);
                    if api::groups::role_of(&db, &space, &owner).await.map_err(worker::Error::RustError)?.is_none() {
                        space::forget_history(&self.db, &owner).map_err(worker::Error::RustError)?;
                    }
                }
                Response::ok("")
            }
            "/reassign" => {
                let r: Reassign = req.json().await?;
                if !self.created.get() {
                    return Response::ok(""); // no comments to reassign
                }
                let now = now_ms();
                let change = self
                    .atomic(move |db| space::reassign_author(db, &r.space, &r.from, &r.to, now))
                    .map_err(worker::Error::RustError)?;
                if let Some(c) = &change {
                    self.broadcast(&ServerMsg::Change { change: c }.json());
                }
                Response::ok("")
            }
            "/merge" => {
                let m: Merge = req.json().await?;
                self.create()?;
                let now = now_ms();
                let changes = self
                    .atomic(move |db| space::merge(db, &m.owner, &m.from, &m.rows, now))
                    .map_err(worker::Error::RustError)?;
                for c in &changes {
                    self.broadcast(&ServerMsg::Change { change: c }.json());
                }
                Response::from_json(&changes.len())
            }
            _ => Response::error("not found", 404),
        }
    }

    async fn websocket_message(&self, ws: WebSocket, message: WebSocketIncomingMessage) -> Result<()> {
        let WebSocketIncomingMessage::String(text) = message else { return Ok(()) };
        let Some(mut socket) = ws.deserialize_attachment::<Socket>()? else { return close(&ws, "no session") };
        if text.len() > MAX_FRAME {
            return close(&ws, "message too large");
        }
        match (socket.ready, serde_json::from_str::<ClientMsg>(&text)) {
            (false, Ok(ClientMsg::Hello { protocol, .. })) if protocol < self.min_client_protocol => {
                ws.send_with_str(ServerMsg::Outdated { client: client() }.json())?;
                ws.close(Some(1000), Some("outdated"))
            }
            (false, Ok(ClientMsg::Hello { after, last_op, mut pending, history, .. })) => {
                let mut after = after;
                let created = self.created.get();
                // A replay can't be done or trusted (`space::needs_reset`): send the whole state instead. An empty
                // space has nothing at any seq.
                let needs_reset = if created {
                    space::needs_reset(&self.db, after, last_op.as_deref(), space::REPLAY_LIMIT)
                        .map_err(worker::Error::RustError)?
                } else {
                    after > 0
                };
                if needs_reset {
                    pending.truncate(MAX_HELLO_PENDING);
                    let reset = if created {
                        space::reset(&self.db, &socket.space, &pending).map_err(worker::Error::RustError)?
                    } else {
                        space::Reset { seq: 0, last_op: None, rows: vec![], applied: vec![] }
                    };
                    ws.send_with_str(ServerMsg::reset(&reset).json())?;
                    after = reset.seq;
                }
                let seq = if created { self.replay(&ws, after)? } else { after };
                ws.send_with_str(ServerMsg::Ready { seq, build: api::build(), client: client() }.json())?;
                if socket.account && history {
                    let entries = if created {
                        space::history(&self.db, &socket.owner).map_err(worker::Error::RustError)?
                    } else {
                        vec![]
                    };
                    ws.send_with_str(ServerMsg::History { entries: &entries }.json())?;
                }
                socket.ready = true;
                socket.history = history;
                ws.serialize_attachment(socket)
            }
            (true, Ok(ClientMsg::Op { op })) => self.op(&ws, &socket, &op),
            (true, Ok(ClientMsg::History { entries })) => self.history(&socket, entries),
            // Normally the auto-response's (a ping spelled differently arrives here).
            (_, Ok(ClientMsg::Ping)) => ws.send_with_str(ServerMsg::Pong { client: client() }.json()),
            (false, _) => close(&ws, "expected hello"),
            (true, _) => close(&ws, "expected an op"),
        }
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
    /// Create the schema before the first write.
    fn create(&self) -> Result<()> {
        if !self.created.get() {
            self.atomic(space::init).map_err(worker::Error::RustError)?;
            self.created.set(true);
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

    /// Send every change after `after`; returns the last seq sent (or `after`).
    fn replay(&self, ws: &WebSocket, mut after: u64) -> Result<u64> {
        loop {
            let page = space::changes_since(&self.db, after, REPLAY_PAGE).map_err(worker::Error::RustError)?;
            for c in &page {
                ws.send_with_str(ServerMsg::Change { change: c }.json())?;
                after = c.seq;
            }
            if page.len() < REPLAY_PAGE {
                return Ok(after);
            }
        }
    }

    fn op(&self, ws: &WebSocket, socket: &Socket, op: &ops::Op) -> Result<()> {
        let reject = |code: &str, message: String| {
            ws.send_with_str(ServerMsg::Reject { op_id: &op.op_id, code, message }.json())
        };
        if !socket.write {
            return reject("read_only", "you can view this group but not change it".into());
        }
        if let Err((code, message)) = api::check::check_op(&self.texts.borrow(), op) {
            return reject(code, message);
        }
        self.create()?;
        let now = now_ms();
        let (space_id, author, mut op2) = (socket.space.clone(), socket.owner.clone(), op.clone());
        api::check::clamp_time(&mut op2, now);
        match self.atomic(move |db| space::apply_by(db, &space_id, &author, &op2, now)) {
            Ok(applied) => {
                if !applied.duplicate {
                    self.broadcast(&ServerMsg::Change { change: &applied.change }.json());
                    // A little pruning per op keeps up without long-running work.
                    let before = now.saturating_sub(self.retention_ms);
                    if let Err(e) = self.atomic(move |db| space::prune(db, before, space::PRUNE_BATCH)) {
                        worker::console_error!("prune: {e}");
                    }
                }
                ws.send_with_str(ServerMsg::Ack { op_id: &op.op_id, seq: applied.change.seq }.json())
            }
            Err(ApplyError::Op(e)) => reject(e.code(), e.to_string()),
            Err(ApplyError::Refused(code)) => reject(code, space::refused_message(code).into()),
            // Not the op's fault (storage failed): a reject would make the client drop it for good, so close instead;
            // the client reconnects and re-sends it (ops are idempotent).
            Err(ApplyError::Internal(e)) => {
                worker::console_error!("apply {}: {e}", op.op_id);
                close(ws, "storage error; reconnect")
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
        let changed =
            self.atomic(move |db| space::put_history(db, &owner, &entries)).map_err(worker::Error::RustError)?;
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

/// A static asset's bytes.
pub(crate) async fn asset(env: &Env, path: &str) -> Result<Vec<u8>> {
    let mut res = env.assets("ASSETS")?.fetch(format!("https://assets.local/{path}"), None).await?;
    if res.status_code() != 200 {
        return Err(worker::Error::RustError(format!("{path}: HTTP {}", res.status_code())));
    }
    res.bytes().await
}

/// One entry of `/text/texts.json` (text-build's list of texts; the client reads the rest).
#[derive(serde::Deserialize)]
struct TextEntry {
    id: String,
    /// Set for a text its license limits (`api::pages`).
    #[serde(default)]
    limits: Option<api::pages::Limits>,
}

/// The texts listed in `/text/texts.json` (written by text-build), read from the static assets.
pub(crate) async fn load_texts(env: &Env) -> Result<Texts> {
    let get = |path: String| async move { asset(env, &format!("text/{path}")).await };
    let entries: Vec<TextEntry> = serde_json::from_slice(&get("texts.json".into()).await?)?;
    let mut texts = Texts::default();
    for (id, limits) in entries.iter().map(|e| (&e.id, e.limits)).filter(|(id, _)| api::check::valid_id(id)) {
        let manifest: serde_json::Value = serde_json::from_slice(&get(format!("{id}/manifest.json")).await?)?;
        let index = manifest["index"].as_str().unwrap_or_default();
        let bytes = get(format!("{id}/{index}")).await?;
        texts.add_index(id, &bytes).map_err(worker::Error::RustError)?;
        if let Some(limits) = limits {
            texts.set_limits(id, limits);
        }
    }
    Ok(texts)
}

/// Whether this object's storage has the space schema (anything was ever written).
fn has_schema(db: &Sql) -> std::result::Result<bool, String> {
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

impl Db for Sql {
    fn exec(&self, sql: &str, params: &[Value]) -> std::result::Result<(), String> {
        let cursor = self.0.exec(sql, bind(params)).map_err(|e| e.to_string())?;
        // Run the statement to completion.
        cursor.raw().try_for_each(|r| r.map(drop)).map_err(|e| e.to_string())
    }

    fn query(&self, sql: &str, params: &[Value]) -> std::result::Result<Vec<Vec<Value>>, String> {
        let cursor = self.0.exec(sql, bind(params)).map_err(|e| e.to_string())?;
        cursor
            .raw()
            .map(|row| {
                row.map_err(|e| e.to_string())?
                    .into_iter()
                    .map(|v| match v {
                        SqlStorageValue::Null => Ok(Value::Null),
                        SqlStorageValue::Integer(n) => Ok(Value::Int(n)),
                        SqlStorageValue::String(s) => Ok(Value::Text(s)),
                        other => Err(format!("unexpected SQL value {other:?}")),
                    })
                    .collect()
            })
            .collect()
    }
}
