//! Fan-out to open sockets (`tokio::sync::broadcast`): a space's committed changes go to every socket in it
//! (published on the store's writer thread, in seq order); a member's kicks (their role changed or they left: their
//! sockets close) and reading history go only to that member's sockets there, so one member's scrolling wakes no one
//! else. A channel exists only while some socket is subscribed to it.

use ops::Change;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;

const CAPACITY: usize = 256;

#[derive(Debug, Clone)]
pub enum Event {
    Change(Arc<Change>),
    /// Close this member's sockets.
    Kick,
    /// This member's reading history changed (`space::put_history`): their sockets pass it on.
    History(Arc<Vec<space::HistoryEntry>>),
}

#[derive(Default)]
pub struct Hub {
    /// By space id (changes) or by [`member_key`] (kicks, history).
    channels: Mutex<HashMap<String, broadcast::Sender<Event>>>,
}

fn member_key(space: &str, owner: &str) -> String {
    format!("{space}\0{owner}") // ids never hold a NUL
}

/// A socket's subscription: its space's channel and its member's. Channels are freed when their last subscription
/// drops.
pub struct Subscription<'a> {
    space: Option<broadcast::Receiver<Event>>,
    member: Option<broadcast::Receiver<Event>>,
    hub: &'a Hub,
    keys: [String; 2],
}

impl Subscription<'_> {
    /// The next event from either channel, as `broadcast::Receiver::recv`.
    ///
    /// # Errors
    /// `Lagged` if this socket fell behind a channel; `Closed` never in practice (the hub keeps the senders).
    pub async fn recv(&mut self) -> Result<Event, broadcast::error::RecvError> {
        match (&mut self.space, &mut self.member) {
            (Some(space), Some(member)) => tokio::select! {
                e = space.recv() => e,
                e = member.recv() => e,
            },
            _ => Err(broadcast::error::RecvError::Closed),
        }
    }
}

impl Drop for Subscription<'_> {
    fn drop(&mut self) {
        drop(self.space.take());
        drop(self.member.take());
        // Under the lock, so a subscribe in between keeps the channel (it counts as a receiver).
        let mut channels = self.hub.lock();
        for key in &self.keys {
            if channels.get(key).is_some_and(|tx| tx.receiver_count() == 0) {
                channels.remove(key);
            }
        }
    }
}

impl Hub {
    /// Subscribe a socket of `owner` in `space`.
    pub fn subscribe(&self, space: &str, owner: &str) -> Subscription<'_> {
        let keys = [space.to_string(), member_key(space, owner)];
        let mut channels = self.lock();
        let mut rx =
            |k: &String| channels.entry(k.clone()).or_insert_with(|| broadcast::channel(CAPACITY).0).subscribe();
        let (space, member) = (rx(&keys[0]), rx(&keys[1]));
        drop(channels);
        Subscription { space: Some(space), member: Some(member), hub: self, keys }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, broadcast::Sender<Event>>> {
        self.channels.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn publish(&self, space: &str, change: &Change) {
        self.send(space, Event::Change(Arc::new(change.clone())));
    }

    pub fn kick(&self, space: &str, owner: &str) {
        self.send(&member_key(space, owner), Event::Kick);
    }

    pub fn history(&self, space: &str, owner: &str, entries: Vec<space::HistoryEntry>) {
        self.send(&member_key(space, owner), Event::History(Arc::new(entries)));
    }

    fn send(&self, key: &str, event: Event) {
        let mut channels = self.lock();
        if let Some(tx) = channels.get(key) {
            if tx.send(event).is_err() {
                channels.remove(key); // nobody listening any more
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Event, Hub};

    #[tokio::test]
    async fn channels_exist_only_while_subscribed() {
        let hub = Hub::default();
        let channels = || hub.lock().len();
        let a = hub.subscribe("s", "x");
        let mut b = hub.subscribe("s", "x");
        let other = hub.subscribe("t", "x");
        assert_eq!(channels(), 4, "s, s/x, t, t/x");
        drop(a);
        assert_eq!(channels(), 4, "b still listens");
        hub.kick("s", "x");
        assert!(matches!(b.recv().await, Ok(Event::Kick)));
        drop(b);
        assert_eq!(channels(), 2, "s and s/x are freed");
        drop(other);
        assert_eq!(channels(), 0);
        let mut again = hub.subscribe("s", "y");
        hub.kick("s", "y");
        assert!(matches!(again.recv().await, Ok(Event::Kick)), "a fresh channel works");
    }

    #[tokio::test]
    async fn a_members_events_reach_only_their_sockets() {
        let hub = Hub::default();
        let mut mine = hub.subscribe("s", "x");
        let mut theirs = hub.subscribe("s", "y");
        hub.history("s", "x", vec![]);
        hub.kick("s", "x");
        assert!(matches!(mine.recv().await, Ok(Event::History(_))));
        assert!(matches!(mine.recv().await, Ok(Event::Kick)));
        let change = ops::Change { seq: 1, op_id: "o".into(), kind: "paint".into(), rows: vec![] };
        hub.publish("s", &change);
        assert!(matches!(theirs.recv().await, Ok(Event::Change(c)) if c.seq == 1), "y saw only the change");
        assert!(matches!(mine.recv().await, Ok(Event::Change(_))));
    }
}
