//! Accounts: owners, sessions and external identities (`accounts.sqlite` self-hosted, D1 on Cloudflare), and who a
//! sign-in makes you.
//!
//! Everyone starts as an anonymous owner (`POST /api/session`). Signing in either makes the current anonymous owner
//! an account (a new identity) or, if the identity already has an account, **merges** the anonymous owner's live
//! data into it (`space::merge`; the anonymous data stays where it was) and switches the session to that account.
//! Signing in while signed in to another account just switches accounts. Every sign-in issues a new session token
//! (no session fixation).

/// An external sign-in identity.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Identity {
    pub provider: String,
    /// The provider's stable user id (never the email, which can change).
    pub subject: String,
    pub email: Option<String>,
    pub name: Option<String>,
}

/// Idempotent; statements separated by `;` (no PRAGMAs, so D1 accepts it too).
pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS owners (id TEXT PRIMARY KEY, created_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS sessions (
  token_hash TEXT PRIMARY KEY,
  owner_id TEXT NOT NULL REFERENCES owners(id),
  created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS sessions_by_owner ON sessions (owner_id);
CREATE INDEX IF NOT EXISTS sessions_by_time ON sessions (created_at);
CREATE TABLE IF NOT EXISTS identities (
  provider TEXT NOT NULL,
  subject TEXT NOT NULL,
  owner_id TEXT NOT NULL REFERENCES owners(id),
  email TEXT,
  name TEXT,
  created_at INTEGER NOT NULL,
  PRIMARY KEY (provider, subject)
);
CREATE INDEX IF NOT EXISTS identities_by_owner ON identities (owner_id);
";

/// Every statement of the accounts schema (this module's and [`crate::groups::SCHEMA`]), in order.
#[must_use]
pub fn schema_statements() -> Vec<&'static str> {
    [SCHEMA, crate::groups::SCHEMA].iter().flat_map(|s| s.split(';')).filter(|s| !s.trim().is_empty()).collect()
}

// Positional parameters, in the order given.
/// `(id, created_at)`
pub const CREATE_OWNER: &str = "INSERT INTO owners (id, created_at) VALUES (?, ?)";
/// `(token_hash, owner_id, created_at)`
pub const CREATE_SESSION: &str = "INSERT INTO sessions (token_hash, owner_id, created_at) VALUES (?, ?, ?)";
/// A session ends this long after it was last renewed (a session's `created_at` is when it was created or last
/// renewed). Browsers keep a cookie at most 400 days anyway.
pub const SESSION_MAX_AGE_MS: i64 = 400 * 24 * 60 * 60 * 1000;
/// A session in use is renewed (by `POST /api/session`, which every app start sends) once it is this old.
pub const SESSION_RENEW_MS: i64 = 30 * 24 * 60 * 60 * 1000;
/// Expired sessions deleted at most per new session (a little each time, never a long job).
pub const SESSION_PRUNE_BATCH: u32 = 100;

/// `(token_hash, now - SESSION_MAX_AGE_MS)` -> `owner_id`: a session that hasn't expired.
pub const SESSION_OWNER: &str = "SELECT owner_id FROM sessions WHERE token_hash = ? AND created_at > ?";
/// `(now, token_hash, now - SESSION_RENEW_MS)`: renew a session in use (a write only once a month per session).
pub const RENEW_SESSION: &str = "UPDATE sessions SET created_at = ? WHERE token_hash = ? AND created_at < ?";
/// `(now - SESSION_MAX_AGE_MS, SESSION_PRUNE_BATCH)`: delete some expired sessions.
pub const PRUNE_SESSIONS: &str =
    "DELETE FROM sessions WHERE token_hash IN (SELECT token_hash FROM sessions WHERE created_at <= ? LIMIT ?)";
/// `(token_hash)`
pub const DELETE_SESSION: &str = "DELETE FROM sessions WHERE token_hash = ?";
/// `(owner_id)`: every session of an owner (sign out everywhere).
pub const DELETE_OWNER_SESSIONS: &str = "DELETE FROM sessions WHERE owner_id = ?";
/// `(provider, subject)` -> `owner_id`
pub const IDENTITY_OWNER: &str = "SELECT owner_id FROM identities WHERE provider = ? AND subject = ?";
/// `(provider, subject, owner_id, email, name, created_at)`
pub const ADD_IDENTITY: &str =
    "INSERT INTO identities (provider, subject, owner_id, email, name, created_at) VALUES (?, ?, ?, ?, ?, ?)";
/// `(owner_id)` -> `provider, subject, email, name`: the identity an owner signs in with (the first one).
pub const OWNER_IDENTITY: &str = "SELECT provider, subject, email, name FROM identities WHERE owner_id = ?
 ORDER BY created_at, provider LIMIT 1";

/// Who signing in makes the session's owner.
#[derive(Debug, PartialEq, Eq)]
pub enum SignIn {
    /// The identity's existing account; first merge this anonymous owner's data into it, if `Some`.
    Existing { owner: String, merge_from: Option<String> },
    /// Attach the identity to the current anonymous owner, which becomes the account.
    Link(String),
    /// A new owner with this identity (signed in elsewhere, or no session).
    New,
}

/// `current`: the session's owner, if any; `anonymous`: it has no identity; `existing`: the identity's owner.
#[must_use]
pub fn sign_in(current: Option<&str>, anonymous: bool, existing: Option<&str>) -> SignIn {
    match (current, existing) {
        (_, Some(x)) => SignIn::Existing {
            owner: x.to_string(),
            merge_from: current.filter(|a| anonymous && *a != x).map(str::to_string),
        },
        (Some(a), None) if anonymous => SignIn::Link(a.to_string()),
        (_, None) => SignIn::New,
    }
}

// ---- the flows both servers run, over the accounts database (`AccountsDb`) ----

use crate::groups::AccountsDb;
use crate::session::{random_hex, token_hash};
use space::{Error, Value};

fn text_at(rows: &[Vec<Value>]) -> Option<String> {
    match rows.first().and_then(|r| r.first()) {
        Some(Value::Text(s)) => Some(s.clone()),
        _ => None,
    }
}

/// The owner of the session whose cookie holds `token`, if it hasn't expired.
///
/// # Errors
/// On storage failure.
pub async fn session_owner(db: &impl AccountsDb, token: Option<&str>, now: i64) -> Result<Option<String>, Error> {
    let Some(token) = token else { return Ok(None) };
    let expired = now.saturating_sub(SESSION_MAX_AGE_MS);
    Ok(text_at(&db.query(SESSION_OWNER, vec![token_hash(token).into(), expired.into()]).await?))
}

/// The identity `owner` signs in with, or `None` for an anonymous owner.
///
/// # Errors
/// On storage failure.
pub async fn owner_identity(db: &impl AccountsDb, owner: &str) -> Result<Option<Identity>, Error> {
    let rows = db.query(OWNER_IDENTITY, vec![owner.into()]).await?;
    let Some(r) = rows.first() else { return Ok(None) };
    let opt = |v: &Value| match v {
        Value::Text(s) => Some(s.clone()),
        _ => None,
    };
    let (Some(provider), Some(subject)) = (opt(&r[0]), opt(&r[1])) else {
        return Err(Error::Storage("an identity without provider or subject".into()));
    };
    Ok(Some(Identity { provider, subject, email: opt(&r[2]), name: opt(&r[3]) }))
}

/// A session: its owner, their account (`None` while anonymous), and the token for the cookie.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub owner: String,
    pub account: Option<Identity>,
    pub token: String,
}

