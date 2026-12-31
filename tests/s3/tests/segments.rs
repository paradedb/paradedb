// Copyright (c) 2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0

use s3_tests::*;
use serde_json::json;
use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::thread;
use std::time::Instant;

const SIZE: &str = "SELECT sum(byte_size) FROM pdb.index_info('idx')";
const DELETED: &str = "SELECT sum(num_deleted) FROM pdb.index_info('idx')";

#[test]
fn operator_guide() {
    const GUIDE: &str = include_str!("../../../docs/operate/index-maintenance/s3-segments.mdx");
    let mut examples = GUIDE
        .split("```sql\n")
        .skip(1)
        .map(|block| block.split_once("```").unwrap().0);
    let db = Cluster::new();
    let profiles = db.json("SHOW paradedb.s3_profiles");
    db.restart_with(&format!(
        "paradedb.s3_profiles='{}'",
        json!({"archive":profiles["test"]})
    ));
    db.sql(
        "CREATE TABLE products(id bigint PRIMARY KEY, description text);
            INSERT INTO products VALUES(1, 'wireless')",
    );
    db.sql(examples.next().unwrap());
    assert!(!db.objects().is_empty());
    db.sql(
        "DROP INDEX products_search;
            CREATE INDEX products_search ON products USING paradedb (id, description)",
    );
    db.bucket().clear();
    db.sql(examples.next().unwrap());
    let query = "SELECT id FROM products WHERE description === 'wireless'";
    wait_until(TIMEOUT, || {
        assert_eq!(db.sql(query), "1");
        !db.gets().is_empty()
    });
    assert!(db.sql(examples.next().unwrap()).contains("S3"));
    db.offline();
    for statement in examples
        .next()
        .unwrap()
        .split_terminator(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        db.sql(statement);
    }
    assert_eq!(db.sql(query), "1");
    assert!(db.bucket().requests.is_empty());
    assert!(examples.next().is_none());
}

#[test]
fn profile_transitions_in_one_backend() {
    let db = Cluster::with_cache(BUDGET);
    db.create(ROWS, false, 0);
    let mut client = db.client();
    writeln!(
        client.stdin.as_mut().unwrap(),
        "EXPLAIN (VERBOSE) {QUERY}; {OPT_IN};"
    )
    .unwrap();
    wait_until(TIMEOUT, || {
        assert_eq!(db.sql(QUERY), EXPECTED);
        !db.gets().is_empty()
    });
    db.offline();
    let output = db.finish(client, &format!(
        "EXPLAIN (VERBOSE) {QUERY}; {RESET}; EXPLAIN (VERBOSE) {QUERY}; REINDEX INDEX idx; {QUERY};"
    ));
    assert!(output.ends_with(EXPECTED));
    assert!(db.bucket().requests.is_empty());
}

#[test]
fn private_socket() {
    let db = Cluster::new();
    assert_eq!(
        fs::canonicalize(db.sql("SHOW data_directory")).unwrap(),
        db.data.canonicalize().unwrap()
    );
    assert_eq!(db.sql("SELECT inet_server_addr() IS NULL"), "t");
}

#[test]
fn local_control() {
    let db = Cluster::new();
    db.create(ROWS, false, 0);
    assert_eq!(db.count(), ROWS);
    db.sql("DELETE FROM docs WHERE id=1");
    db.sql(VACUUM);
    assert_eq!(db.count(), ROWS - 1);
    assert!(db.bucket().requests.is_empty());
}

#[test]
fn opt_in() {
    let db = Cluster::new();
    db.create(0, true, 0);
    assert!(db.objects().is_empty());
    db.insert(1, 1);
    assert_eq!(db.objects().len(), 1);
    assert_eq!(db.count(), 1);
    assert!(!db.gets().is_empty());
    for r in db.gets() {
        assert!(
            db.objects()
                .iter()
                .any(|o| o.key == r.key && Some(&o.version) == r.version.as_ref())
        );
    }
}

