// Copyright (c) 2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0

use s3_tests::*;
use serde_json::{Value, json};

const WORKERS: usize = 2;
const SEGMENTS: usize = WORKERS * 2;
const BATCH: usize = ROWS / SEGMENTS;
const AGE_GROUPS: usize = 100;
const POLL_SECONDS: f64 = 0.01;
const TOTAL: &str = "SELECT sum(id) FROM docs WHERE body === 'match'";
const NATIVE: &str =
    "SET paradedb.enable_custom_scan=off; SET paradedb.enable_aggregate_custom_scan=off;
    SET enable_bitmapscan=off; SET enable_seqscan=off;";

fn parallel_docs(budget: &str, remote: bool) -> Cluster {
    let db = Cluster::with_cache(budget);
    let placement = if remote {
        "s3_profile='test',s3_min_segment_size=0,"
    } else {
        ""
    };
    db.sql(&format!(
        "CREATE TABLE docs(id int PRIMARY KEY, body text, age int);
            CREATE INDEX idx ON docs USING paradedb(id, body, age)
            WITH({placement}mutable_segment_rows=0,
                 layer_sizes='0',background_layer_sizes='0')",
    ));
    for start in (0..ROWS).step_by(BATCH) {
        db.sql(&format!(
            "INSERT INTO docs SELECT i,'match '||md5(i::text),i%{AGE_GROUPS}
             FROM generate_series({},{}) i",
            start + 1,
            start + BATCH
        ));
    }
    db.sql("ANALYZE docs");
    db.bucket().clear();
    db
}

fn parallel_settings() -> String {
    format!(
        "SET max_parallel_workers_per_gather={WORKERS}; SET parallel_tuple_cost=0;
         SET parallel_setup_cost=0; SET paradedb.min_rows_per_worker=0;
         SET parallel_leader_participation=off; SET min_parallel_table_scan_size=0;
         SET min_parallel_index_scan_size=0;"
    )
}

fn worker_plan(settings: &str, query: &str, check: impl Fn(&Value)) {
    let db = parallel_docs("0", true);
    let result = db.sql(&format!(
        "{} {settings}
         EXPLAIN (ANALYZE, VERBOSE, BUFFERS, FORMAT JSON) {query};
         EXPLAIN (ANALYZE, FORMAT JSON) SELECT 1",
        parallel_settings()
    ));
    let mut plans = serde_json::Deserializer::from_str(&result).into_iter::<Value>();
    let plan = plans.next().unwrap().unwrap();
    let next = plans.next().unwrap().unwrap();
    assert!(next[0].get("S3 Planning").is_none(), "{next}");
    assert!(next[0].get("S3 Execution").is_none(), "{next}");
    check(&plan);
    assert!(!db.gets().is_empty());
    db.assert_downloads(std::slice::from_ref(&plan));
    let execution = &plan[0]["S3 Execution"];
    assert!(execution["Range Requests"].as_u64().unwrap() > 0, "{plan}");
    assert!(execution["Bytes Verified"].as_u64().unwrap() > 0, "{plan}");
    assert!(execution["Footer Decodes"].as_u64().unwrap() > 0, "{plan}");
}

#[test]
fn parallel_aggregate_downloads() {
    worker_plan(
        "SET paradedb.enable_aggregate_custom_scan=on;",
        TOTAL,
        |plan| {
            assert_eq!(
                plan[0]["Plan"]["Parallelism"]["Workers Launched"], WORKERS,
                "{plan}"
            );
        },
    );
}

#[test]
fn parallel_index_downloads() {
    worker_plan(NATIVE, TOTAL, assert_parallel_index);
}

#[test]
fn parallel_explain_scope_is_private() {
    let db = Cluster::new();
    let name = "pg_search.s3_explain_scope";
    assert_eq!(db.sql(&format!("SHOW {name}")), "0");
    assert_eq!(
        db.number(&format!(
            "SELECT count(*) FROM pg_settings WHERE name='{name}'"
        )),
        0
    );
    assert!(db.error(&format!("SET {name}=1")).contains(name));
    db.sql("CREATE ROLE reader");
    assert!(
        db.error(&format!("SET ROLE reader; SET {name}=1"))
            .contains(name)
    );
}

