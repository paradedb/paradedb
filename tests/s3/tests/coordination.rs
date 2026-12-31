// Copyright (c) 2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0

use s3_tests::*;
use serde_json::Value;
use std::io::Write;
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
        SELECT n, (SELECT array_agg(id) FROM ({MATCH}) s WHERE n > 0) AS ids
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
    (plan, serde_json::from_str(ids).unwrap())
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
    let measured = |buffers, rounds| {
        let (plan, _) = parallel_scan(&db, buffers, rounds);
        db.assert_downloads(std::slice::from_ref(&plan));
        nodes(&plan)
            .into_iter()
            .find(|n| n["Index"] == "idx" && n["Parallel Aware"] == true)
            .unwrap()["S3"]
            .clone()
    };
    for (buffers, rounds) in [("OFF", 1), ("ON", 2)] {
        db.bucket().clear();
        let stats = measured(buffers, rounds);
        assert!(!db.gets().is_empty());
        assert!(stats["Range Requests"].as_u64().unwrap() > 0);
        assert!(stats["Bytes Downloaded"].as_u64().unwrap() > 0);
        assert_eq!(stats["Cache Hits"], 0);
        assert_eq!(stats["Cache Wait (us)"], 0);
    }

    db.restart_with(&format!("paradedb.s3_cache_size='{BUDGET}'"));
    db.bucket().clear();
    let cold = measured("OFF", 1);
    assert!(!db.gets().is_empty());
    assert!(cold["Range Requests"].as_u64().unwrap() > 0);
    db.offline();
    let warm = measured("ON", 1);
    assert!(warm["Cache Hits"].as_u64().unwrap() > 0);
    assert_eq!(warm["Range Requests"], 0);
    assert_eq!(warm["Bytes Downloaded"], 0);
    assert!(db.bucket().requests.is_empty());
}

