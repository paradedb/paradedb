// Copyright (c) 2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0

use s3_tests::*;
use serde_json::{Deserializer, Value, from_slice, json};
use std::collections::BTreeMap;
use std::process::{Command, Output};
use std::time::{Duration, Instant};
use std::{env, fs, thread};

fn benchmark_cluster() -> Cluster {
    let db = Cluster::with_cache(BUDGET);
    let mut profiles = db.json("SHOW paradedb.s3_profiles");
    profiles["bench"] = profiles["test"].clone();
    db.restart_with(&format!("paradedb.s3_profiles='{profiles}'"));
    db
}

fn experiment(db: &Cluster, mode: &str, workload: &str, args: &[&str]) -> Output {
    output(
        Command::new("node")
            .arg("../../benchmarks/s3/experiment.mjs")
            .args(args)
            .env("PGHOST", db.root())
            .env("PGPORT", "5432")
            .env("PGUSER", "postgres")
            .env_remove("PGHOSTADDR")
            .env_remove("PGSERVICE")
            .env_remove("SEGMENT_DOCKER")
            .env("SEGMENT_PREFIX", "experiment/test")
            .env("SEGMENT_OUTPUT", db.root())
            .env("SEGMENT_WORKLOAD", workload)
            .env("BENCH_URL", "postgres")
            .env("SEGMENT_MODE", mode),
    )
    .unwrap()
}

