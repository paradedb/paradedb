// Copyright (c) 2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0

use s3_tests::*;
use std::io::Write;

const APP: &str =
    "CREATE ROLE app; GRANT CREATE ON SCHEMA public TO app; ALTER TABLE docs OWNER TO app";
const INSERT: &str = "INSERT INTO docs VALUES(1,'match','shoe')";

#[test]
fn administrator_can_create_profiled_index_for_application() {
    let db = Cluster::new();
    db.sql(&format!(
        "CREATE TABLE docs(id bigint PRIMARY KEY,body text,category text); {APP}; {INSERT}"
    ));
    db.index(true, 0);
    assert_eq!(db.objects().len(), 1);
    assert_eq!(db.sql(&format!("SET ROLE app; {QUERY}")), "1");
    assert!(!db.gets().is_empty());
}

#[test]
fn owner_may_change_only_unrelated_options() {
    let db = Cluster::new();
    db.create(0, true, 0);
    db.sql(APP);
    db.bucket().clear();
    db.sql(
        "SET ROLE app;
         ALTER INDEX idx SET(mutable_segment_rows=1);
         ALTER TABLE idx RESET(mutable_segment_rows)",
    );
    for command in ["ALTER INDEX", "ALTER TABLE"] {
        for change in [
            "SET(s3_profile='test')",
            "SET(s3_min_segment_size='1MB')",
            "RESET(s3_profile)",
            "RESET(s3_min_segment_size)",
            "SET(mutable_segment_rows=1), RESET(s3_profile)",
        ] {
            let error = db.error(&format!("SET ROLE app; {command} idx {change}"));
            assert!(error.contains("superuser"), "{error}");
        }
    }
    assert!(db.bucket().requests.is_empty());
    assert_eq!(
        db.sql(
            "SELECT reloptions @> ARRAY['s3_profile=test','s3_min_segment_size=0']
             FROM pg_class WHERE oid='idx'::regclass"
        ),
        "t"
    );
}

#[test]
fn owner_cannot_copy_or_create_s3_settings() {
    let db = Cluster::new();
    db.create(0, true, 0);
    db.sql(APP);
    db.bucket().clear();
    for ddl in [
        "CREATE TABLE clone (LIKE docs INCLUDING INDEXES)",
        "CREATE TABLE copy(id bigint PRIMARY KEY, body text); CREATE INDEX denied ON copy USING bm25(id,body) WITH(s3_min_segment_size=0)",
        "CREATE TABLE copy(id bigint PRIMARY KEY, body text); CREATE INDEX denied ON copy USING paradedb(id,body) WITH(s3_profile='test')",
    ] {
        let error = db.error(&format!(
            "SET ROLE app; SET paradedb.auto_set_vacuum_index_cleanup=off; {ddl}"
        ));
        assert!(error.contains("superuser"), "{error}");
    }
    assert!(db.bucket().requests.is_empty());
}

#[test]
fn rollback_discards_storage_target_across_sessions() {
    let db = Cluster::new();
    for change in [RESET, "ALTER TABLE idx RESET(s3_min_segment_size)"] {
        db.create(0, true, 0);
        let mut client = db.client();
        writeln!(
            client.stdin.as_mut().unwrap(),
            "BEGIN; SAVEPOINT outer_sp; SAVEPOINT inner_sp; {change}; RELEASE inner_sp;
             ROLLBACK TO outer_sp; SET LOCAL application_name='after_rollback';"
        )
        .unwrap();
        wait_until(SHORT_WAIT, || {
            db.number("SELECT count(*) FROM pg_stat_activity WHERE application_name='after_rollback' AND state='idle in transaction'") == 1
        });
        db.sql(change);
        db.bucket().clear();
        db.finish(client, &format!("{INSERT}; COMMIT;"));
        assert!(db.objects().is_empty(), "{change}");
        assert_eq!(db.count(), 1);
        assert!(db.bucket().requests.is_empty());
        db.sql("DROP TABLE docs");
    }
}

