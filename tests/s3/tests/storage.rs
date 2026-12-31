// Copyright (c) 2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0

use s3_tests::*;
use serde_json::Value;
use std::collections::{HashMap, HashSet};

const PAGE_HEADER_BYTES: usize = 24;
const SAMPLE_SIZE: usize = 64;
const START: &str = "SELECT pg_current_wal_insert_lsn()";
const END: &str = "SELECT pg_current_wal_flush_lsn()";
const CONTENTS: &str = "SELECT contents FROM pdb.storage_info('idx') s,
                    LATERAL pdb.page_info('idx',s.block) WHERE visible";
const LOW_SCRATCH: &str = "paradedb.s3_scratch_size='64kB'";

fn page(db: &Cluster, block: u64) -> Vec<u8> {
    let raw = db.sql(&format!("SELECT encode(get_raw_page('idx',{block}),'hex')"));
    hex::decode(&raw[2 * PAGE_HEADER_BYTES..]).unwrap()
}

fn attribution(db: &Cluster, remote: bool, start: &str, components: &[&str]) {
    db.sql("CHECKPOINT");
    let end = db.sql(END);
    let entries = db.sql(CONTENTS);
    assert!(!entries.is_empty());
    for row in entries.lines() {
        let row: Value = serde_json::from_str(row).unwrap();
        let entry = &row["content"]["Immutable"];
        if remote && components.contains(&"vec") {
            assert_eq!(
                entry["vec"]["starting_block"],
                entry["centroids"]["starting_block"]
            );
        }
        for component in components {
            let mut file = &entry[component];
            if *component == "delete" {
                file = &file["file_entry"];
            }
            let header = page(db, file["starting_block"].as_u64().unwrap());
            let block = u32::from_ne_bytes(header[..size_of::<u32>()].try_into().unwrap());
            let sample = &page(db, block.into())[..SAMPLE_SIZE];
            assert_eq!(sample.starts_with(b"{\"format\":"), remote, "{component}");
            let count = db.number(&format!(
                "SELECT count(*) FROM pg_get_wal_block_info('{start}','{end}')
                    WHERE relfilenode=pg_relation_filenode('idx') AND relblocknumber={block}
                    AND position(decode('{}','hex') in coalesce(block_data,''::bytea) ||
                                coalesce(block_fpi_data,''::bytea))>0",
                hex::encode(sample)
            ));
            assert!(count > 0, "{component}");
        }
    }
}

#[test]
fn payload_block_attribution() {
    let db = Cluster::new();
    db.sql("CREATE EXTENSION pg_walinspect; CREATE EXTENSION pageinspect");
    for remote in [false, true] {
        db.create(0, remote, 0);
        db.sql("CHECKPOINT");
        let start = db.sql(START);
        db.insert(1, PAYLOAD_ROWS);
        db.sql("DELETE FROM docs WHERE id%3=0");
        db.sql(VACUUM);
        attribution(
            &db,
            remote,
            &start,
            &["terms", "postings", "fast_fields", "delete"],
        );
        db.sql("DROP TABLE docs");
    }
}

fn check_write(db: &Cluster, writer: impl FnOnce(), required: &[&str]) {
    db.sql("CHECKPOINT");
    let start = db.sql(START);
    let previous = db.objects().len();
    writer();
    db.sql("CHECKPOINT");
    let objects = db.objects();
    assert!(objects.len() > previous);
    let records = db.sql(&format!(
        "SELECT encode(coalesce(block_data,''::bytea) || coalesce(block_fpi_data,''::bytea),'hex')
        FROM pg_get_wal_block_info('{start}',pg_current_wal_flush_lsn())
        WHERE relfilenode=pg_relation_filenode('idx')"
    ));
    assert!(!records.is_empty());
    let mut markers = HashMap::new();
    for object in &objects[previous..] {
        let (footer, payload) = object.footer();
        let mut checked = HashSet::new();
        for f in footer["files"].as_array().unwrap() {
            let name = f["name"].as_str().unwrap();
            let begin = f["offset"].as_u64().unwrap() as usize;
            let end = begin + f["length"].as_u64().unwrap() as usize;
            let step = if required.contains(&name) {
                SAMPLE_SIZE
            } else {
                BLOCK
            };
            for marker in payload[begin..end].windows(SAMPLE_SIZE).step_by(step) {
                if marker.iter().all(|b| *b == marker[0]) {
                    continue;
                }
                markers.insert(marker, name.to_owned());
                checked.insert(name);
            }
        }
        assert!(!checked.is_empty());
        for component in required {
            assert!(checked.contains(component), "{component}");
        }
    }
    for record in records.lines() {
        let bytes = hex::decode(record).unwrap();
        for window in bytes.windows(SAMPLE_SIZE) {
            if let Some(name) = markers.get(window) {
                panic!("found {name} payload in index WAL");
            }
        }
    }
}