#[test]
fn nested_explain_in_worker_preserves_launch_scope() {
    let db = Cluster::new();
    let pids = db.sql(&format!(
        "{} CREATE TABLE seed(i int) WITH (parallel_workers={WORKERS});
         INSERT INTO seed SELECT generate_series(1,{PAYLOAD_ROWS});
         ANALYZE seed;
         CREATE FUNCTION check_worker_scope() RETURNS void LANGUAGE plpgsql PARALLEL SAFE AS $$
         BEGIN
             EXECUTE 'EXPLAIN ANALYZE SELECT 1';
             IF current_setting('pg_search.s3_explain_scope') <> '0' THEN
                 RAISE EXCEPTION 'parallel worker created its own EXPLAIN scope';
             END IF;
         END $$;
         CREATE FUNCTION worker_explain() RETURNS int LANGUAGE plpgsql PARALLEL SAFE AS $$
         BEGIN
             EXECUTE 'EXPLAIN ANALYZE SELECT check_worker_scope()';
             RETURN pg_backend_pid();
         END $$;
         SELECT pg_backend_pid();
         SELECT max(CASE WHEN i=1 THEN worker_explain() END) FROM seed",
        parallel_settings()
    ));
    let (leader, worker) = pids.split_once('\n').unwrap();
    assert_ne!(leader, worker);
}

#[test]
fn nested_explain_error_preserves_worker_downloads() {
    worker_plan(
        &format!(
            "{NATIVE}
             CREATE FUNCTION pg_temp.nested_explain(total bigint) RETURNS bigint
             LANGUAGE plpgsql PARALLEL RESTRICTED AS $$
             DECLARE scope text:=current_setting('pg_search.s3_explain_scope');
             BEGIN
                 EXECUTE 'EXPLAIN ANALYZE SELECT 1/0';
                 RAISE EXCEPTION 'expected division by zero';
             EXCEPTION WHEN division_by_zero THEN
                 IF scope='0' OR scope<>current_setting('pg_search.s3_explain_scope') THEN
                     RAISE EXCEPTION 'outer scope lost';
                 END IF;
                 RETURN total;
             END $$;"
        ),
        "SELECT pg_temp.nested_explain(sum(id)) FROM docs WHERE body === 'match'",
        assert_parallel_index,
    );
}

#[test]
fn workers_finish_during_nested_explain() {
    worker_plan(
        &format!(
            "{NATIVE}
             CREATE FUNCTION pg_temp.wait_for_workers() RETURNS void LANGUAGE plpgsql AS $$
             BEGIN
                 LOOP
                     PERFORM pg_stat_clear_snapshot();
                     EXIT WHEN NOT EXISTS (SELECT FROM pg_stat_activity
                         WHERE leader_pid=pg_backend_pid() AND backend_type='parallel worker');
                     PERFORM pg_sleep({POLL_SECONDS});
                 END LOOP;
             END $$;
             CREATE FUNCTION pg_temp.nested_explain(i int) RETURNS int
             LANGUAGE plpgsql PARALLEL RESTRICTED AS $$
             BEGIN
                 EXECUTE 'EXPLAIN ANALYZE SELECT pg_temp.wait_for_workers()';
                 RETURN i;
             END $$;"
        ),
        &format!(
            "SELECT pg_temp.nested_explain(id) FROM docs WHERE body === 'match' AND id%{BATCH}=1"
        ),
        assert_parallel_index,
    );
}

