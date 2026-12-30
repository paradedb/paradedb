// Copyright (c) 2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0

use s3_tests::*;
use serde_json::{Value, from_slice};
use std::fs;
use std::process::Command;

fn benchmark_cluster() -> Cluster {
    let db = Cluster::with_cache(BUDGET);
    let mut profiles = db.json("SHOW paradedb.s3_profiles");
    profiles["bench"] = profiles["test"].clone();
    db.restart_with(&format!("paradedb.s3_profiles='{profiles}'"));
    db
}

fn run_experiment(db: &Cluster, mode: &str, args: &[&str]) {
    let result = output(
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
            .env("BENCH_URL", "postgres")
            .env("SEGMENT_MODE", mode),
    )
    .unwrap();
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

#[test]
fn partitioned_stressgres_placement() {
    let db = benchmark_cluster();
    let root = db.root().to_str().unwrap();
    let run = |args: &[&str]| run_experiment(&db, "s3", args);
    run(&[
        "suite",
        "../../stressgres/suites/partitioned-table.toml",
        root,
    ]);
    let fixture = fs::read_to_string(db.root().join("suite.toml")).unwrap();
    for section in ["setup", "teardown"] {
        let prefix = format!("[server.{section}]\nsql = \"\"\"");
        let sql = fixture
            .split_once(&prefix)
            .unwrap()
            .1
            .split_once("\"\"\"")
            .unwrap()
            .0;
        db.sql(sql);
    }
    run(&["verify-suite", root]);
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
