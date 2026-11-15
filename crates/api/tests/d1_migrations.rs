//! The Worker's accounts database is made by wrangler D1 migrations (`crates/cloudflare/migrations`), the
//! self-hosted server's by `api::accounts::schema_statements`: applied to empty databases, both must give the same
//! tables and indexes, so the two can't drift.

use rusqlite::Connection;

fn schema(db: &Connection) -> Vec<(String, String, String)> {
    let mut s =
        db.prepare("SELECT type, name, sql FROM sqlite_master WHERE name NOT LIKE 'sqlite_%' ORDER BY name").unwrap();
    // Whitespace aside, the stored `CREATE` text is the statement as written.
    let squash = |sql: String| sql.split_whitespace().collect::<Vec<_>>().join(" ");
    s.query_map([], |r| Ok((r.get(0)?, r.get(1)?, squash(r.get(2)?)))).unwrap().map(Result::unwrap).collect()
}

#[test]
fn the_d1_migrations_give_the_accounts_schema() {
    let ours = Connection::open_in_memory().unwrap();
    for s in api::accounts::schema_statements() {
        ours.execute_batch(s).unwrap();
    }
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../cloudflare/migrations");
    let mut files: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()).collect();
    files.sort();
    assert!(!files.is_empty());
    let d1 = Connection::open_in_memory().unwrap();
    for f in files {
        d1.execute_batch(&std::fs::read_to_string(&f).unwrap()).unwrap_or_else(|e| panic!("{}: {e}", f.display()));
    }
    assert_eq!(schema(&d1), schema(&ours));
}