fn run_experiment(db: &Cluster, mode: &str, args: &[&str]) {
    let result = experiment(db, mode, "", args);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[test]
fn verify_segment_evidence() {
    for mode in ["local", "s3"] {
        let db = benchmark_cluster();
        db.create(ROWS, false, 0);
        if mode == "s3" {
            db.sql("ALTER INDEX idx SET (s3_profile='bench',s3_min_segment_size=0)");
            wait_until(TIMEOUT, || {
                assert_eq!(db.count(), ROWS);
                !db.gets().is_empty()
            });
        }
        db.restart_with("");
        db.bucket().clear();
        run_experiment(&db, mode, &["probe"]);
        let report: Value =
            from_slice(&fs::read(db.root().join("placement.json")).unwrap()).unwrap();
        assert_eq!(report["scans"][0]["name"], "idx");
        let scan = &report["scans"][0];
        let cold = &scan["cold"];
        assert_eq!(cold["requests"], db.gets().len());
        assert_eq!(cold["bytes"], db.bucket().downloaded);
        assert_eq!(scan["warm"]["requests"], 0);
        assert_eq!(cold["planning"]["ms"], cold["plan"]["Planning Time"]);
        assert_eq!(cold["execution"]["ms"], cold["plan"]["Execution Time"]);
        for probe in [cold, &scan["warm"]] {
            assert!(probe["client_ms"].as_f64().unwrap() > probe["ms"].as_f64().unwrap());
        }
        assert_eq!(scan["ids"], "1\n2\n3\n4\n5\n6\n7\n8\n9\n10");
    }
}

const QUERY_TIMEOUT_MS: usize = 1_000;

fn benchmark_queries(db: &Cluster, queries: &[(&str, &str)]) -> Output {
    let dataset = db.root().join("datasets/probe");
    fs::create_dir_all(dataset.join("queries")).unwrap();
    fs::create_dir_all(dataset.join("indexes")).unwrap();
    fs::write(dataset.join("indexes/idx.sql"), "").unwrap();
    fs::write(
        dataset.join("config.toml"),
        format!("sampling_seed=1\ntables=[]\n[root_table]\nname='docs'\nprimary_key='id'\n[indexes.idx]\nstatement_timeout_ms={QUERY_TIMEOUT_MS}"),
    )
    .unwrap();
    for (name, sql) in queries {
        fs::write(dataset.join(format!("queries/{name}.sql")), sql).unwrap();
    }
    output(
        Command::new(env::var_os("BENCHMARKS_BIN").unwrap())
            .current_dir(db.root())
            .env("SEGMENT_MODE", "s3")
            .args(["benchmark", "--url"])
            .arg(format!(
                "postgresql://postgres@localhost:5432/postgres?host={}",
                db.root().display()
            ))
            .args([
                "--dataset",
                "probe",
                "--index",
                "idx",
                "--output",
                "json",
                "--skip-index",
                "--runs",
                "1",
                "--clear-caches",
                "false",
                "--vacuum",
                "false",
            ]),
    )
    .unwrap()
}

fn timed_cluster() -> Cluster {
    let db = Cluster::with_cache(BUDGET);
    db.restart_with("shared_preload_libraries='pg_search,pg_stat_statements'\npg_stat_statements.track_planning=on");
    db.sql("CREATE EXTENSION pg_stat_statements");
    db.create(ROWS, true, 0);
    db.sql("VACUUM ANALYZE docs");
    db.restart_with("");
    db.bucket().clear();
    db
}

fn results(db: &Cluster, output: Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    from_slice(&fs::read(db.root().join("results_probe_idx.json")).unwrap()).unwrap()
}

#[test]
#[ignore = "requires an absolute BENCHMARKS_BIN path"]
fn query_id_explain_records_first_access() {
    let db = timed_cluster();
    let rows = results(&db, benchmark_queries(&db, &[("lookup", QUERY)]));
    assert_eq!(rows[0]["replay"]["sample"][0]["values"], json!(["1"]));
    let first = &rows[0]["query_id_explain"];
    assert!(first["client_ms"].as_f64().unwrap() > 0.);
    assert!(first["planning"]["Range Requests"].as_u64().unwrap() > 0);
    assert!(first["planning"]["Bytes Downloaded"].as_u64().unwrap() > 0);
    assert!(
        first["planning"]["Bytes Downloaded"].as_u64().unwrap() <= db.bucket().downloaded as u64
    );
}

#[test]
#[ignore = "requires an absolute BENCHMARKS_BIN path"]
fn query_id_explain_stops_on_corruption() {
    let db = timed_cluster();
    db.bucket().corrupt = true;
    let result = benchmark_queries(&db, &[("bad", QUERY)]);
    assert!(!result.status.success());
    let error = String::from_utf8_lossy(&result.stderr);
    assert!(
        error.contains("checksum") || error.contains("hash"),
        "{error}"
    );
}

#[test]
#[ignore = "requires an absolute BENCHMARKS_BIN path"]
fn diagnostic_explain_error_is_fatal() {
    let db = timed_cluster();
    db.sql(
        "CREATE FUNCTION check_scan() RETURNS int VOLATILE LANGUAGE plpgsql AS $$
        BEGIN
            IF starts_with(current_query(), 'EXPLAIN (ANALYZE') THEN
                RAISE EXCEPTION 'checksum mismatch';
            END IF;
            RETURN 42;
        END $$",
    );
    let run = benchmark_queries(&db, &[("bad", "SELECT check_scan()")]);
    assert!(!run.status.success());
    assert!(String::from_utf8_lossy(&run.stderr).contains("checksum mismatch"));
}

#[test]
#[ignore = "requires an absolute BENCHMARKS_BIN path"]
fn replay_tracks_each_projection_independently() {
    let db = timed_cluster();
    let rows = results(
        &db,
        benchmark_queries(
            &db,
            &[
                ("base", "SELECT 1 AS id, 1 AS score, 'a' AS v"),
                ("ids", "SELECT 2 AS id, 1 AS score, 'a' AS v"),
                ("scores", "SELECT 1 AS id, 2 AS score, 'a' AS v"),
                ("values", "SELECT 1 AS id, 1 AS score, 'b' AS v"),
            ],
        ),
    );
    for row in &rows.as_array().unwrap()[1..] {
        for key in ["ids", "scores", "values"] {
            assert_eq!(
                row["replay"][key] != rows[0]["replay"][key],
                row["name"] == key,
                "{row}"
            );
        }
    }
}

#[test]
#[ignore = "requires an absolute BENCHMARKS_BIN path"]
fn replay_tracks_id_associations_beyond_sample() {
    const SAMPLE_ROWS: usize = 100;
    let db = timed_cluster();
    db.sql(&format!(
        "CREATE VIEW pairs AS
         SELECT 1 AS id, 0 AS peer, 0 AS score, 0 AS v FROM generate_series(1, {SAMPLE_ROWS})
         UNION ALL VALUES (1, 1, 1, 1), (1, 2, -1, -1)"
    ));
    let rows = results(
        &db,
        benchmark_queries(
            &db,
            &[
                (
                    "base",
                    "SELECT id, peer AS id, score, v FROM pairs ORDER BY peer",
                ),
                (
                    "order",
                    "SELECT id, peer AS id, score, v FROM pairs ORDER BY peer DESC",
                ),
                (
                    "scores",
                    "SELECT id, peer AS id, -score AS score, v FROM pairs ORDER BY peer",
                ),
                (
                    "values",
                    "SELECT id, peer AS id, score, -v AS v FROM pairs ORDER BY peer",
                ),
            ],
        ),
    );
    let base = &rows[0]["replay"];
    assert_eq!(base["sample"].as_array().unwrap().len(), SAMPLE_ROWS);
    for row in &rows.as_array().unwrap()[1..] {
        let replay = &row["replay"];
        assert_ne!(row["answer"], rows[0]["answer"]);
        if row["name"] != "order" {
            assert_eq!(replay["sample"], base["sample"]);
        }
        for key in ["ids", "scores", "values"] {
            assert_eq!(replay[key], base[key]);
        }
        assert_eq!(
            replay["id_scores"] != base["id_scores"],
            row["name"] == "scores"
        );
        assert_eq!(
            replay["id_values"] != base["id_values"],
            row["name"] == "values"
        );
    }
}

#[test]
#[ignore = "requires an absolute BENCHMARKS_BIN path"]
fn replay_recognizes_pdb_score_with_duplicate_ids() {
    let db = timed_cluster();
    let rows = results(
        &db,
        benchmark_queries(
            &db,
            &[
                ("base", "SELECT 1 AS id, 2 AS id, 3 AS pdb_score, 'a' AS v"),
                ("other", "SELECT 1 AS id, 2 AS id, 4 AS pdb_score, 'a' AS v"),
            ],
        ),
    );
    let first = &rows[0]["replay"];
    let second = &rows[1]["replay"];
    assert_eq!(first["columns"], json!(["id", "id", "pdb_score", "v"]));
    assert_ne!(first["scores"], second["scores"]);
    assert_eq!(first["ids"], second["ids"]);
    assert_eq!(first["values"], second["values"]);
}

#[test]
#[ignore = "requires an absolute BENCHMARKS_BIN path"]
fn replay_flags_transient_row_count_change() {
    let db = timed_cluster();
    db.sql("CREATE SEQUENCE probe_runs");
    let rows = results(
        &db,
        benchmark_queries(
            &db,
            &[(
                "changes",
                "SELECT generate_series(1, CASE WHEN nextval('probe_runs') = 2 THEN 2 ELSE 1 END) AS id",
            )],
        ),
    );
    let changes = &rows[0]["unstable_rows"];
    assert_eq!(changes["runs"][0], 1);
    assert_eq!(changes["runs"][1], 2);
    assert_eq!(changes["runs"][2], 1);
    assert_eq!(changes["replay"], 1);
    assert_eq!(rows[0]["replay"]["rows"], 1);
}

#[test]
#[ignore = "requires an absolute BENCHMARKS_BIN path"]
fn replay_row_count_change_keeps_evidence_and_continues() {
    let db = timed_cluster();
    db.sql(
        "CREATE FUNCTION result_size() RETURNS int VOLATILE LANGUAGE plpgsql AS $$
        BEGIN
            IF starts_with(current_query(), 'EXPLAIN (ANALYZE') THEN
                PERFORM set_config('probe.replayed', 'true', false);
                RETURN 1;
            END IF;
            RETURN CASE WHEN current_setting('probe.replayed', true) = 'true' THEN 2 ELSE 1 END;
        END $$",
    );
    let run = benchmark_queries(
        &db,
        &[
            ("changes", "SELECT generate_series(1, result_size()) AS id"),
            ("next", "SELECT 42"),
        ],
    );
    let stderr = String::from_utf8_lossy(&run.stderr).into_owned();
    let rows = results(&db, run);
    assert!(stderr.contains("::warning::") && stderr.contains("changes"));
    let changes = &rows[0]["unstable_rows"];
    assert_eq!(changes["runs"][0], 1);
    assert_eq!(changes["replay"], 2);
    assert_eq!(rows[0]["replay"]["sample"][1]["values"], json!(["2"]));
    assert_eq!(rows[0]["answer"].as_str().unwrap().len(), 64);
    assert_eq!(rows[1]["name"], "next");
    assert!(rows[1]["unstable_rows"].is_null());
    assert_eq!(rows[1]["answer"].as_str().unwrap().len(), 64);
}

#[test]
#[ignore = "requires an absolute BENCHMARKS_BIN path"]
fn timeout_during_constant_folding_continues_benchmark() {
    let db = timed_cluster();
    db.sql(
        "CREATE FUNCTION blocked() RETURNS int IMMUTABLE LANGUAGE plpgsql AS $$
        BEGIN PERFORM pg_sleep(10); RETURN 1; END $$",
    );
    let rows = results(
        &db,
        benchmark_queries(
            &db,
            &[("blocked", "SELECT blocked()"), ("next", "SELECT 42")],
        ),
    );
    assert_eq!(rows[0]["query_id_explain"]["timed_out"], true);
    assert_eq!(rows[1]["name"], "next");
    assert_eq!(rows[1]["answer"].as_str().unwrap().len(), 64);
}

#[test]
#[ignore = "requires an absolute BENCHMARKS_BIN path"]
fn query_id_explain_timeout_does_not_skip_next_query() {
    let db = timed_cluster();
    db.store.read.pause();
    let result = thread::scope(|scope| {
        let run =
            scope.spawn(|| benchmark_queries(&db, &[("blocked", QUERY), ("next", "SELECT 42")]));
        db.store.read.wait();
        let result = run.join().unwrap();
        db.store.read.release();
        result
    });
    let rows = results(&db, result);
    assert_eq!(rows[0]["range"], "timed out");
    assert_eq!(rows[0]["value"], QUERY_TIMEOUT_MS as f64);
    assert_eq!(rows[0]["query_id_explain"]["timed_out"], true);
    assert!(rows[0]["answer"].is_null());
    assert_eq!(rows[1]["name"], "next");
    assert_eq!(rows[1]["answer"].as_str().unwrap().len(), 64);
}

#[test]
#[ignore = "requires an absolute BENCHMARKS_BIN path"]
fn replay_distinguishes_nested_order_duplicates_ids_scores_and_values() {
    let db = timed_cluster();
    let queries = [
        (
            "a",
            "SELECT id, id+1 AS id, 1.0 AS score, 'a' AS v FROM (VALUES (1),(1),(2)) t(id) ORDER BY id+1",
        ),
        (
            "b",
            "SELECT id, id+1 AS id, 1.0 AS score, 'a' AS v FROM (VALUES (2),(1),(1)) t(id) ORDER BY id+1 DESC",
        ),
        (
            "c",
            "SELECT * FROM (SELECT id FROM (VALUES (1),(1),(2)) t(id) ORDER BY id) x",
        ),
        (
            "d",
            "SELECT * FROM (SELECT id FROM (VALUES (1),(1),(2)) t(id) ORDER BY id DESC) x",
        ),
        (
            "e",
            "SELECT id, row_number() OVER (ORDER BY id) FROM (VALUES (1),(2)) t(id)",
        ),
        (
            "join_permissioned_search_03pct - default",
            "SELECT p.id, 1.0 AS relevance FROM (VALUES (3),(1),(2)) p(id) ORDER BY relevance DESC LIMIT 2",
        ),
        (
            "pairs",
            "SELECT * FROM (VALUES (1, 1, 'a'), (1, 2, 'b')) t(id, score, v)",
        ),
        (
            "swapped",
            "SELECT * FROM (VALUES (1, 2, 'a'), (1, 1, 'b')) t(id, score, v)",
        ),
    ];
    let rows = results(&db, benchmark_queries(&db, &queries));
    let a = &rows[0]["replay"];
    assert_eq!(a["ordered"], true);
    assert_eq!(a["rows"], 3);
    assert_eq!(a["distinct_rows"], 2);
    assert_eq!(a["columns"], json!(["id", "id", "score", "v"]));
    assert_eq!(a["sample"][0]["values"], json!(["1", "2", "1.0", "a"]));
    assert_ne!(rows[0]["answer"], rows[1]["answer"]);
    assert_eq!(a["multiset"], rows[1]["replay"]["multiset"]);
    assert_ne!(rows[2]["replay"]["sequence"], rows[3]["replay"]["sequence"]);
    assert_eq!(rows[2]["answer"], rows[3]["answer"]);
    assert_eq!(rows[4]["replay"]["ordered"], false);
    let supplemental = &rows[5]["replay"]["supplemental"];
    assert_eq!(supplemental["sample"][0]["values"][0], "1");
    assert_eq!(supplemental["sample"][1]["values"][0], "2");
    assert_eq!(rows[5]["replay"]["sample"][0]["values"][0], "3");
    let pairs = &rows[6]["replay"];
    let swapped = &rows[7]["replay"];
    assert_ne!(pairs["multiset"], swapped["multiset"]);
    for field in ["ids", "scores", "values", "id_scores", "id_values"] {
        assert!(pairs[field].is_string());
        assert_eq!(pairs[field], swapped[field]);
    }
}

fn suite_sql<'a>(fixture: &'a str, name: &str) -> &'a str {
    let prefix = format!("[server.{name}]\nsql = \"\"\"");
    fixture
        .split_once(&prefix)
        .unwrap()
        .1
        .split_once("\"\"\"")
        .unwrap()
        .0
}