#[test]
fn profile_alter_search_path() {
    let db = Cluster::new();
    db.create(0, false, 0);
    db.sql(
        "CREATE SCHEMA other;
            CREATE UNLOGGED TABLE other.docs (id bigint PRIMARY KEY, body text);
            CREATE INDEX idx ON other.docs USING paradedb(id,body);
            CREATE FUNCTION move_path() RETURNS event_trigger LANGUAGE plpgsql AS $$
            BEGIN
                PERFORM set_config('search_path', 'other,public', true);
            END
            $$;
            CREATE EVENT TRIGGER move_path ON ddl_command_start WHEN TAG IN ('ALTER INDEX')
                EXECUTE FUNCTION move_path();
            ALTER INDEX idx SET(s3_profile='test')",
    );
    for (schema, enabled) in [("public", "t"), ("other", "f")] {
        assert_eq!(
            db.sql(&format!(
                "SELECT coalesce('s3_profile=test'=ANY(reloptions),false)
                FROM pg_class WHERE oid='{schema}.idx'::regclass"
            )),
            enabled
        );
    }
}

#[test]
fn profile_rejection() {
    let db = Cluster::new();
    db.create(1, true, 0);
    for kind in ["TEMP", "UNLOGGED"] {
        let table = format!("CREATE {kind} TABLE other(id bigint PRIMARY KEY, body text);");
        db.sql(&format!("{table} DROP TABLE other"));
        assert!(db.error(&format!("{table} CREATE INDEX other_idx ON other USING paradedb(id,body) WITH(s3_profile='test')")).contains("permanent"));
    }
    assert!(
        db.error("ALTER INDEX idx SET(s3_profile='unknown')")
            .contains("unknown")
    );
    assert_eq!(db.count(), 1);
}

#[test]
fn profile_permissions() {
    let db = Cluster::new();
    db.create(ROWS, true, 0);
    db.sql("CREATE ROLE app; GRANT CREATE ON SCHEMA public TO app; GRANT SELECT ON docs TO app");
    assert_eq!(db.sql(&format!("SET ROLE app; {QUERY}")), EXPECTED);
    db.sql("CREATE TABLE other (id bigint PRIMARY KEY, body text); ALTER TABLE other OWNER TO app");
    assert!(db.error("SET ROLE app; CREATE INDEX denied ON other USING paradedb(id,body) WITH(s3_profile='test')").contains("superuser"));
    db.bucket().suspended = true;
    assert!(db.error(OPT_IN).contains("versioning"));
    db.bucket().suspended = false;
}

#[test]
fn planning_outage_and_visibility() {
    let db = Cluster::new();
    db.create(ROWS, true, 0);
    db.offline();
    db.error(COUNT);
    assert!(!db.gets().is_empty());
    db.bucket().offline = false;
    db.bucket().clear();
    let group = "SELECT category,count(*) FROM docs WHERE body === 'match' GROUP BY category";
    for q in [
        QUERY,
        "SELECT * FROM docs WHERE id @@@ pdb.all() AND id > 5",
        group,
    ] {
        assert!(db.sql(&format!("EXPLAIN (VERBOSE) {q}")).contains("Scan"));
    }
    assert!(!db.gets().is_empty());
    db.sql("VACUUM docs");
    db.sql("UPDATE docs SET note='hot' WHERE id=6");
    db.sql("BEGIN; DELETE FROM docs; ROLLBACK");
    db.sql("DELETE FROM docs WHERE id<6");
    assert_eq!(db.sql(QUERY), "6\n7\n8\n9");
    assert_eq!(
        db.sql("SELECT note FROM docs WHERE body === 'match' ORDER BY id LIMIT 1"),
        "hot"
    );
    assert_eq!(db.count(), ROWS - 5);
    assert_eq!(db.sql(group), format!("shoe|{}", ROWS - 5));
}

#[test]
fn mask_union() {
    let db = Cluster::new();
    db.create(ROWS, true, 0);
    let initial = db.objects().len();
    for deleted in 1..=2 {
        db.sql(&format!("DELETE FROM docs WHERE id={deleted}"));
        db.sql(VACUUM);
        assert_eq!(db.objects().len(), initial + deleted);
        assert_eq!(db.number(DELETED), deleted);
        assert_eq!(db.count(), ROWS - deleted);
    }
    db.sql(VACUUM);
    assert_eq!(db.objects().len(), initial + 2);
    db.sql("DELETE FROM docs");
    db.sql(VACUUM);
    assert_eq!(db.count(), 0);
    assert_eq!(db.objects().len(), initial + 2);
}

