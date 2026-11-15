//! Sessions and signing in (`api::accounts`), against an in-memory accounts database and fake spaces.

use api::accounts::{
    logout, logout_everywhere, open_session, session_owner, sign_in_with, Spaces, SESSION_MAX_AGE_MS, SESSION_RENEW_MS,
};
use api::groups::AccountsDb;
use api::Identity;
use rusqlite::Connection;
use space::{Db, Value};
use std::cell::{Cell, RefCell};
use std::future::Future;
use std::task::{Context, Poll, Waker};

/// The accounts database; `race` attaches the identity to another owner just before the next `ADD_IDENTITY`, as a
/// second tab's sign-in would.
struct Mem {
    db: Connection,
    race: Cell<bool>,
}

#[allow(clippy::unused_async_trait_impl)] // a synchronous database
impl AccountsDb for Mem {
    async fn exec(&self, sql: &str, params: Vec<Value>) -> Result<(), space::Error> {
        if sql == api::accounts::ADD_IDENTITY && self.race.replace(false) {
            self.db.exec(api::accounts::CREATE_OWNER, &["other".into(), 0i64.into()])?;
            let mut p = params.clone();
            p[2] = "other".into();
            self.db.exec(sql, &p)?;
        }
        self.db.exec(sql, &params)
    }
    async fn query(&self, sql: &str, params: Vec<Value>) -> Result<Vec<Vec<Value>>, space::Error> {
        self.db.query(sql, &params)
    }
}

#[derive(Default)]
struct FakeSpaces {
    calls: RefCell<Vec<String>>,
}

#[allow(clippy::unused_async_trait_impl)]
impl Spaces for FakeSpaces {
    async fn merge(&self, from: &str, into: &str, _now: i64) -> Result<usize, space::Error> {
        self.calls.borrow_mut().push(format!("merge {from} {into}"));
        Ok(0)
    }
    async fn reassign(&self, space: &str, from: &str, to: &str, _now: i64) -> Result<(), space::Error> {
        self.calls.borrow_mut().push(format!("reassign {space} {from} {to}"));
        Ok(())
    }
    async fn kick(&self, space: &str, owner: &str) -> Result<(), space::Error> {
        self.calls.borrow_mut().push(format!("kick {space} {owner}"));
        Ok(())
    }
}

fn run<T>(f: impl Future<Output = T>) -> T {
    let mut f = std::pin::pin!(f);
    match f.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(v) => v,
        Poll::Pending => panic!("pending"),
    }
}

fn mem() -> Mem {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch("PRAGMA foreign_keys = ON").unwrap();
    for s in api::accounts::schema_statements() {
        db.execute_batch(s).unwrap();
    }
    Mem { db, race: Cell::new(false) }
}

fn google(subject: &str) -> Identity {
    Identity { provider: "google".into(), subject: subject.into(), email: None, name: Some("Ann".into()) }
}

#[test]
fn a_session_is_created_renewed_and_ends() {
    let db = mem();
    let s = run(open_session(&db, None, 1)).unwrap();
    assert_eq!(s.account, None);
    let again = run(open_session(&db, Some(&s.token), 2)).unwrap();
    assert_eq!((again.owner.as_str(), again.token.as_str()), (s.owner.as_str(), s.token.as_str()));
    // Unused for longer than the max age: gone, and a new anonymous owner instead.
    let late = SESSION_MAX_AGE_MS + 10;
    assert_eq!(run(session_owner(&db, Some(&s.token), late)).unwrap(), None);
    // Used within it: renewed (once it's due), so it outlives the first expiry.
    let s2 = run(open_session(&db, None, 0)).unwrap();
    run(open_session(&db, Some(&s2.token), SESSION_RENEW_MS + 1)).unwrap();
    assert_eq!(run(session_owner(&db, Some(&s2.token), late)).unwrap(), Some(s2.owner.clone()));
    run(logout(&db, Some(&s2.token))).unwrap();
    assert_eq!(run(session_owner(&db, Some(&s2.token), 1)).unwrap(), None);
}

