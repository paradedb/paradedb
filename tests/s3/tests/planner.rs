// Copyright (c) 2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0

use s3_tests::*;
use serde_json::Value;
use std::collections::BTreeSet;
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
