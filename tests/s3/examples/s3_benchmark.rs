// Copyright (c) 2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0

use s3_tests::*;
use serde_json::{Value, json};
use std::env;
use std::fs;
use std::path::Path;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const SAMPLE: Duration = Duration::from_millis(10);
const SAMPLES: usize = 20;

fn disk(path: &Path) -> u64 {
    fs::read_dir(path)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let metadata = e.metadata().ok()?;
            Some(if metadata.is_dir() {
                disk(&e.path())
            } else {
                metadata.len()
            })
        })
        .sum()
}

fn plan(db: &Cluster) -> Value {
    let plan = db.json(&format!("EXPLAIN (ANALYZE,BUFFERS,FORMAT JSON) {QUERY}"));
    let scan = nodes(&plan)
        .into_iter()
        .find(|n| n["Tantivy Query"].to_string().contains("category"))
        .unwrap_or_else(|| panic!("missing pushed category: {plan}"));
    json!({"execution_ms":plan[0]["Execution Time"],"scan":scan})
}

fn percentile(times: &[f64], quantile: f64) -> f64 {
    let index = (times.len() - 1) as f64 * quantile;
    let low = times[index.floor() as usize];
    low + (times[index.ceil() as usize] - low) * index.fract()
}

fn measure(mode: &str, live: Option<&str>) -> Value {
    let remote = mode != "local";
    let mut db = Cluster::with_cache(if mode == "cached" { BUDGET } else { "0" });
    let mut result = json!({"mode":mode,"endpoint":if live.is_some(){"AWS"}else{"fixture"},"disk_sample_seconds":SAMPLE.as_secs_f64()});
    if remote && let Some(input) = live {
        result["retained_prefix"] = json!(db.live(live_profile(input).unwrap()));
    }
    thread::scope(|scope| {
        let (stop, rx) = mpsc::channel::<()>();
        let temp = db.data.join("base/pgsql_tmp");
        let cache = db.cache.clone();
        let sampler = scope.spawn(move || {
            let mut peaks = (0, 0);
            loop {
                peaks = (peaks.0.max(disk(&temp)), peaks.1.max(disk(&cache)));
                if !matches!(
                    rx.recv_timeout(SAMPLE),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ) {
                    return peaks;
                }
            }
        });
        db.sql("CREATE EXTENSION pg_walinspect");
        db.create(0, remote, 0);
        db.sql("CHECKPOINT");
        let start = db.sql("SELECT pg_current_wal_insert_lsn()");
        let begin = Instant::now();
        db.insert(1, PAYLOAD_ROWS);
        result["insert_seconds"] = json!(begin.elapsed().as_secs_f64());
        let wal=db.json(&format!("SELECT json_build_array(coalesce(sum(block_data_length),0),coalesce(sum(block_fpi_length),0))
                FROM pg_get_wal_block_info('{start}', pg_current_wal_flush_lsn())
                WHERE relfilenode=pg_relation_filenode('idx')"));
        result["index_wal_block_bytes"] =
            json!(wal[0].as_u64().unwrap() + wal[1].as_u64().unwrap());
        result["index_wal_data_bytes"] = wal[0].clone();
        result["index_wal_fpi_bytes"] = wal[1].clone();
        result["first"] = plan(&db);
        result["repeat"] = plan(&db);
        let mut times = Vec::new();
        for _ in 0..SAMPLES {
            let start = Instant::now();
            assert_eq!(db.sql(QUERY), EXPECTED);
            times.push(start.elapsed().as_secs_f64() * 1000.);
        }
        times.sort_by(f64::total_cmp);
        result["client_ms_p50"] = json!(percentile(&times, 0.50));
        result["client_ms_p95"] = json!(percentile(&times, 0.95));
        result["cache_file_bytes"] = json!(disk(&db.cache));
        result["segments"] = json!(db.number("SELECT count(*) FROM pdb.index_info('idx')"));
        result["merges_running"] = json!(db.number("SELECT count(*) FROM pdb.merge_info('idx')"));
        db.sql("DELETE FROM docs WHERE id%5=0");
        let start = Instant::now();
        db.sql(VACUUM);
        result["vacuum_seconds"] = json!(start.elapsed().as_secs_f64());
        assert_eq!(db.count(), PAYLOAD_ROWS - PAYLOAD_ROWS / 5);
        result["local_index_bytes"] = json!(db.number("SELECT pg_relation_size('idx')"));
        if remote {
            result["inventory"] = db.json("SELECT to_json(s) FROM pdb.s3_storage('test') s");
        }
        drop(stop);
        let (temp, cache) = sampler.join().unwrap();
        result["peak_temp_bytes"] = json!(temp);
        result["peak_cache_file_bytes"] = json!(cache);
    });
    result
}

fn main() {
    let args = env::args().skip(1).collect::<Vec<_>>();
    let live = match args.as_slice() {
        [] => None,
        [flag] if flag == "--live" => Some(env::var("PARADEDB_TEST_S3_PROFILE").unwrap()),
        _ => panic!("usage: s3_benchmark [--live]"),
    };
    for mode in ["local", "disabled", "cached"] {
        println!("{}", measure(mode, live.as_deref()));
    }
}
