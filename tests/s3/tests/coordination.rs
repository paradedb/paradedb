// Copyright (c) 2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0

use s3_tests::*;
use serde_json::Value;
use std::thread;

const PARALLEL: &str = "SET max_parallel_workers_per_gather=2;
    SET parallel_tuple_cost=0; SET parallel_setup_cost=0; SET paradedb.min_rows_per_worker=0;
    SET parallel_leader_participation=off;";
const BATCH: usize = ROWS / 4;

fn remote_batches(db: &Cluster) {
    db.create(0, true, 0);
    for start in (0..ROWS).step_by(BATCH) {
        db.insert(start + 1, start + BATCH);
    }
}

fn parallel_scan(db: &Cluster, buffers: &str, rounds: usize) -> (Value, Vec<Vec<u64>>) {
    let output = db.sql(&format!(
        "{PARALLEL} EXPLAIN (ANALYZE, BUFFERS {buffers}, FORMAT JSON)
        CREATE TEMP TABLE scan_result AS
        SELECT n, (SELECT array_agg(id) FROM ({QUERY}) s WHERE n > 0) AS ids
        FROM generate_series(1, {rounds}) n;
        SELECT jsonb_agg(ids ORDER BY n) FROM scan_result"
    ));
    let (plan, ids) = output.rsplit_once('\n').unwrap();
    let plan = serde_json::from_str(plan).unwrap();
    assert!(
        nodes(&plan)
            .iter()
            .any(|n| n["Workers Launched"].as_u64().unwrap_or(0) > 0 && n["Actual Loops"] == rounds)
    );
    let scan = nodes(&plan)
        .into_iter()
        .find(|n| n["Index"] == "idx" && n["Parallel Aware"] == true)
        .unwrap();
    assert!(scan["Actual Rows"].as_f64().unwrap() > 0.0);
    (scan["S3"].clone(), serde_json::from_str(ids).unwrap())
}

#[test]
fn publication_rejects_a_different_mask_with_the_same_count() {
    let db = Cluster::new();
    db.create(0, true, 0);
    db.insert(1, BATCH);
    db.insert(BATCH + 1, 2 * BATCH);
    db.sql(&format!("DELETE FROM docs WHERE id IN (1, {})", BATCH + 2));
    db.sql(VACUUM);
    db.sql(
        "CREATE FUNCTION pg_temp.check_stale_mask(regclass) RETURNS void
            AS '$libdir/pg_search', 'test_s3_stale_mask_publication_wrapper' LANGUAGE c STRICT;
            SELECT pg_temp.check_stale_mask('idx')",
    );
    assert_eq!(db.count(), 2 * (BATCH - 1));
    assert_eq!(db.number(MERGE), 2);
    assert_eq!(db.count(), 2 * (BATCH - 1));
}

#[test]
fn parallel_scan_accounts_for_worker_downloads() {
    let db = Cluster::new();
    remote_batches(&db);
    for (buffers, rounds) in [("OFF", 1), ("ON", 2)] {
        db.bucket().clear();
        let (stats, _) = parallel_scan(&db, buffers, rounds);
        assert!(!db.gets().is_empty());
        assert_eq!(stats["Range Requests"], db.gets().len());
        assert_eq!(stats["Bytes Downloaded"], db.bucket().downloaded);
        assert_eq!(stats["Cache Hits"], 0);
        assert_eq!(stats["Cache Wait (us)"], 0);
    }

    db.restart_with(&format!("paradedb.s3_cache_size='{BUDGET}'"));
    db.bucket().clear();
    let (cold, _) = parallel_scan(&db, "OFF", 1);
    assert!(!db.gets().is_empty());
    assert_eq!(cold["Range Requests"], db.gets().len());
    assert_eq!(cold["Bytes Downloaded"], db.bucket().downloaded);
    db.offline();
    let (warm, _) = parallel_scan(&db, "ON", 1);
    assert!(warm["Cache Hits"].as_u64().unwrap() > 0);
    assert_eq!(warm["Range Requests"], 0);
    assert_eq!(warm["Bytes Downloaded"], 0);
    assert!(db.bucket().requests.is_empty());
}

