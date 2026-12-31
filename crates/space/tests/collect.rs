//! Collection: once the last change that wrote a deleted row is pruned, nothing can revert it, so `prune` deletes
//! it unless something still refers to it (a comment on a tagging, a tagging merged into it, a tagging of a tag).
//! `upkeep` also forgets pruned changes' op ids after `OP_ID_KEEP_MS`.
use ops::{Op, Row};
use rusqlite::Connection;
use serde_json::json;
use space::{apply, init, prune, pruned_through, reset, upkeep, OP_ID_KEEP_MS, SCHEMA, SCHEMA_VERSION};

fn open() -> Connection {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch("PRAGMA foreign_keys = ON").unwrap();
    init(&db).unwrap();
    db
}

fn op(v: serde_json::Value) -> Op {
    serde_json::from_value(v).unwrap()
}

const W: u32 = 2 << 24 | 1 << 16 | 1 << 8; // Genesis 1:1, word 0 (space doesn't check ordinals)

/// Apply ops in order, op `i` (from 1) at time `i`.
fn run(db: &Connection, ops: &[serde_json::Value]) {
    for (i, v) in ops.iter().enumerate() {
        apply(db, "me", &op(v.clone()), i64::try_from(i).unwrap() + 1).unwrap();
    }
}

fn ids(db: &Connection, table: &str) -> Vec<String> {
    let mut s = db.prepare(&format!("SELECT id FROM {table} ORDER BY id")).unwrap();
    s.query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect()
}

fn tag(id: &str, n: u32) -> serde_json::Value {
    json!({"op_id": format!("t-{id}"), "kind": "tag_create", "id": id, "name": id, "color": "#123456", "now": n})
}

fn paint(op_id: &str, id: &str, start: u32, end: u32) -> serde_json::Value {
    json!({"op_id": op_id, "kind": "paint", "tag": "T", "text_id": "kjv", "start": W + start, "end": W + end,
           "new_id": id, "now": 1})
}

fn erase(op_id: &str, start: u32, end: u32) -> serde_json::Value {
    json!({"op_id": op_id, "kind": "erase", "tag": "T", "text_id": "kjv", "start": W + start, "end": W + end,
           "split_id": null, "now": 1})
}

#[test]
fn an_erased_tagging_goes_once_its_change_is_pruned_and_not_before() {
    let db = open();
    run(&db, &[tag("T", 1), paint("p1", "g1", 0, 2), paint("p2", "g2", 5, 6), erase("e1", 0, 2)]);
    prune(&db, 4, 64).unwrap(); // seqs 1-3: the erase (seq 4, time 4) isn't pruned
    assert_eq!(ids(&db, "taggings"), ["g1", "g2"], "the erase can still be undone");
    prune(&db, 5, 64).unwrap();
    assert_eq!(ids(&db, "taggings"), ["g2"]);
    let r = reset(&db, "me", &[]).unwrap();
    assert!(!r.rows.iter().any(|r| matches!(r, Row::Tagging(t) if t.id == "g1")), "a reset no longer sends it");
}

#[test]
fn a_tombstone_written_again_recently_stays() {
    // Erased long ago, restored by an undo, erased again by a redo: the redo is recent, and undoing it again needs the
    // row, although its deleted_at is the first erase's.
    let db = open();
    run(&db, &[tag("T", 1), paint("p1", "g1", 0, 2), erase("e1", 0, 2)]);
    let revert = |op_id: &str, target: &str| json!({"op_id": op_id, "kind": "revert", "target": target, "now": 1});
    apply(&db, "me", &op(revert("u1", "e1")), 100).unwrap();
    apply(&db, "me", &op(revert("r1", "u1")), 101).unwrap();
    prune(&db, 50, 64).unwrap(); // seqs 1-3
    assert_eq!(pruned_through(&db).unwrap(), 3);
    assert_eq!(ids(&db, "taggings"), ["g1"]);
    prune(&db, 102, 64).unwrap();
    assert_eq!(ids(&db, "taggings"), Vec::<String>::new());
}