/// `POST /api/session`: the session whose cookie holds `token`, renewed if due (send its cookie again, so only
/// sessions nobody uses expire), or else a new anonymous owner with a new session.
///
/// # Errors
/// On storage failure.
pub async fn open_session(db: &impl AccountsDb, token: Option<&str>, now: i64) -> Result<Session, Error> {
    if let (Some(owner), Some(token)) = (session_owner(db, token, now).await?, token) {
        let due = now.saturating_sub(SESSION_RENEW_MS);
        db.exec(RENEW_SESSION, vec![now.into(), token_hash(token).into(), due.into()]).await?;
        let account = owner_identity(db, &owner).await?;
        return Ok(Session { owner, account, token: token.to_string() });
    }
    let owner = random_hex(16)?;
    db.exec(CREATE_OWNER, vec![owner.as_str().into(), now.into()]).await?;
    let token = new_session(db, &owner, now).await?;
    Ok(Session { owner, account: None, token })
}

/// A new session for `owner` (deleting a few expired ones first); returns its token.
async fn new_session(db: &impl AccountsDb, owner: &str, now: i64) -> Result<String, Error> {
    let expired = now.saturating_sub(SESSION_MAX_AGE_MS);
    db.exec(PRUNE_SESSIONS, vec![expired.into(), i64::from(SESSION_PRUNE_BATCH).into()]).await?;
    let token = random_hex(32)?;
    db.exec(CREATE_SESSION, vec![token_hash(&token).into(), owner.into(), now.into()]).await?;
    Ok(token)
}

/// `POST /api/logout`: end the session whose cookie holds `token`.
///
/// # Errors
/// On storage failure.
pub async fn logout(db: &impl AccountsDb, token: Option<&str>) -> Result<(), Error> {
    match token {
        Some(t) => db.exec(DELETE_SESSION, vec![token_hash(t).into()]).await,
        None => Ok(()),
    }
}

/// What signing in needs from the spaces (Durable Objects, or the self-hosted store and hub).
#[allow(async_fn_in_trait)] // implemented per server; the server checks `Send` on its concrete type
pub trait Spaces {
    /// Copy anonymous owner `from`'s live data (their personal space) into account `into`'s personal space
    /// (`space::export` + `space::merge`, sending the new changes to `into`'s sockets). Returns how many changes.
    ///
    /// # Errors
    /// On storage failure.
    async fn merge(&self, from: &str, into: &str, now: i64) -> Result<usize, Error>;
    /// Make `to` the author of `from`'s comments in group `space` (`space::reassign_author`, sent to its sockets),
    /// then close `from`'s sockets there.
    ///
    /// # Errors
    /// On storage failure.
    async fn reassign(&self, space: &str, from: &str, to: &str, now: i64) -> Result<(), Error>;
    /// Close `owner`'s sockets in `space`.
    ///
    /// # Errors
    /// If the space can't be reached.
    async fn kick(&self, space: &str, owner: &str) -> Result<(), Error>;
}

