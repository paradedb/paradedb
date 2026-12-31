// Copyright (c) 2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0

use s3_tests::*;
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::FileExt;
use std::thread;
use std::time::{Duration, Instant};

#[test]
fn single_run_build_uses_one_scratch_copy() {
    const KIB: usize = 1024;
    const SERIAL: &str = "SET max_parallel_maintenance_workers=0";
    let db = Cluster::new();
    db.sql(&format!(
        "CREATE TABLE docs AS SELECT i::bigint id, md5(i::text) body
            FROM generate_series(1,{ROWS}) i;
         ALTER TABLE docs ADD PRIMARY KEY(id);
         {SERIAL};
         CREATE INDEX idx ON docs USING paradedb(id,body)
             WITH (target_segment_count=1,s3_profile='test',s3_min_segment_size=0)"
    ));
    let objects = db.objects();
    assert_eq!(objects.len(), 1);
    let bytes = objects[0].footer().1.len();
    let budget = (bytes + bytes / 2).div_ceil(KIB);
    db.restart_with(&format!("paradedb.s3_scratch_size='{budget}kB'"));
    db.sql(&format!("{SERIAL}; REINDEX INDEX idx"));
    assert_eq!(db.objects().len(), 2);
    assert_eq!(
        db.number("SELECT count(*) FROM docs WHERE id @@@ pdb.all()"),
        ROWS
    );
}