#[test]
#[ignore = "requires an absolute STRESSGRES_BIN path and auto_explain"]
fn background_merge_cutoffs() {
    const DURATION: Duration = Duration::from_secs(10);
    const SAMPLE_INTERVAL: Duration = Duration::from_millis(100);
    const FIXTURE: &str = "../../stressgres/suites/background-merge.toml";
    for cutoff in ["suite", "suite-default"] {
        let db = benchmark_cluster();
        db.restart_with(
            "paradedb.s3_cache_size='64MB'
            session_preload_libraries='auto_explain'
            auto_explain.log_format='json'
            auto_explain.log_analyze=on
            auto_explain.log_timing=off
            auto_explain.log_buffers=on",
        );
        let root = db.root().to_str().unwrap();
        run_experiment(&db, "s3", &[cutoff, FIXTURE, root]);
        let path = db.root().join("suite.toml");
        let suite = fs::read_to_string(&path).unwrap();
        let setup = Instant::now();
        db.sql(suite_sql(&suite, "setup"));
        let setup_ms = setup.elapsed().as_millis();
        let initial = db.objects().len();
        assert!(initial > 0);
        let setup_upload_us = db.bucket().upload_time.as_micros();
        let setup_head_us = db.bucket().head_time.as_micros();
        db.bucket().clear();

        let host = root.replace('/', "%2F");
        let (_, jobs) = suite.split_once("[server.setup]").unwrap();
        fs::write(&path, format!(
            "[[server]]\nname='Primary'\n[server.style.With]\nconnection_string='postgresql://postgres@{host}:5432/postgres?application_name=write_probe&options=-c%20auto_explain.log_min_duration%3D0'\n[server.setup]{jobs}"
        )).unwrap();
        let counts = db.root().join("operations.json");
        let mut samples = 0;
        let mut activity = BTreeMap::new();
        thread::scope(|scope| {
            let run = scope.spawn(|| {
                output(
                    Command::new(env::var_os("STRESSGRES_BIN").unwrap())
                        .env("STRESSGRES_OPERATIONS", &counts)
                        .arg("headless")
                        .arg(&path)
                        .args([
                            "--skip-setup",
                            "--runtime",
                            &DURATION.as_millis().to_string(),
                        ])
                        .arg("--log-file")
                        .arg(db.root().join("stress.log")),
                )
                .unwrap()
            });
            while !run.is_finished() {
                let states = db.sql(
                    "SELECT coalesce(wait_event_type || '/' || wait_event, 'running')
                    FROM pg_stat_activity WHERE state='active' AND application_name='write_probe'",
                );
                for state in states.lines() {
                    *activity.entry(state.to_owned()).or_insert(0) += 1;
                }
                samples += 1;
                thread::sleep(SAMPLE_INTERVAL);
            }
            let result = run.join().unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
        });
        let operations: Vec<Value> = from_slice(&fs::read(counts).unwrap()).unwrap();
        assert!(
            !operations.is_empty()
                && operations
                    .iter()
                    .all(|job| job["completed"].as_u64().unwrap() > 0)
        );
        assert!(!activity.is_empty());
        let mut scans = 0;
        let mut totals = BTreeMap::new();
        for record in db.log().split("plan:\n").skip(1) {
            let plan = Deserializer::from_str(record)
                .into_iter::<Value>()
                .next()
                .unwrap()
                .unwrap();
            for node in nodes(&json!([plan])) {
                if node["Index"] == "idxtest" && node["S3"].is_object() {
                    scans += 1;
                    for key in [
                        "Bytes Verified",
                        "Range Requests",
                        "Bytes Downloaded",
                        "Cache Hits",
                        "Footer Decodes",
                    ] {
                        *totals.entry(key).or_insert(0) += node["S3"][key].as_u64().unwrap();
                    }
                }
            }
        }
        assert!(scans > 0 && totals["Bytes Verified"] > 0);
        let bucket = db.bucket();
        eprintln!(
            "{}",
            json!({
                "cutoff": cutoff, "setup_ms": setup_ms, "setup_objects": initial,
                "setup_upload_us": setup_upload_us, "setup_head_us": setup_head_us,
                "new_objects": bucket.objects.len() - initial, "puts": bucket.puts(),
                "heads": bucket.requests.iter().filter(|r| r.method == "HEAD").count(),
                "server_upload_us": bucket.upload_time.as_micros(), "server_head_us": bucket.head_time.as_micros(),
                "gets": bucket.gets().len(), "downloaded": bucket.downloaded,
                "scan_count": scans, "execution_totals": totals, "samples": samples, "activity": activity,
                "operations": operations,
            })
        );
        drop(bucket);
        db.sql(suite_sql(&suite, "teardown"));
        run_experiment(&db, "s3", &["verify-suite", root]);
    }
}

