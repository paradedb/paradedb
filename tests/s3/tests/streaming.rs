// Copyright (c) 2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0

use s3_tests::*;
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::FileExt;
use std::thread;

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
