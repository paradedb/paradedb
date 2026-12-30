// Copyright (c) 2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0

use s3_tests::*;
use serde_json::{Value, from_slice, json};
use std::fs;
use std::process::{Command, Output};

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
        run_experiment(&db, mode, &["probe"]);
        let report: Value =
            from_slice(&fs::read(db.root().join("placement.json")).unwrap()).unwrap();
        assert_eq!(report["scans"][0]["name"], "idx");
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
    let section = |name: &str| {
        let prefix = format!("[server.{name}]\nsql = \"\"\"");
        fixture
            .split_once(&prefix)
            .unwrap()
            .1
            .split_once("\"\"\"")
            .unwrap()
            .0
    };
    db.sql(section("setup"));
    if let Some(sql) = mutation {
        db.sql(sql);
        assert!(db.number("SELECT active_bytes FROM pdb.s3_storage('bench')") > 0);
    }
    db.sql(section("teardown"));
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
