// Copyright (c) 2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0

use s3_tests::*;
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::FileExt;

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