/// `POST /api/logout?everywhere=1`: end every session of the owner whose cookie holds `token` (a lost device, a
/// shared computer), and close their open sockets (their personal space's and every group's), which then can't
/// reconnect. Returns the owner, if the session was valid.
///
/// # Errors
/// On storage failure.
pub async fn logout_everywhere(
    db: &impl AccountsDb,
    spaces: &impl Spaces,
    token: Option<&str>,
    now: i64,
) -> Result<Option<String>, Error> {
    let Some(owner) = session_owner(db, token, now).await? else { return Ok(None) };
    db.exec(DELETE_OWNER_SESSIONS, vec![owner.as_str().into()]).await?;
    spaces.kick(&owner, &owner).await?;
    for space in crate::groups::spaces_of(db, &owner).await? {
        spaces.kick(&space, &owner).await?;
    }
    Ok(Some(owner))
}

/// Sign in with `identity` from the session whose cookie holds `token` (`sign_in` decides the account; an anonymous
/// owner merged into an existing account brings its personal data, its groups and its comments in them), and open
/// a new session for the account (the old one is deleted: no session fixation). Returns the new token.
///
/// # Errors
/// On storage failure.
pub async fn sign_in_with(
    db: &impl AccountsDb,
    spaces: &impl Spaces,
    token: Option<&str>,
    identity: &Identity,
    now: i64,
) -> Result<String, Error> {
    let current = session_owner(db, token, now).await?;
    let anonymous = match &current {
        Some(c) => owner_identity(db, c).await?.is_none(),
        None => false,
    };
    // Two first sign-ins of one identity at once (two tabs) both see no account; the second's insert breaks the
    // identity's key, and deciding again finds the first's account.
    let mut tries = 0;
    let owner = loop {
        tries += 1;
        let existing = text_at(
            &db.query(IDENTITY_OWNER, vec![identity.provider.as_str().into(), identity.subject.as_str().into()])
                .await?,
        );
        let decided = match sign_in(current.as_deref(), anonymous, existing.as_deref()) {
            SignIn::Existing { owner, merge_from } => {
                if let Some(from) = merge_from {
                    spaces.merge(&from, &owner, now).await?;
                    carry_groups(db, spaces, &from, &owner, now).await?;
                }
                Ok(owner)
            }
            SignIn::Link(owner) => add_identity(db, identity, &owner, now).await.map(|()| owner),
            SignIn::New => {
                let owner = random_hex(16)?;
                db.exec(CREATE_OWNER, vec![owner.as_str().into(), now.into()]).await?;
                add_identity(db, identity, &owner, now).await.map(|()| owner)
            }
        };
        match decided {
            Err(Error::Constraint(_)) if tries < 2 => {}
            other => break other?,
        }
    };
    logout(db, token).await?;
    new_session(db, &owner, now).await
}

async fn add_identity(db: &impl AccountsDb, id: &Identity, owner: &str, now: i64) -> Result<(), Error> {
    let opt = |s: &Option<String>| Value::from(s.as_deref());
    let params = vec![
        id.provider.as_str().into(),
        id.subject.as_str().into(),
        owner.into(),
        opt(&id.email),
        opt(&id.name),
        now.into(),
    ];
    db.exec(ADD_IDENTITY, params).await
}

/// The anonymous owner `from`, merged into account `to`, may have joined (or created) groups: its comments there
/// become `to`'s (so they stay editable), its sockets there are closed, then its memberships move to `to`.
async fn carry_groups(db: &impl AccountsDb, spaces: &impl Spaces, from: &str, to: &str, now: i64) -> Result<(), Error> {
    for space in crate::groups::spaces_of(db, from).await? {
        spaces.reassign(&space, from, to, now).await?;
    }
    crate::groups::move_memberships(db, from, to, now).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sign_in_rules() {
        let merge = SignIn::Existing { owner: "x".into(), merge_from: Some("a".into()) };
        assert_eq!(sign_in(Some("a"), true, Some("x")), merge);
        assert_eq!(sign_in(Some("x"), false, Some("x")), SignIn::Existing { owner: "x".into(), merge_from: None });
        assert_eq!(sign_in(Some("y"), false, Some("x")), SignIn::Existing { owner: "x".into(), merge_from: None });
        assert_eq!(sign_in(None, false, Some("x")), SignIn::Existing { owner: "x".into(), merge_from: None });
        assert_eq!(sign_in(Some("a"), true, None), SignIn::Link("a".into()));
        assert_eq!(sign_in(Some("y"), false, None), SignIn::New);
        assert_eq!(sign_in(None, false, None), SignIn::New);
    }
}