#[test]
fn sparse_phrase_skips_unused_position_blocks() {
    const ROWS: usize = 8192;
    const POSITION_GROUP: usize = 128;
    const SPARSE: &str = "SELECT id FROM docs WHERE body ### 'rare x y'";
    const DENSE: &str = "SELECT count(*) FROM docs WHERE body ### 'x y'";
    const VERIFY_ATTEMPTS: usize = 2;
    let db = Cluster::new();
    db.sql(&format!(
        "CREATE TABLE docs AS SELECT i::bigint id,
                repeat('x ',{POSITION_GROUP} - 1) ||
                CASE WHEN i = 1 THEN 'rare ' ELSE '' END || 'x ' || repeat('y ',{POSITION_GROUP}) body
             FROM generate_series(1,{ROWS}) i;
         ALTER TABLE docs ADD PRIMARY KEY(id);
         SET max_parallel_maintenance_workers=0;
         CREATE INDEX idx ON docs USING paradedb(id,body)
             WITH (target_segment_count=1,s3_profile='test',s3_min_segment_size=0)"
    ));
    let objects = db.objects();
    assert_eq!(objects.len(), 1);
    let (footer, _) = objects[0].footer();
    let positions = footer["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["name"] == "pos")
        .unwrap();
    let start = positions["offset"].as_u64().unwrap() as usize;
    let end = start + positions["length"].as_u64().unwrap() as usize;
    let interior = start.div_ceil(BLOCK)..end / BLOCK;
    assert!(!interior.is_empty(), "{positions}");
    let requested = || {
        db.gets()
            .into_iter()
            .map(|req| {
                let range = req.range.unwrap();
                let (first, last) = range
                    .strip_prefix("bytes=")
                    .unwrap()
                    .split_once('-')
                    .unwrap();
                first.parse::<usize>().unwrap() / BLOCK..=last.parse::<usize>().unwrap() / BLOCK
            })
            .collect::<Vec<_>>()
    };
    db.bucket().clear();
    assert_eq!(db.sql(SPARSE), "1");
    let sparse = requested().into_iter().flatten().collect::<Vec<_>>();
    eprintln!("sparse reads {sparse:?} in {} GETs", db.gets().len());
    assert!(!sparse.is_empty());
    db.bucket().clear();
    assert_eq!(db.number(DENSE), ROWS);
    let dense = requested();
    let full = dense.iter().cloned().flatten().collect::<Vec<_>>();
    eprintln!("dense reads {dense:?} in {} GETs", dense.len());
    assert!(interior.clone().all(|b| full.contains(&b)), "{full:?}");
    assert!(
        interior.clone().any(|b| !sparse.contains(&b)),
        "sparse={sparse:?}, positions={interior:?}"
    );
    let combined = dense
        .iter()
        .find(|span| {
            span.start() < span.end()
                && interior.contains(span.start())
                && interior.contains(span.end())
        })
        .expect("expected adjacent dense position blocks in one GET");
    let required = *combined.start();
    db.bucket().clear();
    db.bucket().corrupt_offset = Some(required * BLOCK);
    assert!(db.error(DENSE).contains("checksum"));
    let attempts = requested()
        .into_iter()
        .filter(|span| span.contains(&required))
        .collect::<Vec<_>>();
    assert_eq!(attempts.len(), VERIFY_ATTEMPTS);
    assert_eq!(attempts[0], *combined);
    assert_eq!(attempts[1], required..=required);

    db.restart_with(&format!("paradedb.s3_cache_size='{BUDGET}'"));
    let optional = *combined.end();
    let offset = optional * BLOCK;
    let mut corrupt = objects[0].data[offset..offset + BLOCK].to_vec();
    corrupt[BLOCK / 2] ^= 1;
    db.bucket().clear();
    db.bucket().corrupt_offset = Some(offset + BLOCK / 2);
    db.bucket().transient = true;
    db.bucket().pause_read_at = Some(offset);
    db.store.read.pause();
    thread::scope(|scope| {
        let query = scope.spawn(|| db.number(DENSE));
        db.store.read.wait();
        let cache = fs::read(db.cache_file()).unwrap();
        db.store.read.release();
        assert!(
            !cache
                .as_chunks::<BLOCK>()
                .0
                .iter()
                .any(|slot| slot.as_slice() == corrupt)
        );
        assert_eq!(query.join().unwrap(), ROWS);
    });
    let reads = requested()
        .into_iter()
        .filter(|span| span.contains(&required) || span.contains(&optional))
        .collect::<Vec<_>>();
    assert_eq!(reads.len(), VERIFY_ATTEMPTS + 1, "{reads:?}");
    assert_eq!(reads[0], *combined);
    assert_eq!(reads[1], required..=required);
    assert_eq!(*reads[2].start(), optional);
    assert!(db.bucket().corrupt_offset.is_none());
    db.offline();
    assert_eq!(db.number(DENSE), ROWS);
    assert!(db.gets().is_empty());
}

#[test]
fn parsed_footer_revalidates_shared_cache_bytes() {
    let db = Cluster::with_cache(BUDGET);
    db.create(ROWS, true, 0);
    let mut client = db.client();
    writeln!(
        client.stdin.as_mut().unwrap(),
        "{COUNT}; {COUNT}; SET application_name='s3_footer_ready';"
    )
    .unwrap();
    wait_until(TIMEOUT, || {
        db.number(
            "SELECT count(*) FROM pg_stat_activity
            WHERE application_name='s3_footer_ready' AND state='idle'",
        ) == 1
    });
    let objects = db.objects();
    assert_eq!(objects.len(), 1);
    let object = &objects[0];
    let (_, payload) = object.footer();
    let footer = &object.data[payload.len()..];
    let file = db.cache_file();
    let bytes = fs::read(&file).unwrap();
    let slot = bytes
        .as_chunks::<BLOCK>()
        .0
        .iter()
        .position(|block| block.starts_with(footer))
        .unwrap();
    OpenOptions::new()
        .write(true)
        .open(file)
        .unwrap()
        .write_all_at(&[footer[0] ^ 1], (slot * BLOCK) as u64)
        .unwrap();
    db.bucket().clear();
    assert_eq!(
        db.finish(client, &format!("{COUNT};")),
        format!("{ROWS}\n{ROWS}\n{ROWS}")
    );
    assert!(db.gets().iter().any(|r| {
        r.range
            .as_ref()
            .unwrap()
            .starts_with(&format!("bytes={}-", payload.len()))
    }));
}

#[test]
fn wide_merge_reuses_small_inputs_across_common_terms() {
    const INPUTS: usize = 65;
    let db = Cluster::new();
    db.create(0, true, 0);
    let append = |id| {
        db.sql(&format!(
            "INSERT INTO docs VALUES
        ({id}, 'match apple berry cherry date fig grape lemon mango', 'shoe', 'initial')"
        ))
    };
    for i in 1..=INPUTS {
        append(i);
    }
    assert_eq!(db.objects().len(), INPUTS);
    let bytes = db.number("SELECT sum(byte_size) FROM pdb.index_info('idx') WHERE visible");
    // The merge policy adds a third to the layer target.
    let layer = bytes * 3 / 4;
    db.sql(&format!(
        "ALTER INDEX idx SET(target_segment_count=1,layer_sizes='{layer} bytes')"
    ));
    db.bucket().clear();
    append(INPUTS + 1);
    let gets = db.gets();
    assert_eq!(
        db.number("SELECT count(*) FROM pdb.index_info('idx') WHERE visible"),
        2
    );
    assert_eq!(db.count(), INPUTS + 1);
    let data: Vec<_> = gets
        .iter()
        .filter(|r| r.range.as_ref().unwrap().starts_with("bytes=0-"))
        .collect();
    let unique: HashSet<_> = data.iter().copied().collect();
    eprintln!(
        "wide merge, {} inputs, {} payload GETs, {} total GETs",
        unique.len(),
        data.len(),
        gets.len()
    );
    assert_eq!(unique.len(), INPUTS);
    assert_eq!(data.len(), unique.len());
}

#[test]
fn vector_merge_reuses_validated_inputs() {
    const INPUTS: usize = 16;
    let db = Cluster::configured("0", "0");
    db.sql(
        "CREATE EXTENSION vector;
         CREATE TABLE docs(id bigint PRIMARY KEY, v vector(3));
         CREATE INDEX idx ON docs USING paradedb(id, v vector_l2_ops)
         WITH (s3_profile='test',s3_min_segment_size=0,mutable_segment_rows=0,
         target_segment_count=1,layer_sizes='0',background_layer_sizes='0')",
    );
    let append = |id| db.sql(&format!("INSERT INTO docs VALUES ({id}, '[{id},1,2]')"));
    for id in 1..INPUTS {
        append(id);
    }
    let bytes = db.number("SELECT sum(byte_size) FROM pdb.index_info('idx') WHERE visible");
    let row = bytes / (INPUTS - 1);
    // Cross the merge threshold with the final input, accounting for the policy's extra third.
    let layer = (bytes + row / 2) * 3 / 4;
    db.sql(&format!("ALTER INDEX idx SET(layer_sizes='{layer} bytes')"));
    db.bucket().clear();
    append(INPUTS);
    let gets = db.gets();
    assert_eq!(
        db.number("SELECT count(*) FROM pdb.index_info('idx') WHERE visible"),
        1
    );
    assert_eq!(
        db.number("SELECT count(*) FROM docs WHERE id @@@ pdb.all()"),
        INPUTS
    );
    let objects = db.objects();
    assert_eq!(objects.len(), INPUTS + 1);
    let mut payloads = 0;
    for object in &objects[..INPUTS] {
        let (_, payload) = object.footer();
        assert!(payload.len() < BLOCK);
        let range = format!("bytes=0-{}", payload.len() - 1);
        let reads = gets
            .iter()
            .filter(|r| {
                r.key == object.key
                    && r.version.as_ref() == Some(&object.version)
                    && r.range.as_ref() == Some(&range)
            })
            .count();
        assert!(reads > 0);
        payloads += reads;
    }
    eprintln!(
        "vector merge, {INPUTS} inputs, {payloads} payload GETs, {} total GETs",
        gets.len()
    );
    assert_eq!(payloads, INPUTS);
}

#[test]
fn verified_bytes_and_decodes_are_charged_once_per_read() {
    let db = Cluster::with_cache(BUDGET);
    db.create(ROWS, true, 0);
    let object = db.objects().pop().unwrap();
    let (_, payload) = object.footer();
    assert!(payload.len() <= BLOCK);
    let explain = format!("EXPLAIN (ANALYZE, FORMAT JSON) {QUERY}");
    for warm in [false, true] {
        if warm {
            db.offline();
        }
        let plan = db.json(&explain);
        let stats = nodes(&plan)
            .into_iter()
            .find_map(|node| node.get("S3"))
            .unwrap();
        assert_eq!(stats["Bytes Verified"], object.data.len(), "{plan}");
        let planning = &plan[0]["S3 Planning"];
        let decodes = planning["Footer Decodes"].as_u64().unwrap_or(0)
            + stats["Footer Decodes"].as_u64().unwrap();
        assert_eq!(decodes, 1, "{plan}");
        assert_eq!(db.gets().is_empty(), warm);
    }
}

#[test]
fn cohere_footers_fit_in_the_decode_window() {
    let db = Cluster::with_cache("32MB");
    db.offline();
    db.sql("SELECT tests.test_s3_footer_working_set()");
    assert!(db.bucket().requests.is_empty());
}

const PACKED_READS: &str = "SELECT tests.test_s3_packed_ranges()";
const PARTIAL: usize = 29;

fn packed_pattern(len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| (i ^ (i >> u8::BITS) ^ (i / BLOCK)) as u8)
        .collect()
}

