// Copyright (c) 2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0

use s3_tests::*;
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::FileExt;
use std::thread;
use std::time::Instant;

const THRESHOLD: usize = 64;
const DIM: usize = 64;
const TOP_K: usize = 10;
const SETTINGS: &str = "SET enable_seqscan=off; SET paradedb.vector_stats=on;
    SET paradedb.vector_adaptive_probing=off; SET paradedb.vector_cluster_max_probe=100000;";
const OPTIONS: &str = "target_segment_count=1,mutable_segment_rows=0,layer_sizes='0',
    background_layer_sizes='0',target_leaf_size=10,training_sample_ratio=1";
const VECTORS: &str = "SELECT vector_format,quantized FROM pdb.vector_info('idx','v')";
const NEAREST: &str =
    "SELECT id FROM docs WHERE id @@@ pdb.all() ORDER BY v <-> embedding(1),id LIMIT 4";

fn setup(db: &Cluster, rows: usize) {
    db.sql(&format!("CREATE EXTENSION vector;
        CREATE FUNCTION embedding(n integer) RETURNS vector LANGUAGE SQL IMMUTABLE PARALLEL SAFE
        AS $$ SELECT ARRAY(SELECT (((n*31+i*17+n*i)%1009)-500)::real FROM generate_series(1,{DIM}) i)::vector $$;
        CREATE TABLE docs(id bigint PRIMARY KEY, body text, category text, v vector({DIM}))"));
    if rows > 0 {
        insert(db, 1, rows);
    }
}

fn insert(db: &Cluster, first: usize, last: usize) {
    db.sql(&format!("INSERT INTO docs SELECT i, CASE WHEN i%3=0 THEN 'match match' ELSE 'item' END,
        CASE WHEN i%2=0 THEN 'shoe' ELSE 'hat' END,embedding(i) FROM generate_series({first},{last}) i"));
}

fn build(op: &str, quant: &str, extra: &str) -> String {
    format!("SET max_parallel_maintenance_workers=0; SET paradedb.vector_clustering_threshold={THRESHOLD};
        CREATE INDEX idx ON docs USING paradedb(id,body,(category::pdb.literal),v vector_{op}_ops)
        WITH({OPTIONS},quantization='{quant}'{extra})")
}

const REMOTE: &str = ",s3_profile='test',s3_min_segment_size=0";

#[test]
fn vector_create() {
    let db = Cluster::new();
    setup(&db, 0);
    db.sql(&build("l2", "0", REMOTE));
    insert(&db, 1, THRESHOLD - 1);
    db.sql("CREATE ROLE app; GRANT SELECT ON docs TO app");
    assert_eq!(
        db.sql(&format!("SET ROLE app; {NEAREST}")).lines().next(),
        Some("1")
    );
    assert!(!db.gets().is_empty());
}

#[test]
fn vector_alter() {
    let db = Cluster::new();
    setup(&db, THRESHOLD);
    db.sql(&build("l2", "[1,4]", ""));
    let before = db.sql(NEAREST);
    db.sql(&format!("BEGIN; {OPT_IN}; ROLLBACK"));
    assert!(db.objects().is_empty());
    db.sql(OPT_IN);
    wait_until(TIMEOUT, || {
        assert_eq!(db.sql(NEAREST), before);
        !db.gets().is_empty()
    });
    db.offline();
    db.sql(RESET);
    db.sql("REINDEX INDEX idx");
    assert_eq!(db.sql(NEAREST), before);
    assert!(db.bucket().requests.is_empty());
}

#[test]
fn vector_guardrails() {
    let db = Cluster::new();
    setup(&db, THRESHOLD);
    for kind in ["TEMP", "UNLOGGED"] {
        assert!(
            db.error(&format!(
                "CREATE {kind} TABLE tmp (LIKE docs INCLUDING ALL);
          CREATE INDEX bad ON tmp USING paradedb(id,v vector_l2_ops) WITH(s3_profile='test')"
            ))
            .contains("permanent")
        );
    }
    db.sql("CREATE ROLE app; GRANT CREATE ON SCHEMA public TO app; ALTER TABLE docs OWNER TO app");
    assert!(
        db.error(&format!("SET ROLE app; {}", build("l2", "0", REMOTE)))
            .contains("superuser")
    );
    db.sql(&build("l2", "0", ""));
    assert!(
        db.error(&format!("SET ROLE app; {OPT_IN}"))
            .contains("superuser")
    );
    assert!(
        db.error("ALTER INDEX idx SET(s3_profile='unknown')")
            .contains("unknown")
    );
    db.bucket().suspended = true;
    assert!(db.error(OPT_IN).contains("versioning"));
    assert_eq!(db.sql(NEAREST).lines().next(), Some("1"));
    assert!(db.objects().is_empty());
}

#[test]
fn live_isolation() {
    for invalid in [
        "{}",
        r#"{"region":"a","bucket":"b","prefix":"/"}"#,
        r#"{"region":"a","bucket":"b","prefix":"test","endpoint":"http://bad"}"#,
    ] {
        assert!(live_profile(invalid).is_err());
    }
    let input = r#"{"region":"a","bucket":"b","prefix":"test"}"#;
    assert_ne!(live_profile(input).unwrap(), live_profile(input).unwrap());
}

fn assert_layout(obj: &Object, ivf: bool) {
    let (footer, payload) = obj.footer();
    let mut offset = 0;
    let mut names = HashSet::new();
    for f in footer["files"].as_array().unwrap() {
        assert_eq!(f["offset"], offset);
        offset += f["length"].as_u64().unwrap();
        names.insert(f["name"].as_str().unwrap());
    }
    assert_eq!(offset as usize, payload.len());
    assert!(names.contains("vec"));
    assert_eq!(names.contains("centroids"), ivf);
}

#[test]
fn layout_boundary() {
    let db = Cluster::new();
    setup(&db, 0);
    for rows in [THRESHOLD - 1, THRESHOLD] {
        insert(&db, 1, rows);
        db.sql("UPDATE docs SET v=NULL WHERE id=2; UPDATE docs SET v=array_fill(0::real,ARRAY[64])::vector WHERE id=3");
        for quant in ["0", "[1,4]"] {
            db.sql(&build("l2", quant, ""));
            let local = db.sql(VECTORS);
            let count = db.number("SELECT sum(vector_num_vectors) FROM pdb.vector_info('idx','v')");
            assert_eq!(count, rows - 1);
            db.sql("DROP INDEX idx");
            let previous = db.objects().len();
            db.sql(&build("l2", quant, REMOTE));
            assert_eq!(db.objects().len(), previous + 1);
            assert_eq!(db.sql(VECTORS), local);
            let ivf = rows == THRESHOLD;
            assert_layout(db.objects().last().unwrap(), ivf);
            assert_eq!(
                db.number("SELECT sum(vector_num_vectors) FROM pdb.vector_info('idx','v')"),
                count
            );
            assert_eq!(
                db.sql("SELECT quantized FROM pdb.vector_config('idx','v')") == "t",
                quant != "0"
            );
            assert_eq!(
                local,
                format!(
                    "{}|{}",
                    if ivf { "ivf" } else { "flat" },
                    if ivf && quant != "0" { "t" } else { "f" }
                )
            );
            db.sql("DROP INDEX idx");
        }
        db.sql("TRUNCATE docs");
    }
    insert(&db, 1, THRESHOLD);
    db.sql("UPDATE docs SET v=NULL");
    db.sql(&build("l2", "0", ""));
    let local = db.sql(NEAREST);
    db.sql("DROP INDEX idx");
    db.sql(&build("l2", "0", REMOTE));
    assert_eq!(db.sql(NEAREST), local);
    assert_eq!(
        db.number("SELECT count(*) FROM docs WHERE id @@@ pdb.all()"),
        THRESHOLD
    );
}

#[test]
fn streamed_ivf() {
    let db = Cluster::new();
    setup(&db, ROWS);
    db.sql("UPDATE docs SET v=NULL WHERE id%97=0");
    for (extra, streamed) in [
        (REMOTE, true),
        (
            ",s3_profile='test',s3_min_segment_size=0,sort_by='none'",
            false,
        ),
    ] {
        db.bucket().clear();
        let notices = db.notices(&build("l2", "[1,4]", extra));
        let line = notices
            .lines()
            .find(|l| l.contains("ivf_build"))
            .expect("IVF build notice");
        let reads: usize = line
            .split_whitespace()
            .find_map(|s| s.strip_prefix("exact_reads="))
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(reads == 0, streamed, "{line}");
        assert_eq!(db.bucket().puts(), 1);
        assert!(db.gets().is_empty());
        assert_layout(db.objects().last().unwrap(), true);
        assert_eq!(db.sql(VECTORS), "ivf|t");
        assert_eq!(
            db.number("SELECT sum(vector_num_vectors) FROM pdb.vector_info('idx','v')"),
            ROWS - ROWS / 97
        );
        db.sql("DROP INDEX idx");
    }
}

fn scan(plan: &Value) -> &Value {
    nodes(plan)
        .into_iter()
        .find(|n| {
            n["Index"] == "idx"
                && n["Exec Method"] == "TopKScanExecState"
                && n["Vector Search"].is_object()
        })
        .unwrap_or_else(|| panic!("missing vector top-k {plan}"))
}

fn search(db: &Cluster, op: &str, filter: &str) -> String {
    let q = format!(
        "SELECT id,v {op} embedding(1) AS d FROM docs WHERE {filter} ORDER BY d,id LIMIT {TOP_K}"
    );
    let plan = db.json(&format!(
        "{SETTINGS} EXPLAIN (ANALYZE,VERBOSE,FORMAT JSON) {q}"
    ));
    let node = scan(&plan);
    assert!(node["   TopK Order By"].to_string().contains(op), "{node}");
    if filter.contains("category") {
        assert!(
            node["Tantivy Query"].to_string().contains("category"),
            "{node}"
        );
    }
    db.sql(&format!("{SETTINGS} {q}"))
}

fn ids(rows: &str) -> Vec<i64> {
    rows.lines()
        .map(|row| row.split('|').next().unwrap().parse().unwrap())
        .collect()
}

#[test]
fn nearest_and_filter() {
    let db = Cluster::new();
    setup(&db, THRESHOLD - 1);
    db.sql(
        "UPDATE docs SET category='coat' WHERE id%5=1; UPDATE docs SET v=embedding(1) WHERE id=31; UPDATE docs SET v=NULL WHERE id=17;
        CREATE TABLE reference AS TABLE docs",
    );
    for (metric, op) in [("l2", "<->"), ("cosine", "<=>"), ("ip", "<#>")] {
        db.sql(&build(metric, "0", ""));
        let filters = [
            "id @@@ pdb.all()",
            "category='shoe'",
            "category IN ('shoe','hat')",
        ];
        let local = filters.map(|filter| search(&db, op, filter));
        db.sql(OPT_IN);
        wait_until(TIMEOUT, || {
            !db.objects().is_empty() && {
                db.bucket().clear();
                db.sql(&format!("{SETTINGS} {NEAREST}"));
                !db.gets().is_empty()
            }
        });
        for (filter, expected) in filters.into_iter().zip(local) {
            let actual = search(&db, op, filter);
            assert_eq!(actual, expected);
            let predicate = if filter.contains("category") {
                filter
            } else {
                "true"
            };
            let exact=db.sql(&format!("SELECT id,v {op} embedding(1) AS d FROM reference WHERE {predicate} ORDER BY d,id LIMIT {TOP_K}"));
            assert_eq!(actual, exact);
            assert_eq!(ids(&actual), ids(&exact));
        }
        db.sql("DROP INDEX idx");
    }
}

#[test]
fn recall_and_reranking() {
    const LARGE: usize = 4096;
    let db = Cluster::with_cache(BUDGET);
    setup(&db, LARGE);
    db.sql("CREATE TABLE reference AS TABLE docs");
    let exact = ids(&db.sql(&format!(
        "SELECT id FROM reference ORDER BY v <-> embedding(1),id LIMIT {TOP_K}"
    )));
    for extra in ["", REMOTE] {
        db.sql(&build("l2", "[1,4]", extra));
        let query = format!(
            "SELECT id FROM docs WHERE id @@@ pdb.all() ORDER BY v <-> embedding(1),id LIMIT {TOP_K}"
        );
        let explain =
            format!("{SETTINGS} EXPLAIN (ANALYZE,VERBOSE,BUFFERS OFF,FORMAT JSON) {query}");
        db.offline();
        db.sql(&format!("{SETTINGS} EXPLAIN (VERBOSE) {query}"));
        assert!(db.bucket().requests.is_empty());
        db.bucket().offline = false;
        let start = Instant::now();
        let plan = db.json(&explain);
        let cold = start.elapsed();
        let node = scan(&plan);
        let stats = &node["Vector Search"];
        for key in [
            "Rows Scored Quantized Layer 0",
            "Rows Scored Full Precision",
        ] {
            assert!(stats[key].as_u64().unwrap() > 0, "{stats}");
        }
        let info: Value = serde_json::from_str(node["Segment Info"].as_str().unwrap()).unwrap();
        let logical: u64 = info
            .as_object()
            .unwrap()
            .values()
            .map(|s| s["exact_bytes_read"].as_u64().unwrap())
            .sum();
        assert!(logical > 0);
        let bytes = db.bucket().downloaded;
        let gets = db.gets();
        if extra == REMOTE {
            assert_eq!(node["S3"]["Range Requests"], gets.len());
            assert_eq!(node["S3"]["Bytes Downloaded"], bytes);
            assert!(bytes > 0);
            let objects = db.objects();
            let (footer, _) = objects[0].footer();
            let vec = footer["files"]
                .as_array()
                .unwrap()
                .iter()
                .find(|f| f["name"] == "vec")
                .unwrap();
            let offset = vec["offset"].as_u64().unwrap();
            let length = vec["length"].as_u64().unwrap();
            assert!(length > BLOCK as u64);
            assert!(gets.iter().any(|r| {
                let (a, b) = r
                    .range
                    .as_ref()
                    .unwrap()
                    .strip_prefix("bytes=")
                    .unwrap()
                    .split_once('-')
                    .unwrap();
                a.parse::<u64>().unwrap() < offset + length && b.parse::<u64>().unwrap() >= offset
            }));
        }
        db.offline();
        let start = Instant::now();
        let warm = db.json(&explain);
        let elapsed = start.elapsed();
        let actual = ids(&db.sql(&format!("{SETTINGS} {query}")));
        assert_eq!(actual.len(), TOP_K);
        let hits = actual.iter().filter(|id| exact.contains(id)).count();
        assert!(hits > 0);
        eprintln!(
            "profile={extra:?} recall={hits}/{TOP_K} cold={cold:?} warm={elapsed:?} exact_bytes={logical} GETs={} network_bytes={bytes}",
            gets.len()
        );
        assert!(db.bucket().requests.is_empty());
        if extra == REMOTE {
            assert_eq!(scan(&warm)["S3"]["Range Requests"], 0);
        }
        db.bucket().offline = false;
        let filtered = search(&db, "<->", "category='shoe'");
        let truth=ids(&db.sql(&format!("SELECT id FROM reference WHERE category='shoe' ORDER BY v <-> embedding(1),id LIMIT {TOP_K}")));
        let found = ids(&filtered);
        assert!(found.iter().all(|i| i % 2 == 0));
        let correct = found.iter().filter(|id| truth.contains(id)).count();
        assert_eq!(found.len(), TOP_K);
        assert!(correct > 0);
        eprintln!("filtered profile={extra:?} recall={correct}/{TOP_K}");
        db.sql("DROP INDEX idx");
    }
}

fn hybrid(db: &Cluster) -> String {
    let text = "SELECT id,row_number() OVER (ORDER BY pdb.score(id) DESC,id) AS r FROM docs
        WHERE body === 'match' ORDER BY pdb.score(id) DESC,id LIMIT 10";
    let vector = "SELECT id,row_number() OVER (ORDER BY v <-> embedding(1),id) AS r FROM docs
        WHERE id @@@ pdb.all() ORDER BY v <-> embedding(1),id LIMIT 10";
    let mut scores = BTreeMap::new();
    const K: f64 = 60.;
    let a = ids(&db.sql(text));
    let b = ids(&db.sql(vector));
    assert_ne!(a[0], b[0]);
    assert!(a.iter().any(|i| b.contains(i)) && a.iter().any(|i| !b.contains(i)));
    for branch in [&a, &b] {
        for (i, id) in branch.iter().enumerate() {
            *scores.entry(*id).or_insert(0.) += 1. / (K + (i + 1) as f64);
        }
    }
    let fusion=format!("WITH lexical AS ({text}), semantic AS ({vector})
        SELECT id, sum(1::float8/({K}+r)) AS score FROM (SELECT * FROM lexical UNION ALL SELECT * FROM semantic) q
        GROUP BY id ORDER BY score DESC,id");
    let plan = db.json(&format!("EXPLAIN (ANALYZE,FORMAT JSON) {fusion}"));
    assert_eq!(
        nodes(&plan).iter().filter(|n| n["Index"] == "idx").count(),
        2
    );
    let results = db.sql(&fusion);
    let mut expected: Vec<_> = scores.into_iter().collect();
    expected.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    assert_eq!(
        ids(&results),
        expected.iter().map(|r| r.0).collect::<Vec<_>>()
    );
    for (row, (_, score)) in results.lines().zip(expected) {
        let actual = row.split_once('|').unwrap().1.parse::<f64>().unwrap();
        assert!((score - actual).abs() < f64::EPSILON);
    }
    results
}

#[test]
fn mixed_migration_and_hybrid() {
    let db = Cluster::new();
    setup(&db, 0);
    db.sql(&build("l2", "0", ""));
    insert(&db, 1, 20);
    insert(&db, 21, 60);
    db.sql("UPDATE docs SET v=embedding(1) WHERE id=24");
    db.sql("DELETE FROM docs WHERE id=55");
    db.sql(VACUUM);
    let initial = search(&db, "<->", "id @@@ pdb.all()");
    let filtered = search(&db, "<->", "category='shoe'");
    let fusion = hybrid(&db);
    let segments = "SELECT segno FROM pdb.index_info('idx') WHERE visible ORDER BY segno";
    let local = db.sql(segments);
    db.bucket().reject_after = Some(1);
    db.sql(OPT_IN);
    wait_until(TIMEOUT, || db.bucket().puts() >= 2);
    assert_eq!(db.sql(segments), local);
    assert_eq!(db.sql(NEAREST).lines().next(), Some("1"));
    assert_eq!(search(&db, "<->", "id @@@ pdb.all()"), initial);
    let next = db.objects().len() + 2;
    db.bucket().reject_after = Some(next);
    wait_until(TIMEOUT, || {
        db.objects().len() == next && db.sql(segments) != local
    });
    let mixed = db.sql(segments);
    assert_eq!(mixed.lines().filter(|id| !local.contains(id)).count(), 1);
    for phase in ["mixed", "remote"] {
        if phase == "remote" {
            db.bucket().reject_after = None;
            wait_until(TIMEOUT, || {
                db.sql(segments).lines().all(|id| !local.contains(id))
            });
        }
        db.bucket().clear();
        assert_eq!(search(&db, "<->", "id @@@ pdb.all()"), initial);
        assert_eq!(search(&db, "<->", "category='shoe'"), filtered);
        assert_eq!(hybrid(&db), fusion);
        let keys: HashSet<_> = db
            .gets()
            .into_iter()
            .map(|r| (r.key, r.version.unwrap()))
            .collect();
        assert_eq!(keys.len(), if phase == "mixed" { 2 } else { 4 });
        assert_eq!(
            keys,
            db.objects()
                .into_iter()
                .skip(1)
                .map(|o| (o.key, o.version))
                .collect()
        );
    }
}

#[test]
fn vector_merge_and_snapshots() {
    let db = Cluster::new();
    setup(&db, 0);
    db.sql(&build("l2", "0", REMOTE));
    insert(&db, 1, 20);
    insert(&db, 21, 60);
    let before = db.sql(NEAREST);
    let mut old = db.client();
    let begin = format!(
        "BEGIN ISOLATION LEVEL REPEATABLE READ; SET application_name='vector_snapshot'; {NEAREST};"
    );
    writeln!(old.stdin.as_mut().unwrap(), "{begin}").unwrap();
    wait_until(TIMEOUT, || {
        db.number("SELECT count(*) FROM pg_stat_activity WHERE application_name='vector_snapshot' AND state='idle in transaction'")==1
    });
    db.sql("BEGIN; DELETE FROM docs; ROLLBACK");
    db.sql("UPDATE docs SET v=embedding(1) WHERE id=25; DELETE FROM docs WHERE id=1");
    assert_eq!(db.sql(NEAREST).lines().next(), Some("25"));
    assert_eq!(
        db.finish(old, &format!("{NEAREST}; COMMIT;")),
        format!("{before}\n{before}")
    );
    db.sql(VACUUM);
    let expected = db.sql(NEAREST);
    db.bucket().reject = true;
    db.error(MERGE);
    db.bucket().reject = false;
    assert_eq!(db.sql(NEAREST), expected);
    assert!(db.number(MERGE) > 0);
    assert_eq!(db.sql(NEAREST), expected);
    db.bucket().corrupt = true;
    assert!(db.error(NEAREST).contains("S3"));
    db.bucket().corrupt = false;
    assert_eq!(db.sql(NEAREST), expected);
}

#[test]
fn vector_scratch_and_cancellation() {
    let db = Cluster::new();
    setup(&db, ROWS);
    db.restart_with("paradedb.s3_scratch_size='128kB'");
    let ddl = build("l2", "[1,4]", REMOTE);
    let err = db.error(&ddl);
    assert!(err.contains("scratch") && !err.contains("CTID"), "{err}");
    assert_eq!(db.bucket().uploads(), 0);
    db.restart_with("paradedb.s3_scratch_size='1MB'");
    db.sql("CREATE TABLE other (LIKE docs INCLUDING ALL); INSERT INTO other TABLE docs");
    db.store.verify.pause();
    let mut writer = db.client();
    writeln!(writer.stdin.as_mut().unwrap(),
        "SET application_name='vector_build';\n\\set ON_ERROR_STOP off\n{ddl};\n\\echo :SQLSTATE\n\\set ON_ERROR_STOP on").unwrap();
    db.store.verify.wait();
    let other = ddl.replace("idx ON docs", "other_idx ON other");
    let err = db.error(&other);
    assert!(err.contains("scratch"), "{err}");
    let pid = db.number("SELECT pid FROM pg_stat_activity WHERE application_name='vector_build'");
    assert_eq!(db.sql(&format!("SELECT pg_cancel_backend({pid})")), "t");
    wait_until(TIMEOUT, || {
        db.sql(&format!(
            "SELECT state FROM pg_stat_activity WHERE pid={pid}"
        )) == "idle"
    });
    db.store.verify.release();
    const QUERY_CANCELED: &str = "57014";
    assert_eq!(
        db.finish(writer, &format!("{ddl}; SELECT pg_backend_pid();")),
        format!("{QUERY_CANCELED}\n{pid}")
    );
    db.sql(&other);
    assert_eq!(db.sql(NEAREST).lines().next(), Some("1"));
}

#[test]
fn vector_multipart_failure() {
    const PART_BYTES: usize = 8 * 1024 * 1024;
    let db = Cluster::new();
    setup(&db, PART_BYTES / (DIM * size_of::<f32>()) + 1);
    db.bucket().reject_part = Some(2);
    let ddl = build("l2", "0", REMOTE);
    assert!(db.error(&ddl).contains("S3"));
    assert!(db.bucket().requests.iter().any(|r| r.method == "DELETE"));
    assert!(db.objects().is_empty());
    assert_eq!(db.sql("SELECT to_regclass('idx')"), "");
    db.bucket().reject_part = None;
    db.sql(&ddl);
    let objects = db.objects();
    assert_eq!(objects.len(), 1);
    assert_layout(&objects[0], true);
    assert!(objects[0].data.len() > PART_BYTES);
    assert!(!db.sql(NEAREST).is_empty());
}

#[test]
fn checkpoint_precedes_upload() {
    const READY: i64 = 1;
    const GATE: i64 = 2;
    let db = Cluster::new();
    setup(&db, ROWS);
    let mut lock = db.client();
    writeln!(
        lock.stdin.as_mut().unwrap(),
        "SELECT pg_advisory_lock({GATE});"
    )
    .unwrap();
    wait_until(TIMEOUT, || {
        db.number(&format!(
            "SELECT count(*) FROM pg_locks WHERE locktype='advisory' AND objid={GATE} AND granted"
        )) == 1
    });
    let mut writer = db.client();
    let ddl = build("l2", "[1,4]", REMOTE);
    writeln!(
        writer.stdin.as_mut().unwrap(),
        "SET pg_search.test_vector_checkpoint_ready='{READY}';
        SET pg_search.test_vector_checkpoint_gate='{GATE}'; {ddl};"
    )
    .unwrap();
    wait_until(TIMEOUT, || {
        assert!(
            db.bucket().uploads() == 0,
            "upload before checkpoint released"
        );
        assert!(writer.try_wait().unwrap().is_none());
        db.number(&format!("SELECT count(*) FROM pg_locks WHERE locktype='advisory' AND objid={GATE} AND NOT granted"))==1
    });
    assert!(db.gets().is_empty());
    db.finish(lock, "");
    db.finish(writer, "");
    assert_eq!(db.objects().len(), 1);
}

#[test]
fn bad_vector_digest() {
    let db = Cluster::new();
    setup(&db, ROWS);
    db.bucket().bad_digest = true;
    let ddl = build("l2", "[1,4]", REMOTE);
    assert!(db.error(&ddl).contains("S3"));
    assert_eq!(db.sql("SELECT to_regclass('idx')"), "");
    db.bucket().bad_digest = false;
    db.sql(&ddl);
    assert_eq!(db.sql(NEAREST).lines().next(), Some("1"));
}

fn cached_vector_block(db: &Cluster, object: &Object) -> usize {
    let cache = fs::read(db.cache_file()).unwrap();
    let slots = cache.as_chunks::<BLOCK>().0;
    let blocks = object.footer().1.as_chunks::<BLOCK>().0;
    object
        .interior_blocks("vec")
        .unwrap()
        .find(|&n| slots.contains(&blocks[n]))
        .expect("cached vector block")
}

fn corrupt_cached_block(db: &Cluster, object: &Object, block: usize) {
    let (_, payload) = object.footer();
    let bytes = fs::read(db.cache_file()).unwrap();
    let slot = bytes
        .as_chunks::<BLOCK>()
        .0
        .iter()
        .position(|data| data == &payload[block * BLOCK..(block + 1) * BLOCK])
        .expect("current cache slot for vector block");
    let cache = OpenOptions::new()
        .write(true)
        .open(db.cache_file())
        .unwrap();
    cache
        .write_all_at(&[bytes[slot * BLOCK] ^ 1], (slot * BLOCK) as u64)
        .unwrap();
    db.bucket().clear();
}

#[test]
fn vector_cache_refetch() {
    let db = Cluster::with_cache(BUDGET);
    setup(&db, ROWS * 2);
    db.sql(&build("l2", "[1,4]", REMOTE));
    let query = format!("{SETTINGS} {NEAREST}");
    let expected = db.sql(&query);
    let object = db.objects().pop().unwrap();
    let block = cached_vector_block(&db, &object);
    let corrupt = || corrupt_cached_block(&db, &object, block);
    corrupt();
    assert_eq!(db.sql(&query), expected);
    assert!(db.gets().iter().any(|r| {
        r.range
            .as_ref()
            .unwrap()
            .starts_with(&format!("bytes={}-", block * BLOCK))
    }));
    corrupt();
    db.bucket().corrupt_offset = Some(block * BLOCK);
    assert!(db.error(&query).contains("checksum"));
    db.bucket().corrupt_offset = None;
    assert_eq!(db.sql(&query), expected);
}

#[test]
fn delete_during_migration() {
    let db = Cluster::new();
    setup(&db, THRESHOLD - 1);
    db.sql(&build("l2", "0", ""));
    db.store.verify.pause();
    db.sql(OPT_IN);
    db.store.verify.wait();
    let deletion = db.sql("DELETE FROM docs WHERE id=1 RETURNING pg_current_xact_id()::xid");
    thread::scope(|s| {
        let vacuum = s.spawn(|| db.sql(VACUUM));
        wait_until(TIMEOUT, || {
            vacuum.is_finished() || db.number("SELECT count(*) FROM pg_stat_activity WHERE query LIKE 'VACUUM%' AND state='active'")==1
        });
        db.store.verify.release();
        vacuum.join().unwrap();
    });
    // The migration's pre-DELETE snapshot can outlive upload verification.
    let removable = format!(
        "SELECT NOT EXISTS (SELECT FROM pg_stat_activity WHERE datname = current_database()
         AND (age(backend_xid) >= age('{deletion}'::xid)
           OR age(backend_xmin) >= age('{deletion}'::xid)))"
    );
    wait_until(TIMEOUT, || db.sql(&removable) == "t");
    db.sql(VACUUM);
    wait_until(TIMEOUT, || {
        db.bucket().clear();
        assert!(!ids(&db.sql(NEAREST)).contains(&1));
        !db.gets().is_empty()
    });
    assert_eq!(
        db.number("SELECT sum(num_deleted) FROM pdb.index_info('idx') WHERE visible"),
        1
    );
}

#[test]
fn mutable_vector() {
    let db = Cluster::new();
    setup(&db, 0);
    db.sql(&build("l2", "0", REMOTE).replace(
        "mutable_segment_rows=0",
        &format!("mutable_segment_rows={THRESHOLD}"),
    ));
    insert(&db, 1, TOP_K);
    assert_eq!(
        db.number("SELECT sum(num_docs) FROM pdb.index_info('idx') WHERE mutable"),
        TOP_K
    );
    assert!(db.objects().is_empty());
    assert_eq!(db.sql(NEAREST).lines().next(), Some("1"));
    insert(&db, TOP_K + 1, ROWS);
    assert!(!db.objects().is_empty());
    assert_eq!(db.sql(NEAREST).lines().next(), Some("1"));
    assert!(!db.gets().is_empty());
}

#[test]
fn ivf_metrics_during_migration() {
    let db = Cluster::new();
    setup(&db, ROWS);
    for (metric, op) in [("l2", "<->"), ("cosine", "<=>"), ("ip", "<#>")] {
        db.sql("UPDATE docs SET category='coat' WHERE id%5=1");
        db.sql(&build(metric, "[1,4]", ""));
        assert_eq!(db.sql(VECTORS), "ivf|t");
        insert(&db, ROWS + 1, ROWS + TOP_K);
        let filters = [
            "id @@@ pdb.all()",
            "category='shoe'",
            "category IN ('shoe','hat')",
        ];
        let local = filters.map(|filter| search(&db, op, filter));
        let segments = "SELECT segno FROM pdb.index_info('idx') WHERE visible ORDER BY segno";
        let original = db.sql(segments);
        assert_eq!(original.lines().count(), 2);
        db.bucket().reject_after = Some(db.objects().len() + 1);
        db.sql(OPT_IN);
        for remote in [1, 2] {
            if remote == 2 {
                db.bucket().reject_after = None;
            }
            wait_until(TIMEOUT, || {
                db.sql(segments)
                    .lines()
                    .filter(|id| !original.lines().any(|old| old == *id))
                    .count()
                    == remote
            });
            db.bucket().clear();
            for (filter, expected) in filters.iter().zip(&local) {
                assert_eq!(&search(&db, op, filter), expected);
            }
            assert!(!db.gets().is_empty());
        }
        db.sql(&format!("DROP INDEX idx; DELETE FROM docs WHERE id>{ROWS}"));
    }
}

#[test]
fn vector_placement_includes_vector_files() {
    let db = Cluster::new();
    setup(&db, THRESHOLD - 1);
    db.sql(&build("l2", "0", ",s3_profile='test'"));
    assert!(db.objects().is_empty());
    assert_eq!(db.sql(NEAREST).lines().next(), Some("1"));
    insert(&db, THRESHOLD, ROWS);
    assert_eq!(db.objects().len(), 1);
    db.sql("REINDEX INDEX idx");
    let objects = db.objects();
    assert_eq!(objects.len(), 2);
    let (footer, payload) = objects.last().unwrap().footer();
    assert_eq!(
        db.number("SELECT byte_size FROM pdb.index_info('idx') WHERE visible"),
        payload.len()
    );
    let vector_bytes: usize = footer["files"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| matches!(f["name"].as_str(), Some("vec" | "centroids" | "stats")))
        .map(|f| f["length"].as_u64().unwrap() as usize)
        .sum();
    assert!(payload.len() >= DEFAULT_BYTES && payload.len() - vector_bytes < DEFAULT_BYTES);
    assert_eq!(db.sql(NEAREST).lines().next(), Some("1"));
}

const GROUPED: &str = "SELECT c.post_id
    FROM docs c JOIN posts p ON c.post_id = p.id
    WHERE p.id @@@ pdb.all() AND p.score >= 10 AND c.v IS NOT NULL
    GROUP BY c.post_id ORDER BY MIN(c.v <-> embedding(1)), c.post_id LIMIT 4";

fn vector_payload(statement: &str, expected: &str) -> (Cluster, Object, usize, String) {
    let db = Cluster::with_cache(BUDGET);
    setup(&db, 0);
    db.sql(&format!(
        "ALTER TABLE docs ADD COLUMN post_id bigint;
        INSERT INTO docs(id,post_id,v)
        SELECT i,(i+1)/2, embedding(1) + array_fill(i::real, ARRAY[{DIM}])::vector
        FROM generate_series(1,{ROWS}) i;
        INSERT INTO docs(id,post_id,v)
        VALUES(0,0,embedding(1) + array_fill(({ROWS}+1)::real, ARRAY[{DIM}])::vector);
        CREATE TABLE posts(id bigint PRIMARY KEY, score int);
        INSERT INTO posts SELECT i,i*5 FROM generate_series(1,{ROWS}/2) i;
        INSERT INTO posts VALUES(0,10);
        CREATE INDEX posts_idx ON posts USING paradedb(id,score) WITH (mutable_segment_rows=0)"
    ));
    db.sql(&build("l2", "0", REMOTE).replace("id,body", "id,post_id,body"));
    db.sql("ANALYZE posts,docs");
    db.bucket().clear();
    let settings = format!("{SETTINGS} SET paradedb.enable_join_custom_scan=on;");
    let query = format!("{settings} {statement}");
    let explain = db.sql(&format!(
        "{settings} EXPLAIN (ANALYZE,VERBOSE,FORMAT JSON) {statement}"
    ));
    let plan: Value = serde_json::from_str(&explain).unwrap();
    if statement == GROUPED {
        let node = nodes(&plan)
            .into_iter()
            .find(|n| n["Custom Plan Provider"] == "ParadeDB Aggregate Scan")
            .unwrap();
        assert_eq!(node["Backend"], "DataFusion");
        assert_eq!(node["Group By"], "post_id");
        assert_eq!(node["Vector Search"]["Table"], "c");
        assert!(
            node["Vector Search"]["Rows Scored Full Precision"]
                .as_u64()
                .unwrap()
                > 0
        );
        assert!(
            explain
                .lines()
                .any(|line| line.contains("PgSearchScan: table=p")
                    && line.contains(r#"\"field\":\"score\",\"lower_bound\":{\"included\":10}"#)),
            "{explain}"
        );
    } else {
        assert!(scan(&plan)["Actual Rows"].as_f64().unwrap() > 0.0);
    }
    assert_eq!(db.sql(&query), expected);
    let object = db.objects().pop().unwrap();
    let block = cached_vector_block(&db, &object);
    assert!(object.requested(&db, block * BLOCK), "{:?}", db.gets());
    corrupt_cached_block(&db, &object, block);
    (db, object, block * BLOCK, query)
}

fn vector_read_cancel(statement: &str, expected: &str, cause: Cancel) {
    let (db, object, offset, query) = vector_payload(statement, expected);
    let peer = db.client();
    let (reader, _) = db.cancel_read(&object, offset, &query, cause, |_| {});
    assert_eq!(db.finish(reader, &query), expected);
    assert_eq!(db.finish(peer, &query), expected);
    db.offline();
    assert_eq!(db.sql(&query), expected);
    assert!(db.bucket().requests.is_empty());
}

const GROUPED_IDS: &str = "2\n3\n4\n5";

#[test]
fn grouped_read_cancel() {
    vector_read_cancel(GROUPED, GROUPED_IDS, Cancel::User);
}

#[test]
fn grouped_read_timeout() {
    vector_read_cancel(GROUPED, GROUPED_IDS, Cancel::Timeout);
}

#[test]
fn standalone_read_cancel() {
    vector_read_cancel(NEAREST, EXPECTED, Cancel::User);
}

#[test]
fn before_vector_read_cancel() {
    vector_read_cancel(GROUPED, GROUPED_IDS, Cancel::BeforeFetch);
}

#[test]
fn cache_wait_read_cancel() {
    let (db, object, offset, query) = vector_payload(GROUPED, GROUPED_IDS);
    db.bucket().pause_key = Some(object.key.clone());
    db.bucket().pause_read_covering = Some(offset);
    db.store.read.pause();
    let mut owner = db.client();
    writeln!(owner.stdin.as_mut().unwrap(), "{query};").unwrap();
    db.store.read.wait();
    assert!(object.requested(&db, offset));
    let (waiter, _) = db.cancel_read(&object, offset, &query, Cancel::CacheWait, |_| {});
    assert_eq!(db.finish(owner, ""), GROUPED_IDS);
    assert_eq!(db.finish(waiter, &query), GROUPED_IDS);
    assert_eq!(db.gets().len(), 1);
}

#[test]
fn grouped_read_checksum_failure() {
    let (db, object, offset, query) = vector_payload(GROUPED, GROUPED_IDS);
    db.bucket().corrupt_offset = Some(offset);
    let diagnostics = db.finish(
        db.client(),
        &format!("\\set ON_ERROR_STOP off\n{query};\n\\echo :SQLSTATE :LAST_ERROR_MESSAGE"),
    );
    assert!(object.requested(&db, offset));
    assert!(
        diagnostics.starts_with("XX000 ") && diagnostics.contains("checksum"),
        "{diagnostics}"
    );
    db.bucket().corrupt_offset = None;
    assert_eq!(db.sql(&query), GROUPED_IDS);
}
