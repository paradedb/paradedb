// Copyright (c) 2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0

use s3_tests::*;
use serde_json::Value;
use std::collections::HashSet;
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
        for (operator, term) in [("|||", "match"), ("|||", "  "), ("###", "  ")] {
            let error = db.error(&format!(
                "SET ROLE app; EXPLAIN SELECT id FROM docs WHERE body {operator} pdb.expand_with_index('{term}', '{relation}')"
            ));
            assert!(error.contains(expected), "{error}");
        }
    }
    assert_eq!(db.number("SELECT pg_relation_size('empty_heap')"), 0);
    assert!(db.bucket().requests.is_empty());
}

#[test]
fn denied_synonym_rules_never_read_cold_or_cached_objects() {
    let db = Cluster::with_cache(BUDGET);
    db.create(1, true, 0);
    db.sql(
        "CREATE TABLE rules(rule pdb.synonym_rule NOT NULL);
        INSERT INTO rules VALUES ('find, match');
        CREATE INDEX rules_idx ON rules USING paradedb(rule)
            WITH(s3_profile='test',s3_min_segment_size=0);
        CREATE ROLE app; GRANT SELECT ON docs TO app",
    );
    let objects = db.objects();
    assert_eq!(objects.len(), 2);
    for warm in [false, true] {
        db.bucket().clear();
        for (operator, term) in [("|||", "find"), ("|||", "  "), ("###", "  ")] {
            for action in ["EXPLAIN", ""] {
                let err = db.error(&format!(
                    "SET ROLE app; {action} SELECT id FROM docs
                     WHERE body {operator} pdb.expand_with_index('{term}', 'rules_idx')"
                ));
                assert!(err.contains("permission denied for table rules"), "{err}");
                assert!(db.bucket().requests.is_empty());
            }
        }
        db.sql("GRANT SELECT ON rules TO app");
        assert_eq!(
            db.sql(
                "SET ROLE app; SELECT id FROM docs
            WHERE body ||| pdb.expand_with_index('find','rules_idx')"
            ),
            "1"
        );
        for object in &objects {
            assert_eq!(object.requested(&db, 0), !warm, "{}", object.key);
        }
        db.sql("REVOKE SELECT ON rules FROM app");
    }
}

