// Copyright (c) 2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0

use s3_tests::*;
use serde_json::{Deserializer, Value};

const DIMENSIONS: usize = 384;
const ROW_COUNT: usize = 8192;
const TOP_K: usize = 10;
const SELECTIVE: &str = "category='shoe'";
const FILTERS: [&str; 3] = [SELECTIVE, "category='boot'", "id @@@ pdb.all()"];
const SETTINGS: &str = "SET enable_seqscan=off; SET paradedb.vector_stats=on;
    SET paradedb.vector_adaptive_probing=off; SET paradedb.vector_cluster_max_probe=100000;";
const SEGMENT: &str = "SELECT segno FROM pdb.index_info('idx') WHERE visible";

struct Search {
    rows: String,
    stats: Value,
    segment: Value,
}

fn measured(db: &Cluster, query: &str, columns: &str, repeats: usize) -> Vec<(Value, String)> {
    let explain = format!(
        "EXPLAIN (ANALYZE,VERBOSE,BUFFERS OFF,FORMAT JSON) CREATE TEMP TABLE measured AS {query};
         SELECT to_json(string_agg(concat_ws('|', {columns}), chr(10) ORDER BY ctid)) FROM measured;
         DROP TABLE measured;"
    );
    let output = db.sql(&format!("{SETTINGS} {}", explain.repeat(repeats)));
    let mut values = Deserializer::from_str(&output).into_iter::<Value>();
    let runs = (0..repeats)
        .map(|_| {
            let plan = values.next().unwrap().unwrap();
            let rows = values.next().unwrap().unwrap().as_str().unwrap().to_owned();
            (plan, rows)
        })
        .collect();
    assert!(values.next().is_none());
    runs
}

fn search(db: &Cluster, filter: &str) -> Search {
    let query = format!(
        "SELECT id,v <-> embedding(1) AS d FROM docs WHERE {filter} ORDER BY d,id LIMIT {TOP_K}"
    );
    let (plan, rows) = measured(db, &query, "id,d", 1).pop().unwrap();
    let node = nodes(&plan)
        .into_iter()
        .find(|n| n["Index"] == "idx" && n["Exec Method"] == "TopKScanExecState")
        .unwrap_or_else(|| panic!("missing vector scan {plan}"));
    if filter.contains("category") {
        assert!(
            node["Tantivy Query"].to_string().contains("category"),
            "{node}"
        );
        assert!(node["Vector Search"]["Filtering"].is_string(), "{node}");
    }
    let info: Value = serde_json::from_str(node["Segment Info"].as_str().unwrap()).unwrap();
    let segments = info.as_object().unwrap();
    assert_eq!(segments.len(), 1);
    let segment = segments.values().next().unwrap().clone();
    eprintln!(
        "{filter}: layer0={} reads={} full_clusters={} scored={} layer1={} exact={} verified={} hits={} downloaded={} ms={}",
        segment["layer0_bytes_read"],
        segment["layer0_reads"],
        segment["layer0_full_clusters"],
        segment["layer0_scored"],
        segment["layer1_bytes_read"],
        segment["exact_bytes_read"],
        node["S3"]["Bytes Verified"],
        node["S3"]["Cache Hits"],
        node["S3"]["Bytes Downloaded"],
        plan[0]["Execution Time"]
    );
    assert_eq!(rows, db.sql(&format!("{SETTINGS} {query}")));
    assert_eq!(rows.lines().count(), TOP_K);
    Search {
        rows,
        stats: node["Vector Search"].clone(),
        segment,
    }
}