fn packed_fixture(budget: &str) -> Cluster {
    let db = Cluster::with_cache(budget);
    let data = packed_pattern(3 * BLOCK + PARTIAL);
    db.bucket().objects.push(Object {
        key: "/search-test/ranges".into(),
        version: "v0".into(),
        data: data.into(),
        checksum: String::new(),
    });
    db
}

#[test]
fn packed_ranges_reuse_the_verified_middle_and_prefix_blocks() {
    for budget in [BUDGET, "256kB", "0"] {
        let db = packed_fixture(budget);
        const DELAY: Duration = Duration::from_millis(100);
        db.bucket().get_delay = DELAY;
        let start = Instant::now();
        let disk_hits = db.number(PACKED_READS);
        eprintln!(
            "cache={budget} delay={DELAY:?} elapsed={:?} GETs={:?}",
            start.elapsed(),
            db.gets()
        );
        let gets = db.gets();
        assert_eq!(disk_hits, 0, "{budget} {gets:?}");
        assert_eq!(
            db.bucket().downloaded,
            3 * BLOCK + PARTIAL,
            "{budget} {gets:?}"
        );
        assert_eq!(gets.len(), 3, "{budget} {gets:?}");
        if budget == BUDGET {
            db.offline();
            assert_eq!(db.number(PACKED_READS), 4);
            assert!(db.bucket().requests.is_empty());
        }
    }
}