#[test]
fn late_parallel_workers_replay_the_leaders_mask() {
    let db = Cluster::new();
    remote_batches(&db);
    db.sql("DELETE FROM docs WHERE id=1");
    db.sql(VACUUM);
    let original = db.objects().pop().unwrap();
    db.sql("DELETE FROM docs WHERE id=2");
    db.bucket().clear();
    db.bucket().pause_key = Some(original.key.clone());
    db.store.read.pause();
    thread::scope(|scope| {
        let scan = scope.spawn(|| parallel_scan(&db, "OFF", 1));
        db.store.read.wait();
        let blocked = db
            .gets()
            .into_iter()
            .find(|r| r.key == original.key)
            .unwrap();
        assert_eq!(blocked.version.as_ref(), Some(&original.version));
        db.bucket().pause_key = Some(String::new());
        let vacuum = scope.spawn(|| db.sql(VACUUM));
        wait_until(SHORT_WAIT, || {
            assert!(!vacuum.is_finished());
            db.sql(
                "SELECT EXISTS (SELECT FROM pg_locks WHERE locktype='page'
                AND relation='idx'::regclass AND mode='ExclusiveLock' AND NOT granted)",
            ) == "t"
        });
        let replacement = db.objects().pop().unwrap();
        assert_ne!(replacement.version, original.version);
        db.bucket().clear();
        db.store.read.release();
        let (_, ids) = scan.join().unwrap();
        vacuum.join().unwrap();
        assert_eq!(ids, [[3, 4, 5, 6]]);
        let gets = db.gets();
        assert!(gets.contains(&blocked));
        assert!(
            !gets
                .iter()
                .any(|r| r.version.as_ref() == Some(&replacement.version))
        );
        db.bucket().clear();
        assert_eq!(db.sql(QUERY), "3\n4\n5\n6");
        assert!(
            db.gets()
                .iter()
                .any(|r| r.version.as_ref() == Some(&replacement.version))
        );
    });
}

fn race_vector_merges(hold_output: bool) {
    let db = Cluster::configured("0", "0");
    db.sql(
        "CREATE EXTENSION vector;
        CREATE TABLE docs(id bigint PRIMARY KEY, v vector(3));
        CREATE INDEX idx ON docs USING paradedb(id, v vector_l2_ops)
        WITH (s3_profile='test',s3_min_segment_size=0,mutable_segment_rows=0,
        target_segment_count=1,layer_sizes='0',background_layer_sizes='0')",
    );
    for start in [0, BATCH] {
        db.sql(&format!(
            "INSERT INTO docs SELECT i, ARRAY[i, i+1, i+2]::vector
             FROM generate_series({}, {}) i",
            start + 1,
            start + BATCH
        ));
    }
    assert_eq!(db.objects().len(), 2);
    db.bucket().clear();
    db.store.read.pause();
    thread::scope(|scope| {
        let first = scope.spawn(|| db.number(MERGE));
        db.store.read.wait();
        assert!(!db.gets().is_empty());
        let probe = scope.spawn(|| {
            db.number(
                "SET application_name='merge_probe'; SELECT count(*) FROM pdb.merge_info('idx')",
            )
        });
        let blocked = "SELECT EXISTS (SELECT FROM pg_stat_activity
            WHERE application_name='merge_probe' AND wait_event LIKE 'BufferContent%')";
        wait_until(SHORT_WAIT, || probe.is_finished() || db.sql(blocked) == "t");
        if !probe.is_finished() {
            db.store.read.release();
            panic!("merge lock blocked a second backend during a vector GET");
        }
        assert_eq!(probe.join().unwrap(), 0);
        db.bucket().pause_key = Some(String::new());
        if hold_output {
            db.store.verify.pause();
            let second = scope.spawn(|| db.number(MERGE));
            db.store.verify.wait();
            assert_eq!(db.number("SELECT count(*) FROM pdb.merge_info('idx')"), 2);
            db.store.read.release();
            assert_eq!(first.join().unwrap(), 0);
            db.store.verify.release();
            assert_eq!(second.join().unwrap(), 2);
        } else {
            assert_eq!(db.number(MERGE), 2);
            db.store.read.release();
            assert_eq!(first.join().unwrap(), 0);
        }
    });
    assert_eq!(db.number("SELECT count(*) FROM pdb.merge_info('idx')"), 0);
    assert_eq!(
        db.number("SELECT count(*) FROM docs WHERE id @@@ pdb.all()"),
        2 * BATCH
    );
}

#[test]
fn vector_validation_releases_merge_lock_and_rechecks_claims() {
    race_vector_merges(true);
}

#[test]
fn vector_validation_rechecks_retired_inputs() {
    race_vector_merges(false);
}
