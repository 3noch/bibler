//! The sync WebSocket (`GET /api/sync`), JSON text frames:
//! ```text
//! client: {"type":"hello","after":seq,"last_op":op_id,"pending":[op_id],"history":true,"protocol":n}  first
//!                                                  message: the last seq the client has and that change's op (so a
//!                                                  space restored from an older backup is noticed), the ops it
//!                                                  holds unconfirmed (only used for a reset), whether it takes
//!                                                  `history` messages, and its protocol version
//!         {"type":"op","op":{op_id,kind,...}}      an ops::Op (idempotent by op_id)
//!         {"type":"history","entries":[..]}      reading history entries that changed (signed-in members; any
//!                                                  role), merged into the sender's (`space::put_history`)
//!         {"type":"ping"}                          at any time: answered with a pong (the client checks, after
//!                                                  resuming, that its socket is alive and its own version current)
//! server: {"type":"change","change":{seq,...}}     every change after `after`, then live, in seq order
//!         {"type":"reset","seq":n,"last_op":..,"rows":[..],"changes":[],"applied":[op_id]}   instead of the
//!                                                  replay when one can't be trusted or done (`space::needs_reset`:
//!                                                  changes after `after` were pruned, or the space has a different
//!                                                  change at `after` or none): the whole state at seq n;
//!                                                  `applied` = which of `pending` are already in it
//!         {"type":"ready","seq":n,"pruned_through":n,"build":..,"client":..}   replay finished (deleted rows
//!                                                  last written at or before `pruned_through` can be dropped)
//!         {"type":"ack","op_id":..,"seq":n}        op applied (its change arrives as a `change` message, unless
//!                                                  it was applied long ago: seq <= the client's, change pruned)
//!         {"type":"reject","op_id":..,"code":..,"message":..}   op refused for good (the client drops it); it had
//!                                                  no effect. A storage failure is an `error` instead, so the op is
//!                                                  re-sent after reconnecting
//!         {"type":"history","entries":[..]}      the member's whole history after `ready` (signed in only), then
//!                                                  what their other devices change
//!         {"type":"pong","client":..}             the client version served now (as in `ready`)
//!         {"type":"outdated","client":..}         instead of anything else, if `protocol` is below
//!                                                  [`MIN_CLIENT_PROTOCOL`]; then the server closes. The client stops
//!                                                  connecting and reloads (or offers to)
//!         {"type":"error","message":..}            then the server closes; the client reconnects with hello
//! ```
//! Clients ignore message types they don't know, so a new one needs no new protocol version; a change old clients
//! can't live with does (raise [`MIN_CLIENT_PROTOCOL`] to the version that copes, so older ones reload).

use ops::{Change, Op, Row};
use serde::{Deserialize, Serialize};

/// A ping as clients send it: the Durable Object's auto-response matches this exact text.
pub const PING: &str = r#"{"type":"ping"}"#;

/// Clients that say a lower `hello.protocol` (absent = 0: every client before protocol versions) are told
/// they're outdated. Servers may be configured higher (tests).
pub const MIN_CLIENT_PROTOCOL: u32 = 0;

/// History entries considered per message.
pub const MAX_HISTORY_MSG: usize = 100;
/// How far ahead of the server's clock a history time may be (a device whose clock runs fast would otherwise
/// keep its entries on top for good).
const HISTORY_FUTURE_MS: i64 = 60 * 60 * 1000;

/// The well-formed entries of a history message (valid ids, times not in the future), at most
/// [`MAX_HISTORY_MSG`].
#[must_use]
pub fn check_history(mut entries: Vec<space::HistoryEntry>, now: i64) -> Vec<space::HistoryEntry> {
    entries.truncate(MAX_HISTORY_MSG);
    let ok_at = |at: i64| (0..=now.saturating_add(HISTORY_FUTURE_MS)).contains(&at);
    entries.retain(|e| crate::check::valid_id(&e.id) && ok_at(e.anchor.at) && ok_at(e.last.at));
    entries
}

/// Changes per replay query.
pub const REPLAY_PAGE: usize = 500;
/// `hello.pending` op ids considered at most (a client rarely holds more).
pub const MAX_HELLO_PENDING: usize = 1000;
/// Incoming frames: an op is small, except a comment (<= 10,000 code points, up to 4 bytes each, plus JSON escaping).
pub const MAX_FRAME: usize = 128 * 1024;

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMsg {
    Hello {
        after: u64,
        /// The op of the client's change at `after` (absent from older clients: then only a missing change counts).
        #[serde(default)]
        last_op: Option<String>,
        #[serde(default)]
        pending: Vec<String>,
        /// The client takes `history` messages. Clients from before reading history don't, and one that got them
        /// dropped the socket and reconnected in a loop, so they're sent only to clients that ask.
        #[serde(default)]
        history: bool,
        #[serde(default)]
        protocol: u32,
    },
    Op {
        op: Op,
    },
    Ping,
    /// The sender's reading history entries that changed (`space::put_history`); signed-in members only.
    History {
        entries: Vec<space::HistoryEntry>,
    },
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMsg<'a> {
    Change {
        change: &'a Change,
    },
    /// The replay is done; `build` is the server's (`crate::build`), `client` the client version it serves now
    /// (`crate::client_version`; none in dev, where Vite serves the client).
    Ready {
        seq: u64,
        /// The space's last pruned seq (`space::pruned_through`): the client may drop the deleted rows whose last
        /// change is at or before it, as the server did (`space` module docs, "Collection").
        pruned_through: u64,
        build: &'a crate::Build,
        #[serde(skip_serializing_if = "Option::is_none")]
        client: Option<&'a str>,
    },
    /// The answer to a ping: the client version served now, as in `Ready` (a socket that stays open while the
    /// client is replaced would otherwise never hear of it).
    Pong {
        #[serde(skip_serializing_if = "Option::is_none")]
        client: Option<&'a str>,
    },
    /// This member's reading history: all of it after `ready`, then entries changed by their other devices.
    History {
        entries: &'a [space::HistoryEntry],
    },
    Reset {
        seq: u64,
        last_op: Option<&'a str>,
        rows: &'a [Row],
        changes: &'a [Change],
        applied: &'a [String],
    },
    Ack {
        op_id: &'a str,
        seq: u64,
    },
    Reject {
        op_id: &'a str,
        code: &'a str,
        message: String,
    },
    /// The client's protocol is too old (`MIN_CLIENT_PROTOCOL`): the client version served now, as in `Ready`.
    Outdated {
        #[serde(skip_serializing_if = "Option::is_none")]
        client: Option<&'a str>,
    },
    Error {
        message: &'a str,
    },
}

impl ServerMsg<'_> {
    /// # Panics
    /// Never: these types always serialize (no maps with non-string keys, no failing `Serialize` impls). An empty
    /// string instead would reach clients as a frame they can't parse.
    #[must_use]
    pub fn json(&self) -> String {
        serde_json::to_string(self).expect("server messages serialize")
    }
}

impl<'a> ServerMsg<'a> {
    /// The `reset` message for a [`space::Reset`] (no changes: they may be pruned).
    #[must_use]
    pub fn reset(r: &'a space::Reset) -> Self {
        ServerMsg::Reset { seq: r.seq, last_op: r.last_op.as_deref(), rows: &r.rows, changes: &[], applied: &r.applied }
    }
}
