// Copyright (c) 2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0

use s3_tests::*;

const DEFAULT_ROWS: usize = 1000;
const PROFILE: &str = "ALTER INDEX idx SET(s3_profile='test')";
const IDS: &str = "SELECT id FROM docs WHERE body === 'match' AND category='shoe' ORDER BY id";
const SEGMENTS: &str =
    "SELECT mutable,num_docs FROM pdb.index_info('idx') WHERE visible ORDER BY num_docs";

fn check_ids(db: &Cluster) {
    let plan = db.sql(&format!("EXPLAIN {IDS}"));
    assert!(
        plan.contains("Custom Scan") && plan.contains("Index: idx"),
        "{plan}"
    );
    assert_eq!(db.sql(IDS), db.sql("SELECT id FROM docs ORDER BY id"));
}

#[test]
fn tiny_write_survives_offline_restart() {
    let db = Cluster::new();
    db.sql(
        "CREATE TABLE docs(id bigint PRIMARY KEY, body text, category text,note text);
        CREATE INDEX idx ON docs USING paradedb(id,body,(category::pdb.literal))
        WITH(s3_profile='test',mutable_segment_rows=0)",
    );
    assert!(db.objects().is_empty());
    db.bucket().clear();
    db.sql("CHECKPOINT");
    db.insert(1, 1);
    assert_eq!(db.sql(SEGMENTS), "f|1");
    assert_eq!(db.bucket().uploads(), 0);
    db.offline();
    db.ctl("crash");
    db.ctl("start");
    check_ids(&db);
    assert!(db.bucket().requests.is_empty());
}

#[test]
fn idle_batches_flush_offline() {
    let db = Cluster::new();
    db.create(0, false, ROWS);
    db.sql(PROFILE);
    db.offline();
    for i in 1..=2 {
        db.insert(i, i);
        assert_eq!(db.count(), i);
        wait_until(TIMEOUT, || db.sql(SEGMENTS) == vec!["f|1"; i].join("\n"));
    }
    check_ids(&db);
    assert!(db.bucket().requests.is_empty());
}

#[test]
fn statement_tail_stays_local() {
    let db = Cluster::new();
    db.sql(
        "CREATE TABLE docs(id bigint PRIMARY KEY,body text,category text,note text);
            CREATE INDEX idx ON docs USING paradedb(id,body,(category::pdb.literal))
            WITH(s3_profile='test',layer_sizes='0',background_layer_sizes='0')",
    );
    db.insert(1, DEFAULT_ROWS + 1);
    wait_until(TIMEOUT, || {
        db.sql(SEGMENTS) == format!("f|1\nf|{DEFAULT_ROWS}")
    });
    assert!(
        db.number("SELECT max(byte_size) FROM pdb.index_info('idx') WHERE visible") < DEFAULT_BYTES
    );
    check_ids(&db);
    assert!(db.objects().is_empty());
}

#[test]
fn alter_table_on_index_preserves_cutoff_until_commit() {
    let db = Cluster::new();
    db.create(0, false, 0);
    db.sql(PROFILE);
    db.sql(
        "BEGIN; ALTER TABLE idx SET(s3_min_segment_size=0);
            INSERT INTO docs VALUES(0,'match','shoe'); ROLLBACK",
    );
    assert!(db.objects().is_empty());
    db.insert(1, 1);
    check_ids(&db);
    assert!(db.objects().is_empty());
}

#[test]
fn alter_table_on_index_cannot_bypass_cutoff_permissions() {
    let db = Cluster::new();
    db.create(0, false, 0);
    db.sql(
        "ALTER INDEX idx SET(s3_min_segment_size=0);
            CREATE ROLE app; ALTER TABLE docs OWNER TO app",
    );
    assert!(
        db.error("SET ROLE app; ALTER TABLE idx RESET(s3_min_segment_size)")
            .contains("superuser")
    );
}
