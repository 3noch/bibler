//! The sync socket's decisions (protocol: [`crate::protocol`]), shared by the self-hosted server (`crates/server/src/
//! sync.rs`: a task per socket, a hub for live changes) and the Durable Object (`crates/cloudflare/src/object.rs`:
//! one event per message, hibernating sockets). They differ only in I/O: how a frame arrives and leaves, where the
//! space's database is, how a change reaches the other sockets. What a frame means, what a hello is answered
//! with, which ops are refused before they reach the space, and what an op's result tells the client are here.

use crate::check::Texts;
use crate::protocol::{ClientMsg, ServerMsg, MAX_FRAME, MAX_HELLO_PENDING, REPLAY_PAGE};
use ops::Op;
use space::{Applied, ApplyError, Db, Error, HistoryEntry};

/// What a socket's `hello` said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hello {
    pub after: u64,
    pub last_op: Option<String>,
    /// At most [`MAX_HELLO_PENDING`].
    pub pending: Vec<String>,
    pub history: bool,
}

/// A frame before `ready`.
#[derive(Debug)]
pub enum First {
    Hello(Hello),
    /// Answer with a pong and keep waiting for the hello.
    Ping,
    /// The client is too old: send [`ServerMsg::Outdated`] and close.
    Outdated,
    /// Close, saying why.
    Close(&'static str),
}

/// Read a frame sent before `ready`.
#[must_use]
pub fn first(text: &str, min_protocol: u32) -> First {
    if text.len() > MAX_FRAME {
        return First::Close("message too large");
    }
    match serde_json::from_str::<ClientMsg>(text) {
        Ok(ClientMsg::Hello { protocol, .. }) if protocol < min_protocol => First::Outdated,
        Ok(ClientMsg::Hello { after, last_op, mut pending, history, .. }) => {
            pending.truncate(MAX_HELLO_PENDING);
            First::Hello(Hello { after, last_op, pending, history })
        }
        Ok(ClientMsg::Ping) => First::Ping,
        _ => First::Close("expected hello"),
    }
}

/// A frame after `ready`.
#[derive(Debug)]
pub enum Next {
    Op(Op),
    Ping,
    History(Vec<HistoryEntry>),
    Close(&'static str),
}

/// Read a frame sent after `ready`.
#[must_use]
pub fn next(text: &str) -> Next {
    if text.len() > MAX_FRAME {
        return Next::Close("message too large");
    }
    match serde_json::from_str::<ClientMsg>(text) {
        Ok(ClientMsg::Op { op }) => Next::Op(op),
        Ok(ClientMsg::Ping) => Next::Ping,
        Ok(ClientMsg::History { entries }) => Next::History(entries),
        Ok(ClientMsg::Hello { .. }) | Err(_) => Next::Close("expected an op"),
    }
}

/// Answer a hello: a `reset` if the client can't be replayed to (`space::needs_reset`), else every change after its
/// seq, then `ready`; each frame goes to `send`, in order. Returns the seq the client is at after them. `db` is
/// `None` for a space nothing was ever written to (answered as empty without touching storage). Read everything in
/// one transaction (or one Durable Object event), so pruning can't land between the decision and the replay.
///
/// # Errors
/// On storage failure (close the socket: the client reconnects).
pub fn catch_up<D: Db>(
    db: Option<&D>,
    space: &str,
    hello: &Hello,
    client: Option<&str>,
    mut send: impl FnMut(String),
) -> Result<u64, Error> {
    let Some(db) = db else {
        // An empty space has nothing at any seq.
        if hello.after > 0 {
            let empty = space::Reset { seq: 0, last_op: None, rows: vec![], applied: vec![] };
            send(ServerMsg::reset(&empty).json());
        }
        send(ServerMsg::Ready { seq: 0, pruned_through: 0, build: crate::build(), client }.json());
        return Ok(0);
    };
    let mut seq = hello.after;
    if space::needs_reset(db, seq, hello.last_op.as_deref(), space::REPLAY_LIMIT)? {
        let reset = space::reset(db, space, &hello.pending)?;
        send(ServerMsg::reset(&reset).json());
        seq = reset.seq;
    }
    loop {
        let page = space::changes_since(db, seq, REPLAY_PAGE)?;
        for c in &page {
            send(ServerMsg::Change { change: c }.json());
            seq = c.seq;
        }
        if page.len() < REPLAY_PAGE {
            break;
        }
    }
    let pruned_through = space::pruned_through(db)?;
    send(ServerMsg::Ready { seq, pruned_through, build: crate::build(), client }.json());
    Ok(seq)
}

/// The checks before an op reaches the space: the socket may write, the op's text and ordinals are valid. Returns
/// the op to apply (its time clamped to the server's, `check::clamp_time`), or the `reject` frame to send.
///
/// # Errors
/// The reject frame.
pub fn admit(texts: &Texts, write: bool, op: &Op, now: i64) -> Result<Op, String> {
    let reject = |code: &str, message: String| ServerMsg::Reject { op_id: &op.op_id, code, message }.json();
    if !write {
        return Err(reject("read_only", "you can view this group but not change it".into()));
    }
    if let Err((code, message)) = crate::check::check_op(texts, op) {
        return Err(reject(code, message));
    }
    let mut op = op.clone();
    crate::check::clamp_time(&mut op, now);
    Ok(op)
}

/// What to tell the client after applying its op.
#[derive(Debug)]
pub enum Answer {
    /// Send this (an ack or a reject). On an ack the change itself goes to every socket (the caller's broadcast).
    Send(String),
    /// Not the op's fault (storage failed): a reject would make the client drop it for good, so close instead; the
    /// client reconnects and re-sends it (ops are idempotent). Log the error.
    Close(&'static str, Error),
}

/// The answer to op `op_id`'s result.
#[must_use]
pub fn answer(op_id: &str, result: &Result<Applied, ApplyError>) -> Answer {
    let reject = |code: &str, message: String| Answer::Send(ServerMsg::Reject { op_id, code, message }.json());
    match result {
        Ok(applied) => Answer::Send(ServerMsg::Ack { op_id, seq: applied.change.seq }.json()),
        Err(ApplyError::Op(e)) => reject(e.code(), e.to_string()),
        Err(ApplyError::Refused(code)) => reject(code, space::refused_message(code).into()),
        Err(ApplyError::Internal(e)) => Answer::Close("storage error; reconnect", e.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames() {
        assert!(matches!(first(r#"{"type":"hello","after":3,"protocol":1}"#, 1), First::Hello(h) if h.after == 3));
        assert!(matches!(first(r#"{"type":"hello","after":3}"#, 1), First::Outdated));
        assert!(matches!(first(r#"{"type":"ping"}"#, 0), First::Ping));
        assert!(matches!(first(r#"{"type":"op"}"#, 0), First::Close("expected hello")));
        assert!(matches!(first(&" ".repeat(MAX_FRAME + 1), 0), First::Close("message too large")));
        let many: Vec<String> = (0..MAX_HELLO_PENDING + 5).map(|i| i.to_string()).collect();
        let hello = serde_json::json!({"type": "hello", "after": 0, "pending": many}).to_string();
        assert!(matches!(first(&hello, 0), First::Hello(h) if h.pending.len() == MAX_HELLO_PENDING));
        assert!(matches!(next(r#"{"type":"hello","after":0}"#), Next::Close("expected an op")));
        assert!(matches!(next(r#"{"type":"history","entries":[]}"#), Next::History(e) if e.is_empty()));
    }
}