#[test]
fn aggregate_join_checks_json_subfields_during_planning() {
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
    db.bucket().clear();
    let plan = db.sql(&format!("{SETTINGS}; EXPLAIN (VERBOSE) {}", query("color")));
    assert!(plan.contains("ParadeDB Aggregate Scan"), "{plan}");
    assert!(!db.gets().is_empty());
    let error = db.error(&format!("{SETTINGS}; EXPLAIN (VERBOSE) {}", query("qty")));
    assert!(
        error.contains("only a text sub-field can be read as a column"),
        "{error}"
    );
    db.bucket().clear();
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

const AGG_SETTINGS: &str =
    "SET paradedb.enable_aggregate_custom_scan=on; SET paradedb.enable_join_custom_scan=on";
const JOIN: &str = "FROM products p JOIN tags t ON p.id=t.product_id";
const TAGS_FIRST: &str =
    "FROM tags t JOIN products p ON p.id=t.product_id WHERE p.body ||| 'laptop'";
const NESTED_TERMS: &str = r#"pdb.agg('{"terms":{"field":"metadata.key"},"aggs":{"nested":{"terms":{"field":"p.metadata.key"}}}}')"#;

fn aggregate_tables(db: &Cluster, remote_products: bool) {
    let profile = if remote_products {
        ",s3_profile='test',s3_min_segment_size=0"
    } else {
        ""
    };
    db.sql(&format!(r#"CREATE TABLE products(id int PRIMARY KEY, body text, category text, metadata jsonb);
        INSERT INTO products VALUES (1,'laptop','electronics','{{"key":"black","qty":1}}'),
        (2,'laptop','electronics','{{"key":"silver","qty":2}}'), (3,'laptop','toys','{{"key":"black","qty":1}}');
        CREATE INDEX products_idx ON products USING paradedb(id,body,(category::pdb.literal),(metadata::pdb.simple('columnar=true')))
            WITH(mutable_segment_rows=0{profile});
        CREATE TABLE tags(id int PRIMARY KEY,product_id int);
        INSERT INTO tags VALUES (1,1),(2,2),(3,3);
        CREATE INDEX tags_idx ON tags USING paradedb(id,product_id);
        ANALYZE products; ANALYZE tags"#));
}

#[test]
fn aggregate_display_reads_remote_pruning_and_synonyms() {
    let db = Cluster::new();
    for remote_products in [true, false] {
        aggregate_tables(&db, remote_products);
        let predicate = if remote_products {
            "p.id @@@ pdb.term(1)"
        } else {
            db.sql("CREATE TABLE rules(rule pdb.synonym_rule NOT NULL);
            INSERT INTO rules VALUES ('notebook, laptop');
            CREATE INDEX rules_idx ON rules USING paradedb(rule) WITH(s3_profile='test',s3_min_segment_size=0)");
            "p.body ||| (SELECT pdb.expand('notebook',rule) FROM rules)"
        };
        let query = format!(
            r#"SELECT pdb.agg('{{"terms":{{"field":"metadata.key"}}}}') {JOIN} WHERE {predicate}"#
        );
        db.bucket().clear();
        let plan = db.sql(&format!("{AGG_SETTINGS}; EXPLAIN (VERBOSE) {query}"));
        assert!(
            plan.contains("ParadeDB Aggregate Scan")
                && plan.contains("DataFusion")
                && !plan.contains("rebuild failed"),
            "{plan}"
        );
        assert!(!db.gets().is_empty(), "{plan}");
        db.bucket().clear();
        let result = db.json(&format!("{AGG_SETTINGS}; {query}"));
        assert_eq!(
            result["buckets"][0]["doc_count"],
            if remote_products { 1 } else { 2 }
        );
        assert!(!db.gets().is_empty());
        db.sql("DROP TABLE products,tags");
    }
}

const NUMERIC_TERMS: &str = r#"SELECT category,count(*),pdb.agg('{"terms":{"field":"metadata.qty","order":{"_key":"asc"}}}')
        FROM products WHERE body ||| 'laptop' GROUP BY category ORDER BY count(*) DESC LIMIT 2"#;

#[test]
fn profiled_json_grouping_preserves_tantivy_numeric_terms() {
    let db = Cluster::new();
    aggregate_tables(&db, false);
    let expected = db.sql(&format!("{AGG_SETTINGS}; {NUMERIC_TERMS}"));
    assert!(
        expected.contains("electronics|2|") && expected.contains("toys|1|"),
        "{expected}"
    );
    check_profiled_grouping(&db, AGG_SETTINGS, NUMERIC_TERMS, &expected, false);
}

#[test]
fn profiled_json_grouping_below_bucket_cap_on_larger_table() {
    const BUCKET_CAP: usize = 16;
    let db = Cluster::new();
    aggregate_tables(&db, false);
    db.sql(&format!(
        "INSERT INTO products SELECT -i,'laptop','electronics',jsonb_build_object('qty',1)
         FROM generate_series(1,{BUCKET_CAP}) i; ANALYZE products"
    ));
    let settings = format!("{AGG_SETTINGS}; SET paradedb.max_term_agg_buckets={BUCKET_CAP}");
    let expected = db.sql(&format!("{settings}; {NUMERIC_TERMS}"));
    assert!(
        expected.contains(&format!("electronics|{}|", BUCKET_CAP + 2)),
        "{expected}"
    );
    check_profiled_grouping(&db, &settings, NUMERIC_TERMS, &expected, false);
}

fn check_required_datafusion(settings: &str, query: &str, values: [&str; 2]) {
    let db = Cluster::new();
    aggregate_tables(&db, false);
    let settings = format!("{AGG_SETTINGS}; {settings}");
    let sql = format!("{settings}; {query}");
    let expected = db.sql(&sql);
    assert!(
        values.iter().all(|value| expected.contains(value)),
        "{expected}"
    );
    check_profiled_grouping(&db, &settings, query, &expected, true);
}

fn check_profiled_grouping(
    db: &Cluster,
    settings: &str,
    query: &str,
    expected: &str,
    datafusion: bool,
) {
    let sql = format!("{settings}; {query}");
    let explain = format!("{settings}; EXPLAIN (VERBOSE) {query}");
    let local = db.sql(&explain);
    assert_eq!(local.contains("DataFusion"), datafusion, "{local}");
    db.sql("ALTER INDEX products_idx SET(s3_profile='test',s3_min_segment_size='10MB')");
    assert_eq!(db.sql(&sql), expected);
    assert!(db.objects().is_empty());
    db.sql("ALTER INDEX products_idx SET(s3_min_segment_size=0); REINDEX INDEX products_idx");
    db.bucket().clear();
    let plan = db.sql(&explain);
    assert!(
        plan.contains("ParadeDB Aggregate Scan") && !plan.contains("rebuild failed"),
        "{plan}"
    );
    assert_eq!(plan.contains("DataFusion"), datafusion, "{plan}");
    assert!(!db.gets().is_empty(), "{plan}");
    db.bucket().clear();
    assert_eq!(db.sql(&sql), expected);
    assert!(!db.gets().is_empty());
}

#[test]
fn profiled_json_text_grouping_above_bucket_cap() {
    check_required_datafusion(
        "SET paradedb.max_term_agg_buckets=1",
        r#"SELECT category,count(*),pdb.agg('{"terms":{"field":"metadata.key","order":{"_key":"asc"}}}')
        FROM products WHERE body ||| 'laptop' GROUP BY category ORDER BY category"#,
        ["black", "silver"],
    );
}

#[test]
fn profiled_json_text_grouping_with_functional_dependency() {
    check_required_datafusion(
        "",
        r#"SELECT id,category,pdb.agg('{"terms":{"field":"metadata.key"}}')
        FROM products WHERE id @@@ pdb.all() GROUP BY id ORDER BY id"#,
        ["black", "silver"],
    );
}

#[test]
fn profiled_grouping_above_bucket_cap() {
    check_required_datafusion(
        "SET paradedb.max_term_agg_buckets=1",
        "SELECT category,count(*) FROM products WHERE body ||| 'laptop'
         GROUP BY category ORDER BY count(*) DESC",
        ["electronics|2", "toys|1"],
    );
}

const LARGE_BIGINT: i64 = (1 << 53) + 1;
const BUCKET_CAP: usize = 10;
const CATEGORIES: usize = BUCKET_CAP * 8;
const REMOTE_PRODUCTS: &str = "ALTER INDEX products_idx SET(s3_profile='test',s3_min_segment_size=0); REINDEX INDEX products_idx";

fn selective_products(db: &Cluster) -> String {
    db.sql(&format!(r#"CREATE TABLE products(id int PRIMARY KEY, body text, category text, metadata jsonb, n bigint, k int);
        INSERT INTO products SELECT id, CASE WHEN id=1 THEN 'laptop' ELSE 'mobile' END,
            'group'||id,'{{"qty":1,"key":"black"}}'::jsonb,{LARGE_BIGINT},NULL FROM generate_series(1,{CATEGORIES}) id;
        CREATE INDEX products_idx ON products USING paradedb(id,body,(category::pdb.literal),(metadata::pdb.simple('columnar=true')),n,k)
            WITH(mutable_segment_rows=0); ANALYZE products"#));
    format!(
        "{AGG_SETTINGS}; SET paradedb.max_term_agg_buckets={BUCKET_CAP}; SET max_parallel_workers_per_gather=0"
    )
}

#[test]
fn coalesced_bigint_sum_is_exact_at_both_bucket_caps() {
    const HIGH_CAP: usize = CATEGORIES + 1;
    let db = Cluster::new();
    let low = selective_products(&db);
    let query = "SELECT category,sum(coalesce(n,0)) FROM products WHERE body ||| 'laptop' GROUP BY category";
    let exact = db.sql(&format!(
        "SET paradedb.enable_aggregate_custom_scan=off; {query}"
    ));
    assert_eq!(exact, format!("group1|{LARGE_BIGINT}"));
    let high = format!("{AGG_SETTINGS}; SET paradedb.max_term_agg_buckets={HIGH_CAP}");
    let warnings = db.notices(&format!("{AGG_SETTINGS}; EXPLAIN SELECT SUM(COALESCE((metadata->>'score')::bigint, -1)) FROM products WHERE id @@@ pdb.all()"));
    assert!(
        warnings.contains("COALESCE default -1 for 'metadata.score' does not fit"),
        "{warnings}"
    );
    for ddl in [None, Some(REMOTE_PRODUCTS)] {
        if let Some(ddl) = ddl {
            db.sql(ddl);
        }
        for settings in [&low, &high] {
            assert_eq!(db.sql(&format!("{settings}; {query}")), exact, "{settings}");
        }
    }
}

#[test]
fn s3_preserves_plain_group_count() {
    let db = Cluster::new();
    let settings = selective_products(&db);
    db.sql(REMOTE_PRODUCTS);
    let query = "SELECT category,min(coalesce(k,0)) FROM products WHERE body ||| 'mobile' GROUP BY category ORDER BY category";
    let expected = db.sql(&format!(
        "SET paradedb.enable_aggregate_custom_scan=off; {query}"
    ));
    assert_eq!(expected.lines().count(), CATEGORIES - 1);
    assert_eq!(db.sql(&format!("{settings}; {query}")), expected);
}

#[test]
fn s3_exact_sum_and_array_buckets() {
    let db = Cluster::new();
    db.sql(&format!("CREATE TABLE products(id int PRIMARY KEY, body text, n bigint, tags text[]);
        INSERT INTO products VALUES (1,'laptop',{LARGE_BIGINT},ARRAY['blue','green']);
        CREATE INDEX products_idx ON products USING paradedb(id,body,n,(tags::pdb.literal)) WITH(mutable_segment_rows=0);
        ANALYZE products"));
    let query = r#"SELECT sum(n),pdb.agg('{"terms":{"field":"tags","order":{"_key":"asc"}}}')
        FROM products WHERE body ||| 'laptop'"#;
    for ddl in [None, Some(REMOTE_PRODUCTS)] {
        if let Some(ddl) = ddl {
            db.sql(ddl);
        }
        let result = db.sql(&format!("{AGG_SETTINGS}; {query}"));
        let (sum, terms) = result.split_once('|').unwrap();
        assert_eq!(sum, LARGE_BIGINT.to_string());
        let terms = terms.parse::<Value>().unwrap();
        let buckets = terms["buckets"].as_array().unwrap();
        assert_eq!(buckets.len(), 2);
        for (bucket, key) in buckets.iter().zip(["blue", "green"]) {
            assert_eq!(bucket["key"], key);
            assert_eq!(bucket["doc_count"], 1);
        }
    }
}

fn array_products(db: &Cluster) {
    db.sql(&format!("CREATE TABLE products(id int PRIMARY KEY, body text, n bigint, tags text[]);
        INSERT INTO products VALUES (1,'laptop',{LARGE_BIGINT},ARRAY['7']), (2,'laptop',{LARGE_BIGINT},NULL);
        CREATE INDEX products_idx ON products USING paradedb(id,body,n,(tags::pdb.literal)) WITH(mutable_segment_rows=0);
        ANALYZE products"));
}

#[test]
fn exact_sum_rejects_numeric_missing_on_text_array() {
    let db = Cluster::new();
    array_products(&db);
    let terms = r#"pdb.agg('{"terms":{"field":"tags","missing":7}}') FROM products WHERE body ||| 'laptop'"#;
    for ddl in [None, Some(REMOTE_PRODUCTS)] {
        if let Some(ddl) = ddl {
            db.sql(ddl);
        }
        let result = db.json(&format!("{AGG_SETTINGS}; SELECT {terms}"));
        let buckets = result["buckets"].as_array().unwrap();
        assert_eq!(buckets.len(), 2);
        assert!(buckets.iter().all(|b| b["doc_count"] == 1));
        assert!(buckets.iter().any(|b| b["key"] == "7"));
        assert!(buckets.iter().any(|b| b["key"] == 7));
        let error = db.error(&format!("{AGG_SETTINGS}; SELECT sum(n),{terms}"));
        assert!(
            error.contains("tags")
                && error.contains("missing")
                && error.contains("Compute SUM(bigint) and pdb.agg separately"),
            "{error}"
        );
    }
}

#[test]
fn exact_sum_rejects_nested_array_with_different_missing() {
    let db = Cluster::new();
    array_products(&db);
    let query = r#"SELECT sum(n),pdb.agg('{"terms":{"field":"tags"},"aggs":{"nested":{"terms":{"field":"tags","missing":"none"}}}}')
        FROM products WHERE body ||| 'laptop'"#;
    for ddl in [None, Some(REMOTE_PRODUCTS)] {
        if let Some(ddl) = ddl {
            db.sql(ddl);
        }
        let error = db.error(&format!("{AGG_SETTINGS}; {query}"));
        assert!(
            error.contains("tags")
                && error.contains("repeats")
                && error.contains("Compute SUM(bigint) and pdb.agg separately"),
            "{error}"
        );
    }
}

fn skewed_categories(db: &Cluster) -> String {
    const LAST: usize = BUCKET_CAP * 2 + 1;
    db.sql(&format!(r#"CREATE TABLE products(id int PRIMARY KEY, body text, category text, metadata jsonb, k int);
        INSERT INTO products SELECT id,'laptop',
            CASE WHEN id={LAST} THEN 'the_longest_category' ELSE 'c'||((id-1)%{BUCKET_CAP}) END,
            '{{"qty":1}}'::jsonb,id FROM generate_series(1,{LAST}) id;
        CREATE INDEX products_idx ON products USING paradedb(id,body,(category::pdb.literal),(metadata::pdb.simple('columnar=true')),k)
            WITH(mutable_segment_rows=0); ANALYZE products"#));
    format!(
        "{AGG_SETTINGS}; SET paradedb.max_term_agg_buckets={BUCKET_CAP}; SET max_parallel_workers_per_gather=0"
    )
}

const LONGEST_CATEGORY: &str = "FROM products WHERE body ||| 'laptop' GROUP BY category ORDER BY length(category) DESC LIMIT 1";

#[test]
fn s3_plain_limit_preserves_expression_order() {
    let db = Cluster::new();
    let settings = skewed_categories(&db);
    let query = format!("{settings}; SELECT category,min(coalesce(k,0)) {LONGEST_CATEGORY}");
    let expected = db.sql(&query);
    assert!(expected.starts_with("the_longest_category|"), "{expected}");
    db.sql(REMOTE_PRODUCTS);
    assert_eq!(db.sql(&query), expected);
}

#[test]
fn s3_checks_truncation_after_planner_decline() {
    let db = Cluster::new();
    let settings = skewed_categories(&db);
    let target = r#"SELECT category,min(coalesce(k,0)),pdb.agg('{"sum":{"field":"k"}}')"#;
    let explain = format!("{settings}; EXPLAIN (VERBOSE,FORMAT JSON) {target} {LONGEST_CATEGORY}");
    let query = format!("{settings}; {target} {LONGEST_CATEGORY}");
    let local = db.json(&explain);
    let expected = db.error(&query);
    db.sql(REMOTE_PRODUCTS);
    let plan = db.json(&explain);
    assert_eq!(plan[0]["Plan"], local[0]["Plan"]);
    let error = db.error(&query);
    assert_eq!(error, expected);
    assert!(error.contains("max_term_agg_buckets"), "{error}");
    let key_order = query.replace("length(category)", "category");
    let ordered = db.sql(&key_order);
    assert!(ordered.starts_with("the_longest_category|"), "{ordered}");
    assert_eq!(db.sql(&format!("{key_order} OFFSET NULL")), ordered);
}

#[test]
fn s3_checks_truncation_after_json_resolution() {
    let db = Cluster::new();
    let settings = skewed_categories(&db);
    let target = r#"SELECT category,count(*),pdb.agg('{"value_count":{"field":"metadata.qty"}}')"#;
    let query = format!("{target} {LONGEST_CATEGORY}");
    let local = db.sql(&format!("{settings}; EXPLAIN (VERBOSE) {query}"));
    db.sql(REMOTE_PRODUCTS);
    let plan = db.sql(&format!("{settings}; EXPLAIN (VERBOSE) {query}"));
    assert_eq!(
        plan.contains("DataFusion"),
        local.contains("DataFusion"),
        "{plan}"
    );
    assert!(!db.gets().is_empty());
    let error = db.error(&format!("{settings}; {query}"));
    assert!(error.contains("max_term_agg_buckets"), "{error}");
}

const LOWEST_COUNT: &str = r#"SELECT category,count(*),pdb.agg('{"terms":{"field":"metadata.qty"}}')
        FROM products WHERE body ||| 'laptop' GROUP BY category ORDER BY count(*) ASC LIMIT 1"#;

#[test]
fn grouped_limits_distinguish_grouped_and_projected_srfs() {
    let db = Cluster::new();
    array_products(&db);
    db.sql(
        "UPDATE products SET tags=ARRAY['one'] WHERE id=2;
        INSERT INTO products SELECT 3,body,n,tags FROM products WHERE id=1;
        REINDEX INDEX products_idx; ANALYZE products",
    );
    let grouping = r#"pdb.agg('{"value_count":{"field":"id"}}')
        FROM products WHERE id @@@ pdb.all() GROUP BY UNNEST(tags) LIMIT 1 OFFSET 0"#;
    let grouped = format!("SELECT UNNEST(tags),{grouping}");
    let mixed = format!("SELECT UNNEST(tags),count(*),generate_series(count(*),1),{grouping}");
    let run = |query: &str| db.sql(&format!("{AGG_SETTINGS}; {query}"));
    let check = || {
        let plan = run(&format!("EXPLAIN {mixed}"));
        assert!(
            plan.contains("ProjectSet") && !plan.contains("Limit: 1"),
            "{plan}"
        );
        let row = run(&mixed);
        assert!(row.starts_with("one|1|1|"), "{row}");
        let plan = run(&format!("EXPLAIN {grouped}"));
        assert!(
            plan.contains("Limit: 1") && plan.contains("Offset: 0"),
            "{plan}"
        );
        let row = run(&grouped);
        let (tag, count) = row.split_once('|').unwrap();
        let count = count.parse::<Value>().unwrap()["value"].as_f64().unwrap();
        assert!(matches!((tag, count), ("7", 2.0) | ("one", 1.0)), "{row}");
    };
    check();
    db.sql(REMOTE_PRODUCTS);
    check();
}

fn skewed_array_groups(db: &Cluster) {
    db.sql("CREATE TABLE products(id int PRIMARY KEY, tags text[]);
        INSERT INTO products SELECT id, ARRAY[CASE WHEN id <= 3 THEN 'z' ELSE 'a' END]
            FROM generate_series(1,5) id;
        CREATE INDEX products_idx ON products USING paradedb(id,(tags::pdb.literal)) WITH(mutable_segment_rows=0);
        ANALYZE products");
}

#[test]
fn grouped_limits_keep_filtered_srf_counts() {
    let db = Cluster::new();
    skewed_array_groups(&db);
    let query = r#"SELECT UNNEST(tags),count(*) FILTER (WHERE id >= 3),pdb.agg('{"value_count":{"field":"id"}}')
        FROM products WHERE id @@@ pdb.all() GROUP BY UNNEST(tags) LIMIT 1"#;
    let run = || db.sql(&format!("{AGG_SETTINGS}; {query}"));
    let local = run();
    db.sql(REMOTE_PRODUCTS);
    for row in [local, run()] {
        let (counts, total) = row.rsplit_once('|').unwrap();
        let total = total.parse::<Value>().unwrap()["value"].as_f64().unwrap();
        assert!(
            matches!((counts, total), ("z|1", 3.0) | ("a|2", 2.0)),
            "{row}"
        );
    }
}

#[test]
fn grouped_limits_bound_filtered_srf_buckets() {
    const TIGHT_BUCKET_LIMIT: usize = 5;
    let db = Cluster::new();
    skewed_array_groups(&db);
    let query = r#"SELECT UNNEST(tags),count(*) FILTER (WHERE id < 5),pdb.agg('{"value_count":{"field":"id"}}')
        FROM products WHERE id @@@ pdb.all() GROUP BY UNNEST(tags) LIMIT 1"#;
    let check = || {
        let missing = query
            .replace("id < 5", "id < 4")
            .replace("LIMIT 1", "LIMIT 2");
        let rows = db.sql(&format!("{AGG_SETTINGS}; {missing}"));
        assert!(rows.lines().any(|row| row.starts_with("a|0|")), "{rows}");
        assert!(rows.lines().any(|row| row.starts_with("z|3|")), "{rows}");
        let ordered = query
            .replace(r#""field":"id""#, r#""field":"tags""#)
            .replace("LIMIT 1", "ORDER BY 2 DESC LIMIT 1");
        for (predicate, expected) in [("id < 5", ("z|3", 3.0)), ("id >= 3", ("a|2", 2.0))] {
            let ordered = ordered.replace("id < 5", predicate);
            let row = db.sql(&format!("{AGG_SETTINGS}; {ordered}"));
            assert_eq!(row.lines().count(), 1, "{row}");
            let (counts, total) = row.rsplit_once('|').unwrap();
            let total = total.parse::<Value>().unwrap()["value"].as_f64().unwrap();
            assert_eq!((counts, total), expected, "{row}");
        }
        let offset = db.sql(&format!("{AGG_SETTINGS}; {query} OFFSET 1"));
        let bounded = db.sql(&format!(
            "{AGG_SETTINGS}; SET paradedb.max_term_agg_buckets={TIGHT_BUCKET_LIMIT}; {query}"
        ));
        for row in [offset, bounded] {
            let (counts, total) = row.rsplit_once('|').unwrap();
            let total = total.parse::<Value>().unwrap()["value"].as_f64().unwrap();
            assert!(
                matches!((counts, total), ("z|3", 3.0) | ("a|1", 2.0)),
                "{row}"
            );
        }
    };
    check();
    db.sql(REMOTE_PRODUCTS);
    check();
}

#[test]
fn grouped_limits_check_filtered_srf_cap_before_pruning() {
    const BUCKETS_PER_GROUP: usize = 3;
    let db = Cluster::new();
    skewed_array_groups(&db);
    db.sql("INSERT INTO products VALUES (6,ARRAY['b','c']); REINDEX INDEX products_idx; ANALYZE products");
    let query = r#"SELECT UNNEST(tags),count(*) FILTER (WHERE id < 5),pdb.agg('{"value_count":{"field":"tags"}}')
        FROM products WHERE id @@@ pdb.all() GROUP BY UNNEST(tags) LIMIT 1"#;
    let check = || {
        let error = db.error(&format!(
            "{AGG_SETTINGS}; SET paradedb.max_term_agg_buckets={BUCKETS_PER_GROUP}; {query}"
        ));
        assert!(
            error.contains("GROUP BY produced more than paradedb.max_term_agg_buckets"),
            "{error}"
        );
    };
    check();
    db.sql(REMOTE_PRODUCTS);
    check();
}

#[test]
fn grouped_limits_reject_truncated_srf_groups() {
    let db = Cluster::new();
    skewed_array_groups(&db);
    let check = || {
        for (field, order) in [("id", "ORDER BY 1"), ("tags", "")] {
            let error = db.error(&format!(
                r#"{AGG_SETTINGS}; SET paradedb.max_term_agg_buckets=1;
                SELECT UNNEST(tags),pdb.agg('{{"value_count":{{"field":"{field}"}}}}')
                FROM products WHERE id @@@ pdb.all() GROUP BY UNNEST(tags) {order} LIMIT 1"#
            ));
            assert!(error.contains("max_term_agg_buckets"), "{error}");
        }
    };
    check();
    db.sql(REMOTE_PRODUCTS);
    check();
}

#[test]
fn grouped_limits_wait_for_offset_and_project_set() {
    let db = Cluster::new();
    let settings = selective_products(&db);
    db.sql(
        "UPDATE products SET body='laptop' WHERE id=2;
        INSERT INTO products SELECT -id,body,category,metadata,n,k FROM products WHERE id=2;
        REINDEX INDEX products_idx; ANALYZE products",
    );
    let run = |query: &str| db.sql(&format!("{settings}; {query}"));
    let offset = format!("{LOWEST_COUNT} OFFSET (SELECT 1)");
    let series = LOWEST_COUNT.replace("pdb.agg", "generate_series(2,count(*)),pdb.agg");
    let grouping =
        "FROM products WHERE body ||| 'laptop' GROUP BY category ORDER BY count(*) ASC LIMIT 1";
    let plain_offset = format!("SELECT category,count(*) {grouping} OFFSET (SELECT 1)");
    let plain_series = format!("SELECT category,count(*),generate_series(2,count(*)) {grouping}");
    let second = run(&format!("{LOWEST_COUNT} OFFSET 1"));
    let expanded = run(series.strip_suffix(" LIMIT 1").unwrap());
    assert!(second.starts_with("group2|2|"), "{second}");
    assert!(expanded.starts_with("group2|2|2|"), "{expanded}");
    let results = || {
        assert_eq!(
            run(&format!("{LOWEST_COUNT} OFFSET NULL")),
            run(LOWEST_COUNT)
        );
        assert_eq!(run(&format!("{LOWEST_COUNT} OFFSET 1")), second);
        assert_eq!(run(&plain_offset), "group2|2");
        assert_eq!(run(&plain_series), "group2|2|2");
        [run(&offset), run(&series)]
    };
    let local = results();
    let plans = || {
        [&offset, &series, &plain_offset, &plain_series].map(|query| {
            let plan = run(&format!("EXPLAIN (VERBOSE) {query}"));
            assert!(plan.contains("ParadeDB Aggregate Scan"), "{plan}");
            plan.contains("DataFusion")
        })
    };
    let local_plans = plans();
    db.sql(REMOTE_PRODUCTS);
    assert_eq!(plans(), local_plans);
    assert!(!db.gets().is_empty());
    let remote = results();
    let expected = [second, expanded];
    assert_eq!([local, remote], [expected.clone(), expected]);
}

#[test]
fn grouped_limits_check_merged_bucket_boundary() {
    const FIRST_GROUPS: usize = BUCKET_CAP / 2;
    const SEGMENTS: &str = "SELECT count(*) FROM pdb.index_info('products_idx') WHERE visible";
    let db = Cluster::new();
    let settings = selective_products(&db);
    db.sql(&format!("UPDATE products SET body='laptop' WHERE id <= {FIRST_GROUPS};
        INSERT INTO products SELECT -id,body,category,metadata,n,k FROM products WHERE id=1;
        ALTER INDEX products_idx SET(target_segment_count=1,layer_sizes='0',background_layer_sizes='0')"));
    db.sql(REMOTE_PRODUCTS);
    db.sql(&format!(
        "INSERT INTO products SELECT -id,'laptop',category,metadata,n,k FROM products
        WHERE id > {FIRST_GROUPS} AND id <= {BUCKET_CAP}"
    ));
    assert_eq!(db.number(SEGMENTS), 2);
    let query = LOWEST_COUNT.replace("ASC", "DESC");
    let plan = db.sql(&format!("{settings}; EXPLAIN (VERBOSE) {query}"));
    assert!(
        plan.contains("ParadeDB Aggregate Scan") && !plan.contains("DataFusion"),
        "{plan}"
    );
    let sql = format!("{settings}; {query}");
    let winner = db.sql(&sql);
    assert!(winner.starts_with("group1|2|"), "{winner}");
    db.sql(&format!(
        "INSERT INTO products SELECT -id,'laptop',category,metadata,n,k FROM products
        WHERE id={}",
        BUCKET_CAP + 1
    ));
    assert_eq!(db.number(SEGMENTS), 3);
    let error = db.error(&sql);
    assert!(
        error.contains("GROUP BY produced more than paradedb.max_term_agg_buckets"),
        "{error}"
    );
}

#[test]
fn s3_keeps_topk_when_all_groups_fit() {
    const MATCHING_GROUPS: usize = BUCKET_CAP / 2 + 1;
    let db = Cluster::new();
    let settings = selective_products(&db);
    db.sql(&format!(
        "UPDATE products SET body='laptop' WHERE id <= {MATCHING_GROUPS};
        INSERT INTO products SELECT -id,body,category,metadata,n,k FROM products
        WHERE id BETWEEN 2 AND {MATCHING_GROUPS};
        REINDEX INDEX products_idx; ANALYZE products"
    ));
    let query = LOWEST_COUNT;
    let expected = db.sql(&format!("{settings}; {query}"));
    let terms = expected
        .strip_prefix("group1|1|")
        .unwrap()
        .parse::<Value>()
        .unwrap();
    assert_eq!(terms["buckets"][0]["key"], 1);
    assert_eq!(terms["buckets"][0]["doc_count"], 1);
    let wide_limit = u64::from(u32::MAX) + 2;
    let all = format!(
        r#"{settings}; SELECT category,count(*),pdb.agg('{{"value_count":{{"field":"metadata.qty"}}}}')
         FROM products WHERE body ||| 'laptop' GROUP BY category ORDER BY count(*) ASC LIMIT {wide_limit}"#
    );
    assert_eq!(db.sql(&all).lines().count(), MATCHING_GROUPS);
    check_profiled_grouping(&db, &settings, query, &expected, false);
    assert_eq!(db.sql(&all).lines().count(), MATCHING_GROUPS);
}

#[test]
fn s3_counts_all_buckets_before_taking_topk() {
    let db = Cluster::new();
    let settings = skewed_categories(&db);
    db.sql(REMOTE_PRODUCTS);
    let error = db.error(&format!("{settings}; {LOWEST_COUNT}"));
    assert!(
        error.contains("max_term_agg_buckets") || error.contains("bucket limit"),
        "{error}"
    );
}

#[test]
fn s3_cursor_releases_cleanup_admission_after_collection() {
    let db = Cluster::new();
    let settings = selective_products(&db);
    db.sql("UPDATE products SET body='laptop' WHERE id=2");
    db.sql(REMOTE_PRODUCTS);
    db.sql("DELETE FROM products WHERE id=3");
    let query = r#"SELECT category,count(*),pdb.agg('{"terms":{"field":"metadata.qty"}}')
        FROM products WHERE body ||| 'laptop' GROUP BY category ORDER BY category"#;
    let plan = db.sql(&format!("{settings}; EXPLAIN (VERBOSE) {query}"));
    assert!(
        plan.contains("ParadeDB Aggregate Scan") && !plan.contains("DataFusion"),
        "{plan}"
    );
    let mut client = db.client();
    writeln!(client.stdin.as_mut().unwrap(),
        "{settings}; BEGIN; DECLARE c CURSOR FOR {query}; FETCH 1 FROM c; SET LOCAL application_name='paused_aggregate';").unwrap();
    wait_until(SHORT_WAIT, || {
        db.number("SELECT count(*) FROM pg_stat_activity WHERE application_name='paused_aggregate' AND state='idle in transaction'") == 1
    });
    let locks = db.number("SELECT count(*) FROM pg_locks JOIN pg_stat_activity USING (pid)
        WHERE application_name='paused_aggregate' AND locktype='page' AND relation='products_idx'::regclass AND mode='ShareLock' AND granted");
    if locks == 0 {
        db.sql("VACUUM (INDEX_CLEANUP ON) products");
    }
    let rows = db.finish(client, "FETCH ALL FROM c; COMMIT;");
    assert_eq!(locks, 0, "{rows}");
    assert!(
        rows.contains("group1|1|") && rows.contains("group2|1|"),
        "{rows}"
    );
}

#[test]
fn selective_json_terms_choose_backend_at_planning() {
    let db = Cluster::new();
    let settings = selective_products(&db);
    let query = r#"SELECT category,count(*),pdb.agg('{"terms":{"field":"metadata.qty"}}')
        FROM products WHERE body ||| 'laptop' GROUP BY category ORDER BY category"#;
    let expected = db.sql(&format!("{settings}; {query}"));
    assert!(expected.contains("group1|1|"), "{expected}");
    check_profiled_grouping(&db, &settings, query, &expected, false);
    db.bucket().clear();
    let plan = db.json(&format!(
        "{settings}; EXPLAIN (ANALYZE, VERBOSE, FORMAT JSON) {query}"
    ));
    db.assert_downloads(std::slice::from_ref(&plan));
    let gets = db.gets();
    assert!(gets.iter().all(|get| get.version.is_some()), "{gets:?}");
    let execution = &plan[0]["S3 Execution"];
    assert_eq!(
        execution["Range Requests"],
        gets.iter().collect::<HashSet<_>>().len()
    );
    let plan = plan.to_string();
    assert!(
        plan.contains("ParadeDB Aggregate Scan") && !plan.contains("DataFusion"),
        "{plan}"
    );
}

#[test]
fn bigint_sum_with_json_never_uses_lossy_fallback() {
    let db = Cluster::new();
    let settings = selective_products(&db);
    let exact = db.sql(&format!(
        "{settings}; SELECT sum(n) FROM products WHERE body ||| 'laptop'"
    ));
    assert_eq!(exact, LARGE_BIGINT.to_string());
    let text = r#"SELECT sum(n),pdb.agg('{"terms":{"field":"metadata.key"}}')
        FROM products WHERE body ||| 'laptop'"#;
    let numeric = text.replace("metadata.key", "metadata.qty");
    for ddl in [
        None,
        Some("ALTER INDEX products_idx SET(s3_profile='test',s3_min_segment_size='10MB')"),
        Some("ALTER INDEX products_idx SET(s3_min_segment_size=0); REINDEX INDEX products_idx"),
    ] {
        if let Some(ddl) = ddl {
            db.sql(ddl);
        }
        let result = db.sql(&format!("{settings}; {text}"));
        assert_eq!(result.split('|').next(), Some(exact.as_str()));
        let error = db.error(&format!("{settings}; {numeric}"));
        assert!(
            error.contains("only a text sub-field can be read as a column"),
            "{error}"
        );
        assert!(
            error.contains("Compute SUM(bigint) and pdb.agg separately"),
            "{error}"
        );
    }
}

#[test]
fn bigint_sum_with_coalesce_and_json_requires_exact_arithmetic() {
    let db = Cluster::new();
    let settings = selective_products(&db);
    let query = r#"SELECT category,sum(coalesce(n,0)),pdb.agg('{"terms":{"field":"metadata.qty"}}')
        FROM products WHERE body ||| 'laptop' GROUP BY category"#;
    let exact = db.sql("SELECT sum(coalesce(n,0)) FROM products WHERE id=1");
    assert_eq!(exact, LARGE_BIGINT.to_string());
    for ddl in [
        None,
        Some(
            "ALTER INDEX products_idx SET(s3_profile='test',s3_min_segment_size=0); REINDEX INDEX products_idx",
        ),
    ] {
        if let Some(ddl) = ddl {
            db.sql(ddl);
        }
        let error = db.error(&format!("{settings}; {query}"));
        assert!(
            error.contains("SUM(bigint)") || error.contains("wrapped expressions"),
            "{error}"
        );
    }
}

#[test]
fn selective_coalesce_on_literal_can_stay_on_tantivy() {
    let db = Cluster::new();
    let settings = selective_products(&db);
    let query = r#"SELECT category,min(coalesce(k,0)),pdb.agg('{"terms":{"field":"category"}}')
        FROM products WHERE body ||| 'laptop' GROUP BY category"#;
    let expected = db.sql(&format!("{settings}; {query}"));
    assert!(expected.contains("group1|0|"), "{expected}");
    check_profiled_grouping(&db, &settings, query, &expected, false);
}

#[test]
fn selective_coalesce_can_stay_on_tantivy() {
    let db = Cluster::new();
    let settings = selective_products(&db);
    let query = r#"SELECT category,min(coalesce(k,0)),pdb.agg('{"terms":{"field":"metadata.qty"}}')
        FROM products WHERE body ||| 'laptop' GROUP BY category"#;
    let expected = db.sql(&format!("{settings}; {query}"));
    assert!(expected.contains("group1|0|"), "{expected}");
    check_profiled_grouping(&db, &settings, query, &expected, false);
    let broad = query.replace("laptop", "mobile");
    let error = db.error(&format!("{settings}; {broad}"));
    assert!(
        error.contains("bucket limit") || error.contains("max_term_agg_buckets"),
        "{error}"
    );
}

#[test]
fn profiled_json_topk_with_having_uses_datafusion() {
    check_required_datafusion(
        "",
        r#"SELECT category,count(*),pdb.agg('{"terms":{"field":"metadata.key"}}')
        FROM products WHERE body ||| 'laptop' GROUP BY category HAVING count(*)>1
        ORDER BY count(*) DESC LIMIT 1"#,
        ["electronics|2", "silver"],
    );
    check_required_datafusion(
        "",
        r#"SELECT category,count(*),pdb.agg('{"terms":{"field":"metadata.key"}}')
        FROM products WHERE body ||| 'laptop' GROUP BY category HAVING count(*)=1
        ORDER BY count(*) DESC LIMIT 1"#,
        ["toys|1", "black"],
    );
}

fn add_tag_metadata(db: &Cluster, value: &str) {
    db.sql(&format!("DROP INDEX tags_idx; ALTER TABLE tags ADD COLUMN metadata jsonb;
        UPDATE tags SET metadata=jsonb_build_object('key',{value});
        CREATE INDEX tags_idx ON tags USING paradedb(id,product_id,(metadata::pdb.simple('columnar=true')))"));
}

fn check_nested_terms(query: &str, tag_value: &str, reason: &str, window: bool) {
    let db = Cluster::new();
    aggregate_tables(&db, false);
    add_tag_metadata(&db, tag_value);
    let sql = format!("{AGG_SETTINGS}; {query}");
    let local = db.error(&sql);
    assert!(local.contains(reason), "{local}");
    let check_plan = || {
        let explain = format!("{AGG_SETTINGS}; EXPLAIN (VERBOSE,FORMAT JSON) {query}");
        if window {
            let plan = db.json(&explain);
            assert!(
                nodes(&plan).iter().any(|n| n["Node Type"] == "WindowAgg"),
                "{plan}"
            );
            plan[0]["Plan"].clone()
        } else {
            let error = db.error(&explain);
            assert!(error.contains(reason), "{error}");
            Value::String(error)
        }
    };
    let local_plan = check_plan();
    db.sql(
        "ALTER INDEX tags_idx SET(s3_profile='test',s3_min_segment_size=0); REINDEX INDEX tags_idx",
    );
    let remote_plan = check_plan();
    assert_eq!(local_plan, remote_plan);
    assert!(!db.gets().is_empty());
    let error = db.error(&sql);
    assert!(error.contains(reason), "{error}");
    assert_eq!(
        error.lines().find(|line| line.starts_with("HINT:")),
        local.lines().find(|line| line.starts_with("HINT:")),
        "{error}"
    );
}

#[test]
fn grouped_rebound_json_path_rejects_repeated_key() {
    check_nested_terms(
        &format!("SELECT {NESTED_TERMS} {TAGS_FIRST}"),
        "id",
        "repeats on one path",
        false,
    );
}

#[test]
fn window_rebound_json_path_rejects_repeated_key() {
    check_nested_terms(
        &format!("SELECT {NESTED_TERMS} OVER () {TAGS_FIRST} ORDER BY p.id LIMIT 2"),
        "id",
        "repeats on one path",
        true,
    );
}

#[test]
fn provisional_json_binding_does_not_hide_ambiguity() {
    check_nested_terms(
        &format!("SELECT {NESTED_TERMS} {JOIN} WHERE p.body ||| 'laptop'"),
        "'blue'::text",
        "exists in more than one table",
        false,
    );
}

#[test]
fn join_window_rejects_mixed_json_types() {
    let db = Cluster::new();
    aggregate_tables(&db, true);
    let query = format!(
        r#"SELECT p.id,pdb.agg('{{"terms":{{"field":"metadata.key"}}}}') OVER ()
        {JOIN} WHERE p.body ||| 'laptop' ORDER BY p.id LIMIT 2"#
    );
    let result = db.sql(&format!("{AGG_SETTINGS}; {query}"));
    assert!(
        result.contains("black") && result.contains("silver"),
        "{result}"
    );
    db.sql(
        r#"INSERT INTO products VALUES (4,'laptop','electronics','{"key":true}');
        INSERT INTO tags VALUES (4,4); REINDEX INDEX products_idx"#,
    );
    db.bucket().clear();
    let check = || {
        let plan = db.json(&format!(
            "{AGG_SETTINGS}; EXPLAIN (VERBOSE,FORMAT JSON) {query}"
        ));
        assert!(
            nodes(&plan).iter().any(|n| n["Node Type"] == "WindowAgg"),
            "{plan}"
        );
        for action in ["", "EXPLAIN ANALYZE"] {
            let err = db.error(&format!("{AGG_SETTINGS}; {action} {query}"));
            assert!(
                err.contains("only a text sub-field can be read as a column"),
                "{err}"
            );
        }
        plan[0]["Plan"].clone()
    };
    let remote = check();
    assert!(!db.gets().is_empty());
    db.sql("ALTER INDEX products_idx RESET(s3_profile); REINDEX INDEX products_idx");
    assert_eq!(check(), remote);
}

#[test]
fn json_join_resolves_only_the_text_source() {
    let db = Cluster::new();
    aggregate_tables(&db, false);
    add_tag_metadata(&db, "id");
    let query = format!(
        r#"SELECT pdb.agg('{{"terms":{{"field":"metadata.key"}}}}') {JOIN} WHERE p.body ||| 'laptop'"#
    );
    let expected = db.json(&format!("{AGG_SETTINGS}; {query}"));
    assert_eq!(expected["buckets"][0]["key"], "black");
    let window = format!(
        r#"SELECT p.id, pdb.agg('{{"terms":{{"field":"metadata.key"}}}}') OVER ()
           {TAGS_FIRST} ORDER BY p.id LIMIT 2"#
    );
    let repeated = format!(
        r#"SELECT pdb.agg('{{"terms":{{"field":"metadata.key"}}}}'),
           pdb.agg('{{"value_count":{{"field":"metadata.key"}}}}') {TAGS_FIRST}"#
    );
    let window_expected = db.sql(&format!("{AGG_SETTINGS}; {window}"));
    let repeated_expected = db.sql(&format!("{AGG_SETTINGS}; {repeated}"));
    assert!(window_expected.contains("black") && repeated_expected.contains("black"));
    for index in ["tags_idx", "products_idx"] {
        db.sql(&format!("ALTER INDEX {index} SET(s3_profile='test',s3_min_segment_size=0); REINDEX INDEX {index}"));
        db.bucket().clear();
        let plan = db.sql(&format!("{AGG_SETTINGS}; EXPLAIN (VERBOSE) {query}"));
        assert!(plan.contains("ParadeDB Aggregate Scan"), "{plan}");
        let plan = db.sql(&format!("{AGG_SETTINGS}; EXPLAIN (VERBOSE) {window}"));
        assert!(plan.contains("ParadeDB Join Scan"), "{plan}");
        assert!(!db.gets().is_empty());
        db.bucket().clear();
        assert_eq!(db.json(&format!("{AGG_SETTINGS}; {query}")), expected);
        assert_eq!(
            db.sql(&format!("{AGG_SETTINGS}; {window}")),
            window_expected
        );
        assert_eq!(
            db.sql(&format!("{AGG_SETTINGS}; {repeated}")),
            repeated_expected
        );
    }
    db.sql("UPDATE tags SET metadata=jsonb_build_object('key','blue'::text)");
    db.sql("VACUUM tags");
    db.sql("REINDEX INDEX tags_idx");
    let tags_query = query.replace("metadata.key", "t.metadata.key");
    let tags = db.json(&format!("{AGG_SETTINGS}; {tags_query}"));
    assert_eq!(tags["buckets"][0]["key"], "blue");
    let err = db.error(&format!("{AGG_SETTINGS}; {query}"));
    assert!(err.contains("exists in more than one table"), "{err}");
    let err = db.error(&format!("{AGG_SETTINGS}; {window}"));
    assert!(err.contains("exists in more than one table"), "{err}");
    let qualified = query.replace("metadata.key", "p.metadata.key");
    assert_eq!(db.json(&format!("{AGG_SETTINGS}; {qualified}")), expected);
}

#[test]
fn unreadable_json_candidate_cannot_disambiguate_a_field() {
    let db = Cluster::new();
    aggregate_tables(&db, false);
    add_tag_metadata(&db, "'blue'::text");
    db.sql(
        "ALTER INDEX tags_idx SET(s3_profile='test',s3_min_segment_size=0); REINDEX INDEX tags_idx",
    );
    let query = format!(
        r#"{AGG_SETTINGS}; EXPLAIN SELECT pdb.agg('{{"terms":{{"field":"metadata.key"}}}}') {JOIN} WHERE p.body ||| 'laptop'"#
    );
    let ambiguous = db.error(&query);
    assert!(
        ambiguous.contains("exists in more than one table"),
        "{ambiguous}"
    );
    db.bucket().objects.clear();
    let unavailable = db.error(&query);
    assert!(unavailable.contains("S3"), "{unavailable}");
}

#[test]
fn prepared_json_aggregate_rechecks_new_segments() {
    check_prepared_json(false);
}

#[test]
fn prepared_json_window_rechecks_new_segments() {
    check_prepared_json(true);
}

fn check_prepared_json(window: bool) {
    let db = Cluster::new();
    aggregate_tables(&db, true);
    let agg = r#"pdb.agg('{"terms":{"field":"metadata.key"}}')"#;
    let query = if window {
        format!("SELECT p.id,{agg} OVER () {JOIN} WHERE p.body ||| 'laptop' ORDER BY p.id LIMIT 2")
    } else {
        format!("SELECT {agg} {JOIN} WHERE p.body ||| 'laptop'")
    };
    let output = db.finish(
        db.client(),
        &format!(
            r#"{AGG_SETTINGS};
        SET plan_cache_mode=force_generic_plan;
        PREPARE grouped AS {query};
        EXECUTE grouped;
        INSERT INTO products VALUES(4,'laptop','electronics','{{"key":true}}');
        INSERT INTO tags VALUES (4,4);
        \set ON_ERROR_STOP off
        EXECUTE grouped;
        \echo cached :SQLSTATE :LAST_ERROR_MESSAGE"#
        ),
    );
    assert!(
        output.contains("black") && output.contains("silver"),
        "{output}"
    );
    let fresh = db.error(&format!("{AGG_SETTINGS}; {query}"));
    let reason = "Field 'metadata.key' is a JSON sub-field holding bool values; only a text sub-field can be read as a column";
    assert!(fresh.contains(reason), "{fresh}");
    assert!(
        output.contains(&format!("cached XX000 Cannot execute pdb.agg: {reason}")),
        "{output}"
    );
}

#[test]
fn serial_json_window_scans_the_validated_manifest() {
    let db = Cluster::new();
    aggregate_tables(&db, true);
    let query = format!(
        r#"SELECT p.id,pdb.agg('{{"terms":{{"field":"metadata.key"}}}}') OVER ()
        {JOIN} WHERE p.body ||| 'laptop' ORDER BY p.id LIMIT 2"#
    );
    let mut client = db.client();
    writeln!(client.stdin.as_mut().unwrap(), "{AGG_SETTINGS}; SET max_parallel_workers_per_gather=0;
        SET plan_cache_mode=force_generic_plan;
        PREPARE windows AS {query}; EXPLAIN EXECUTE windows; SET application_name='prepared_window';").unwrap();
    wait_until(TIMEOUT, || {
        db.number("SELECT count(*) FROM pg_stat_activity WHERE application_name='prepared_window' AND state='idle'")==1
    });
    db.bucket().clear();
    let result = db.finish(client, "EXECUTE windows;");
    assert!(
        result.contains("ParadeDB Join Scan")
            && result.contains("black")
            && result.contains("silver"),
        "{result}"
    );
    let object = db.objects().pop().unwrap();
    let end = format!("-{}", object.data.len() - 1);
    let gets = db.gets();
    assert_eq!(
        gets.iter()
            .filter(|get| get.key == object.key
                && get
                    .range
                    .as_ref()
                    .is_some_and(|range| range.ends_with(&end)))
            .count(),
        1,
        "{gets:?}"
    );
}

#[test]
fn lifted_subplan_json_fields_stay_out_of_outer_scope() {
    let db = Cluster::new();
    aggregate_tables(&db, true);
    db.sql(r#"CREATE TABLE excluded(id int PRIMARY KEY,other_id int, metadata jsonb);
        INSERT INTO excluded VALUES (1,3,'{"key":"secret"}');
        CREATE INDEX excluded_idx ON excluded USING paradedb(id,other_id,(metadata::pdb.simple('columnar=true')));
        ANALYZE excluded"#);
    let agg = r#"pdb.agg('{"terms":{"field":"metadata.key"}}')"#;
    let from =
        format!("{JOIN} WHERE p.body ||| 'laptop' AND p.id NOT IN (SELECT other_id FROM excluded)");
    for (query, ids) in [
        (
            format!("SELECT p.id,{agg} OVER () {from} ORDER BY p.id LIMIT 2"),
            vec!["1", "2"],
        ),
        (format!("SELECT {agg} {from}"), vec![""]),
    ] {
        let plan = db.sql(&format!("{AGG_SETTINGS}; EXPLAIN (VERBOSE) {query}"));
        assert!(plan.contains("ANTI") || plan.contains("Anti"), "{plan}");
        let output = db.sql(&format!("{AGG_SETTINGS}; {query}"));
        assert!(
            output.contains("black") && output.contains("silver") && !output.contains("secret"),
            "{output}"
        );
        assert_eq!(output.lines().count(), ids.len(), "{output}");
        for (row, expected) in output.lines().zip(ids) {
            let (id, json) = row.split_once('|').unwrap_or(("", row));
            assert_eq!(id, expected);
            let result: Value = serde_json::from_str(json).unwrap();
            let mut terms: Vec<_> = result["buckets"]
                .as_array()
                .unwrap()
                .iter()
                .map(|bucket| {
                    (
                        bucket["key"].as_str().unwrap(),
                        bucket["doc_count"].as_u64().unwrap(),
                    )
                })
                .collect();
            terms.sort_unstable();
            assert_eq!(terms, [("black", 1), ("silver", 1)]);
        }
    }
}