#[test]
fn separated_misses_can_complete_out_of_order() {
    const POLL: Duration = Duration::from_millis(10);
    let db = packed_fixture(BUDGET);
    db.bucket().pause_read_at = Some(0);
    db.store.read.pause();
    thread::scope(|scope| {
        let query = scope.spawn(|| db.number(PACKED_READS));
        db.store.read.wait();
        let deadline = Instant::now() + SHORT_WAIT;
        while db.bucket().downloaded == BLOCK && Instant::now() < deadline {
            thread::sleep(POLL);
        }
        let transferred = db.bucket().downloaded;
        let object = db.objects().pop().unwrap();
        let (waiter, _) = db.cancel_read(&object, 0, PACKED_READS, Cancel::CacheWait, |_| {});
        let disk_hits = query.join().unwrap();
        assert_eq!(db.finish(waiter, PACKED_READS), "4");
        assert_eq!(transferred, 2 * BLOCK + PARTIAL, "{:?}", db.gets());
        assert_eq!(disk_hits, 0);
        assert_eq!(db.bucket().downloaded, 3 * BLOCK + PARTIAL);
        assert_eq!(db.gets().len(), 3);
    });
}

#[test]
fn failed_ranges_release_all_fills() {
    let db = packed_fixture(BUDGET);
    let bad = 2 * BLOCK;
    db.bucket().corrupt_offset = Some(bad);
    assert!(db.error(PACKED_READS).contains("checksum"));
    db.bucket().clear();
    db.bucket().corrupt_offset = None;
    db.number(PACKED_READS);
    assert!(db.gets().iter().any(|request| {
        request
            .range
            .as_ref()
            .unwrap()
            .starts_with(&format!("bytes={bad}-"))
    }));
    db.offline();
    assert_eq!(db.number(PACKED_READS), 4);
    assert!(db.bucket().requests.is_empty());
}