#[test]
fn quantized_reads_match_the_local_segment() {
    let db = Cluster::with_cache("32MB");
    db.sql(&format!(
        "CREATE EXTENSION vector;
         CREATE FUNCTION embedding(n integer) RETURNS vector LANGUAGE SQL IMMUTABLE PARALLEL SAFE
         AS $$ SELECT ARRAY(SELECT hashtextextended(n::text || ':' || i::text, 81985529216486895)::real/1e18
            FROM generate_series(1,{DIMENSIONS}) i)::vector $$;
         CREATE TABLE docs(id bigint PRIMARY KEY, category text, v vector({DIMENSIONS}));
         INSERT INTO docs SELECT i, CASE WHEN i%100=1 THEN 'shoe' WHEN i%2=0 THEN 'boot' ELSE 'hat' END,
            embedding(i) FROM generate_series(1,{ROW_COUNT}) i;
         ANALYZE docs;"
    ));
    let exact = FILTERS.map(|filter| {
        let predicate = if filter.contains("category") {
            filter
        } else {
            "true"
        };
        db.sql(&format!(
            "SELECT id FROM docs WHERE {predicate} ORDER BY v <-> embedding(1),id LIMIT {TOP_K}"
        ))
    });
    db.sql(
        "SET max_parallel_maintenance_workers=0;
         SET paradedb.vector_clustering_threshold=64;
         CREATE INDEX idx ON docs USING paradedb(id,(category::pdb.literal),v vector_l2_ops)
         WITH(target_segment_count=1,mutable_segment_rows=0,layer_sizes='0',background_layer_sizes='0',
            target_leaf_size=256,training_sample_ratio=1,quantization='[1,4]')",
    );
    let before = db.sql(SEGMENT);
    let local = FILTERS.map(|filter| search(&db, filter));
    assert!(local[0].segment["layer0_bytes_read"].as_u64().unwrap() > 0);
    assert_eq!(local[0].stats["Filtering"], "Pre (postings)");
    db.sql(OPT_IN);
    wait_until(TIMEOUT, || db.sql(SEGMENT) != before);
    let objects = db.objects();
    assert_eq!(objects.len(), 1);
    db.bucket().clear();
    for warm in [false, true] {
        if warm {
            db.offline();
        }
        for ((filter, expected), truth) in FILTERS.into_iter().zip(&local).zip(&exact) {
            let actual = search(&db, filter);
            assert_eq!(actual.rows, expected.rows, "{filter}");
            let recall = |rows: &str| {
                rows.lines()
                    .filter(|row| truth.lines().any(|id| id == row.split_once('|').unwrap().0))
                    .count()
            };
            let local_hits = recall(&expected.rows);
            assert!(local_hits > 0, "{filter}");
            assert_eq!(recall(&actual.rows), local_hits);
            eprintln!("{filter} local and S3 recall {local_hits}/{TOP_K}");
            for field in [
                "Filtering",
                "Work Budget",
                "Clusters Probed",
                "Rows Visited Total",
                "Segments Ivf",
            ] {
                if field != "Filtering" {
                    assert!(expected.stats[field].is_number(), "{field}");
                }
                assert_eq!(
                    actual.stats[field], expected.stats[field],
                    "{filter} {field}"
                );
            }
            for field in [
                "layer0_bytes_read",
                "layer0_reads",
                "layer0_full_clusters",
                "layer0_scored",
                "layer1_bytes_read",
                "exact_bytes_read",
                "candidates_scored",
                "exact_rows",
            ] {
                assert!(expected.segment[field].is_number(), "{field}");
                assert_eq!(
                    actual.segment[field], expected.segment[field],
                    "{filter} {field}"
                );
            }
        }
        let gets = db.gets();
        assert_eq!(gets.is_empty(), warm);
        assert!(gets.iter().all(|r| r.key == objects[0].key && r.version.as_ref() == Some(&objects[0].version)));
    }
    repeated_reads(
        &db,
        &format!(
            "SELECT id,v <-> embedding(1) AS d FROM docs WHERE {SELECTIVE} ORDER BY d,id LIMIT {TOP_K}"
        ),
        "id,d",
        &local[0].rows,
    );
}

fn repeated_reads(db: &Cluster, query: &str, columns: &str, expected: &str) {
    const REPEATS: usize = 6;
    let (counts, totals): (Vec<_>, Vec<_>) = measured(db, query, columns, REPEATS)
        .into_iter()
        .map(|(plan, rows)| {
            assert_eq!(rows, expected);
            let io = nodes(&plan).into_iter().find_map(|n| n.get("S3")).unwrap();
            (
                io["Bytes Verified"].as_u64().unwrap(),
                total_s3(&plan, "Bytes Verified"),
            )
        })
        .unzip();
    assert_eq!(counts.len(), REPEATS);
    assert!(db.bucket().requests.is_empty());
    assert!(counts[REPEATS - 1] < counts[0], "{counts:?}");
    assert!(totals[REPEATS - 1] < totals[0], "{totals:?}");
    eprintln!("warm verified bytes {counts:?}, full statements {totals:?}");
}

#[test]
fn repeated_text_verifies_fewer_bytes() {
    let db = Cluster::with_cache(BUDGET);
    db.create(PAYLOAD_ROWS, true, 0);
    assert_eq!(db.sql(QUERY), EXPECTED);
    db.offline();
    repeated_reads(&db, QUERY, "id", EXPECTED);
}