#[test]
fn earlier_storage_target_survives_nested_changes() {
    let db = Cluster::new();
    for first in [
        RESET.to_owned(),
        format!("SAVEPOINT first; {RESET}; RELEASE first"),
    ] {
        db.create(0, true, 0);
        let before = db.objects().len();
        db.sql(&format!(
            "BEGIN; {first}; SAVEPOINT later; {OPT_IN}; ROLLBACK TO later; {INSERT}; COMMIT"
        ));
        assert_eq!(db.objects().len(), before + 1);
        assert_eq!(db.count(), 1);
        db.sql("DROP TABLE docs");
    }
}

#[test]
fn planning_validates_synonym_indexes_before_opening_storage() {
    let db = Cluster::new();
    db.create(1, false, 0);
    db.sql(
        "CREATE TABLE empty_heap(id bigint);
            CREATE TABLE rules(rule pdb.synonym_rule NOT NULL);
            CREATE INDEX rules_idx ON rules USING paradedb(rule);
            CREATE ROLE app; GRANT SELECT ON docs TO app",
    );
    for (relation, expected) in [
        ("empty_heap", "is not an index"),
        ("docs_pkey", "is not a ParadeDB index"),
        ("idx", "is not a synonym index"),
        ("rules_idx", "permission denied for table rules"),
    ] {
        let error = db.error(&format!(
            "SET ROLE app; EXPLAIN SELECT id FROM docs WHERE body ||| pdb.expand_with_index('match', '{relation}')"
        ));
        assert!(error.contains(expected), "{error}");
    }
    assert_eq!(db.number("SELECT pg_relation_size('empty_heap')"), 0);
    assert!(db.bucket().requests.is_empty());
}

#[test]
fn offline_aggregate_join_defers_json_subfield_checks() {
    let db = Cluster::new();
    db.sql(r#"CREATE TABLE products(id int PRIMARY KEY, body text, metadata jsonb);
        INSERT INTO products VALUES (1,'laptop','{"color":"black","qty":1}');
        CREATE INDEX products_idx ON products USING paradedb(id,body,(metadata::pdb.simple('columnar=true')))
            WITH(s3_profile='test',s3_min_segment_size=0);
        CREATE TABLE tags(id int PRIMARY KEY,product_id int);
        INSERT INTO tags VALUES (1,1),(2,1);
        CREATE INDEX tags_idx ON tags USING paradedb(id,product_id);
        ANALYZE products; ANALYZE tags"#);
    const SETTINGS: &str = "SET paradedb.enable_aggregate_custom_scan=on";
    let query = |key| {
        format!(
            r#"SELECT pdb.agg('{{"terms":{{"field":"metadata.{key}"}}}}')
         FROM products p JOIN tags t ON p.id=t.product_id WHERE p.body ||| 'laptop'"#
        )
    };
    db.offline();
    for key in ["color", "qty"] {
        let plan = db.sql(&format!("{SETTINGS}; EXPLAIN (VERBOSE) {}", query(key)));
        assert!(plan.contains("ParadeDB Aggregate Scan"), "{plan}");
        assert!(db.bucket().requests.is_empty());
    }
    db.bucket().offline = false;
    let result = db.json(&format!("{SETTINGS}; {}", query("color")));
    assert_eq!(result["buckets"][0]["key"], "black");
    assert_eq!(result["buckets"][0]["doc_count"], 2);
    assert!(!db.gets().is_empty());
    db.bucket().clear();
    let analyzed = db.sql(&format!("{SETTINGS}; EXPLAIN (ANALYZE) {}", query("color")));
    assert!(analyzed.contains("ParadeDB Aggregate Scan"), "{analyzed}");
    assert!(!db.gets().is_empty());
    let error = db.error(&format!("{SETTINGS}; {}", query("qty")));
    assert!(
        error.contains("only a text sub-field can be read as a column"),
        "{error}"
    );
}
