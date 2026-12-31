// Copyright (c) 2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0

use s3_tests::*;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;

#[test]
fn explain_fetches_pinned_postings_and_populates_cache() {
    for budget in ["0", BUDGET] {
        let db = Cluster::with_cache(budget);
        db.create(ROWS, true, 0);
        db.sql("ANALYZE docs");
        let object = db.objects().pop().unwrap();
        let explain = "EXPLAIN (FORMAT JSON) SELECT id FROM docs WHERE body === 'match'";
        db.bucket().clear();
        let plan = db.json(explain);
        let gets = db.gets();
        assert!(!gets.is_empty());
        assert_eq!(plan[0]["Plan"]["Plan Rows"], ROWS, "{plan}");
        assert!(gets.iter().all(|r| r.key == object.key
            && r.version.as_ref() == Some(&object.version)
            && r.range.is_some()));
        let planning = &plan[0]["S3 Planning"];
        assert_eq!(planning["Range Requests"], gets.len(), "{plan}");
        assert_eq!(planning["Bytes Downloaded"], db.bucket().downloaded);
        if budget == "0" {
            db.bucket().clear();
            db.sql(explain);
            assert_eq!(db.gets(), gets);
        } else {
            db.offline();
            let warm = db.json(explain);
            assert_eq!(warm[0]["S3 Planning"]["Range Requests"], 0);
            assert_eq!(warm[0]["Plan"]["Plan Rows"], ROWS);
            assert!(db.bucket().requests.is_empty());
        }
    }
}

const ATTACH: &str = "SET(s3_profile='test',s3_min_segment_size='256MB')";
const SWEEP: &str = "50ms";

fn migrate(db: &Cluster, index: &str) {
    let ids = || {
        db.sql(&format!(
            "SELECT segno FROM pdb.index_info('{index}') WHERE visible"
        ))
        .lines()
        .map(str::to_owned)
        .collect::<BTreeSet<_>>()
    };
    let old = ids();
    let count = old.len();
    let layout = || {
        db.sql(&format!(
            "SELECT num_docs,num_deleted,byte_size FROM pdb.index_info('{index}')
             WHERE visible ORDER BY 1,2,3"
        ))
    };
    let before = layout();
    db.sql(&format!(
        "ALTER INDEX {index} SET(s3_profile='test',s3_min_segment_size=0)"
    ));
    wait_until(TIMEOUT, || ids().difference(&old).count() == count);
    assert_eq!(layout(), before);
    db.bucket().clear();
}

fn shape(plan: &Value) -> Vec<Value> {
    nodes(plan)
        .into_iter()
        .map(|node| {
            let child_count = node["Plans"].as_array().map_or(0, Vec::len);
            let mut node = node.clone();
            node.as_object_mut().unwrap().retain(|k, _| {
                matches!(
                    k.as_str(),
                    "Node Type"
                        | "Parent Relationship"
                        | "Custom Plan Provider"
                        | "Plan Rows"
                        | "Workers Planned"
                        | "Parallel Aware"
                        | "Index"
                        | "Index Name"
                        | "Relation Name"
                        | "Strategy"
                        | "Segment Count"
                        | "Segments"
                        | "Exec Method"
                        | "Tantivy Query"
                        | "Join Type"
                )
            });
            node["Children"] = child_count.into();
            node
        })
        .collect()
}