#[test]
fn worker_first_read_during_nested_explain() {
    const GATE: i64 = 1;
    let db = parallel_docs("0", true);
    db.sql(&format!(
        "CREATE TABLE seed(i int) WITH (parallel_workers={WORKERS});
         INSERT INTO seed SELECT generate_series(1,{PAYLOAD_ROWS});
         ANALYZE seed;
         CREATE FUNCTION late_read() RETURNS boolean LANGUAGE plpgsql STABLE PARALLEL SAFE AS $$
         BEGIN
             WHILE NOT EXISTS (SELECT FROM pg_locks WHERE locktype='advisory' AND objid={GATE} AND granted) LOOP
                 PERFORM pg_sleep({POLL_SECONDS});
             END LOOP;
             PERFORM id FROM docs WHERE body === 'match';
             RETURN false;
         END $$;
         CREATE FUNCTION release_worker() RETURNS void LANGUAGE plpgsql AS $$
         BEGIN
             PERFORM pg_advisory_xact_lock({GATE});
             LOOP
                 PERFORM pg_stat_clear_snapshot();
                 EXIT WHEN NOT EXISTS (SELECT FROM pg_stat_activity
                     WHERE leader_pid=pg_backend_pid() AND backend_type='parallel worker');
                 PERFORM pg_sleep({POLL_SECONDS});
             END LOOP;
         END $$;
         CREATE FUNCTION inner_plan(i int) RETURNS int LANGUAGE plpgsql PARALLEL RESTRICTED AS $$
         DECLARE result jsonb;
         BEGIN
             EXECUTE 'EXPLAIN (ANALYZE, FORMAT JSON) SELECT release_worker()' INTO result;
             IF result->0 ?| ARRAY['S3 Planning','S3 Execution'] THEN
                 RAISE EXCEPTION 'local plan captured outer worker downloads: %', result;
             END IF;
             RETURN i;
         END $$"
    ));
    let plan = db.json(&format!(
        "{} {NATIVE} SET enable_seqscan=on; SET synchronize_seqscans=off;
         EXPLAIN (ANALYZE, VERBOSE, FORMAT JSON)
         SELECT inner_plan(i) FROM seed WHERE CASE WHEN i=1 THEN late_read() ELSE i={PAYLOAD_ROWS} END",
        parallel_settings()
    ));
    assert!(
        nodes(&plan)
            .iter()
            .any(|n| n["Workers Launched"] == WORKERS),
        "{plan}"
    );
    assert!(!db.gets().is_empty());
    db.assert_downloads(&[plan]);
}

#[test]
fn serial_explain_scopes_leave_room_for_parallel_workers() {
    let db = parallel_docs("0", true);
    let plan = db.json(&format!(
        "{} {NATIVE}
         CREATE FUNCTION pg_temp.nest(depth int) RETURNS void LANGUAGE plpgsql AS $$
         DECLARE result jsonb;
         BEGIN
             IF depth = 0 THEN
                 IF (SELECT count(*) FROM pg_locks WHERE locktype='advisory'
                     AND pid=pg_backend_pid() AND granted) <= current_setting('max_worker_processes')::int THEN
                     RAISE EXCEPTION 'serial scopes did not saturate worker capacity';
                 END IF;
                 EXECUTE $query$EXPLAIN (ANALYZE, FORMAT JSON) {TOTAL}$query$ INTO result;
                 PERFORM set_config('probe.innermost', result::text, true);
             ELSE
                 PERFORM pg_advisory_xact_lock(depth);
                 EXECUTE format('EXPLAIN (ANALYZE, FORMAT JSON) SELECT pg_temp.nest(%s)', depth-1)
                     INTO result;
                 IF result->0 ?| ARRAY['S3 Planning','S3 Execution'] THEN
                     RAISE EXCEPTION 'serial scope captured nested reads: %', result;
                 END IF;
             END IF;
         END $$;
         SELECT pg_temp.nest(current_setting('max_worker_processes')::int+1);
         SELECT current_setting('probe.innermost')",
        parallel_settings()
    ));
    assert_parallel_index(&plan);
    assert!(!db.gets().is_empty());
    db.assert_downloads(&[plan]);
}