#[test]
fn repeated_reads_refetch_damaged_verified_slices() {
    let db = packed_fixture(BUDGET);
    let mut client = db.client();
    let prime = format!("{PACKED_READS};").repeat(4);
    writeln!(
        client.stdin.as_mut().unwrap(),
        "{prime} SELECT tests.test_s3_prime_verified_sector(); SET application_name='s3_slices_ready';"
    )
    .unwrap();
    wait_until(TIMEOUT, || {
        db.number(
            "SELECT count(*) FROM pg_stat_activity
             WHERE application_name='s3_slices_ready' AND state='idle'",
        ) == 1
    });
    let file = db.cache_file();
    let data = db.objects().pop().unwrap().data;
    let slot = fs::read(&file)
        .unwrap()
        .as_chunks::<BLOCK>()
        .0
        .iter()
        .position(|bytes| bytes == &data[BLOCK..2 * BLOCK])
        .unwrap();
    OpenOptions::new()
        .write(true)
        .open(file)
        .unwrap()
        .write_all_at(&[0], (slot * BLOCK) as u64)
        .unwrap();
    db.bucket().clear();
    db.finish(client, PACKED_READS);
    let gets = db.gets();
    assert_eq!(gets.len(), 1, "{gets:?}");
    assert_eq!(
        gets[0].range.as_ref().unwrap(),
        &format!("bytes={BLOCK}-{}", 2 * BLOCK - 1)
    );
}

#[test]
fn dense_sectors_revert_to_one_verified_block_per_open() {
    let db = packed_fixture(BUDGET);
    db.number(PACKED_READS);
    db.offline();
    db.sql("SELECT tests.test_s3_dense_sectors()");
    assert!(db.bucket().requests.is_empty());
}

#[test]
fn mixed_width_reads_reuse_one_verified_block_per_open() {
    let db = packed_fixture(BUDGET);
    db.number(PACKED_READS);
    db.offline();
    db.sql("SELECT tests.test_s3_mixed_width()");
    assert!(db.bucket().requests.is_empty());
}

#[test]
fn packed_batches_trim_the_verified_prefix_before_grouping_misses() {
    check_batch_ranges("0", "SELECT tests.test_s3_packed_batches()");
}

#[test]
fn reopened_batches_trim_the_cached_disk_prefix() {
    check_batch_ranges("32MB", "SELECT tests.test_s3_reopened_batches()");
}

const RANGE_BLOCKS: usize = 32;

fn batch_fixture(budget: &str, len: usize) -> Cluster {
    let db = Cluster::with_cache(budget);
    add_batches(&db, len);
    db
}

fn add_batches(db: &Cluster, len: usize) {
    db.bucket().objects.push(Object {
        key: "/search-test/batches".into(),
        version: "v0".into(),
        data: packed_pattern(len).into(),
        checksum: String::new(),
    });
}

#[test]
fn strided_sectors_larger_than_the_window_revert_to_blocks() {
    const WINDOW_ENTRIES: usize = 64;
    let db = Cluster::with_cache(BUDGET);
    let stride = 2 * db.number("SHOW block_size");
    let blocks = WINDOW_ENTRIES / (BLOCK / stride) + 1;
    add_batches(&db, blocks * BLOCK);
    db.sql("SELECT tests.test_s3_strided_sectors()");
    assert_eq!(db.gets().len(), 1);
    assert_eq!(db.bucket().downloaded, blocks * BLOCK);
}