#[test]
fn unverified_upload() {
    let db = Cluster::new();
    db.create(ROWS, true, 0);
    db.bucket().null_version = true;
    db.error("INSERT INTO docs VALUES (0,'match','shoe')");
    db.bucket().null_version = false;
    db.bucket().reject = true;
    db.error("REINDEX INDEX idx");
    db.bucket().reject = false;
    assert_eq!(db.count(), ROWS);
    db.bucket().corrupt = true;
    db.error(COUNT);
    db.bucket().corrupt = false;
    assert_eq!(db.count(), ROWS);
}

#[test]
fn mutable_and_reindex() {
    let db = Cluster::new();
    db.create(0, true, 100);
    db.insert(1, 3);
    assert!(db.objects().is_empty());
    assert_eq!(db.count(), 3);
    db.insert(4, ROWS);
    assert!(!db.objects().is_empty());
    assert_eq!(db.count(), ROWS);
    db.sql("REINDEX INDEX idx");
    assert_eq!(db.count(), ROWS);
}

#[test]
fn single_busy_slot_across_databases() {
    let mut db = Cluster::with_cache(&format!("{}kB", BLOCK / 1024));
    db.create(ROWS, true, 0);
    let objects = db.objects();
    assert_eq!(objects.len(), 1);
    db.bucket().pause_key = Some(objects[0].key.clone());
    db.sql("CREATE DATABASE second");
    db.database = "second";
    db.sql("CREATE EXTENSION pg_search");
    db.create(ROWS + 1, true, 0);
    db.database = "postgres";
    let cache = db.cache_file();
    assert_eq!(cache.metadata().unwrap().len() as usize, BLOCK);
    assert_eq!(cache.metadata().unwrap().permissions().mode() & 0o077, 0);
    db.store.read.pause();
    let mut owner = db.client();
    writeln!(owner.stdin.as_mut().unwrap(), "{COUNT};").unwrap();
    db.store.read.wait();
    db.database = "second";
    assert_eq!(db.count(), ROWS + 1);
    assert!(owner.try_wait().unwrap().is_none());
    assert_eq!(
        db.number(&format!(
            "SELECT count(*) FROM pg_stat_activity
        WHERE datname = 'postgres' AND state = 'active' AND query = $q${COUNT};$q$"
        )),
        1
    );
    db.store.read.release();
    assert_eq!(db.finish(owner, ""), ROWS.to_string());
    db.database = "postgres";
    assert_eq!(db.count(), ROWS);
    assert_eq!(db.cache_file(), cache);
    assert_eq!(cache.metadata().unwrap().len() as usize, BLOCK);
}

#[test]
fn unsafe_cache_path_bypasses() {
    let db = Cluster::with_cache(BUDGET);
    db.create(ROWS, true, 0);
    db.restart_with(&format!("paradedb.s3_cache_dir='{}'", db.data.display()));
    for _ in 0..2 {
        db.bucket().clear();
        assert_eq!(db.count(), ROWS);
        assert!(!db.gets().is_empty());
    }
    assert!(!db.data.join("pg_search_s3.cache").exists());
}

#[test]
fn shared_cache() {
    let db = Cluster::with_cache(BUDGET);
    db.create(ROWS, true, 0);
    db.bucket().clear();
    db.store.read.pause();
    thread::scope(|s| {
        let reads: Vec<_> = (0..3).map(|_| s.spawn(|| db.count())).collect();
        db.store.read.wait();
        db.store.read.release();
        for r in reads {
            assert_eq!(r.join().unwrap(), ROWS);
        }
    });
    let gets = db.gets();
    assert!(!gets.is_empty());
    assert_eq!(gets.iter().collect::<HashSet<_>>().len(), gets.len());
    db.cache_file();
    db.offline();
    assert_eq!(db.count(), ROWS);
    assert!(db.bucket().requests.is_empty());
    db.ctl("restart");
    db.error(COUNT);
}

#[test]
fn cache_corruption_and_metrics() {
    let db = Cluster::with_cache(BUDGET);
    db.create(ROWS, true, 0);
    db.bucket().clear();
    let plan = db.json(&format!("EXPLAIN (ANALYZE,FORMAT JSON) {QUERY}"));
    assert!(plan.to_string().contains("S3"));
    assert!(!db.gets().is_empty());
    db.bucket().clear();
    db.sql(QUERY);
    assert!(db.bucket().requests.is_empty());
    fs::File::create(db.cache_file()).unwrap();
    assert_eq!(db.sql(QUERY), EXPECTED);
    assert!(!db.gets().is_empty());
}

