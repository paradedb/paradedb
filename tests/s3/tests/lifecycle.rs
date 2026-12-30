// Copyright (c) 2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0

use s3_tests::*;
use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::thread;

#[test]
fn parallel_view() {
    let db = Cluster::new();
    db.create(0, true, 0);
    const BATCH: usize = ROWS / 4;
    for start in (0..ROWS).step_by(BATCH) {
        db.insert(start + 1, start + BATCH);
    }
    db.sql("DELETE FROM docs WHERE id IN (2,5)");
    db.sql(VACUUM);
    let settings = "SET max_parallel_workers_per_gather=2; SET parallel_tuple_cost=0;
         SET parallel_setup_cost=0; SET paradedb.min_rows_per_worker=0;";
    let plan = db.json(&format!("{settings} EXPLAIN (ANALYZE,FORMAT JSON) {QUERY}"));
    assert!(
        nodes(&plan)
            .iter()
            .any(|n| n["Workers Launched"].as_u64().unwrap_or(0) > 0)
    );
    assert!(plan.to_string().contains("category"));
    assert_eq!(db.sql(&format!("{settings} {QUERY}")), "1\n3\n4\n6");
    assert_eq!(db.count(), ROWS - 2);
}

#[test]
fn owner_cancellation() {
    let db = Cluster::with_cache(BUDGET);
    db.create(ROWS, true, 0);
    db.store.read.pause();
    thread::scope(|scope| {
        let owner = scope.spawn(|| db.error(&format!("SET application_name='owner'; {QUERY}")));
        db.store.read.wait();
        let waiter = scope.spawn(|| db.sql(QUERY));
        assert_eq!(
            db.sql(
                "SELECT pg_cancel_backend(pid) FROM pg_stat_activity WHERE application_name='owner'"
            ),
            "t"
        );
        owner.join().unwrap();
        db.store.read.release();
        assert_eq!(waiter.join().unwrap(), EXPECTED);
    });
    db.offline();
    assert_eq!(db.sql(QUERY), EXPECTED);
}

fn page_lock(db: &Cluster, condition: &str, mut running: impl FnMut() -> bool) -> String {
    let mut pid = String::new();
    wait_until(TIMEOUT, || {
        assert!(running());
        pid=db.sql(&format!("SELECT pid FROM pg_locks WHERE locktype='page' AND relation='idx'::regclass AND {condition}"));
        !pid.is_empty()
    });
    pid
}

#[test]
fn cancelled_cleanup_before_heap_slot_reuse() {
    let db = Cluster::new();
    db.create(ROWS, true, 0);
    let victim = ROWS - 2;
    let slot = db.sql(&format!(
        "DELETE FROM docs WHERE id={victim} RETURNING ctid"
    ));
    let mut old = db.client();
    writeln!(
        old.stdin.as_mut().unwrap(),
        "BEGIN; DECLARE c CURSOR FOR SELECT id FROM docs WHERE body === 'match'; FETCH 1 FROM c;"
    )
    .unwrap();
    page_lock(&db, "mode='ShareLock' AND granted", || {
        old.try_wait().unwrap().is_none()
    });
    thread::scope(|scope| {
        let pending = "mode='ExclusiveLock' AND NOT granted";
        let first = scope.spawn(|| db.error(VACUUM));
        let pid = page_lock(&db, pending, || !first.is_finished());
        assert_eq!(
            db.number("SELECT sum(num_deleted) FROM pdb.index_info('idx')"),
            1
        );
        assert_eq!(db.sql(&format!("SELECT pg_cancel_backend({pid})")), "t");
        assert!(first.join().unwrap().contains("cancel"));
        let retry = scope.spawn(|| db.sql(VACUUM));
        page_lock(&db, pending, || !retry.is_finished());
        let mut ids: Vec<usize> = db
            .finish(old, "FETCH ALL FROM c; COMMIT;")
            .lines()
            .map(|s| s.parse().unwrap())
            .collect();
        ids.sort_unstable();
        assert!(ids.into_iter().eq((1..=ROWS).filter(|i| *i != victim)));
        retry.join().unwrap();
    });
    let replacement = ROWS + 1;
    assert_eq!(db.sql(&format!("INSERT INTO docs VALUES ({replacement},'other ' || md5('{replacement}'),'shoe','initial') RETURNING ctid")),slot);
    assert_eq!(
        db.number(&format!(
            "SELECT count(*) FROM docs WHERE body === 'match' AND id={replacement}"
        )),
        0
    );
    assert_eq!(db.count(), ROWS - 1);
}

#[test]
fn vacuum_exclusion() {
    let db = Cluster::new();
    db.create(ROWS, true, 0);
    db.sql("DELETE FROM docs WHERE id=1");
    db.store.read.pause();
    thread::scope(|scope| {
        let vacuum = scope.spawn(|| db.sql(VACUUM));
        db.store.read.wait();
        assert_ne!(db.number("SELECT count(*) FROM pdb.vacuum_info('idx')"), 0);
        db.sql("SET statement_timeout=1000; SELECT * FROM pdb.merge_info('idx')");
        db.store.read.release();
        vacuum.join().unwrap();
    });
    assert_eq!(db.count(), ROWS - 1);
}