#[test]
fn writer_wal_samples() {
    let db = Cluster::new();
    db.sql("CREATE EXTENSION pg_walinspect");
    db.create(PAYLOAD_ROWS, false, 0);
    db.sql("DROP INDEX idx");
    check_write(&db, || db.index(true, 0), &[]);
    for sql in [
        "REINDEX INDEX idx",
        "UPDATE docs SET body='changed ' || md5(id::text) WHERE id%3=0",
    ] {
        check_write(
            &db,
            || {
                db.sql(sql);
            },
            &[],
        );
    }
    let source = db.root().join("extra");
    db.sql(&format!(
        "COPY (SELECT i, 'match ' || md5(i::text), 'shoe', 'note'
        FROM generate_series({},{}) i) TO '{}'",
        PAYLOAD_ROWS + 1,
        2 * PAYLOAD_ROWS,
        source.display()
    ));
    check_write(
        &db,
        || {
            db.sql(&format!("COPY docs FROM '{}'", source.display()));
        },
        &[],
    );
    check_write(
        &db,
        || {
            db.sql(VACUUM);
        },
        &[],
    );
    check_write(
        &db,
        || {
            db.bucket().clear();
            db.sql(MERGE);
            let gets = db.gets();
            assert!(!gets.is_empty());
            assert!(gets.len() <= 2 * gets.iter().collect::<HashSet<_>>().len());
        },
        &[],
    );
    db.sql("DROP INDEX idx");
    db.index(true, 100);
    check_write(
        &db,
        || db.insert(2 * PAYLOAD_ROWS + 1, 3 * PAYLOAD_ROWS),
        &[],
    );
}

#[test]
fn wal_payload() {
    let db = Cluster::new();
    db.sql("CREATE EXTENSION pg_walinspect");
    let mut local = 0;
    for remote in [false, true] {
        db.create(0, remote, 0);
        db.sql("CHECKPOINT");
        let start = db.sql(START);
        db.insert(1, PAYLOAD_ROWS);
        let end = db.sql(END);
        let logged=db.number(&format!("SELECT coalesce(sum(block_data_length + block_fpi_length),0)
            FROM pg_get_wal_block_info('{start}','{end}') WHERE relfilenode=pg_relation_filenode('idx')"));
        if remote {
            assert!(!db.objects().is_empty());
            assert!(logged < local);
            for object in db.objects() {
                let marker = hex::encode(&object.data[..SAMPLE_SIZE]);
                assert_eq!(db.number(&format!("SELECT count(*) FROM pg_get_wal_block_info('{start}','{end}')
                    WHERE relfilenode=pg_relation_filenode('idx') AND position(decode('{marker}','hex') in
                    coalesce(block_data,''::bytea) || coalesce(block_fpi_data,''::bytea))>0")),0);
            }
        } else {
            local = logged;
            assert!(local > 0);
        }
        db.sql("DROP TABLE docs");
    }
}

#[test]
fn vector_wal() {
    const COMPONENTS: &[&str] = &["vec", "centroids"];
    let db = Cluster::new();
    db.sql("CREATE EXTENSION pg_walinspect; CREATE EXTENSION pageinspect; CREATE EXTENSION vector;
        CREATE TABLE docs(id bigint PRIMARY KEY,v vector(64));
        INSERT INTO docs SELECT i, ARRAY(SELECT ((i*31+d*17)%1009)::real FROM generate_series(1,64) d)::vector
        FROM generate_series(1,512) i");
    for remote in [false, true] {
        let profile = if remote {
            ",s3_profile='test',s3_min_segment_size=0"
        } else {
            ""
        };
        let build=format!("SET paradedb.vector_clustering_threshold=64; CREATE INDEX idx ON docs USING paradedb(id,v vector_l2_ops)
            WITH (target_segment_count=1,mutable_segment_rows=0,layer_sizes='0',background_layer_sizes='0'{profile})");
        db.sql("CHECKPOINT");
        let start = db.sql(START);
        if remote {
            check_write(
                &db,
                || {
                    db.sql(&build);
                },
                COMPONENTS,
            );
        } else {
            db.sql(&build);
        }
        attribution(&db, remote, &start, COMPONENTS);
        if !remote {
            db.sql("DROP INDEX idx");
        }
    }
    db.sql("INSERT INTO docs SELECT id+512,v FROM docs; DELETE FROM docs WHERE id=1");
    check_write(
        &db,
        || {
            db.sql(VACUUM);
        },
        &[],
    );
    check_write(
        &db,
        || {
            db.sql(&format!(
                "SET paradedb.vector_clustering_threshold=64; {MERGE}"
            ));
        },
        COMPONENTS,
    );
}

#[test]
fn below_cutoff_still_respects_scratch_limit() {
    let db = Cluster::new();
    db.create(0, false, 0);
    db.sql("ALTER INDEX idx SET(s3_profile='test',s3_min_segment_size='1GB')");
    db.restart_with(LOW_SCRATCH);
    assert!(
        db.error(&format!(
            "INSERT INTO docs SELECT i,md5(i::text),'shoe','note'
          FROM generate_series(1,{PAYLOAD_ROWS}) i"
        ))
        .contains("scratch")
    );
    assert_eq!(db.count(), 0);
    assert!(db.objects().is_empty());
    db.insert(1, 1);
    assert_eq!(db.count(), 1);
}
