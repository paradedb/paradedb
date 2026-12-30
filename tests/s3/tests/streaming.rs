// Copyright (c) 2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0

use s3_tests::*;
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
        let mut blocks = Vec::new();
        for req in db.gets() {
            let range = req.range.unwrap();
            let (first, last) = range
                .strip_prefix("bytes=")
                .unwrap()
                .split_once('-')
                .unwrap();
            blocks.extend(
                first.parse::<usize>().unwrap() / BLOCK..=last.parse::<usize>().unwrap() / BLOCK,
            );
        }
        blocks
    };
    db.bucket().clear();
    assert_eq!(db.sql(SPARSE), "1");
    let sparse = requested();
    assert!(!sparse.is_empty());
    db.bucket().clear();
    assert_eq!(
        db.number("SELECT count(*) FROM docs WHERE body ### 'x y'"),
        ROWS
    );
    let full = requested();
    assert!(interior.clone().all(|b| full.contains(&b)), "{full:?}");
    assert!(
        interior.clone().any(|b| !sparse.contains(&b)),
        "sparse={sparse:?}, positions={interior:?}"
    );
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
        .chunks_exact(BLOCK)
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