#[test]
fn planner_mask_read_allows_vacuum_publication() {
    let db = Cluster::new();
    db.create(ROWS, true, 0);
    db.sql("DELETE FROM docs WHERE id=1");
    db.sql(VACUUM);
    let original = db.objects().pop().unwrap();
    db.sql("DELETE FROM docs WHERE id=2");
    db.bucket().clear();
    db.bucket().pause_key = Some(original.key.clone());
    db.store.read.pause();
    thread::scope(|scope| {
        let plan = scope.spawn(|| db.json(&format!("EXPLAIN (FORMAT JSON) {MATCH}")));
        db.store.read.wait();
        assert!(
            db.gets()
                .iter()
                .any(|r| r.key == original.key && r.version.as_ref() == Some(&original.version))
        );
        db.bucket().pause_key = Some(String::new());
        let vacuum = scope.spawn(|| db.sql(VACUUM));
        wait_until(SHORT_WAIT, || {
            db.number("SELECT sum(num_deleted) FROM pdb.index_info('idx') WHERE visible") == 2
        });
        let replacement = db.objects().pop().unwrap();
        assert_ne!(replacement.version, original.version);
        db.bucket().clear();
        assert_eq!(db.sql(MATCH), "3\n4\n5\n6");
        assert!(
            db.gets()
                .iter()
                .any(|r| r.version.as_ref() == Some(&replacement.version))
        );
        assert!(
            !db.gets()
                .iter()
                .any(|r| r.version.as_ref() == Some(&original.version))
        );
        db.store.read.release();
        let plan = plan.join().unwrap();
        assert!(plan[0]["S3 Planning"]["Range Requests"].as_u64().unwrap() > 0);
        vacuum.join().unwrap();
    });
    assert_eq!(db.sql(MATCH), "3\n4\n5\n6");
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

const HEAP: &str = "SET enable_indexscan=off; SET enable_indexonlyscan=off;
    SET enable_bitmapscan=off; SET paradedb.enable_custom_scan=off;";
const MATCH: &str = "SELECT id FROM docs WHERE body === 'match' ORDER BY id LIMIT 4";
const INPUTS: usize = 2;
const WRITE_MEMORY: &str = "64MB";

fn wide_inputs(db: &Cluster, inputs: usize) {
    db.create(0, true, 0);
    for start in (0..inputs * PAYLOAD_ROWS).step_by(PAYLOAD_ROWS) {
        db.sql(&format!(
            "SET work_mem='{WRITE_MEMORY}';
             INSERT INTO docs SELECT i, 'match ' || md5(i::text),
             md5(i::text) || md5((-i)::text), 'initial'
             FROM generate_series({}, {}) i",
            start + 1,
            start + PAYLOAD_ROWS
        ));
    }
    assert_eq!(db.objects().len(), inputs);
}

fn scan_cancel(parallel: bool) {
    let db = Cluster::new();
    if parallel {
        // Three segments leave two workers useful with leader participation off.
        wide_inputs(&db, 3);
    } else {
        remote_batches(&db);
    }
    db.sql("DELETE FROM docs WHERE id=1");
    db.sql(VACUUM);
    let expected = db.sql(&format!("{HEAP} SELECT id FROM docs ORDER BY id LIMIT 4"));
    assert_eq!(expected, "2\n3\n4\n5");
    let settings = if parallel { PARALLEL } else { "" };
    db.bucket().clear();
    db.sql(&format!("{settings} EXPLAIN {MATCH}"));
    let planned = db.gets();
    db.bucket().clear();
    let plan = db.json(&format!("{settings} EXPLAIN (ANALYZE,FORMAT JSON) {MATCH}"));
    assert!(
        nodes(&plan).iter().any(|n| n["Index"] == "idx"
            && n["Parallel Aware"] == parallel
            && n["Actual Rows"].as_f64().unwrap() > 0.0),
        "{plan}"
    );
    let objects = db.objects();
    let (object, offset) = if parallel {
        assert!(
            nodes(&plan)
                .iter()
                .any(|n| n["Workers Launched"].as_u64().unwrap_or(0) > 0)
        );
        objects
            .iter()
            .filter(|o| !planned.iter().any(|r| r.key == o.key))
            .find_map(|o| {
                let block = o
                    .interior_blocks("term")?
                    .find(|&n| o.requested(&db, n * BLOCK))?;
                Some((o, block * BLOCK))
            })
            .expect("term read inside a remote segment")
    } else {
        let mask = objects.last().unwrap();
        assert!(mask.interior_blocks("del").is_some());
        (mask, 0)
    };
    assert!(!planned.iter().any(|r| r.key == object.key));
    assert!(object.requested(&db, offset));
    let query = format!("{settings} {MATCH}");

    let (reader, leader) = db.cancel_read(object, offset, &query, Cancel::User, |pid| {
        if parallel {
            assert!(
                db.number(&format!(
                    "SELECT count(*) FROM pg_stat_activity WHERE leader_pid={pid}"
                )) > 0
            );
        }
    });
    wait_until(SHORT_WAIT, || {
        db.number(&format!(
            "SELECT count(*) FROM pg_stat_activity WHERE leader_pid={leader}"
        )) == 0
    });
    assert_eq!(db.finish(reader, &query), expected);
}

#[test]
fn mask_read_cancel() {
    scan_cancel(false);
}

#[test]
fn parallel_term_read_cancel() {
    scan_cancel(true);
}

fn nested_query(db: &Cluster, body: &str, analyze: bool) -> String {
    const SETTINGS: &str = "SET paradedb.enable_aggregate_custom_scan=on;
        SET max_parallel_workers_per_gather=0;";
    const SELECT: &str = "SELECT DISTINCT title FROM files
        WHERE content ||| 'Section' AND nested_scan(id) AND id <= 2 ORDER BY title";
    db.sql(&format!(
        "CREATE TABLE files(id int PRIMARY KEY,title text,content text);
         INSERT INTO files SELECT i,'title'||i,'Section' FROM generate_series(1,{BATCH}) i;
         CREATE INDEX files_idx ON files USING paradedb(id,(title::pdb.literal),content);
         CREATE FUNCTION nested_scan(i int) RETURNS bool LANGUAGE plpgsql STABLE
         SET max_parallel_workers_per_gather=0
         AS $$ BEGIN {body} END $$",
    ));
    db.bucket().clear();
    let plan = db.json(&format!(
        "{SETTINGS} EXPLAIN (ANALYZE {analyze},FORMAT JSON) {SELECT}"
    ));
    assert!(
        nodes(&plan)
            .iter()
            .any(|n| n["Custom Plan Provider"] == "ParadeDB Aggregate Scan"
                && n["Backend"] == "DataFusion"
                && (!analyze || n["Actual Rows"].as_f64() == Some(2.0))
                && n.to_string()
                    .contains(r#"\"heap_filter\":\"nested_scan(id)\""#)),
        "{plan}"
    );
    format!("{SETTINGS} {SELECT}")
}

fn nested_mask_read(handler: &str) -> (Cluster, Object, String) {
    let db = Cluster::new();
    remote_batches(&db);
    db.sql("DELETE FROM docs WHERE id=1");
    db.sql(VACUUM);
    let query = nested_query(
        &db,
        &format!("PERFORM body FROM docs WHERE body === 'match'; RETURN FOUND; {handler}"),
        true,
    );
    let mask = db.objects().pop().unwrap();
    assert!(mask.interior_blocks("del").is_some());
    assert!(mask.requested(&db, 0));
    db.bucket().clear();
    (db, mask, query)
}

const CATCH_CANCEL: &str =
    "EXCEPTION WHEN query_canceled THEN RAISE EXCEPTION 'caught %', SQLERRM;";

fn cancel_nested_mask_read(cause: Cancel) {
    let handler = match cause {
        Cancel::CatchUser | Cancel::CatchTimeout => CATCH_CANCEL,
        _ => "",
    };
    let (db, mask, query) = nested_mask_read(handler);
    let (reader, _) = db.cancel_read(&mask, 0, &query, cause, |_| {});
    assert_eq!(db.finish(reader, &query), "title1\ntitle2");
    assert_eq!(db.sql(&query), "title1\ntitle2");
}

#[test]
fn nested_mask_read_cancel() {
    cancel_nested_mask_read(Cancel::User);
}

#[test]
fn nested_mask_read_cancel_by_timeout() {
    cancel_nested_mask_read(Cancel::Timeout);
}

#[test]
fn nested_mask_read_cancel_caught() {
    cancel_nested_mask_read(Cancel::CatchUser);
}

#[test]
fn nested_mask_read_cancel_by_timeout_caught() {
    cancel_nested_mask_read(Cancel::CatchTimeout);
}

const RECOVER_CANCEL: &str = "EXCEPTION WHEN query_canceled THEN
    RETURN SQLERRM='canceling statement due to user request'
        AND paradedb.test_hold_merger('idx', false) > 0;";

#[test]
fn nested_mask_read_cancel_handler_recovers() {
    const PROBE_TIMEOUT_SECS: u64 = 1;
    let (db, mask, query) = nested_mask_read(RECOVER_CANCEL);
    let diagnostics = db.finish(
        db.client(),
        &format!(
            "SELECT pg_backend_pid() AS pid \\gset
             SET pg_search.test_cancel_s3_offset='0';
             {query};
             RESET pg_search.test_cancel_s3_offset;
             SET statement_timeout='{PROBE_TIMEOUT_SECS}s';
             \\set ON_ERROR_STOP off
             SELECT pg_sleep(2*{PROBE_TIMEOUT_SECS});
             \\echo :SQLSTATE :LAST_ERROR_MESSAGE
             \\set ON_ERROR_STOP on
             RESET statement_timeout;
             SELECT pg_backend_pid()=:pid;"
        ),
    );
    assert_eq!(
        diagnostics,
        "title1\ntitle2\n57014 canceling statement due to statement timeout\nt"
    );
    assert!(!mask.requested(&db, 0));
}

const TERMINATION_HANDLERS: &str = "EXCEPTION WHEN query_canceled THEN
             RAISE WARNING 'termination reached cancel handler';
             RAISE EXCEPTION 'caught %', SQLERRM;
         WHEN OTHERS THEN
             RAISE WARNING 'termination reached other handler';
             RAISE;";

#[test]
fn nested_mask_read_termination_bypasses_handlers() {
    let (db, mask, query) = nested_mask_read(TERMINATION_HANDLERS);
    terminate_read(&db, &mask, &query, &query, "title1\ntitle2");
}

#[test]
fn nested_read_lost_client_precedes_statement_timeout() {
    const CHECK_MS: u128 = 100;
    let (db, mask, query) = nested_mask_read(TERMINATION_HANDLERS);
    db.bucket().pause_key = Some(mask.key.clone());
    db.bucket().pause_read_covering = Some(0);
    db.store.read.pause();
    let mut client = db.client();
    let timeout = SHORT_WAIT.as_millis() / 2;
    writeln!(
        client.stdin.as_mut().unwrap(),
        "SET log_error_verbosity=verbose; SET application_name='lost_reader';
         SET client_connection_check_interval={CHECK_MS}; SET statement_timeout={timeout};
         {query};"
    )
    .unwrap();
    db.store.read.wait();
    assert!(mask.requested(&db, 0));
    let reader = "SELECT count(*) FROM pg_stat_activity WHERE application_name='lost_reader'";
    assert_eq!(db.number(reader), 1);
    client.kill().unwrap();
    client.wait().unwrap();
    wait_until(SHORT_WAIT, || db.number(reader) == 0);
    let log = db.log();
    assert!(!log.contains("termination reached"), "{log}");
    assert!(
        log.contains("FATAL:  08006: connection to client lost"),
        "{log}"
    );
    db.store.read.release();
    assert_eq!(db.sql(&query), "title1\ntitle2");
}

fn terminate_read(db: &Cluster, mask: &Object, query: &str, retry: &str, expected: &str) {
    let mut witness = db.client();
    writeln!(
        witness.stdin.as_mut().unwrap(),
        "SELECT pg_backend_pid() AS pid \\gset"
    )
    .unwrap();
    db.bucket().pause_key = Some(mask.key.clone());
    db.bucket().pause_read_covering = Some(0);
    db.store.read.pause();
    let mut client = db.client();
    writeln!(
        client.stdin.as_mut().unwrap(),
        "\\set VERBOSITY verbose\nSET application_name='terminate_reader'; SET statement_timeout=0;\n{query};"
    )
    .unwrap();
    db.store.read.wait();
    assert!(mask.requested(db, 0));
    assert_eq!(db.sql("SELECT pg_terminate_backend(pid) FROM pg_stat_activity
        WHERE application_name='terminate_reader' AND backend_type='client backend' AND state='active'"), "t");
    wait_until(SHORT_WAIT, || client.try_wait().unwrap().is_some());
    let out = client.wait_with_output().unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!err.contains("termination reached"), "{err}");
    assert!(
        err.lines()
            .any(|line| line.starts_with("FATAL:") && line.contains("57P01:")),
        "{err}"
    );
    assert!(
        err.contains("terminating connection due to administrator command"),
        "{err}"
    );
    assert!(
        !err.contains("CONTEXT:  PL/pgSQL function nested_scan"),
        "{err}"
    );
    assert!(out.stdout.is_empty());
    db.store.read.release();
    assert_eq!(
        db.finish(witness, &format!("SELECT pg_backend_pid()=:pid;\n{retry}")),
        format!("t\n{expected}")
    );
    assert!(!db.log().contains("terminated by signal"));
}

const DISPATCH: &str =
    "CREATE FUNCTION pg_temp.dispatch_read(regclass,boolean,boolean,text DEFAULT '')
    RETURNS boolean AS '$libdir/pg_search','test_s3_dispatched_read_wrapper' LANGUAGE c STRICT;";

fn terminate_dispatched_read(worker: bool, nested: bool) {
    let (db, mask, retry, expected) = if nested {
        let (db, mask, retry) = nested_mask_read(TERMINATION_HANDLERS);
        (db, mask, retry, "title1\ntitle2")
    } else {
        let db = Cluster::new();
        remote_batches(&db);
        db.sql("DELETE FROM docs WHERE id=1");
        db.sql(VACUUM);
        let mask = db.objects().pop().unwrap();
        assert!(mask.interior_blocks("del").is_some());
        db.bucket().clear();
        (db, mask, MATCH.to_owned(), "2\n3\n4\n5")
    };
    let query = format!("{DISPATCH} SELECT pg_temp.dispatch_read('idx',{worker},{nested})");
    terminate_read(&db, &mask, &query, &retry, expected);
    assert!(
        db.log().contains("S3 read returned to submitter"),
        "{}",
        db.log()
    );
}

#[test]
fn dispatched_leader_read_termination() {
    terminate_dispatched_read(false, false);
}

#[test]
fn dispatched_worker_read_termination() {
    terminate_dispatched_read(true, false);
}

#[test]
fn dispatched_leader_nested_read_termination() {
    terminate_dispatched_read(false, true);
}

#[test]
fn dispatched_worker_nested_read_termination() {
    terminate_dispatched_read(true, true);
}

fn cancel_dispatched_nested_read(cause: Cancel) {
    let (db, mask, _) = nested_mask_read("");
    let query = format!("{DISPATCH} SELECT pg_temp.dispatch_read('idx',true,true)");
    let (reader, _) = db.cancel_read(&mask, 0, &query, cause, |_| {});
    assert_eq!(
        db.finish(reader, "SELECT pg_temp.dispatch_read('idx',true,true)"),
        "t"
    );
}

#[test]
fn dispatched_worker_nested_read_cancel_uncaught() {
    cancel_dispatched_nested_read(Cancel::User);
}

#[test]
fn dispatched_worker_nested_read_cancel_uncaught_by_timeout() {
    cancel_dispatched_nested_read(Cancel::Timeout);
}

#[test]
fn dispatched_worker_nested_read_cancel() {
    let (db, mask, _) = nested_mask_read(RECOVER_CANCEL);
    assert_eq!(
        db.sql(&format!(
            "{DISPATCH} SET pg_search.test_cancel_s3_offset='0';
        SELECT pg_temp.dispatch_read('idx',true,true)"
        )),
        "t"
    );
    assert!(!mask.requested(&db, 0));
}

#[test]
fn dispatched_worker_unrelated_query_canceled_error() {
    let db = Cluster::new();
    db.create(0, true, 0);
    assert_eq!(
        db.sql(&format!(
            "{DISPATCH}
             CREATE FUNCTION nested_scan(i int) RETURNS boolean LANGUAGE plpgsql AS $$
             BEGIN
                 RAISE EXCEPTION USING ERRCODE='57014', MESSAGE='DIAGNOSTIC';
             END $$;
             CREATE FUNCTION pg_temp.verify_worker_diagnostic() RETURNS boolean LANGUAGE plpgsql AS $$
             BEGIN
                 PERFORM pg_temp.dispatch_read('idx',true,true,'DIAGNOSTIC');
                 RETURN false;
             EXCEPTION WHEN raise_exception THEN
                 IF SQLERRM <> 'worker diagnostic verified' THEN RAISE; END IF;
                 RETURN true;
             END $$;
             SELECT pg_temp.verify_worker_diagnostic()"
        )),
        "t"
    );
    let log = db.log();
    for warning in [
        "resource was not closed",
        "non-empty SPI stack",
        "still active",
    ] {
        assert!(
            !log.lines()
                .any(|line| line.contains("WARNING:") && line.contains(warning)),
            "{log}"
        );
    }
}

#[test]
fn unrelated_query_canceled_error_preserves_diagnostics() {
    let db = Cluster::new();
    let query = nested_query(
        &db,
        "PERFORM pg_cancel_backend(pg_backend_pid());
         RAISE EXCEPTION USING ERRCODE='57014', MESSAGE='DIAGNOSTIC', DETAIL='EXPECTED DETAIL';",
        false,
    );
    let err = db.error(&query);
    assert!(
        err.contains("DIAGNOSTIC") && err.contains("EXPECTED DETAIL"),
        "{err}"
    );
    let diagnostics = db.finish(
        db.client(),
        &format!("\\set ON_ERROR_STOP off\n{query};\n\\echo :SQLSTATE :LAST_ERROR_MESSAGE"),
    );
    assert_eq!(diagnostics, "57014 DIAGNOSTIC");
}

#[test]
fn foreground_merge_read_cancel() {
    cancel_foreground_merge(false);
}

#[test]
fn foreground_merge_read_cancel_after_reset() {
    cancel_foreground_merge(true);
}

fn cancel_foreground_merge(reset: bool) {
    const CHANGED: &str = "SELECT id FROM docs WHERE body === 'changed' ORDER BY id";
    const UPSERT: &str = "INSERT INTO docs VALUES (1,'match changed','shoe','changed')
        ON CONFLICT (id) DO UPDATE SET body=EXCLUDED.body,category=EXCLUDED.category,
        note=docs.note || ' updated'";
    // An aborted upsert can leave its single dead tuple until VACUUM.
    const VISIBLE: &str =
        "SELECT segno FROM pdb.index_info('idx') WHERE visible AND num_docs>1 ORDER BY segno";
    let db = Cluster::configured("0", "0");
    wide_inputs(&db, INPUTS);
    if reset {
        db.sql(RESET);
    }
    let heap = || db.sql(&format!("{HEAP} SELECT * FROM docs ORDER BY id"));
    let indexed = || db.sql("SELECT * FROM docs WHERE body === 'match' ORDER BY id");
    let before = heap();
    let inputs = db.sql(VISIBLE);
    let bytes = db.number("SELECT sum(byte_size) FROM pdb.index_info('idx') WHERE visible");
    let layer = bytes * 3 / 4;
    db.sql(&format!(
        "ALTER INDEX idx SET(target_segment_count=1,layer_sizes='{layer} bytes')"
    ));
    let object = db.objects().pop().unwrap();
    let block = object.interior_blocks("fast").unwrap().next().unwrap();
    let (writer, _) = db.cancel_read(&object, block * BLOCK, UPSERT, Cancel::User, |pid| {
        assert_eq!(
            db.sql(&format!(
                "SELECT segno FROM pdb.merge_info('idx') WHERE pid={pid} ORDER BY segno"
            )),
            inputs
        );
    });
    assert!(heap() == before && indexed() == before);
    assert_eq!(db.sql(CHANGED), "");
    assert_eq!(db.sql(VISIBLE), inputs);
    assert_eq!(db.number("SELECT count(*) FROM pdb.merge_info('idx')"), 0);
    assert_eq!(db.number(MERGE), INPUTS);
    assert_eq!(
        db.number("SELECT num_docs FROM pdb.index_info('idx') WHERE visible AND num_docs>1"),
        INPUTS * PAYLOAD_ROWS
    );
    db.finish(writer, UPSERT);
    assert_eq!(
        db.sql("SELECT body,category,note FROM docs WHERE id=1"),
        "match changed|shoe|initial updated"
    );
    assert!(heap() == indexed());
    assert_eq!(db.sql(CHANGED), "1");
}