#[test]
fn largest_first_with_mask_and_failed_migration() {
    let db = Cluster::new();
    db.create(0, false, 0);
    db.insert(1, ROWS);
    db.insert(ROWS + 1, 3 * ROWS);
    db.sql(&format!(
        "DELETE FROM docs WHERE id>{ROWS} AND id<{}",
        3 * ROWS
    ));
    db.sql(VACUUM);
    let sizes = "SELECT byte_size FROM pdb.index_info('idx') WHERE visible ORDER BY byte_size DESC";
    let before = db.sql(sizes);
    assert_eq!(before.lines().count(), 2);
    db.bucket().reject_after = Some(2);
    db.sql(OPT_IN);
    let start = Instant::now();
    wait_until(TIMEOUT, || db.bucket().puts() >= 3);
    assert_eq!(db.objects().len(), 2);
    assert_eq!(db.count(), ROWS + 1);
    assert!(!db.gets().is_empty());
    db.bucket().reject_after = None;
    wait_until(TIMEOUT.saturating_sub(start.elapsed()), || {
        assert_eq!(db.count(), ROWS + 1);
        db.gets()
            .into_iter()
            .map(|r| r.key)
            .collect::<HashSet<_>>()
            .len()
            >= 3
    });
    assert!(start.elapsed() < TIMEOUT);
    let lengths: Vec<_> = db.objects().iter().map(|o| o.data.len()).collect();
    assert_eq!(lengths.len(), 3);
    assert!(lengths[0] > lengths[2] && lengths[1] < lengths[2]);
    assert_eq!(before, db.sql(sizes));
}

#[test]
fn idle_upload() {
    let db = Cluster::new();
    db.create(0, true, ROWS);
    db.insert(1, 3);
    wait_until(TIMEOUT, || {
        if db.objects().is_empty() {
            return false;
        }
        assert_eq!(db.count(), 3);
        !db.gets().is_empty()
    });
}

#[test]
fn migration_and_offline_exit() {
    let db = Cluster::new();
    db.create(ROWS, false, 0);
    let before = db.sql(SIZE);
    db.sql(&format!("BEGIN; {OPT_IN}; ROLLBACK"));
    assert!(db.objects().is_empty());
    db.sql(OPT_IN);
    wait_until(TIMEOUT, || {
        assert_eq!(db.count(), ROWS);
        !db.gets().is_empty()
    });
    assert_eq!(before, db.sql(SIZE));
    db.offline();
    db.sql(RESET);
    db.sql("REINDEX INDEX idx");
    assert_eq!(db.count(), ROWS);
    assert!(db.bucket().requests.is_empty());
}

#[test]
fn rollback_reset_with_insert() {
    let db = Cluster::new();
    db.create(ROWS, true, 0);
    db.bucket().clear();
    db.sql(&format!(
        "BEGIN; {RESET}; INSERT INTO docs VALUES (0,'match','shoe'); ROLLBACK"
    ));
    assert!(db.bucket().puts() > 0);
    assert_eq!(db.count(), ROWS);
}

#[test]
fn prepared_opt_in() {
    let db = Cluster::new();
    db.create(0, false, 0);
    let mut client = db.client();
    writeln!(
        client.stdin.as_mut().unwrap(),
        "BEGIN; {OPT_IN}; PREPARE TRANSACTION 'optin';"
    )
    .unwrap();
    wait_until(TIMEOUT, || {
        assert!(client.try_wait().unwrap().is_none());
        db.number("SELECT count(*) FROM pg_prepared_xacts WHERE gid='optin'") == 1
    });
    db.sql("COMMIT PREPARED 'optin'");
    db.bucket().clear();
    db.finish(client, "INSERT INTO docs VALUES (0,'match','shoe');");
    assert!(db.bucket().puts() > 0);
    assert_eq!(db.count(), 1);
}

#[test]
fn rollback_opt_in_with_insert() {
    let db = Cluster::new();
    db.create(ROWS, false, 0);
    db.sql(&format!(
        "BEGIN; {OPT_IN}; INSERT INTO docs VALUES (0,'match','shoe'); ROLLBACK"
    ));
    db.offline();
    assert_eq!(db.count(), ROWS);
    assert!(db.bucket().requests.is_empty());
}