#[test]
fn sparse_sectors_under_eviction_pressure_avoid_repeated_disk_reads() {
    for (sparse, blocks) in [(false, 9), (true, 18)] {
        let db = batch_fixture(BUDGET, blocks * BLOCK);
        db.sql(&format!("SELECT tests.test_s3_sector_pressure({sparse})"));
        assert_eq!(db.gets().len(), 1);
        assert_eq!(db.bucket().downloaded, blocks * BLOCK);
    }
}

#[test]
fn window_pressure_does_not_disable_later_sparse_reads() {
    const BLOCKS: usize = 16;
    let db = batch_fixture(BUDGET, BLOCKS * BLOCK);
    db.sql("SELECT tests.test_s3_pressure_is_local()");
    assert_eq!(db.gets().len(), 1);
    assert_eq!(db.bucket().downloaded, BLOCKS * BLOCK);
}

#[test]
fn full_blocks_displace_their_slices_before_eviction() {
    let db = batch_fixture("32MB", RANGE_BLOCKS * BLOCK);
    db.sql("SELECT tests.test_s3_full_blocks_replace_slices()");
    assert_eq!(db.gets().len(), 1);
    assert_eq!(db.bucket().downloaded, RANGE_BLOCKS * BLOCK);
}

#[test]
fn rotating_boundary_reads_preserve_hot_blocks_on_bypass() {
    const PASSES: usize = 4;
    const HOT: usize = RANGE_BLOCKS - 1;
    let len = (HOT + 2 * PASSES) * BLOCK;
    let db = batch_fixture("0", len);
    db.sql("SELECT tests.test_s3_rotating_boundaries()");
    assert_eq!(db.gets().len(), HOT + PASSES);
    assert_eq!(db.bucket().downloaded, len);
}

#[test]
fn boundary_prefix_fits_when_tail_is_already_resident() {
    let db = batch_fixture("0", RANGE_BLOCKS * BLOCK);
    db.sql("SELECT tests.test_s3_resident_tail()");
    assert_eq!(db.gets().len(), RANGE_BLOCKS);
    assert_eq!(db.bucket().downloaded, RANGE_BLOCKS * BLOCK);
}

#[test]
fn repeated_boundary_reads_replace_cold_blocks_on_bypass() {
    let len = (RANGE_BLOCKS + 2) * BLOCK;
    let db = batch_fixture("0", len);
    db.sql("SELECT tests.test_s3_repeated_boundary()");
    assert!(db.gets().len() <= RANGE_BLOCKS + 2);
    assert!(db.bucket().downloaded <= len + BLOCK);
}

#[test]
fn boundary_reads_upgrade_learned_sectors_without_evicting_siblings() {
    let db = batch_fixture("32MB", RANGE_BLOCKS * BLOCK);
    db.sql("SELECT tests.test_s3_boundary_replaces_sector()");
    assert_eq!(db.gets().len(), 1);
    assert_eq!(db.bucket().downloaded, RANGE_BLOCKS * BLOCK);
}

#[test]
fn boundary_prefixes_do_not_displace_a_full_cycle_of_hot_blocks() {
    const PASSES: usize = 4;
    let db = batch_fixture("0", 2 * RANGE_BLOCKS * BLOCK);
    db.sql("SELECT tests.test_s3_boundary_turnover()");
    assert_eq!(db.gets().len(), 3 * (RANGE_BLOCKS + PASSES) - 1);
    let blocks = 3 * RANGE_BLOCKS + PASSES * (RANGE_BLOCKS + 2);
    assert_eq!(db.bucket().downloaded, blocks * BLOCK);
}

#[test]
fn repeated_tail_hits_do_not_protect_unused_blocks() {
    let window = RANGE_BLOCKS * BLOCK;
    let db = batch_fixture("0", 2 * window);
    db.sql("SELECT tests.test_s3_repeated_tail_hits()");
    assert!(db.gets().len() <= 2 * (RANGE_BLOCKS + 2));
    assert!(db.bucket().downloaded <= 4 * window + BLOCK);
}