#[test]
fn pending_parallel_reports_survive_nested_statements() {
    let db = parallel_docs("0", true);
    let depth = db.number("SHOW max_worker_processes") + 1;
    let result = db.sql(&format!(
        "{} {NATIVE}
         CREATE TEMP TABLE reports(plan jsonb);
         CREATE FUNCTION require_worker(i int, leader int) RETURNS boolean LANGUAGE plpgsql PARALLEL SAFE AS $$
         BEGIN
             IF leader=pg_backend_pid() THEN RAISE EXCEPTION 'leader read row %', i; END IF;
             RETURN true;
         END $$;
         CREATE FUNCTION pg_temp.nest(depth int) RETURNS void LANGUAGE plpgsql AS $$
         DECLARE result jsonb; leader int := pg_backend_pid();
         BEGIN
             PERFORM id FROM docs WHERE body === 'match' AND require_worker(id,leader);
             IF NOT FOUND THEN RAISE EXCEPTION 'no rows read at depth %', depth; END IF;
             IF depth>0 THEN
                 EXECUTE format('EXPLAIN (ANALYZE, FORMAT JSON) SELECT pg_temp.nest(%s)', depth-1)
                     INTO result;
                 INSERT INTO reports VALUES(result);
             END IF;
         END $$;
         EXPLAIN (ANALYZE, FORMAT JSON) SELECT pg_temp.nest({depth});
         SELECT plan FROM reports",
        parallel_settings()
    ));
    let plans = serde_json::Deserializer::from_str(&result)
        .into_iter::<Value>()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(plans.len(), depth + 1);
    db.assert_downloads(&plans);
    for plan in plans {
        assert!(plan[0]["S3 Execution"]["Range Requests"].as_u64().unwrap() > 0);
    }
}

#[test]
fn caught_worker_error_reports_downloads() {
    let db = parallel_docs("0", true);
    let plan = db.json(&format!(
        "{} {NATIVE} SET max_parallel_workers=1;
         CREATE FUNCTION pg_temp.catch_worker_error() RETURNS void LANGUAGE plpgsql AS $$
         DECLARE origin text;
         BEGIN
             PERFORM id FROM docs WHERE body === 'match' AND 1/(id-id)>0;
             RAISE EXCEPTION 'expected division by zero';
         EXCEPTION WHEN division_by_zero THEN
             GET STACKED DIAGNOSTICS origin = PG_EXCEPTION_CONTEXT;
             IF position('parallel worker' in origin)=0 THEN RAISE; END IF;
         END $$;
         EXPLAIN (ANALYZE, VERBOSE, FORMAT JSON) SELECT pg_temp.catch_worker_error()",
        parallel_settings()
    ));
    assert!(!db.gets().is_empty());
    db.assert_downloads(&[plan]);
}

fn assert_parallel_index(plan: &Value) {
    assert!(
        nodes(plan).iter().any(|n| n["Workers Launched"] == WORKERS),
        "{plan}"
    );
    assert!(
        nodes(plan)
            .iter()
            .any(|n| n["Index Name"] == "idx" && n["Parallel Aware"] == true),
        "{plan}"
    );
}

fn synonym_plan(remote_docs: bool, settings: &str) -> (Cluster, Value) {
    let db = parallel_docs("0", remote_docs);
    db.sql(
        "CREATE TABLE synonyms(rule pdb.synonym_rule NOT NULL);
                INSERT INTO synonyms VALUES ('find, match');
                CREATE INDEX synonym_idx ON synonyms USING paradedb(rule)
                WITH(mutable_segment_rows=0,s3_profile='test',s3_min_segment_size=0)",
    );
    db.bucket().clear();
    let plan = db.json(&format!(
        "{} {settings} EXPLAIN (ANALYZE, VERBOSE, FORMAT JSON)
             SELECT sum(id) FROM docs WHERE body ||| pdb.expand_with_index('find','synonym_idx')",
        parallel_settings()
    ));
    (db, plan)
}

fn remote_synonyms(remote_docs: bool) {
    let (db, plan) = synonym_plan(remote_docs, NATIVE);
    assert_parallel_index(&plan);
    assert!(
        nodes(&plan).iter().any(|n| n["Index Name"] == "idx"
            && n["Parallel Aware"] == true
            && n["Actual Rows"].as_f64().unwrap() > 0.0),
        "{plan}"
    );
    assert!(!db.gets().is_empty());
    db.assert_downloads(&[plan]);
}

#[test]
fn parallel_custom_scan_reports_remote_synonyms() {
    let (db, plan) = synonym_plan(false, "SET paradedb.enable_aggregate_custom_scan=off;");
    assert!(
        nodes(&plan)
            .iter()
            .any(|n| n["Workers Launched"] == WORKERS),
        "{plan}"
    );
    assert!(
        nodes(&plan).iter().any(|n| n["Index"] == "idx"
            && n["Parallel Aware"] == true
            && n["Actual Rows"].as_f64().unwrap() > 0.0),
        "{plan}"
    );
    assert!(!db.gets().is_empty());
    db.assert_downloads(&[plan]);
}