#[test]
fn synonym_planning_and_recursive_estimates() {
    let db = Cluster::new();
    db.sql(
        "CREATE TABLE synonyms(rule pdb.synonym_rule NOT NULL);
        INSERT INTO synonyms VALUES ('sofa, couch, divan');
        CREATE INDEX synonym_idx ON synonyms USING paradedb(rule) WITH(mutable_segment_rows=0);
        CREATE TABLE items(id bigint PRIMARY KEY, body text);
        INSERT INTO items VALUES (1,'red couch'),(2,'green sofa');
        CREATE INDEX item_idx ON items USING paradedb(id,body)",
    );
    let query = "SELECT id FROM items WHERE body |||
                   (SELECT pdb.expand('sofa',rule) FROM synonyms)
                   ORDER BY pdb.score(id) DESC,id LIMIT 2";
    let explain = format!(
        "SET paradedb.explain_recursive_estimates=on; EXPLAIN (VERBOSE,FORMAT JSON) {query}"
    );
    let local = db.json(&explain);
    db.sql("ALTER INDEX synonym_idx SET(s3_profile='test',s3_min_segment_size=0); REINDEX INDEX synonym_idx");
    db.bucket().clear();
    let remote = db.json(&explain);
    assert_eq!(remote[0]["Plan"], local[0]["Plan"]);
    assert!(!db.gets().is_empty());
    db.assert_downloads(&[remote]);
    db.bucket().clear();
    let result = db.sql(query);
    let mut ids: Vec<_> = result.lines().collect();
    ids.sort_unstable();
    assert_eq!(ids, ["1", "2"]);
    assert!(!db.gets().is_empty());
}

#[test]
fn migration_with_idle_flush_disabled() {
    let db = Cluster::configured("0", "0");
    db.create(ROWS, false, 0);
    db.sql(OPT_IN);
    wait_until(SHORT_WAIT, || !db.objects().is_empty());
    assert_eq!(db.count(), ROWS);
}

#[test]
fn cold_warm_counters() {
    let db = Cluster::with_cache(BUDGET);
    db.create(ROWS, true, 0);
    for buffers in ["OFF", "ON"] {
        db.bucket().clear();
        let plan = db.json(&format!(
            "EXPLAIN (ANALYZE,BUFFERS {buffers},FORMAT JSON) {QUERY}"
        ));
        let stats = nodes(&plan)
            .into_iter()
            .find_map(|node| node.get("S3"))
            .unwrap();
        db.assert_downloads(std::slice::from_ref(&plan));
        if buffers == "OFF" {
            assert!(
                plan[0]["S3 Planning"]["Range Requests"]
                    .as_u64()
                    .unwrap_or(0)
                    > 0
            );
        }
        if buffers == "ON" {
            assert!(stats["Cache Hits"].as_u64().unwrap() > 0);
            assert!(db.gets().is_empty());
        } else {
            assert!(!db.gets().is_empty());
        }
    }
}

#[test]
fn crash_recovery() {
    const ALL_ROWS: &str = "SELECT count(*) FROM docs";
    const HEAP: &str = "SET enable_indexscan=off; SET enable_indexonlyscan=off;
        SET enable_bitmapscan=off; SET paradedb.enable_custom_scan=off;";
    let recover = |remote| {
        let db = Cluster::new();
        db.create(ROWS, remote, 0);
        db.sql("CHECKPOINT");
        db.sql("DELETE FROM docs WHERE id=2");
        db.sql(VACUUM);
        db.sql("INSERT INTO docs VALUES (0,'match','shoe')");
        db.ctl("crash");
        db.offline();
        db.ctl("start");

        let heap = db.json(&format!("{HEAP} EXPLAIN (FORMAT JSON) {ALL_ROWS}"));
        assert!(nodes(&heap).iter().any(|n| n["Node Type"] == "Seq Scan"));
        assert_eq!(db.number(&format!("{HEAP} {ALL_ROWS}")), ROWS);
        assert!(db.bucket().requests.is_empty());

        db.bucket().offline = false;
        let plan = db.json(&format!("EXPLAIN (COSTS OFF, FORMAT JSON) {ALL_ROWS}"));
        assert_eq!(db.number(ALL_ROWS), ROWS);
        assert_eq!(db.sql(QUERY), "0\n1\n3\n4");
        db.sql("DROP TABLE docs");
        assert!(!db.bucket().requests.iter().any(|r| r.method == "DELETE"));
        plan[0]["Plan"].clone()
    };
    let local = recover(false);
    assert_eq!(recover(true), local);
}