#[test]
fn packed_window_fits_a_learned_sector_and_a_short_final_block() {
    let len = RANGE_BLOCKS * BLOCK + 1;
    let db = batch_fixture("32MB", len);
    db.sql("SELECT tests.test_s3_packed_window_edges()");
    assert_eq!(db.gets().len(), 2);
    assert_eq!(db.bucket().downloaded, len);
}

#[test]
fn lookahead_does_not_split_a_full_batch_after_a_cache_hit() {
    let len = (RANGE_BLOCKS + 2) * BLOCK;
    let db = batch_fixture("32MB", len);
    db.sql("SELECT tests.test_s3_fragmented_batches()");
    let ranges: Vec<_> = db.gets().into_iter().map(|r| r.range.unwrap()).collect();
    assert_eq!(db.bucket().downloaded, len);
    assert_eq!(
        ranges,
        [
            format!("bytes={BLOCK}-{}", 2 * BLOCK - 1),
            format!("bytes=0-{}", BLOCK - 1),
            format!("bytes={}-{}", 2 * BLOCK, len - 1),
        ]
    );
}

fn check_batch_ranges(budget: &str, query: &str) {
    const HEADER: usize = 13;
    const BATCH: usize = RANGE_BLOCKS * BLOCK;
    let db = batch_fixture(budget, HEADER + 2 * BATCH);
    let retained = db.number(query);
    let gets = db.gets();
    eprintln!("streaming retained {retained} bytes, GETs {gets:?}");
    assert_eq!(db.bucket().downloaded, HEADER + 2 * BATCH);
    let ranges: Vec<_> = gets.into_iter().map(|r| r.range.unwrap()).collect();
    assert_eq!(
        ranges,
        [
            format!("bytes=0-{}", BLOCK - 1),
            format!("bytes={BLOCK}-{}", BLOCK + BATCH - 1),
            format!("bytes={}-{}", BLOCK + BATCH, HEADER + 2 * BATCH - 1),
        ]
    );
    assert!(retained <= 3 * BLOCK, "retained {retained}");
}

#[test]
fn cancelled_owner_publishes_completed_peer_before_slow_span() {
    const POLL: Duration = Duration::from_millis(10);
    let db = packed_fixture(BUDGET);
    db.bucket().pause_read_at = Some(0);
    db.store.read.pause();
    thread::scope(|scope| {
        let owner =
            scope.spawn(|| db.error(&format!("SET application_name='owner'; {PACKED_READS}")));
        db.store.read.wait();
        wait_until(SHORT_WAIT, || db.bucket().downloaded == 2 * BLOCK + PARTIAL);
        let peer = scope.spawn(|| db.number("SELECT tests.test_s3_packed_tail()"));
        let deadline = Instant::now() + SHORT_WAIT;
        while !peer.is_finished() && Instant::now() < deadline {
            thread::sleep(POLL);
        }
        let completed = peer.is_finished();
        assert_eq!(
            db.sql(
                "SELECT pg_cancel_backend(pid) FROM pg_stat_activity WHERE application_name='owner'"
            ),
            "t"
        );
        assert!(
            owner
                .join()
                .unwrap()
                .contains("canceling statement due to user request")
        );
        db.store.read.release();
        let hits = peer.join().unwrap();
        assert!(completed, "cached peer waited for unrelated GET");
        assert_eq!(hits, 2);
    });
    db.bucket().clear();
    assert_eq!(db.number(PACKED_READS), 3);
    let gets = db.gets();
    assert_eq!(gets.len(), 1, "{gets:?}");
    assert_eq!(
        gets[0].range.as_deref(),
        Some(format!("bytes=0-{}", BLOCK - 1).as_str())
    );
    db.offline();
    assert_eq!(db.number(PACKED_READS), 4);
    assert!(db.bucket().requests.is_empty());
}

#[test]
fn single_timeout_counts_partial_body() {
    check_timeout(false);
}

#[test]
fn paired_timeout_counts_partial_body_and_completed_peer() {
    check_timeout(true);
}

