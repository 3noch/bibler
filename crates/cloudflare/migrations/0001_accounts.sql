-- The accounts database (D1): api::accounts::SCHEMA and api::groups::SCHEMA as of 2026-11-15. Applied by
-- `wrangler d1 migrations apply` before each deploy (ci.sh, the Makefile) and by test/run.sh. Append new files for
-- schema changes; api's tests check that these files, applied in order, give exactly api's schema.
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

CREATE TABLE IF NOT EXISTS groups (
  id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  created_by TEXT NOT NULL,
  created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS memberships (
  space_id TEXT NOT NULL,
  owner_id TEXT NOT NULL REFERENCES owners(id),
  role TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  PRIMARY KEY (space_id, owner_id)
);

CREATE INDEX IF NOT EXISTS memberships_by_owner ON memberships (owner_id);

CREATE TABLE IF NOT EXISTS invites (
  token TEXT PRIMARY KEY,
  space_id TEXT NOT NULL,
  role TEXT NOT NULL,
  created_by TEXT NOT NULL,
  created_at INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS invites_by_space ON invites (space_id, role);