#[test]
fn native_workers_report_remote_synonyms_for_local_docs() {
    remote_synonyms(false);
}

#[test]
fn native_workers_report_remote_synonyms_for_remote_docs() {
    remote_synonyms(true);
}

#[test]
fn native_workers_report_private_inner_index() {
    let db = parallel_docs("0", false);
    db.sql(&format!(
        "CREATE TABLE aux (id int PRIMARY KEY, body text, age int);
        INSERT INTO aux SELECT i, 'find', i%{AGE_GROUPS} FROM generate_series(1,{AGE_GROUPS}) i;
        CREATE INDEX aux_idx ON aux USING paradedb(id,body,age)
        WITH(mutable_segment_rows=0,s3_profile='test',s3_min_segment_size=0);
        ALTER TABLE aux SET(parallel_workers=0);
        ANALYZE aux"
    ));
    db.bucket().clear();
    let plan = db.json(&format!(
        "{} {NATIVE} SET paradedb.enable_join_custom_scan=off; SET enable_mergejoin=off;
         SET enable_nestloop=off; SET enable_parallel_hash=off;
         EXPLAIN (ANALYZE, VERBOSE, FORMAT JSON)
         SELECT sum(a.id) FROM docs a JOIN aux b ON a.age=b.age
         WHERE a.body === 'match' AND b.body === 'find'",
        parallel_settings()
    ));
    assert_parallel_index(&plan);
    assert!(
        nodes(&plan).iter().any(|n| n["Index Name"] == "aux_idx"
            && n["Parallel Aware"] == false
            && n["Actual Rows"].as_f64().unwrap() > 0.0),
        "{plan}"
    );
    assert!(!db.gets().is_empty());
    db.assert_downloads(&[plan]);
}

#[test]
fn parallel_seq_scan_reports_private_inner_index() {
    private_inner(NATIVE, "Index Name");
}

#[test]
fn parallel_seq_scan_reports_private_inner_custom_scan() {
    private_inner(
        "SET paradedb.enable_aggregate_custom_scan=off; SET enable_bitmapscan=off; SET enable_seqscan=off;",
        "Index",
    );
}

fn private_inner(settings: &str, index_key: &str) {
    let db = parallel_docs("0", true);
    let outer_rows = ROWS * AGE_GROUPS;
    db.sql(&format!(
        "CREATE TABLE outer_rows(age int) WITH (parallel_workers={WORKERS});
         INSERT INTO outer_rows SELECT i%{AGE_GROUPS} FROM generate_series(1,{outer_rows}) i;
         ALTER TABLE docs SET(parallel_workers=0);
         ANALYZE outer_rows"
    ));
    db.bucket().clear();
    let plan = db.json(&format!(
        "{} {settings} SET paradedb.enable_join_custom_scan=off; SET enable_mergejoin=off;
         SET enable_nestloop=off; SET enable_parallel_hash=off;
         EXPLAIN (ANALYZE, VERBOSE, FORMAT JSON)
         SELECT sum(b.id) FROM outer_rows a JOIN docs b ON a.age=b.age WHERE b.body === 'match'",
        parallel_settings()
    ));
    let gather = nodes(&plan)
        .into_iter()
        .find(|n| n["Node Type"] == "Gather" && n["Workers Launched"] == WORKERS)
        .unwrap_or_else(|| panic!("{plan}"));
    let subtree = json!([{"Plan": gather}]);
    let children = nodes(&subtree);
    assert!(
        children.iter().any(|n| n["Node Type"] == "Seq Scan"
            && n["Relation Name"] == "outer_rows"
            && n["Parallel Aware"] == true
            && n["Actual Rows"].as_f64().unwrap() > 0.0),
        "{plan}"
    );
    assert!(
        children.iter().any(|n| n[index_key] == "idx"
            && (index_key != "Index" || n["Custom Plan Provider"] == "ParadeDB Base Scan")
            && n["Parallel Aware"] == false
            && n["Actual Loops"].as_f64().unwrap() > 0.0
            && n["Actual Rows"].as_f64().unwrap() > 0.0),
        "{plan}"
    );
    assert!(!db.gets().is_empty());
    db.assert_downloads(&[plan]);
}