fn partitioned_suite(db: &Cluster, mutation: Option<&str>) -> Output {
    let root = db.root().to_str().unwrap();
    run_experiment(
        db,
        "s3",
        &[
            "suite",
            "../../stressgres/suites/partitioned-table.toml",
            root,
        ],
    );
    let fixture = fs::read_to_string(db.root().join("suite.toml")).unwrap();
    db.sql(suite_sql(&fixture, "setup"));
    if let Some(sql) = mutation {
        db.sql(sql);
        assert!(db.number("SELECT active_bytes FROM pdb.s3_storage('bench')") > 0);
    }
    db.sql(suite_sql(&fixture, "teardown"));
    experiment(db, "s3", "", &["verify-suite", root])
}

#[test]
fn partitioned_stressgres_placement() {
    let db = benchmark_cluster();
    let result = partitioned_suite(&db, None);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let report: Value = from_slice(&fs::read(db.root().join("placement.json")).unwrap()).unwrap();
    assert_eq!(report["Primary"]["indexes"].as_array().unwrap().len(), 3);
}

#[test]
fn stressgres_collects_nested_and_top_level_io() {
    let db = benchmark_cluster();
    let root = db.root().to_str().unwrap();
    run_experiment(
        &db,
        "s3",
        &[
            "suite",
            "../../stressgres/suites/background-merge.toml",
            root,
        ],
    );
    let fixture = fs::read_to_string(db.root().join("suite.toml")).unwrap();
    let probe = suite_sql(&fixture, "teardown")
        .split_once("COPY (")
        .unwrap()
        .0;
    let planning = json!({"Range Requests": 2, "Bytes Downloaded": 30});
    let other = json!({"Cache Hits": 3});
    let scan = json!({"Index":"idx", "Actual Rows": 1, "S3": {"Cache Hits": 1}});
    db.create(ROWS, false, 0);
    for plan in [
        json!([{"Plan":scan, "S3 Planning": planning, "S3 Execution": other}]),
        json!([{"Plan":{"Plans":[{"S3 Planning": planning, "S3 Execution": other, "Plans":[scan]}]}}]),
        json!([{"Plan":{
            "S3 Planning": {"Range Requests": 1, "Bytes Downloaded": 10},
            "S3 Execution": {"Cache Hits": 1},
            "Plans":[scan, {"S3 Planning": {"Range Requests": 1, "Bytes Downloaded": 20},
                            "S3 Execution": {"Cache Hits": 2}}]
        }}]),
        json!([{"S3 Planning": planning, "Plan":{"S3 Planning":{"Range Requests": 8},
            "S3 Execution":other, "Plans":[scan]}}]),
    ] {
        let sql = probe.replace("INTO plan;", &format!("INTO plan; plan := '{plan}';"));
        let io = db.json(&format!(
            "{sql} SELECT pg_temp.check_index('docs', 'id', 'idx')"
        ));
        assert_eq!(io["planning"], planning);
        assert_eq!(io["other"], other);
        assert_eq!(io["execution"], scan["S3"]);
    }
}