#[test]
fn signing_in_links_switches_and_merges() {
    let db = mem();
    let spaces = FakeSpaces::default();
    let anon = run(open_session(&db, None, 1)).unwrap();
    // A new identity: the anonymous owner becomes the account; the old token no longer works.
    let t1 = run(sign_in_with(&db, &spaces, Some(&anon.token), &google("g1"), 2)).unwrap();
    assert_eq!(run(session_owner(&db, Some(&t1), 3)).unwrap(), Some(anon.owner.clone()));
    assert_eq!(run(session_owner(&db, Some(&anon.token), 3)).unwrap(), None, "a new token each sign-in");
    // Another anonymous owner signing in to that account: merged into it, groups carried.
    let other = run(open_session(&db, None, 4)).unwrap();
    db.db
        .execute_batch(&format!(
            "INSERT INTO groups (id, name, created_by, created_at) VALUES ('grp', 'G', '{0}', 0);
             INSERT INTO memberships (space_id, owner_id, role, created_at) VALUES ('grp', '{0}', 'admin', 0);",
            other.owner
        ))
        .unwrap();
    let t2 = run(sign_in_with(&db, &spaces, Some(&other.token), &google("g1"), 5)).unwrap();
    assert_eq!(run(session_owner(&db, Some(&t2), 6)).unwrap(), Some(anon.owner.clone()));
    assert_eq!(
        *spaces.calls.borrow(),
        [format!("merge {} {}", other.owner, anon.owner), format!("reassign grp {} {}", other.owner, anon.owner)]
    );
    let role = run(api::groups::role_of(&db, "grp", &anon.owner)).unwrap();
    assert_eq!(role, Some(api::groups::Role::Admin), "the membership moved");
    // Signed in, a different new identity: a new account.
    let t3 = run(sign_in_with(&db, &spaces, Some(&t2), &google("g2"), 7)).unwrap();
    let o3 = run(session_owner(&db, Some(&t3), 8)).unwrap().unwrap();
    assert_ne!(o3, anon.owner);
}

#[test]
fn a_racing_first_sign_in_finds_the_account_the_other_made() {
    let db = mem();
    let spaces = FakeSpaces::default();
    db.race.set(true);
    let t = run(sign_in_with(&db, &spaces, None, &google("g1"), 1)).unwrap();
    assert_eq!(run(session_owner(&db, Some(&t), 2)).unwrap().as_deref(), Some("other"));
}

#[test]
fn signing_out_everywhere_ends_every_session_and_closes_the_sockets() {
    let db = mem();
    let spaces = FakeSpaces::default();
    let t1 = run(sign_in_with(&db, &spaces, None, &google("g1"), 1)).unwrap();
    let t2 = run(sign_in_with(&db, &spaces, None, &google("g1"), 2)).unwrap(); // another device
    let owner = run(session_owner(&db, Some(&t1), 3)).unwrap().unwrap();
    db.db
        .execute_batch(&format!(
            "INSERT INTO groups (id, name, created_by, created_at) VALUES ('grp', 'G', '{owner}', 0);
             INSERT INTO memberships (space_id, owner_id, role, created_at) VALUES ('grp', '{owner}', 'admin', 0);"
        ))
        .unwrap();
    let other = run(open_session(&db, None, 3)).unwrap(); // someone else's session stays
    assert_eq!(run(logout_everywhere(&db, &spaces, Some(&t2), 4)).unwrap().as_deref(), Some(owner.as_str()));
    for t in [&t1, &t2] {
        assert_eq!(run(session_owner(&db, Some(t), 5)).unwrap(), None);
    }
    assert_eq!(run(session_owner(&db, Some(&other.token), 5)).unwrap(), Some(other.owner));
    assert_eq!(*spaces.calls.borrow(), [format!("kick {owner} {owner}"), format!("kick grp {owner}")]);
    assert_eq!(run(logout_everywhere(&db, &spaces, Some(&t1), 6)).unwrap(), None, "already gone");
}