#[test]
fn recursive_estimates_report_downloads() {
    let db = Cluster::new();
    db.create(PAYLOAD_ROWS, true, 0);
    db.bucket().clear();
    let plan = db.json(
        "SET paradedb.explain_recursive_estimates=on;
         EXPLAIN (ANALYZE, VERBOSE, FORMAT JSON)
         SELECT id FROM docs WHERE body === 'match' AND category='shoe' LIMIT 1",
    );
    assert!(nodes(&plan).iter().any(|n| n["Index"] == "idx"), "{plan}");
    assert!(!db.gets().is_empty());
    db.assert_downloads(&[plan]);
}

#[test]
fn native_parallel_reuse_reports_only_warm_hits() {
    let db = parallel_docs(BUDGET, true);
    let explain = format!("EXPLAIN (ANALYZE, BUFFERS OFF, FORMAT JSON) {TOTAL}");
    let output = db.sql(&format!(
        "{} {NATIVE} {explain}; {explain}",
        parallel_settings()
    ));
    let plans: Vec<Value> = serde_json::Deserializer::from_str(&output)
        .into_iter()
        .map(Result::unwrap)
        .collect();
    assert_eq!(plans.len(), 2);
    for plan in &plans {
        assert!(
            nodes(plan).iter().any(|n| n["Workers Launched"] == WORKERS),
            "{plan}"
        );
    }
    db.assert_downloads(&plans);
    assert!(!db.gets().is_empty());
    let warm = &plans[1][0]["S3 Execution"];
    assert!(warm["Cache Hits"].as_u64().unwrap() > 0, "{plans:?}");
    assert_eq!(warm["Range Requests"], 0);
    assert_eq!(warm["Bytes Downloaded"], 0);
}

#[test]
fn mpp_join_downloads() {
    worker_plan(
        "SET paradedb.enable_join_custom_scan=on; SET paradedb.mpp_min_rows=0;",
        "SELECT a.id,b.id FROM docs a JOIN docs b ON a.age=b.age
         WHERE a.body === 'match' ORDER BY a.id,b.id LIMIT 10",
        |plan| {
            assert_eq!(
                plan[0]["Plan"]["Custom Plan Provider"], "ParadeDB Join Scan",
                "{plan}"
            );
            assert!(
                plan[0]["Plan"]["MPP Launch"]
                    .as_str()
                    .unwrap()
                    .starts_with(&format!("workers={WORKERS} ")),
                "{plan}"
            );
        },
    );
}

#[test]
fn distinct_nested_groups_are_summed_once() {
    let plan = json!([{
        "S3 Planning": {"Range Requests": 1},
        "Plan": {"Plans": [
            {"S3 Planning": {"Range Requests": 1}, "S3 Execution": {"Range Requests": 2}},
            {"S3 Execution": {"Range Requests": 3}, "S3": {"Range Requests": 4}}
        ]}
    }]);
    assert_eq!(total_s3(&plan, "Range Requests"), 1 + 2 + 3 + 4);
}

#[test]
fn nested_statement_groups_reconcile() {
    let db = Cluster::new();
    db.create(ROWS, true, 0);
    db.bucket().clear();
    let mut plan = db.json(&format!(
        "SET paradedb.enable_aggregate_custom_scan=on;
         EXPLAIN (ANALYZE, FORMAT JSON) {TOTAL}"
    ));
    assert!(!db.gets().is_empty());
    db.assert_downloads(std::slice::from_ref(&plan));
    for phase in ["S3 Planning", "S3 Execution"] {
        plan[0]["Plan"][phase] = plan[0][phase].clone();
    }
    db.assert_downloads(std::slice::from_ref(&plan));
    for phase in ["S3 Planning", "S3 Execution"] {
        plan[0].as_object_mut().unwrap().remove(phase).unwrap();
    }
    db.assert_downloads(&[plan]);
}