#[test]
fn seeded_mutations() {
    let db = Cluster::with_cache(BUDGET);
    db.create(ROWS, true, 0);
    const SEED: usize = 7731;
    const UPDATES: usize = 17;
    const TURNS: usize = 5;
    for turn in 0..TURNS {
        db.sql(&format!("UPDATE docs SET body='other' WHERE id IN
           (SELECT i FROM generate_series(1,{ROWS}-1) i ORDER BY md5('{SEED}/{turn}/'||i) LIMIT {UPDATES})"));
        db.sql(&format!(
            "BEGIN; DELETE FROM docs WHERE id>{turn}; ROLLBACK"
        ));
        db.sql(&format!("DELETE FROM docs WHERE id%7={turn}"));
        db.sql(VACUUM);
        assert_eq!(
            db.sql("SELECT id FROM docs WHERE body === 'match' ORDER BY id"),
            db.sql("SELECT id FROM docs WHERE split_part(body,' ',1)='match' ORDER BY id")
        );
    }
}

#[test]
fn concurrent_validation() {
    let db = Cluster::new();
    db.create(ROWS, true, 0);
    db.sql("REINDEX INDEX CONCURRENTLY idx");
    assert_eq!(db.count(), ROWS);
}

#[test]
fn storage_report() {
    let db = Cluster::with_cache(BUDGET);
    db.create(ROWS, true, 0);
    let size: usize = db.objects().iter().map(|o| o.data.len()).sum();
    let usage = "SELECT active_bytes,unreferenced_bytes FROM pdb.s3_storage('test')";
    assert_eq!(db.sql(usage), format!("{size}|0"));
    db.sql("DROP TABLE docs");
    assert_eq!(db.sql(usage), format!("0|{size}"));
    assert!(!db.objects().is_empty());
}

#[test]
fn stalled_vacuum() {
    let db = Cluster::new();
    db.create(ROWS, true, 0);
    db.sql("DELETE FROM docs WHERE id=1");
    db.store.read.pause();
    thread::scope(|scope| {
        let vacuum = scope.spawn(|| db.error(VACUUM));
        db.store.read.wait();
        wait_until(SHORT_WAIT, || db.log().contains("S3 request stalled"));
        assert_eq!(
            db.sql(
                "SELECT pg_cancel_backend(pid) FROM pg_stat_activity WHERE query LIKE 'VACUUM%'"
            ),
            "t"
        );
        vacuum.join().unwrap();
        db.store.read.release();
    });
    db.sql(VACUUM);
    assert_eq!(db.count(), ROWS - 1);
}

#[test]
fn transient_corruption_and_revocation() {
    let db = Cluster::with_cache(BUDGET);
    db.create(ROWS, true, 0);
    db.bucket().transient = true;
    assert_eq!(db.count(), ROWS);
    let gets = db.gets();
    assert!(gets.len() > gets.iter().collect::<HashSet<_>>().len());
    db.bucket().clear();
    db.configure("paradedb.s3_profiles='{}'");
    db.ctl("reload");
    wait_until(TIMEOUT, || db.sql("SHOW paradedb.s3_profiles") == "{}");
    assert!(db.error(COUNT).contains("disabled"));
    assert!(db.bucket().requests.is_empty());
}

#[test]
fn mid_copy_failure() {
    const COPY_ROWS: usize = 300_000;
    let db = Cluster::new();
    db.create(0, true, 0);
    let source = db.root().join("copy");
    db.sql(&format!(
        "COPY (SELECT i, 'match ' || md5(i::text), 'shoe', 'note'
                         FROM generate_series(1,{COPY_ROWS}) i) TO '{}'",
        source.display()
    ));
    db.bucket().reject_after = Some(1);
    db.store.verify.pause();
    thread::scope(|scope| {
        let load = scope.spawn(|| db.error(&format!("COPY docs FROM '{}'", source.display())));
        db.store.verify.wait();
        assert!(!load.is_finished());
        assert_eq!(
            db.sql("SELECT bytes_processed < bytes_total FROM pg_stat_progress_copy"),
            "t"
        );
        assert_eq!(db.objects().len(), 1);
        db.store.verify.release();
        assert!(load.join().unwrap().contains("S3"));
    });
    assert_eq!(db.count(), 0);
    db.bucket().reject_after = None;
    db.insert(1, 1);
    db.sql(VACUUM);
    assert_eq!(db.count(), 1);
}

#[test]
fn copy() {
    let db = Cluster::new();
    db.create(0, true, 0);
    let source = db.root().join("copy");
    let data: String = (0..ROWS)
        .map(|i| format!("{i}\tmatch\tshoe\tnote\n"))
        .collect();
    fs::write(&source, data).unwrap();
    let copy = format!("COPY docs FROM '{}'", source.display());
    db.bucket().reject = true;
    db.error(&copy);
    assert_eq!(db.count(), 0);
    db.bucket().reject = false;
    db.sql(&copy);
    assert_eq!(db.count(), ROWS);
}

#[test]
fn merge() {
    let db = Cluster::new();
    db.create(0, true, 0);
    for i in 0..4 {
        db.insert(i * ROWS + 1, (i + 1) * ROWS);
    }
    db.sql("DELETE FROM docs WHERE id%4=0");
    db.sql(VACUUM);
    let before = db.count();
    db.bucket().reject = true;
    db.error(MERGE);
    assert_eq!(db.count(), before);
    db.bucket().reject = false;
    assert!(db.number(MERGE) > 0);
    assert_eq!(db.count(), 3 * ROWS);
}