#[test]
fn cohere_expression_index() {
    let db = benchmark_cluster();
    db.sql("CREATE EXTENSION vector;
        CREATE TABLE cohere_wiki (_id text, text text, emb vector(3));
        INSERT INTO cohere_wiki SELECT i, 'battle ' || i, '[1,0,0]' FROM generate_series(1,100) i;
        CREATE INDEX cohere_wiki_bm25_idx ON cohere_wiki USING paradedb
        ((text::pdb.unicode_words('stemmer=english', 'stopwords_language=english')), emb vector_cosine_ops)
        WITH (s3_profile='bench',s3_min_segment_size=0)");
    db.restart_with("");
    run_experiment(&db, "s3", &["probe"]);
}

#[test]
fn reject_missing_or_unplaced_stressgres_targets() {
    for mutation in [
        "DROP TABLE documents_low",
        "DROP INDEX tenants_idx",
        "DROP INDEX tenants_idx; CREATE INDEX tenants_idx ON tenants USING paradedb (id,name)
         WITH (s3_profile='bench',s3_min_segment_size='10MB')",
    ] {
        let db = benchmark_cluster();
        let result = partitioned_suite(&db, Some(mutation));
        assert!(!result.status.success(), "accepted {mutation}");
        assert!(String::from_utf8_lossy(&result.stderr).contains("index"));
    }
}

#[test]
fn hacker_news_replays_dashboard_terms() {
    let db = benchmark_cluster();
    db.sql(
        "CREATE TABLE hn_items (id bigint, text text);
        INSERT INTO hn_items VALUES (1,'rust'),(2,'postgresql');
        INSERT INTO hn_items SELECT i,'tied' FROM generate_series(14,3,-1) i;
        CREATE INDEX hn_items_idx ON hn_items USING paradedb(id,text)",
    );
    let root = db.root();
    let path = root.join("topk.json");
    fs::write(&path, r#"{"runs":{"paradedb (single_topk)":{"queries":{"paradedb_single":{"query":"SELECT * FROM hn_items WHERE text ||| $1 ORDER BY pdb.score(id) DESC LIMIT 10"}}}}}"#).unwrap();
    fs::write(
        root.join("search_terms_1.json"),
        r#"["postgresql","rust","tied"]"#,
    )
    .unwrap();
    run_experiment(
        &db,
        "local",
        &["hn-results", path.to_str().unwrap(), root.to_str().unwrap()],
    );
    let answers: Value = from_slice(&fs::read(root.join("topk.answers.json")).unwrap()).unwrap();
    assert_eq!(answers[0]["ids"][0][0], "2");
    assert_eq!(answers[0]["ids"][1][0], "1");
    assert_eq!(
        answers[0]["ids"][2],
        json!(["3", "4", "5", "6", "7", "8", "9", "10", "11", "12"])
    );
}

#[test]
fn stackoverflow_requires_active_synonym_storage() {
    let db = benchmark_cluster();
    let mut profiles = db.json("SHOW paradedb.s3_profiles");
    profiles["bench_synonyms"] = profiles["bench"].clone();
    profiles["bench_synonyms"]["prefix"] = Value::from("synonyms");
    db.restart_with(&format!("paradedb.s3_profiles='{profiles}'"));
    for table in ["stackoverflow_posts", "users", "badges", "comments"] {
        db.sql(&format!(
            "CREATE TABLE {table} (id bigint, body text);
            INSERT INTO {table} SELECT i,'exception' FROM generate_series(1,100) i;
            CREATE INDEX {table}_idx ON {table} USING paradedb(id,body)
            WITH (s3_profile='bench',s3_min_segment_size=0)"
        ));
    }
    let file = db.root().join("after_create_index.sql");
    fs::copy(
        "../../benchmarks/datasets/stackoverflow/after_create_index.sql",
        &file,
    )
    .unwrap();
    run_experiment(&db, "s3", &["indexes", file.to_str().unwrap()]);
    let fixture = fs::read_to_string(&file).unwrap();
    let rule = fixture
        .split_once("DO\n$$")
        .unwrap()
        .1
        .split_once("END $$;")
        .unwrap()
        .0;
    db.sql(&format!("DO $$ {rule} END $$;"));
    db.restart_with("");
    let probe = || experiment(&db, "s3", "stackoverflow-bm25", &["probe"]);
    let result = probe();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    db.sql(
        "DROP INDEX bench_synonyms_idx;
        CREATE INDEX bench_synonyms_idx ON bench_synonyms USING paradedb ((rule::pdb.unicode_words))
        WITH (s3_profile='bench_synonyms',s3_min_segment_size='10MB')",
    );
    let result = probe();
    assert!(!result.status.success());
    let error = String::from_utf8_lossy(&result.stderr);
    assert!(error.contains("Missing remote synonym index"), "{error}");
}