#[test]
fn filtered_join_keeps_both_hash_and_rank_plans() {
    const SETTINGS: &str = "SET work_mem='128MB'; SET paradedb.enable_join_custom_scan=on;";
    let db = Cluster::configured(BUDGET, SWEEP);
    db.sql("CREATE TABLE users(id int PRIMARY KEY, about_me text, reputation int);
        CREATE TABLE badges(id int PRIMARY KEY, name text, date timestamp, user_id int, class int);
        INSERT INTO users SELECT i, CASE WHEN i%30=1 THEN 'java' ELSE 'postgres' END, i%10+1
        FROM generate_series(1,12000) i;
        INSERT INTO badges SELECT i, CASE WHEN i%8=1 THEN
            (ARRAY['student','teacher','editor','supporter','scholar','commentator'])[1+(i/8)%6]
            ELSE 'other' END, '2020-01-01'::timestamp+i*interval '1 second',
            1+((i-1)*1553)%12000, 1+(i/13)%10 FROM generate_series(1,96000) i;
        SET max_parallel_maintenance_workers=0;
        CREATE INDEX users_idx ON users USING paradedb(id,(about_me::pdb.unicode_words('columnar=true')),reputation)
            WITH(partition_by='id', target_segment_count=8,mutable_segment_rows=0);
        CREATE INDEX badges_idx ON badges USING paradedb(id,(name::pdb.unicode_words('columnar=true')),date,user_id,class)
            WITH(partition_by='user_id',target_segment_count=8,mutable_segment_rows=0);
        ANALYZE users; ANALYZE badges");
    let check = |term, method| {
        let query = format!(
            "SELECT users.id,badges.id,badges.date FROM users JOIN badges
             ON badges.user_id=users.id AND badges.class=users.reputation
             WHERE users.about_me ||| '{term}' AND badges.name ||| 'student teacher editor supporter scholar commentator'
             ORDER BY badges.date DESC,badges.id DESC LIMIT 20"
        );
        let expected = db.sql(&format!(
            "SELECT users.id,badges.id,badges.date FROM users JOIN badges
             ON badges.user_id=users.id AND badges.class=users.reputation
             WHERE (users.id%30=1)={} AND badges.id%8=1
             ORDER BY badges.date DESC,badges.id DESC LIMIT 20",
            term == "java"
        ));
        assert_eq!(expected.lines().count(), 20);
        let plan = db.sql(&format!(
            "{SETTINGS} SET s3_test.join_estimates=on; EXPLAIN (VERBOSE) {query}"
        ));
        let user_estimate = if term == "java" { 400 } else { 11600 };
        assert!(
            plan.contains(&format!("Estimated rows users: {user_estimate}")),
            "{plan}"
        );
        let badges = plan
            .lines()
            .find_map(|line| line.trim().strip_prefix("Estimated rows badges: "))
            .expect("badges source estimate")
            .parse::<usize>()
            .unwrap();
        assert!((1..96000).contains(&badges), "{plan}");
        assert!(plan.contains(method), "{plan}");
        assert_eq!(db.sql(&format!("{SETTINGS} {query}")), expected);
        plan.lines()
            .filter(|line| {
                line.contains("Exec")
                    || line.contains("PgSearchScan")
                    || line.contains("Estimated rows")
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    let plans = || {
        [
            check("java", "HashJoinExec"),
            check("postgres", "RankJoinExec"),
        ]
    };
    let split_points = || {
        let points = db.json(
            "CREATE FUNCTION pg_temp.split_points(regclass,text) RETURNS text AS
            '$libdir/pg_search','test_s3_split_points_wrapper' LANGUAGE c STRICT;
            SELECT pg_temp.split_points('users_idx','id')",
        );
        assert!(!points.as_array().unwrap().is_empty());
        points
    };
    let local_points = split_points();
    eprintln!("local joins");
    let local = plans();
    assert_eq!(plans(), local);
    for index in ["users_idx", "badges_idx"] {
        db.sql(&format!("ALTER INDEX {index} {ATTACH}"));
    }
    db.bucket().clear();
    eprintln!("profile joins");
    assert_eq!(plans(), local);
    assert!(db.gets().is_empty());
    for index in ["users_idx", "badges_idx"] {
        migrate(&db, index);
        assert_eq!(split_points(), local_points);
        assert_eq!(plans(), local);
        assert!(!db.gets().is_empty());
        assert_eq!(plans(), local);
    }
}

#[test]
fn grouped_common_term_keeps_workers_and_selective_term_stays_serial() {
    const SETTINGS: &str = "SET max_parallel_workers_per_gather=3; SET parallel_setup_cost=0;
        SET parallel_tuple_cost=0; SET paradedb.enable_aggregate_custom_scan=off; SET work_mem='128MB';";
    const BATCH: usize = 100_000;
    let db = Cluster::configured("32MB", SWEEP);
    db.sql("CREATE TABLE posts(id int PRIMARY KEY,title text,body text);
        CREATE INDEX idx ON posts USING paradedb(id,(title::pdb.literal),body)
            WITH(target_segment_count=4,mutable_segment_rows=0,layer_sizes='0',background_layer_sizes='0')");
    for batch in 0..4 {
        db.sql(&format!("INSERT INTO posts SELECT i,'topic-'||(i%2503),CASE WHEN i%5=0 THEN 'help please' ELSE 'show code' END
        FROM generate_series({},{})i",batch*BATCH+1,(batch+1)*BATCH));
    }
    db.sql("ANALYZE posts");
    let check = |term, parallel| {
        let suffix = "GROUP BY title ORDER BY count(*) DESC,title LIMIT 10";
        let query = format!("SELECT title,count(*) FROM posts WHERE body ||| '{term}' {suffix}");
        let plan = db.json(&format!(
            "{SETTINGS} EXPLAIN (ANALYZE,TIMING OFF,FORMAT JSON) {query}"
        ));
        assert!(nodes(&plan).iter().any(|n| n["Index"] == "idx"), "{plan}");
        let workers = nodes(&plan)
            .into_iter()
            .find_map(|n| n["Workers Planned"].as_u64())
            .unwrap_or(0);
        let launched = nodes(&plan)
            .into_iter()
            .find_map(|n| n["Workers Launched"].as_u64())
            .unwrap_or(0);
        eprintln!("{term} planned={workers} launched={launched}");
        assert_eq!(workers > 0, parallel, "{plan}");
        let expected = db.sql(&format!(
            "SELECT title,count(*) FROM posts WHERE (id%5<>0)={parallel} {suffix}"
        ));
        assert_eq!(db.sql(&format!("{SETTINGS} {query}")), expected);
        shape(&plan)
    };
    let plans = || [check("code", true), check("help", false)];
    let local = plans();
    assert_eq!(plans(), local);
    db.sql(&format!("ALTER INDEX idx {ATTACH}"));
    assert_eq!(plans(), local);
    migrate(&db, "idx");
    assert_eq!(plans(), local);
    assert!(!db.gets().is_empty());
    db.offline();
    assert_eq!(plans(), local);
    assert!(db.bucket().requests.is_empty());
}

#[test]
fn unordered_group_limit_keeps_every_segments_metrics() {
    check_unordered_group_limit(
        3,
        [
            "SELECT tag, -i FROM (VALUES ('a',8),('b',7),('c',2),('d',1)) t(tag,n), generate_series(1,n) i",
            "SELECT tag, i FROM (VALUES ('a',1),('b',2),('c',7),('d',8)) t(tag,n), generate_series(1,n) i",
        ],
        Some(9),
    );
}

#[test]
fn unordered_group_limit_handles_merged_overflow() {
    check_unordered_group_limit(
        2,
        ["VALUES ('a',1),('b',10)", "VALUES ('a',4),('c',20)"],
        None,
    );
}

#[test]
fn unordered_group_limit_counts_non_null_integers_across_segments() {
    let db = Cluster::configured(BUDGET, SWEEP);
    db.sql(
        "CREATE TABLE posts(id serial PRIMARY KEY,tags text,score int) WITH(autovacuum_enabled=false);
         INSERT INTO posts(tags,score) VALUES ('a',1),('a',NULL),('b',NULL);
         ALTER TABLE posts ALTER COLUMN tags SET (n_distinct=1); ANALYZE posts;
         CREATE INDEX idx ON posts USING paradedb(id,(tags::pdb.literal),score)
            WITH(target_segment_count=1,mutable_segment_rows=0,layer_sizes='0',background_layer_sizes='0')",
    );
    db.sql("INSERT INTO posts(tags,score) VALUES ('a',4),('c',NULL)");
    assert_eq!(
        db.number("SELECT count(*) FROM pdb.index_info('idx') WHERE visible"),
        2
    );
    let query = "SELECT tags,count(score) FROM posts WHERE id @@@ pdb.all() GROUP BY tags LIMIT 2";
    let check = || {
        let settings =
            "SET paradedb.enable_aggregate_custom_scan=on; SET paradedb.max_term_agg_buckets=2";
        let plan = db.sql(&format!("{settings}; EXPLAIN (VERBOSE) {query}"));
        assert!(plan.contains("Tantivy Query"), "{plan}");
        assert!(
            plan.contains("Custom Scan (ParadeDB Aggregate Scan)")
                && plan.contains("Group By: tags"),
            "{plan}"
        );
        let output = db.sql(&format!("{settings}; {query}"));
        let rows = output.lines().collect::<BTreeSet<_>>();
        assert_eq!(rows.len(), 2);
        assert!(rows.contains("a|2"), "{output}");
        assert!(
            rows.is_subset(&BTreeSet::from(["a|2", "b|0", "c|0"])),
            "{output}"
        );
    };
    check();
    migrate(&db, "idx");
    check();
}

#[test]
fn unordered_group_limit_distinguishes_missing_from_real_text() {
    let sentinel = "\u{10ffff}\u{10ffff}\u{10ffff}\u{10ffff}__PDB_NULL__";
    let larger = format!("{sentinel}z");
    let db = Cluster::configured(BUDGET, SWEEP);
    db.sql(&format!("CREATE TABLE posts(id serial PRIMARY KEY, tags text, score int);
        INSERT INTO posts(tags,score) VALUES ('a',1),('a',2);
        ANALYZE posts;
        INSERT INTO posts(tags,score) VALUES ('{sentinel}',3),('{larger}',4),(NULL,5);
        CREATE INDEX idx ON posts USING paradedb(id,(tags::pdb.literal),score)
        WITH(target_segment_count=1,mutable_segment_rows=0,layer_sizes='0',background_layer_sizes='0')"));
    db.sql("INSERT INTO posts(tags,score) VALUES (NULL,6),(NULL,7)");
    let check = || {
        let query = r#"SELECT tags,count(tags),sum(score),pdb.agg('{"value_count":{"field":"tags"}}')
            FROM posts WHERE id @@@ pdb.all() GROUP BY tags"#;
        let run = |cap, bounds| {
            db.sql(&format!(
                "SET paradedb.max_term_agg_buckets={cap};
                 SELECT CASE tags WHEN '{sentinel}' THEN 'sentinel' WHEN '{larger}' THEN 'larger'
                        ELSE tags END,count,sum,(agg->>'value')::numeric::int FROM ({query} {bounds}) g"
            ))
        };
        let all = run(4, "LIMIT 4");
        assert_eq!(
            db.sql(&format!(
                "SET paradedb.max_term_agg_buckets=4;
                 SELECT tags IS NULL FROM ({query} LIMIT 4) g WHERE count=0"
            )),
            "t"
        );
        assert_eq!(
            all.lines().collect::<BTreeSet<_>>(),
            BTreeSet::from(["|0|18|0", "a|2|3|2", "sentinel|1|3|1", "larger|1|4|1"])
        );
        for (bounds, count) in [("LIMIT 3", 3), ("LIMIT 2 OFFSET 1", 2)] {
            let limited = run(3, bounds);
            let rows = limited.lines().collect::<BTreeSet<_>>();
            assert_eq!(rows.len(), count);
            assert!(rows.is_subset(&all.lines().collect()), "{limited}");
        }
        for bounds in [
            "",
            "LIMIT 3",
            "LIMIT 2 OFFSET 1",
            "LIMIT (SELECT 1)",
            "LIMIT 1 OFFSET (SELECT 1)",
            "ORDER BY length(tags) LIMIT 1",
        ] {
            let error = db.error(&format!(
                "SET paradedb.max_term_agg_buckets=2; {query} {bounds}"
            ));
            assert!(error.contains("max_term_agg_buckets"), "{error}");
        }
    };
    check();
    migrate(&db, "idx");
    check();
}

const TAG_COUNT: &str = r#"pdb.agg('{"value_count":{"field":"tags"}}')"#;

fn posts_with_stale_tag_stats(tokenizer: &str) -> Cluster {
    const LARGE_BIGINT: i64 = (1 << 53) + 1;
    let db = Cluster::configured(BUDGET, SWEEP);
    db.sql(&format!(
        "CREATE TABLE posts(id serial PRIMARY KEY, tags text, score bigint DEFAULT {LARGE_BIGINT})
            WITH(autovacuum_enabled=false);
         INSERT INTO posts(tags) VALUES ('seed'),('seed'); ANALYZE posts;
         CREATE INDEX idx ON posts USING paradedb(id,(tags::{tokenizer}),score)
            WITH(mutable_segment_rows=0,layer_sizes='0',background_layer_sizes='0')"
    ));
    db
}

#[test]
fn unordered_group_limit_requires_raw_text() {
    let db = posts_with_stale_tag_stats("pdb.literal_normalized('normalizer=lowercase')");
    db.sql("INSERT INTO posts(tags) VALUES ('a'),('A'),('b'),('B'),('c'),('C')");
    let check = || {
        let query = format!(
            "SET paradedb.enable_aggregate_custom_scan=on; SET paradedb.max_term_agg_buckets=2;
             SELECT tags,count(*),{TAG_COUNT} FROM posts WHERE id @@@ pdb.all() GROUP BY tags LIMIT 2"
        );
        assert!(db.error(&query).contains("max_term_agg_buckets"));
    };
    check();
    migrate(&db, "idx");
    check();
}

#[test]
fn unordered_group_limit_rejects_lossy_extrema_and_nested_terms() {
    let db = posts_with_stale_tag_stats("pdb.literal");
    db.sql("INSERT INTO posts(tags) VALUES ('a'),('b'),('c')");
    let check = || {
        let rejects = |metrics: &str| {
            let error = db.error(&format!(
                "SET paradedb.enable_aggregate_custom_scan=on; SET paradedb.max_term_agg_buckets=3;
                 SELECT tags,{metrics} FROM posts WHERE id @@@ pdb.all() GROUP BY tags LIMIT 1"
            ));
            assert!(error.contains("max_term_agg_buckets"), "{error}");
        };
        rejects(r#"pdb.agg('{"terms":{"field":"tags","size":1}}')"#);
        for metric in ["min(score)", "max(score)"] {
            rejects(&format!("{metric},{TAG_COUNT}"));
            rejects(metric);
        }
    };
    check();
    migrate(&db, "idx");
    check();
}

#[test]
fn unordered_group_limit_rejects_citext() {
    let db = Cluster::configured(BUDGET, SWEEP);
    db.sql(
        "CREATE EXTENSION citext;
         CREATE TABLE posts(id serial PRIMARY KEY,tags citext);
         INSERT INTO posts(tags) VALUES ('seed'),('seed'); ANALYZE posts;
         CREATE INDEX idx ON posts USING paradedb(id,(tags::pdb.literal_normalized('normalizer=raw')))
            WITH(mutable_segment_rows=0,layer_sizes='0',background_layer_sizes='0')",
    );
    db.sql("INSERT INTO posts(tags) VALUES ('a'),('A'),('b'),('B'),('c'),('C')");
    let check = || {
        let query = format!(
            "SET paradedb.max_term_agg_buckets=2;
             SELECT tags,count(*),{TAG_COUNT} FROM posts WHERE id @@@ pdb.all() GROUP BY tags LIMIT 2"
        );
        assert!(db.error(&query).contains("max_term_agg_buckets"));
    };
    check();
    migrate(&db, "idx");
    check();
}

#[test]
fn unordered_group_limit_rejects_unsupported_metrics() {
    check_unsupported_group_metrics(&[
        &format!("count(metadata->>'color'),{TAG_COUNT}"),
        "count(metadata->>'color')",
        &format!("count(score::text::real),{TAG_COUNT}"),
        r#"pdb.agg('{"sum":{"field":"score","missing":9007199254740992}}')"#,
        r#"pdb.agg('{"sum":{"field":"scores"}}')"#,
        &format!("sum(coalesce(score,0)),{TAG_COUNT}"),
        &format!("sum(score::text::real),{TAG_COUNT}"),
        &format!("min(score::text::real),{TAG_COUNT}"),
        &format!("max(score::text::real),{TAG_COUNT}"),
        &format!("count(tags::varchar),{TAG_COUNT}"),
        &format!("count(coalesce(score,0)),{TAG_COUNT}"),
        &format!("sum(score ORDER BY 1/(score-score)),{TAG_COUNT}"),
        r#"pdb.agg('{"value_count":{"field":"tags"}}',false ORDER BY 1/(score-score))"#,
    ]);
}

#[test]
fn unordered_group_limit_preserves_sum_null_semantics() {
    let db = Cluster::configured(BUDGET, SWEEP);
    db.sql(
        "CREATE TABLE posts(id serial PRIMARY KEY,tags text,score int);
         INSERT INTO posts(tags) VALUES ('seed'),('seed'); ANALYZE posts;
         CREATE INDEX idx ON posts USING paradedb(id,(tags::pdb.literal),score)
            WITH(mutable_segment_rows=0,layer_sizes='0',background_layer_sizes='0')",
    );
    db.sql("INSERT INTO posts(tags,score) VALUES ('a',NULL),('a',NULL),('b',-1),('c',5)");
    let check = || {
        let query = r#"SELECT tags,count(tags),sum(score),pdb.agg('{"sum":{"field":"score"}}') AS custom
            FROM posts WHERE id @@@ pdb.all() GROUP BY tags LIMIT 2"#;
        let settings =
            "SET paradedb.enable_aggregate_custom_scan=on; SET paradedb.max_term_agg_buckets=2";
        let plan = db.sql(&format!("{settings}; EXPLAIN (VERBOSE) {query}"));
        assert!(
            plan.contains(r#""sum""#) && !plan.contains(r#""stats""#),
            "{plan}"
        );
        assert_eq!(db.sql(&format!(
            "{settings}; SELECT tags,count,sum,(custom->>'value')::numeric::int FROM ({query}) g ORDER BY tags"
        )), "a|2||0\nb|1|-1|-1");
        let plan = db.sql(&format!(
            "SET paradedb.max_term_agg_buckets=3; EXPLAIN (VERBOSE) {query}"
        ));
        assert!(plan.contains(r#""segment_size":3,"size":2"#), "{plan}");
    };
    check();
    migrate(&db, "idx");
    check();
}

fn check_unsupported_group_metrics(metrics: &[&str]) {
    let db = Cluster::configured(BUDGET, SWEEP);
    db.sql(
        r#"CREATE TABLE posts(id serial PRIMARY KEY,tags text,score int,scores int[],
            metadata jsonb DEFAULT '[{"color":"red"}]');
         INSERT INTO posts(tags) VALUES ('seed'),('seed'); ANALYZE posts;
         CREATE INDEX idx ON posts USING paradedb(id,(tags::pdb.literal),score,scores,(metadata::pdb.literal))
            WITH(mutable_segment_rows=0,layer_sizes='0',background_layer_sizes='0')"#,
    );
    db.sql(
        "INSERT INTO posts(tags,score,scores) VALUES
        ('a',NULL,ARRAY[1,2]),('a',1,ARRAY[3,4]),('b',2,ARRAY[5,6]),('c',3,ARRAY[7,8])",
    );
    let check = || {
        let array_error = db.error(&format!(
            "SET paradedb.max_term_agg_buckets=2;
             SELECT tags,count(scores),{TAG_COUNT} FROM posts WHERE id @@@ pdb.all() GROUP BY tags LIMIT 2"
        ));
        assert!(
            array_error.contains("array columns"),
            "count(scores) failed with {array_error}"
        );
        for metric in metrics {
            let query = format!(
                "SET paradedb.enable_aggregate_custom_scan=on; SET paradedb.max_term_agg_buckets=2;
                 SELECT tags,{metric} FROM posts WHERE id @@@ pdb.all() GROUP BY tags LIMIT 2"
            );
            let error = db.error(&query);
            assert!(
                error.contains("max_term_agg_buckets"),
                "{metric} failed with {error}"
            );
        }
    };
    check();
    migrate(&db, "idx");
    check();
}

#[test]
fn unordered_group_limit_rechecks_cap_for_cached_plan() {
    let db = posts_with_stale_tag_stats("pdb.literal");
    let query =
        format!("SELECT tags,{TAG_COUNT} FROM posts WHERE id @@@ pdb.all() GROUP BY tags LIMIT 3");
    let cached = |before, after| {
        format!(
            "BEGIN; SET plan_cache_mode=force_generic_plan;
         SET paradedb.max_term_agg_buckets={before}; PREPARE grouped AS {query}; EXECUTE grouped;
         INSERT INTO posts(tags) VALUES ('a'),('b'),('c');
         SET paradedb.max_term_agg_buckets={after}; EXECUTE grouped"
        )
    };
    let check = || {
        let error = db.error(&cached(3, 2));
        assert!(error.contains("max_term_agg_buckets"), "{error}");
        let rows = db.sql(&format!("{}; {query}; ROLLBACK", cached(2, 3)));
        let rows: Vec<_> = rows.lines().collect();
        assert_eq!(rows.len(), 1 + 2 * 3);
        assert_eq!(&rows[1..4], &rows[4..]);
    };
    check();
    migrate(&db, "idx");
    check();
}

#[test]
fn unordered_group_limit_bounds_each_segment() {
    let db = posts_with_stale_tag_stats("pdb.literal");
    let plan = db.sql(&format!(
        "EXPLAIN (VERBOSE) SELECT tags,{TAG_COUNT} FROM posts WHERE id @@@ pdb.all()
         GROUP BY tags LIMIT 1 OFFSET 1"
    ));
    assert!(plan.contains(r#""segment_size":2,"size":2"#), "{plan}");
}

#[test]
fn unordered_group_limit_at_stackoverflow_cap() {
    const CAP: usize = 65_000;
    let groups = CAP + 1;
    check_unordered_group_limit(
        CAP,
        [
            &format!("SELECT i::text,-i FROM generate_series(1,{groups}) i"),
            &format!("SELECT i::text,i FROM generate_series(1,{groups}) i"),
        ],
        None,
    );
}

fn check_unordered_group_limit(
    cap: usize,
    segments: [&str; 2],
    expected_score_count: Option<usize>,
) {
    const METRICS: &str = "count(tags), min(score), max(score), sum(score)";
    const CUSTOM: &str = r#"pdb.agg('{"value_count":{"field":"tags"}}',false),
        pdb.agg('{"min":{"field":"score"}}',false), pdb.agg('{"max":{"field":"score"}}',false),
        pdb.agg('{"sum":{"field":"score"}}',false)"#;
    let db = Cluster::configured(BUDGET, SWEEP);
    db.sql(
        "CREATE TABLE posts(id serial PRIMARY KEY, tags varchar, score int,
            body text DEFAULT 'javascript') WITH(autovacuum_enabled=false);
        INSERT INTO posts(tags,score,body) VALUES ('seed',0,'other'),('seed',0,'other');
        ANALYZE posts",
    );
    db.sql(&format!(
        "SET max_parallel_maintenance_workers=0; INSERT INTO posts(tags,score) {};
        CREATE INDEX idx ON posts USING bm25(id,(tags::pdb.literal_normalized),score,body)
        WITH(target_segment_count=1,mutable_segment_rows=0,layer_sizes='0',background_layer_sizes='0')",
        segments[0]
    ));
    db.sql(&format!(
        "SET work_mem='128MB'; INSERT INTO posts(tags,score) {}",
        segments[1]
    ));
    assert_eq!(
        db.number("SELECT count(*) FROM pdb.index_info('idx') WHERE visible"),
        segments.len()
    );
    let heap = db.sql(&format!(
        "SET paradedb.enable_aggregate_custom_scan=off;
         SELECT tags,{METRICS} FROM posts WHERE score<>0 GROUP BY tags"
    ));
    let expected: BTreeMap<_, _> = heap
        .lines()
        .map(|line| line.split_once('|').unwrap())
        .collect();
    assert_eq!(expected.len(), cap + 1);
    let plan_shape = |settings: &str, query: &str| {
        let plan = db.json(&format!(
            "{settings}; EXPLAIN (VERBOSE, FORMAT JSON) {query}"
        ));
        let scan = nodes(&plan)
            .into_iter()
            .find(|node| {
                node["Custom Plan Provider"] == "ParadeDB Aggregate Scan" && node["Index"] == "idx"
            })
            .unwrap_or_else(|| panic!("{plan}"));
        assert_eq!(scan["  Group By"], "tags");
        assert!(
            scan["Tantivy Query"].to_string().contains("javascript"),
            "{plan}"
        );
        let definition = scan["  Aggregate Definition"]
            .as_str()
            .unwrap()
            .parse::<Value>()
            .unwrap();
        let terms = &definition["grouped"]["terms"];
        assert_eq!(terms["segment_size"], cap);
        assert_eq!(terms["size"], cap);
        (shape(&plan), definition)
    };
    let check = || {
        let count_plan = expected_score_count.map(|expected_count| {
            let settings = format!(
                "SET paradedb.max_term_agg_buckets={}; SET paradedb.enable_aggregate_custom_scan=on",
                expected.len()
            );
            let query = format!(
                "SELECT tags,count(score) FROM posts WHERE body ||| 'javascript' GROUP BY tags LIMIT {cap}"
            );
            let plan = plan_shape(&settings, &query);
            let rows = db.sql(&format!("{settings}; {query}"));
            let mut keys = BTreeSet::new();
            for line in rows.lines() {
                let (key, count) = line.split_once('|').unwrap();
                assert!(expected.contains_key(key) && keys.insert(key), "{line}");
                assert_eq!(count.parse::<usize>().unwrap(), expected_count, "{line}");
            }
            assert_eq!(keys.len(), cap);
            plan
        });
        let metrics = [(METRICS, "on"), (CUSTOM, "off")].map(|(metrics, enabled)| {
            let settings = format!(
                "SET paradedb.max_term_agg_buckets={cap};
                 SET paradedb.enable_aggregate_custom_scan={enabled}; SET work_mem='4GB'"
            );
            let count_score = if metrics == METRICS { ",count(score)" } else { "" };
            let query = format!(
                "SELECT tags,{metrics}{count_score} FROM posts WHERE body ||| 'javascript' GROUP BY tags LIMIT {cap}"
            );
            let plan = plan_shape(&settings, &query);
            let rows = db.sql(&format!("{settings}; {query}"));
            let mut keys = BTreeSet::new();
            for line in rows.lines() {
                let (key, values) = line.split_once('|').unwrap();
                assert!(keys.insert(key.to_owned()), "duplicate {line}");
                let actual = if metrics == CUSTOM {
                    values.split('|').map(|metric| {
                        metric.parse::<Value>().unwrap()["value"].as_f64().unwrap().to_string()
                    }).collect::<Vec<_>>().join("|")
                } else {
                    let (values, count_score) = values.rsplit_once('|').unwrap();
                    assert_eq!(count_score, expected[key].split_once('|').unwrap().0, "{line}");
                    values.to_owned()
                };
                assert_eq!(actual, expected[key], "{line}");
            }
            assert_eq!(keys.len(), cap);
            (plan, keys)
        });
        (count_plan, metrics)
    };
    let local = check();
    migrate(&db, "idx");
    assert_eq!(check(), local);
    assert!(!db.gets().is_empty());
}

#[test]
fn samples_the_same_live_segment_after_partial_and_full_migration() {
    for other_rows in [ROWS / 2, ROWS - 1] {
        check_sampling(other_rows);
    }
}

fn check_sampling(other_rows: usize) {
    let db = Cluster::configured(BUDGET, SWEEP);
    db.create(0, false, 0);
    db.insert(1, ROWS);
    db.sql(&format!(
        "INSERT INTO docs SELECT i,'other','hat' FROM generate_series({},{}) i",
        ROWS + 1,
        ROWS + other_rows
    ));
    db.sql("DELETE FROM docs WHERE id=1");
    db.sql(VACUUM);
    db.sql("ANALYZE docs");
    let sample = || {
        [
            "body === 'match'",
            "body === 'match' AND id < 20",
            "body === 'absent'",
            "body === 'match' AND id < 0",
        ]
        .map(|predicate| {
            let query = format!("SELECT id FROM docs WHERE {predicate} ORDER BY id");
            let heap = predicate
                .replace("body === 'match'", &format!("id<={ROWS}"))
                .replace("body === 'absent'", "false");
            let expected = db.sql(&format!("SELECT id FROM docs WHERE {heap} ORDER BY id"));
            let plan = db.json(&format!("EXPLAIN (ANALYZE, FORMAT JSON) {query}"));
            assert_eq!(db.sql(&query), expected);
            shape(&plan)
        })
    };
    let local = sample();
    assert_eq!(local[0][0]["Plan Rows"], ROWS - 1 + other_rows);
    assert_eq!(sample(), local);
    db.sql(&format!("ALTER INDEX idx {ATTACH}"));
    assert_eq!(sample(), local);
    assert!(db.gets().is_empty());
    let first = db.sql("SELECT segno FROM pdb.index_info('idx') WHERE visible AND num_deleted=1");
    let cutoff =
        db.number("SELECT max(byte_size-deletes_bytes) FROM pdb.index_info('idx') WHERE visible");
    db.store.verify.pause();
    db.sql(&format!(
        "ALTER INDEX idx SET(s3_min_segment_size='{cutoff} bytes')"
    ));
    db.store.verify.wait();
    let mut reader = db.client();
    writeln!(
        reader.stdin.as_mut().unwrap(),
        "BEGIN; DECLARE old_view CURSOR FOR SELECT id FROM docs WHERE body === 'match';
        FETCH 1 FROM old_view; SET LOCAL application_name='old_view';"
    )
    .unwrap();
    wait_until(SHORT_WAIT, || {
        db.number(
            "SELECT count(*) FROM pg_locks JOIN pg_stat_activity USING(pid)
         WHERE application_name='old_view' AND locktype='page' AND relation='idx'::regclass
         AND mode='ShareLock' AND granted",
        ) > 0
    });
    db.store.verify.release();
    wait_until(TIMEOUT, || {
        db.sql("SELECT segno FROM pdb.index_info('idx') WHERE visible AND num_deleted=1") != first
    });
    assert_eq!(db.objects().len(), 2);
    assert_eq!(sample(), local);
    let rows = db.finish(reader, "FETCH ALL FROM old_view; ROLLBACK;");
    let mut ids = rows
        .lines()
        .map(|s| s.parse::<usize>().unwrap())
        .collect::<Vec<_>>();
    ids.sort_unstable();
    assert!(ids.into_iter().eq(2..=ROWS));
    let second = db.sql("SELECT segno FROM pdb.index_info('idx') WHERE visible AND num_deleted=0");
    db.sql(OPT_IN);
    wait_until(TIMEOUT, || {
        db.sql("SELECT segno FROM pdb.index_info('idx') WHERE visible AND num_deleted=0") != second
    });
    assert_eq!(db.objects().len(), 3);
    assert_eq!(sample(), local);
    db.sql(RESET);
    assert_eq!(sample(), local);
}

#[test]
fn partition_and_full_scan_match_local_paths() {
    const FULL: &str = "SET max_parallel_workers_per_gather=3;
        SET parallel_setup_cost=0; SET parallel_tuple_cost=0;
        SET min_parallel_table_scan_size=0; SET enable_seqscan=off;
        SET enable_bitmapscan=off; SET paradedb.enable_custom_scan=off;";
    let db = Cluster::configured(BUDGET, SWEEP);
    db.sql(&format!("CREATE TABLE docs(id bigint, body text) PARTITION BY RANGE(id);
        CREATE TABLE empty PARTITION OF docs DEFAULT;
        CREATE TABLE small PARTITION OF docs FOR VALUES FROM (0) TO (10);
        CREATE TABLE large PARTITION OF docs FOR VALUES FROM (10) TO (MAXVALUE);
        INSERT INTO docs SELECT i, (CASE WHEN i%2=0 THEN 'match' ELSE 'other' END)||' '||md5(i::text)
            FROM generate_series(1,{PAYLOAD_ROWS}) i;
        CREATE INDEX idx ON docs USING paradedb(id,body) WITH (mutable_segment_rows=0,target_segment_count=1);
        ANALYZE docs"));
    let index =
        db.sql("SELECT indexrelid::regclass FROM pg_index WHERE indrelid='large'::regclass");
    let pages = || {
        db.number(&format!(
            "SELECT pg_relation_size('{index}') / current_setting('block_size')::int"
        ))
    };
    let local_pages = pages();
    let at_boundary = local_pages.to_string();
    let above_boundary = (local_pages + 1).to_string();
    let parallel_thresholds = ["128kB", "3200kB", "4096kB", &at_boundary, &above_boundary];
    let check = || {
        let full = parallel_thresholds.map(|minimum| {
            let plan = db.json(&format!(
                "{FULL} SET min_parallel_index_scan_size='{minimum}';
                EXPLAIN (FORMAT JSON) SELECT id FROM large"
            ));
            assert!(
                nodes(&plan)
                    .iter()
                    .any(|n| n["Node Type"] == "Index Only Scan"),
                "{plan}"
            );
            let rows = db.sql(&format!(
                "{FULL} SET min_parallel_index_scan_size='{minimum}'; SELECT id FROM large"
            ));
            let mut ids = rows
                .lines()
                .map(|row| row.parse::<usize>().unwrap())
                .collect::<Vec<_>>();
            ids.sort_unstable();
            assert!(ids.into_iter().eq(10..=PAYLOAD_ROWS));
            shape(&plan)
        });
        let query = "SELECT id FROM docs WHERE body === 'match' ORDER BY id";
        let filtered = db.json(&format!("EXPLAIN (FORMAT JSON) {query}"));
        assert_eq!(
            db.sql(query),
            db.sql("SELECT id FROM docs WHERE id%2=0 ORDER BY id")
        );
        let mut client = db.client();
        writeln!(
            client.stdin.as_mut().unwrap(),
            "BEGIN; REINDEX INDEX {index}; SET application_name='locked_leaf';"
        )
        .unwrap();
        wait_until(SHORT_WAIT, || {
            db.number("SELECT count(*) FROM pg_stat_activity WHERE application_name='locked_leaf' AND state='idle in transaction'")==1
        });
        let pruned = db.json("SET lock_timeout='1s'; EXPLAIN (FORMAT JSON) SELECT id FROM docs WHERE body === 'match' AND id<10");
        db.finish(client, "ROLLBACK;");
        assert!(nodes(&pruned).iter().all(|n| n["Relation Name"] != "large"));
        (full, shape(&filtered), shape(&pruned))
    };
    let local = check();
    assert_eq!(local.0[0][0]["Workers Planned"], 3);
    assert_eq!(local.0[1][0]["Workers Planned"], 1);
    assert!(local.0[2][0].get("Workers Planned").is_none());
    assert_eq!(local.0[3][0]["Workers Planned"], 1);
    assert!(local.0[4][0].get("Workers Planned").is_none());
    db.sql(&format!("ALTER INDEX {index} {ATTACH}"));
    assert_eq!(check(), local);
    migrate(&db, &index);
    assert_eq!(check(), local);
    db.sql(&format!("REINDEX INDEX {index}"));
    assert!(pages() < local_pages);
    assert_eq!(check(), local);
    db.sql(&format!("ALTER INDEX {index} RESET(s3_profile)"));
    assert_eq!(check(), local);
}

#[test]
fn prepared_estimates_and_io_are_scoped_to_each_explain() {
    let db = Cluster::configured("0", SWEEP);
    db.create(ROWS, false, 0);
    db.sql("ANALYZE docs");
    let plans = |mode| {
        db.bucket().clear();
        let sql = format!(
            "SET plan_cache_mode={mode}; PREPARE lookup(text) AS
            SELECT id FROM docs WHERE body === $1 ORDER BY id;
            EXPLAIN (ANALYZE,FORMAT JSON) EXECUTE lookup('match');
            EXPLAIN (ANALYZE,FORMAT JSON) EXECUTE lookup('absent');
            EXPLAIN (FORMAT JSON) SELECT 1"
        );
        let output = db.sql(&sql);
        let plans: Vec<Value> = serde_json::Deserializer::from_str(&output)
            .into_iter()
            .map(Result::unwrap)
            .collect();
        assert_eq!(plans.len(), 3);
        assert!(plans[2][0].get("S3 Planning").is_none());
        assert_eq!(
            plans[0][0]["Plan"]["Actual Rows"].as_f64(),
            Some(ROWS as f64)
        );
        assert_eq!(plans[1][0]["Plan"]["Actual Rows"].as_f64(), Some(0.0));
        if !db.objects().is_empty() {
            if mode == "force_custom_plan" {
                assert!(
                    plans[0][0]["S3 Planning"]["Range Requests"]
                        .as_u64()
                        .unwrap_or(0)
                        > 0
                );
            } else {
                assert!(plans[1][0].get("S3 Planning").is_none());
            }
            db.assert_downloads(&plans);
        }
        plans.iter().map(shape).collect::<Vec<_>>()
    };
    let modes = ["force_generic_plan", "force_custom_plan"];
    let local = modes.map(plans);
    migrate(&db, "idx");
    assert_eq!(modes.map(plans), local);
    assert_eq!(db.sql("PREPARE lookup(text) AS SELECT id FROM docs WHERE body === $1 ORDER BY id LIMIT 4; EXECUTE lookup('match')"),EXPECTED);
}

#[test]
fn multiple_scans_report_planning_once() {
    let db = Cluster::new();
    db.create(ROWS, true, 0);
    db.sql("ANALYZE docs");
    db.bucket().clear();
    let plan = db.json(&format!(
        "EXPLAIN (ANALYZE,FORMAT JSON) ({QUERY}) UNION ALL ({QUERY})"
    ));
    assert_eq!(
        nodes(&plan)
            .iter()
            .filter(|n| n["Index"] == "idx" && n["S3"]["Range Requests"].as_u64().unwrap_or(0) > 0)
            .count(),
        2
    );
    assert!(
        plan[0]["S3 Planning"]["Range Requests"]
            .as_u64()
            .unwrap_or(0)
            > 0,
        "{plan}"
    );
    db.assert_downloads(&[plan]);
}

#[test]
fn permission_hook_precedes_planning_reads() {
    let db = Cluster::with_cache(BUDGET);
    db.create(ROWS, true, 0);
    for _ in 0..2 {
        db.bucket().clear();
        for action in ["EXPLAIN", ""] {
            let error = db.error(&format!(
                "CREATE FUNCTION pg_temp.deny() RETURNS void AS
                '$libdir/pg_search','test_s3_deny_wrapper' LANGUAGE c;
                SELECT pg_temp.deny(); {action} {QUERY}"
            ));
            assert!(error.contains("denied by permission hook"), "{error}");
            assert!(db.bucket().requests.is_empty());
        }
        assert_eq!(db.sql(QUERY), EXPECTED);
    }
}

#[test]
fn denied_access_never_reads_objects() {
    let db = Cluster::with_cache(BUDGET);
    db.create(ROWS, true, 0);
    db.sql(
        "CREATE ROLE app; CREATE VIEW visible_docs AS SELECT id, body, category FROM docs;
        GRANT SELECT ON visible_docs TO app",
    );
    for _ in 0..2 {
        db.bucket().clear();
        for action in ["EXPLAIN (VERBOSE)", ""] {
            for query in [
                QUERY,
                "SELECT EXISTS(SELECT 1 FROM docs WHERE body === 'match')",
                "SELECT id FROM (SELECT id FROM docs WHERE body === 'match') d",
            ] {
                let error = db.error(&format!("SET ROLE app; {action} {query}"));
                assert!(
                    error.contains("permission denied for table docs"),
                    "{error}"
                );
            }
        }
        assert!(db.bucket().requests.is_empty());
        assert_eq!(
            db.sql(&format!(
                "SET ROLE app; {}",
                QUERY.replace("docs", "visible_docs")
            )),
            EXPECTED
        );
    }
    db.sql("GRANT SELECT(id,body,category) ON docs TO app");
    assert_eq!(db.sql(&format!("SET ROLE app; {QUERY}")), EXPECTED);
    let mut client = db.client();
    writeln!(
        client.stdin.as_mut().unwrap(),
        "SET ROLE app; SET plan_cache_mode=force_generic_plan;
        PREPARE lookup AS {QUERY}; EXECUTE lookup; SET application_name='cached_plan';"
    )
    .unwrap();
    wait_until(SHORT_WAIT, || {
        db.number("SELECT count(*) FROM pg_stat_activity WHERE application_name='cached_plan' AND state='idle'")==1
    });
    db.sql("REVOKE SELECT(body) ON docs FROM app");
    db.bucket().clear();
    let result = db.finish(
        client,
        r"\set ON_ERROR_STOP off
        EXPLAIN EXECUTE lookup;
        \echo :SQLSTATE :LAST_ERROR_MESSAGE
        EXECUTE lookup;
        \echo :SQLSTATE :LAST_ERROR_MESSAGE",
    );
    let denial = "42501 permission denied for table docs";
    assert_eq!(result, format!("{EXPECTED}\n{denial}\n{denial}"));
    assert!(db.bucket().requests.is_empty());
}

#[test]
fn changed_profile_cannot_reuse_warm_entries() {
    let db = Cluster::with_cache(BUDGET);
    db.create(ROWS, true, 0);
    assert_eq!(db.sql(QUERY), EXPECTED);
    let mut profiles = db.json("SHOW paradedb.s3_profiles");
    profiles["test"]["bucket"] = "different-bucket".into();
    db.configure(&format!("paradedb.s3_profiles='{profiles}'"));
    db.ctl("reload");
    wait_until(TIMEOUT, || db.json("SHOW paradedb.s3_profiles") == profiles);
    db.bucket().clear();
    for action in ["EXPLAIN", ""] {
        let error = db.error(&format!("{action} {QUERY}"));
        assert!(error.contains("no longer matches"), "{error}");
    }
    assert!(db.bucket().requests.is_empty());
}

#[test]
fn planner_cancellation_and_timeout_release_cache_fills() {
    for cause in [Cancel::User, Cancel::Timeout] {
        let db = Cluster::with_cache(BUDGET);
        db.create(ROWS, true, 0);
        let object = db.objects().pop().unwrap();
        let (reader, _) = db.cancel_read(&object, 0, &format!("EXPLAIN {QUERY}"), cause, |_| {});
        assert_eq!(db.finish(reader, QUERY), EXPECTED);
        db.offline();
        assert_eq!(db.sql(QUERY), EXPECTED);
        assert!(db.bucket().requests.is_empty());
    }
}

#[test]
fn damaged_or_missing_planning_ranges_never_become_empty_results() {
    let db = Cluster::new();
    db.create(ROWS, true, 0);
    let object = db.objects().pop().unwrap();
    for offset in [0, object.footer().1.len()] {
        db.bucket().corrupt_offset = Some(offset);
        for action in ["EXPLAIN", ""] {
            db.bucket().clear();
            let error = db.error(&format!("{action} {QUERY}"));
            assert!(
                error.contains("checksum") || error.contains("footer hash"),
                "{error}"
            );
            let gets = db.gets();
            assert_eq!(
                gets.iter().filter(|r| **r == *gets.last().unwrap()).count(),
                2
            );
        }
        db.bucket().corrupt_offset = None;
        assert_eq!(db.sql(QUERY), EXPECTED);
    }
    db.bucket().objects.clear();
    assert!(db.error(&format!("EXPLAIN {QUERY}")).contains("S3"));
    db.error(QUERY);
    db.bucket().objects.push(object);
    assert_eq!(db.sql(QUERY), EXPECTED);
}

#[test]
fn inlined_function_and_partition_permissions_precede_planning_reads() {
    let db = Cluster::with_cache(BUDGET);
    db.sql(&format!(
        "CREATE ROLE app;
        CREATE TABLE docs(id bigint,body text) PARTITION BY RANGE(id);
        CREATE TABLE leaf PARTITION OF docs DEFAULT;
        INSERT INTO docs SELECT i,'match' FROM generate_series(1,{ROWS})i;
        CREATE INDEX idx ON docs USING paradedb(id,body)
            WITH (s3_profile='test',s3_min_segment_size=0,mutable_segment_rows=0);
        CREATE FUNCTION names() RETURNS TABLE(id bigint) LANGUAGE sql STABLE AS
            $$ SELECT id FROM docs WHERE body === 'match' $$;
        CREATE VIEW visible AS SELECT id FROM docs WHERE body === 'match';
        GRANT SELECT ON visible TO app; ANALYZE docs"
    ));
    for _ in 0..2 {
        db.bucket().clear();
        for query in [
            "SELECT * FROM names()",
            "SELECT id FROM leaf WHERE body === 'match'",
        ] {
            for action in ["EXPLAIN", ""] {
                let error = db.error(&format!("SET ROLE app; {action} {query}"));
                assert!(error.contains("permission denied for table"), "{error}");
                assert!(db.bucket().requests.is_empty(), "{action} {query}");
            }
        }
        assert_eq!(
            db.number("SET ROLE app; SELECT count(*) FROM visible"),
            ROWS
        );
    }
    db.sql("GRANT SELECT ON docs TO app");
    assert_eq!(
        db.number("SET ROLE app; SELECT count(*) FROM names()"),
        ROWS
    );
    db.bucket().clear();
    assert!(
        db.error("SET ROLE app; SELECT id FROM leaf WHERE body === 'match'")
            .contains("permission denied for table leaf")
    );
    assert!(db.bucket().requests.is_empty());
}

#[test]
fn native_index_scan_costs_match_across_storage() {
    let db = Cluster::configured(BUDGET, SWEEP);
    db.sql(&format!("CREATE TABLE large(id bigint, body text, other int);
        INSERT INTO large SELECT i, (CASE WHEN i%2=0 THEN 'match' ELSE 'other' END)||' '||md5(i::text), i
            FROM generate_series(10,{PAYLOAD_ROWS}) i;
        CREATE INDEX idx ON large USING paradedb(id,body) WITH (mutable_segment_rows=0,target_segment_count=1);
        ANALYZE large"));
    let plans = || {
        [
            "SELECT other FROM large WHERE body === 'match'",
            "SELECT other FROM large WHERE body @@@ pdb.all()",
        ]
        .map(|query| {
            ["", "SET enable_seqscan=off; SET enable_bitmapscan=off;"].map(|settings| {
                let plan = db.json(&format!(
                    "SET max_parallel_workers_per_gather=0;
                    SET paradedb.enable_custom_scan=off; SET effective_cache_size=550;
                    {settings} EXPLAIN (FORMAT JSON) {query}"
                ));
                plan[0]["Plan"].clone()
            })
        })
    };
    let local = plans();
    assert_eq!(local[0][1]["Node Type"], "Index Scan");
    assert_eq!(local[0][1]["Plan Rows"], (PAYLOAD_ROWS - 10) / 2 + 1);
    assert_eq!(local[1][1]["Node Type"], "Index Scan");
    db.sql(&format!("ALTER INDEX idx {ATTACH}"));
    assert_eq!(plans(), local);
    migrate(&db, "idx");
    assert_eq!(plans(), local);
    db.sql("REINDEX INDEX idx");
    assert_eq!(plans(), local);
    db.sql("ALTER INDEX idx RESET(s3_profile)");
    assert_eq!(plans(), local);
}

#[test]
fn elided_branches_do_not_require_permissions() {
    let db = Cluster::new();
    db.create(ROWS, false, 0);
    db.sql(
        "CREATE ROLE app; GRANT SELECT ON docs TO app;
        CREATE TABLE private_docs(id bigint); ANALYZE docs",
    );
    let check = || {
        for query in [
            "SELECT CASE WHEN false THEN (SELECT id FROM private_docs LIMIT 1) ELSE id END
                FROM docs WHERE body === 'match' ORDER BY id LIMIT 1",
            "WITH a AS NOT MATERIALIZED (SELECT id FROM private_docs),
                  b AS NOT MATERIALIZED (SELECT * FROM a)
                SELECT id FROM docs WHERE body === 'match' ORDER BY id LIMIT 1",
            "WITH a AS NOT MATERIALIZED (SELECT id FROM private_docs),
                  b AS (SELECT * FROM a UNION ALL SELECT * FROM a)
                SELECT id FROM docs WHERE body === 'match' ORDER BY id LIMIT 1",
        ] {
            let plan = db.sql(&format!("SET ROLE app; EXPLAIN {query}"));
            assert!(plan.contains("ParadeDB Base Scan"), "{plan}");
            assert_eq!(db.sql(&format!("SET ROLE app; {query}")), "1");
        }
    };
    check();
    db.sql(&format!("{OPT_IN}; REINDEX INDEX idx"));
    db.bucket().clear();
    check();
    assert!(!db.gets().is_empty());
}

#[test]
fn cte_permissions_precede_early_estimates() {
    let db = Cluster::with_cache(BUDGET);
    db.create(ROWS, true, 0);
    let allowed = db.objects().pop().unwrap();
    db.sql("CREATE ROLE app; CREATE TABLE rules(rule pdb.synonym_rule NOT NULL);
        CREATE TABLE private_docs AS SELECT id,body FROM docs;
        CREATE INDEX idx2 ON private_docs USING paradedb(id,body)
            WITH(s3_profile='test',s3_min_segment_size=0,mutable_segment_rows=0);
        CREATE FUNCTION hidden() RETURNS TABLE(id bigint) LANGUAGE sql STABLE AS
            $$ SELECT id FROM private_docs WHERE body ||| (SELECT pdb.expand('match',rule) FROM rules) $$;
        CREATE FUNCTION hidden_docs() RETURNS TABLE(id bigint) LANGUAGE sql STABLE AS
            $$ SELECT id FROM private_docs WHERE body === 'match' $$;
        GRANT SELECT ON rules,docs TO app; ANALYZE docs; ANALYZE private_docs");
    let denied = db.objects().pop().unwrap();
    assert_ne!(allowed.key, denied.key);
    for warm in [false, true] {
        for query in [
            "WITH q AS MATERIALIZED (SELECT id FROM private_docs WHERE body ||| (SELECT pdb.expand('match',rule) FROM rules)) SELECT * FROM q",
            "WITH a AS MATERIALIZED (SELECT id FROM docs WHERE body === 'match'), b AS MATERIALIZED (SELECT id FROM private_docs WHERE body === 'match') SELECT * FROM a UNION ALL SELECT * FROM b",
            "WITH a AS MATERIALIZED (SELECT id FROM docs WHERE body === 'match'),
                  b AS (SELECT id FROM private_docs WHERE body === 'match')
                SELECT * FROM a UNION ALL SELECT * FROM b UNION ALL SELECT * FROM b",
            "SELECT * FROM hidden()",
        ] {
            for action in ["EXPLAIN", ""] {
                db.bucket().clear();
                let err = db.error(&format!("SET ROLE app; {action} {query}"));
                assert!(
                    err.contains("permission denied for table private_docs"),
                    "{err}"
                );
                assert!(db.bucket().requests.is_empty(), "{action} {query}");
            }
        }
        db.bucket().clear();
        for action in ["EXPLAIN", ""] {
            let err = db.error(&format!(
                "SET ROLE app; {action}
                WITH a AS MATERIALIZED (SELECT id FROM docs WHERE body === 'match'),
                     b AS MATERIALIZED (SELECT * FROM hidden_docs())
                SELECT * FROM a UNION ALL SELECT * FROM b"
            ));
            assert!(
                err.contains("permission denied for table private_docs"),
                "{err}"
            );
            assert!(db.bucket().requests.iter().all(|r| r.key == allowed.key));
        }
        assert_eq!(
            db.number(
                "SET ROLE app; WITH unused AS (SELECT * FROM private_docs)
            SELECT count(*) FROM docs WHERE body === 'match'"
            ),
            ROWS
        );
        assert_eq!(
            db.number("SELECT count(*) FROM private_docs WHERE body === 'match'"),
            ROWS
        );
        assert_eq!(db.gets().iter().any(|r| r.key == denied.key), !warm);
    }
}