#[test]
fn merged_tombstones_stay_while_a_comment_is_reached_through_them() {
    let db = open();
    run(
        &db,
        &[
            tag("T", 1),
            paint("p1", "g1", 0, 2),
            paint("p2", "g2", 4, 6),
            json!({"op_id": "c", "kind": "comment_create", "id": "c1", "tagging": "g2", "body": "hi", "now": 1}),
            paint("p3", "g3", 8, 10),
            paint("p4", "g4", 1, 9), // merges g2 and g3 into g1 (the oldest)
        ],
    );
    prune(&db, 100, 64).unwrap();
    assert_eq!(ids(&db, "taggings"), ["g1", "g2"], "g3 had nothing on it; g2 has the comment");
    // Deleting the comment frees g2.
    apply(&db, "me", &op(json!({"op_id": "d", "kind": "comment_delete", "id": "c1", "now": 1})), 200).unwrap();
    prune(&db, 300, 64).unwrap();
    assert_eq!(ids(&db, "comments"), Vec::<String>::new());
    assert_eq!(ids(&db, "taggings"), ["g1"]);
}

#[test]
fn a_tagging_merged_into_another_keeps_it() {
    // g2 (with a comment) merged into g1, then g1 erased: g1 stays while g2 points into it; once the comment goes,
    // collecting g2 frees g1 too, though g1's own change was pruned earlier.
    let db = open();
    run(
        &db,
        &[
            tag("T", 1),
            paint("p1", "g1", 0, 2),
            paint("p2", "g2", 4, 6),
            json!({"op_id": "c", "kind": "comment_create", "id": "c1", "tagging": "g2", "body": "hi", "now": 1}),
            paint("p3", "g3", 1, 5),
            erase("e1", 0, 7),
        ],
    );
    prune(&db, 100, 64).unwrap();
    assert_eq!(ids(&db, "taggings"), ["g1", "g2"]);
    apply(&db, "me", &op(json!({"op_id": "d", "kind": "comment_delete", "id": "c1", "now": 1})), 200).unwrap();
    prune(&db, 300, 64).unwrap();
    assert_eq!(ids(&db, "taggings"), Vec::<String>::new());
}

#[test]
fn a_deleted_tag_goes_with_its_taggings() {
    let db = open();
    run(
        &db,
        &[
            tag("T", 1),
            tag("U", 1),
            paint("p1", "g1", 0, 2),
            json!({"op_id": "d", "kind": "tag_delete", "id": "T", "now": 1}),
        ],
    );
    prune(&db, 100, 64).unwrap();
    assert_eq!(ids(&db, "tags"), ["U"]);
    assert_eq!(ids(&db, "taggings"), Vec::<String>::new());
}

#[test]
fn a_hidden_comment_keeps_its_erased_tagging() {
    // A live comment on an erased tagging is hidden, not deleted: both stay.
    let db = open();
    run(
        &db,
        &[
            tag("T", 1),
            paint("p1", "g1", 0, 2),
            json!({"op_id": "c", "kind": "comment_create", "id": "c1", "tagging": "g1", "body": "hi", "now": 1}),
            erase("e1", 0, 2),
        ],
    );
    prune(&db, 100, 64).unwrap();
    assert_eq!(ids(&db, "taggings"), ["g1"]);
    assert_eq!(ids(&db, "comments"), ["c1"]);
}

#[test]
fn upkeep_forgets_op_ids_after_a_year_but_keeps_the_last_change() {
    let db = open();
    let year = OP_ID_KEEP_MS;
    apply(&db, "me", &op(tag("A", 1)), 1).unwrap();
    apply(&db, "me", &op(tag("B", 1)), 2).unwrap();
    upkeep(&db, year, 10).unwrap(); // both pruned, neither a year old
    assert_eq!(pruned_through(&db).unwrap(), 2);
    let seqs = |db: &Connection| -> Vec<i64> {
        let mut s = db.prepare("SELECT seq FROM changes ORDER BY seq").unwrap();
        s.query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect()
    };
    assert_eq!(seqs(&db), [1, 2]);
    upkeep(&db, year + 100, 10).unwrap();
    assert_eq!(seqs(&db), [2], "the last change keeps the space's seq");
    let next = apply(&db, "me", &op(tag("C", 1)), year + 200).unwrap();
    assert_eq!(next.change.seq, 3);
    // A long-forgotten op re-sent is applied again (here it fails: the tag exists).
    assert!(apply(&db, "me", &op(tag("A", 1)), year + 300).is_err());
}

