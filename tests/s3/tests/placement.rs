// Copyright (c) 2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0

use s3_tests::*;
use std::io::Write;
use std::thread;

const DEFAULT_ROWS: usize = 1000;
const PROFILE: &str = "ALTER INDEX idx SET(s3_profile='test')";
const IDS: &str = "SELECT id FROM docs WHERE body === 'match' AND category='shoe' ORDER BY id";
const SIZES: &str = "SELECT byte_size FROM pdb.index_info('idx') WHERE visible ORDER BY byte_size";
const SEGMENTS: &str =
    "SELECT mutable,num_docs FROM pdb.index_info('idx') WHERE visible ORDER BY num_docs";
const SEGMENT_IDS: &str = "SELECT segno FROM pdb.index_info('idx') WHERE visible ORDER BY segno";

fn check_ids(db: &Cluster) {
    let plan = db.sql(&format!("EXPLAIN {IDS}"));
    assert!(
        plan.contains("Custom Scan") && plan.contains("Index: idx"),
        "{plan}"
    );
    assert_eq!(db.sql(IDS), db.sql("SELECT id FROM docs ORDER BY id"));
}

fn check_versions(db: &Cluster, objects: &[Object]) {
    db.bucket().clear();
    check_ids(db);
    let gets = db.gets();
    for obj in objects {
        assert!(
            gets.iter()
                .any(|r| r.key == obj.key && r.version.as_ref() == Some(&obj.version))
        );
    }
    assert!(gets.iter().all(|r| {
        objects
            .iter()
            .any(|obj| r.key == obj.key && r.version.as_ref() == Some(&obj.version))
    }));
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
fn cutoff_is_inclusive_and_counts_only_the_base() {
    for delta in [1, 0, -1] {
        let db = Cluster::configured("0", "0");
        db.create(0, false, 0);
        db.insert(1, ROWS);
        let bytes = db.number(SIZES);
        let cutoff = bytes.checked_add_signed(delta).unwrap();
        let before = db.sql(SEGMENT_IDS);
        db.sql(&format!(
            "ALTER INDEX idx SET(s3_profile='test',s3_min_segment_size='{cutoff} bytes')"
        ));
        if delta > 0 {
            db.insert(ROWS + 1, ROWS + PAYLOAD_ROWS);
            db.sql(&format!("DELETE FROM docs WHERE id IN (1,{})", ROWS + 1));
            db.sql(VACUUM);
            assert!(
                db.number("SELECT min(byte_size) FROM pdb.index_info('idx') WHERE visible")
                    >= cutoff
            );
            assert!(db.sql(SEGMENT_IDS).lines().any(|s| s == before));
            let objects = db.objects();
            assert_eq!(objects.len(), 2);
            assert!(objects[0].footer().1.len() > cutoff);
            assert!(objects[1].footer().1.len() < cutoff);
            assert_eq!(
                db.sql("SELECT num_deleted FROM pdb.index_info('idx') WHERE visible"),
                "1\n1"
            );
            db.sql(VACUUM);
            // A sweep already in progress could have seen the base before VACUUM.
            const SWEEPS_INCLUDING_IN_FLIGHT: usize = 2;
            for _ in 0..SWEEPS_INCLUDING_IN_FLIGHT {
                let start = db.sql("SELECT clock_timestamp()");
                wait_until(SHORT_WAIT, || {
                    db.number(&format!(
                        "SELECT count(*) FROM pg_stat_activity
                         WHERE application_name='pg_search mutable sweep' AND datname=current_database()
                         AND state='idle' AND state_change>'{start}'"
                    )) > 0
                });
            }
            assert!(db.sql(SEGMENT_IDS).lines().any(|s| s == before));
            assert_eq!(db.objects().len(), 2);
            check_versions(&db, &objects);
            db.sql("ALTER INDEX idx SET(s3_min_segment_size=0)");
            wait_until(TIMEOUT, || {
                db.objects().len() >= 4
                    && db.count() == ROWS + PAYLOAD_ROWS - 2
                    && db.gets().iter().any(|r| r.key == db.objects()[3].key)
            });
            assert_eq!(db.objects()[2].footer().1.len(), bytes);
            check_versions(&db, &db.objects());
        } else {
            wait_until(TIMEOUT, || db.count() == ROWS && !db.gets().is_empty());
            let objects = db.objects();
            assert_eq!(objects.len(), 1);
            let (footer, payload) = objects[0].footer();
            assert_eq!(payload.len(), bytes);
            assert!(
                footer["files"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|f| f["length"].as_u64().unwrap() < cutoff as u64)
            );
            check_versions(&db, &objects);
        }
    }
}

#[test]
fn cutoff_options_and_permissions() {
    let db = Cluster::new();
    db.create(0, false, 0);
    for invalid in ["-1", "bad", "1MB,2MB", "9223372036854775808 bytes"] {
        db.error(&format!(
            "ALTER INDEX idx SET(s3_min_segment_size='{invalid}')"
        ));
    }
    db.sql("ALTER INDEX idx SET(s3_min_segment_size='0 bytes')");
    db.insert(1, 1);
    assert!(db.objects().is_empty());
    db.sql("CREATE ROLE app; ALTER TABLE docs OWNER TO app");
    for ddl in [
        "SET(s3_min_segment_size='2MB')",
        "RESET(s3_min_segment_size)",
    ] {
        assert!(
            db.error(&format!("SET ROLE app; ALTER INDEX idx {ddl}"))
                .contains("superuser")
        );
    }
    db.sql(PROFILE);
    wait_until(TIMEOUT, || db.count() == 1 && !db.gets().is_empty());
    db.sql("ALTER INDEX idx RESET(s3_min_segment_size)");
    db.insert(2, 2);
    assert_eq!(db.objects().len(), 1);
    check_versions(&db, &db.objects());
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
fn write_triggered_flush_matches_local_index() {
    const LIMIT: usize = 10;
    let db = Cluster::configured("0", "0");
    for opt_in in ["", PROFILE, OPT_IN] {
        db.create(0, false, LIMIT);
        db.sql("ALTER INDEX idx SET(target_segment_count=1,layer_sizes='100kB',background_layer_sizes='1MB')");
        if !opt_in.is_empty() {
            db.sql(opt_in);
        }
        db.insert(1, LIMIT);
        db.insert(LIMIT + 1, LIMIT + 1);
        db.insert(LIMIT + 2, LIMIT + 2);
        wait_until(TIMEOUT, || {
            db.sql(SEGMENTS) == format!("t|1\nf|{}", LIMIT + 1)
        });
        check_ids(&db);
        assert_eq!(db.objects().len(), usize::from(opt_in == OPT_IN));
        db.sql("DROP TABLE docs");
    }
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
fn build_and_rebuild_use_finished_size() {
    let db = Cluster::new();
    for rows in [ROWS, PAYLOAD_ROWS] {
        db.sql("CREATE TABLE docs(id bigint PRIMARY KEY,body text,category text,note text)");
        db.insert(1, rows);
        db.sql(
            "SET max_parallel_maintenance_workers=0;
           CREATE INDEX idx ON docs USING paradedb(id,body,(category::pdb.literal))
           WITH(target_segment_count=1,s3_profile='test')",
        );
        for step in 1..=2 {
            if step == 2 {
                db.sql("REINDEX INDEX idx");
            }
            let size = db.number(SIZES);
            assert_eq!(size >= DEFAULT_BYTES, rows == PAYLOAD_ROWS);
            let objs = db.objects();
            assert_eq!(objs.len(), if size >= DEFAULT_BYTES { step } else { 0 });
            if let Some(obj) = objs.last() {
                assert_eq!(obj.footer().1.len(), size);
            }
            check_versions(&db, &objs[objs.len().saturating_sub(1)..]);
        }
        db.sql("DROP TABLE docs");
    }
}

#[test]
fn merge_uses_output_size_and_publishes_after_verification() {
    let db = Cluster::new();
    db.create(0, false, 0);
    db.sql(PROFILE);
    for n in 0..2 {
        db.insert(n * ROWS + 1, (n + 1) * ROWS);
    }
    assert!(db.objects().is_empty());
    let before = db.sql(SEGMENT_IDS);
    db.bucket().bad_digest = true;
    db.store.verify.pause();
    thread::scope(|scope| {
        let writer = scope.spawn(|| db.error(MERGE));
        db.store.verify.wait();
        assert!(!writer.is_finished());
        check_ids(&db);
        let alter =
            scope.spawn(|| db.sql("BEGIN; ALTER INDEX idx SET(s3_min_segment_size=0); ROLLBACK"));
        wait_until(SHORT_WAIT, || {
            assert!(!alter.is_finished());
            db.number(
                "SELECT count(*) FROM pg_locks WHERE relation='idx'::regclass
                       AND mode='AccessExclusiveLock' AND NOT granted",
            ) > 0
        });
        db.store.verify.release();
        writer.join().unwrap();
        alter.join().unwrap();
    });
    assert_eq!(db.sql(SEGMENT_IDS), before);
    check_versions(&db, &[]);
    db.bucket().bad_digest = false;
    let previous = db.objects().len();
    let mut reader = db.client();
    writeln!(
        reader.stdin.as_mut().unwrap(),
        "BEGIN; DECLARE old_view CURSOR FOR {IDS}; FETCH 1 FROM old_view;"
    )
    .unwrap();
    wait_until(SHORT_WAIT, || {
        assert!(reader.try_wait().unwrap().is_none());
        db.number(
            "SELECT count(*) FROM pg_locks WHERE locktype='page' AND relation='idx'::regclass
                  AND mode='ShareLock' AND granted",
        ) > 0
    });
    assert_eq!(db.number(MERGE), 2);
    assert_eq!(
        db.finish(reader, "FETCH ALL FROM old_view; COMMIT;"),
        db.sql("SELECT id FROM docs ORDER BY id")
    );
    assert_eq!(db.objects().len(), previous + 1);
    assert!(db.number(SIZES) >= DEFAULT_BYTES);
    check_versions(&db, &db.objects()[previous..]);
    db.sql("ALTER INDEX idx SET(s3_min_segment_size='1MB')");
    db.insert(2 * ROWS + 1, 4 * ROWS);
    assert_eq!(db.number(MERGE), 2);
    assert_eq!(db.objects().len(), previous + 1);
    db.offline();
    check_versions(&db, &[]);
}

#[test]
fn failed_relocation_does_not_block_idle_flush() {
    let db = Cluster::new();
    db.create(0, false, 0);
    db.insert(1, 2 * ROWS);
    db.insert(2 * ROWS + 1, 5 * ROWS);
    db.sql(&format!("DELETE FROM docs WHERE id={}", 3 * ROWS));
    db.sql(VACUUM);
    let segments = db.sql(SEGMENT_IDS);
    db.sql("ALTER INDEX idx RESET(mutable_segment_rows)");
    db.bucket().reject = true;
    db.sql(PROFILE);
    wait_until(TIMEOUT, || db.bucket().puts() > 0);
    db.insert(5 * ROWS + 1, 5 * ROWS + 1);
    wait_until(TIMEOUT, || db.sql(SEGMENTS).lines().next() == Some("f|1"));
    assert!(
        segments
            .lines()
            .all(|id| db.sql(SEGMENT_IDS).lines().any(|s| s == id))
    );
    check_ids(&db);
    db.bucket().reject = false;
    wait_until(TIMEOUT, || {
        db.objects().len() >= 3
            && db.count() == 5 * ROWS
            && db.gets().iter().any(|r| r.key == db.objects()[2].key)
    });
    let objects = db.objects();
    assert_eq!(objects.len(), 3);
    assert!(objects[0].footer().1.len() > objects[2].footer().1.len());
    assert!(objects[1].footer().1.len() < DEFAULT_BYTES);
    check_versions(&db, &objects);
}

#[test]
fn transactional_cutoff_and_offline_exit() {
    let db = Cluster::new();
    db.create(0, false, 0);
    db.sql(PROFILE);
    db.insert(1, ROWS);
    db.sql(
        "BEGIN; ALTER INDEX idx SET(s3_min_segment_size=0);
            INSERT INTO docs VALUES (0,'match','shoe'); ROLLBACK",
    );
    db.insert(ROWS + 1, 2 * ROWS);
    assert!(db.objects().is_empty());
    db.sql("ALTER INDEX idx SET(s3_min_segment_size=0)");
    wait_until(TIMEOUT, || {
        db.objects().len() >= 2
            && db.count() == 2 * ROWS
            && db.gets().iter().any(|r| r.key == db.objects()[1].key)
    });
    db.sql("ALTER INDEX idx SET(s3_min_segment_size='1MB')");
    db.insert(2 * ROWS + 1, 2 * ROWS + 1);
    assert_eq!(db.objects().len(), 2);
    check_versions(&db, &db.objects());
    db.offline();
    db.sql(RESET);
    db.sql("REINDEX INDEX idx");
    check_ids(&db);
    assert!(db.bucket().requests.is_empty());
}

#[test]
fn a_deferred_flush_does_not_block_relocation() {
    const TOAST_REPETITIONS: usize = 1000;
    const DEFERRED: &str = "SELECT segno FROM pdb.index_info('idx') WHERE visible AND mutable";
    let db = Cluster::new();
    db.create(0, false, ROWS);
    db.sql(&format!(
        "ALTER TABLE docs ALTER COLUMN body SET STORAGE EXTERNAL;
        INSERT INTO docs VALUES(0, 'match '||repeat(md5('0'),{TOAST_REPETITIONS}),'shoe')"
    ));
    let mut holder = db.client();
    writeln!(
        holder.stdin.as_mut().unwrap(),
        "SET application_name='old_snapshot';
        BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT txid_current();"
    )
    .unwrap();
    wait_until(SHORT_WAIT, || {
        db.number("SELECT count(*) FROM pg_stat_activity
        WHERE application_name='old_snapshot' AND backend_xmin IS NOT NULL AND state='idle in transaction'")==1
    });
    db.sql("DELETE FROM docs; ALTER INDEX idx SET(mutable_segment_rows=0)");
    db.insert(1, ROWS);
    db.insert(ROWS + 1, 2 * ROWS);
    wait_until(SHORT_WAIT, || {
        db.number(
            "SELECT count(*) FROM pdb.storage_info('idx') s,
        LATERAL pdb.page_info('idx',s.block) WHERE visible
        AND (contents::jsonb->'content'->'Mutable'->>'frozen')::boolean",
        ) == 1
    });
    let before = db.sql(DEFERRED);
    assert!(!before.is_empty());
    db.sql(OPT_IN);
    wait_until(TIMEOUT, || {
        db.objects().len() >= 2
            && db.count() == 2 * ROWS
            && db.gets().iter().any(|r| r.key == db.objects()[1].key)
    });
    assert_eq!(db.sql(DEFERRED), before);
    check_versions(&db, &db.objects());
    db.finish(holder, "ROLLBACK;");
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