fn check_timeout(paired: bool) {
    let db = packed_fixture(BUDGET);
    db.bucket().stall_body_at = Some(0);
    let counters = db.sql(&format!("SELECT tests.test_s3_packed_timeout({paired})"));
    let downloads = db.bucket().downloaded;
    let requests = db.gets().len();
    assert_eq!(requests, if paired { 3 } else { 1 });
    assert_eq!(
        downloads,
        if paired { 3 * BLOCK + PARTIAL } else { BLOCK } - 1
    );
    assert_eq!(counters, format!("{requests}|{downloads}"));
    db.bucket().clear();
    db.bucket().stall_body_at = None;
    assert_eq!(db.number(PACKED_READS), if paired { 3 } else { 0 });
    assert!(
        db.gets()
            .iter()
            .any(|get| get.range.as_ref().unwrap().starts_with("bytes=0-"))
    );
}

#[test]
fn corrupt_first_span_accounts_for_peer_and_partial_body() {
    let db = packed_fixture(BUDGET);
    db.bucket().corrupt_offset = Some(0);
    db.bucket().malformed.push_back(GetFault::TruncatedBody);
    let counters = db.sql("SELECT tests.test_s3_packed_fault()");
    let downloaded = db.bucket().downloaded;
    let gets = db.gets();
    assert_eq!(gets.len(), 5, "{gets:?}");
    assert_eq!(downloaded, 5 * BLOCK + PARTIAL - 1);
    assert_eq!(counters, format!("{}|{downloaded}", gets.len()), "{gets:?}");
    db.bucket().clear();
    db.bucket().corrupt_offset = None;
    assert_eq!(db.number(PACKED_READS), 3);
    let gets = db.gets();
    assert_eq!(gets.len(), 1, "{gets:?}");
    assert_eq!(
        gets[0].range.as_deref(),
        Some(format!("bytes=0-{}", BLOCK - 1).as_str())
    );
}

#[test]
fn repeated_packed_queries_avoid_sector_then_full_block_hits() {
    const REPETITIONS: usize = 6;
    let db = packed_fixture(BUDGET);
    db.number(PACKED_READS);
    db.offline();
    let hits = db.sql(&format!("{PACKED_READS};").repeat(REPETITIONS));
    assert_eq!(hits, ["4"; REPETITIONS].join("\n"));
    assert!(db.bucket().requests.is_empty());
}

#[test]
fn repeated_estimates_share_verified_payloads_only_in_the_current_plan() {
    let db = Cluster::with_cache("0");
    db.create(ROWS, true, 0);
    db.sql("ANALYZE docs");
    let payload = db.objects().pop().unwrap().footer().1.len();
    assert!(payload <= BLOCK);
    db.bucket().clear();
    let term = "SELECT id FROM docs WHERE body === 'match'";
    let explain = format!("EXPLAIN (FORMAT JSON) {term} UNION ALL {term};");
    db.sql(&explain.repeat(2));
    let gets = db.gets();
    let range = format!("bytes=0-{}", payload - 1);
    assert_eq!(
        gets.iter()
            .filter(|r| r.range.as_ref() == Some(&range))
            .count(),
        2,
        "{gets:?}"
    );
}

#[test]
fn paired_requests_account_for_short_body_before_terminal_error() {
    let db = packed_fixture(BUDGET);
    let setup = format!("SET pg_search.test_cancel_s3_offset='0'; {PACKED_READS}");
    assert!(db.error(&setup).contains("cancel"));
    assert_eq!(db.bucket().downloaded, BLOCK);
    db.bucket().clear();
    db.bucket().corrupt_offset = Some(0);
    db.bucket().malformed.push_back(GetFault::TruncatedBody);
    let counters = db.sql("SELECT tests.test_s3_packed_fault()");
    let downloaded = db.bucket().downloaded;
    let gets = db.gets();
    assert_eq!(gets.len(), 3, "{gets:?}");
    assert_eq!(downloaded, 3 * BLOCK + PARTIAL - 1);
    assert_eq!(counters, format!("{}|{downloaded}", gets.len()), "{gets:?}");
}