#[test]
fn a_version_2_space_is_migrated_and_collected() {
    // Built as version 2 was: the v1 schema plus comment authors.
    let db = Connection::open_in_memory().unwrap();
    for s in SCHEMA {
        db.execute_batch(s).unwrap();
    }
    db.execute_batch(
        "ALTER TABLE comments ADD COLUMN author_id TEXT; UPDATE meta SET value = '2' WHERE key = 'schema';
         INSERT INTO members VALUES ('me', 0);
         INSERT INTO tags (id, owner_id, name, color, created_at, updated_at) VALUES ('T', 'me', 'T', '#000', 0, 0);
         INSERT INTO taggings VALUES ('old', 'me', 'T', 'kjv', 1, 2, 0, 5, NULL);
         INSERT INTO taggings VALUES ('new', 'me', 'T', 'kjv', 3, 4, 0, 6, NULL);
         INSERT INTO changes VALUES (1, 'me', 'a', 'erase', '', 5);
         INSERT INTO meta VALUES ('pruned_through', '1');",
    )
    .unwrap();
    // Change 2 (not pruned) erased `new`.
    let row = json!({"table": "tagging", "id": "new", "tag": "T", "text_id": "kjv", "start": 3, "end": 4,
                     "created_at": 0, "deleted_at": null, "merged_into": null});
    let mut after = row.clone();
    after["deleted_at"] = json!(6);
    let change = json!({"seq": 2, "op_id": "b", "kind": "erase", "rows": [{"before": row, "after": after}]});
    db.execute("INSERT INTO changes VALUES (2, 'me', 'b', 'erase', ?, 6)", [change.to_string()]).unwrap();
    init(&db).unwrap();
    let v: String = db.query_row("SELECT value FROM meta WHERE key = 'schema'", [], |r| r.get(0)).unwrap();
    assert_eq!(v, SCHEMA_VERSION.to_string());
    assert_eq!(ids(&db, "taggings"), ["new"], "`old`'s change is pruned; `new`'s isn't");
    let seq: i64 = db.query_row("SELECT changed_seq FROM taggings WHERE id = 'new'", [], |r| r.get(0)).unwrap();
    assert_eq!(seq, 2);
    init(&db).unwrap(); // idempotent
}

#[test]
fn version_2_migration_marks_rows_across_multiple_change_pages() {
    // More than one page (256) of unpruned changes: rows written in later pages must still get their seq.
    let db = Connection::open_in_memory().unwrap();
    for s in SCHEMA {
        db.execute_batch(s).unwrap();
    }
    db.execute_batch(
        "ALTER TABLE comments ADD COLUMN author_id TEXT; UPDATE meta SET value = '2' WHERE key = 'schema';
         INSERT INTO members VALUES ('me', 0);
         INSERT INTO tags (id, owner_id, name, color, created_at, updated_at) VALUES ('T', 'me', 'T', '#000', 0, 0);",
    )
    .unwrap();
    let total = 300_i64;
    for seq in 1..=total {
        let id = format!("g{seq}");
        let start = u32::try_from(seq * 2).unwrap();
        let end = start + 1;
        db.execute(
            "INSERT INTO taggings VALUES (?, 'me', 'T', 'kjv', ?, ?, 0, NULL, NULL)",
            rusqlite::params![id, start, end],
        )
        .unwrap();
        let after = json!({"table": "tagging", "id": id, "tag": "T", "text_id": "kjv", "start": start, "end": end,
                           "created_at": 0, "deleted_at": null, "merged_into": null});
        let change = json!({"seq": seq, "op_id": format!("o{seq}"), "kind": "paint", "rows": [{"before": null, "after": after}]});
        db.execute(
            "INSERT INTO changes VALUES (?, 'me', ?, 'paint', ?, 1)",
            rusqlite::params![seq, format!("o{seq}"), change.to_string()],
        )
        .unwrap();
    }
    init(&db).unwrap();
    for seq in [1_i64, 256, 257, total] {
        let got: i64 =
            db.query_row("SELECT changed_seq FROM taggings WHERE id = ?", [format!("g{seq}")], |r| r.get(0)).unwrap();
        assert_eq!(got, seq);
    }
    let live: i64 = db.query_row("SELECT live_taggings FROM members WHERE owner_id = 'me'", [], |r| r.get(0)).unwrap();
    assert_eq!(live, total);
}

#[test]
fn a_deleted_tag_stays_while_a_tagging_of_it_does() {
    // Deleting a tag leaves its comments on the tombstoned taggings (undo brings them back): the comment keeps its
    // tagging, and the tagging its tag.
    let db = open();
    run(
        &db,
        &[
            tag("T", 1),
            paint("p1", "g1", 0, 2),
            json!({"op_id": "c", "kind": "comment_create", "id": "c1", "tagging": "g1", "body": "hi", "now": 1}),
            json!({"op_id": "d", "kind": "tag_delete", "id": "T", "now": 1}),
        ],
    );
    prune(&db, 100, 64).unwrap();
    assert_eq!(ids(&db, "tags"), ["T"]);
    assert_eq!(ids(&db, "taggings"), ["g1"]);
}
