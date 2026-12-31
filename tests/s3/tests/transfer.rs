// Copyright (c) 2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0

use s3_tests::{BUDGET, COUNT, Cluster, GetFault, QUERY, RESET, ROWS, nodes};

const VERIFY_ATTEMPTS: usize = 2;
const FAULTS: [GetFault; 3] = [GetFault::Version, GetFault::Length, GetFault::Range];

#[test]
fn transient_get_metadata() {
    let db = Cluster::new();
    db.create(ROWS, true, 0);
    for fault in FAULTS {
        db.bucket().clear();
        db.bucket().malformed.push_back(fault);
        assert_eq!(db.count(), ROWS, "{fault:?}");
        let gets = db.gets();
        assert_eq!(gets[0], gets[1], "{fault:?}");
    }
}

#[test]
fn persistent_get_metadata() {
    let db = Cluster::new();
    db.create(ROWS, true, 0);
    for fault in FAULTS {
        db.bucket().clear();
        db.bucket().malformed = [fault; VERIFY_ATTEMPTS + 1].into();
        assert!(db.error(COUNT).contains("S3"), "{fault:?}");
        let gets = db.gets();
        assert_eq!(gets.len(), VERIFY_ATTEMPTS, "{fault:?}");
        assert_eq!(gets[0], gets[1], "{fault:?}");
    }
}

#[test]
fn get_metadata_shares_checksum_budget() {
    let db = Cluster::new();
    db.create(ROWS, true, 0);
    db.bucket().malformed.push_back(GetFault::Range);
    db.bucket().transient = true;
    assert!(db.error(COUNT).contains("checksum"));
    assert_eq!(db.gets().len(), VERIFY_ATTEMPTS);
    db.offline();
    assert!(db.error(COUNT).contains("S3"));
    assert_eq!(db.gets().len(), 1);
}

#[test]
fn transient_truncated_get_body() {
    let db = Cluster::new();
    db.create(ROWS, true, 0);
    db.bucket().malformed.push_back(GetFault::TruncatedBody);
    assert_eq!(db.count(), ROWS);
    let gets = db.gets();
    assert_eq!(gets[0], gets[1]);
}

#[test]
fn truncated_get_counts_partial_body_and_retry() {
    let db = Cluster::with_cache(BUDGET);
    db.create(ROWS, true, 0);
    db.bucket().clear();
    db.bucket().malformed.push_back(GetFault::TruncatedBody);
    let plan = db.json(&format!("EXPLAIN (ANALYZE,FORMAT JSON) {QUERY}"));
    let stats = nodes(&plan)
        .into_iter()
        .find_map(|node| node.get("S3"))
        .unwrap();
    let gets = db.gets();
    assert_eq!(gets[0], gets[1]);
    assert_eq!(
        gets.iter().filter(|&r| r == &gets[0]).count(),
        VERIFY_ATTEMPTS
    );
    assert!(
        plan[0]["S3 Planning"]["Range Requests"]
            .as_u64()
            .unwrap_or(0)
            >= VERIFY_ATTEMPTS as u64
    );
    assert!(stats["Cache Hits"].as_u64().unwrap() > 0);
    db.assert_downloads(&[plan]);
}

#[test]
fn truncated_get_body_shares_verification_budget() {
    let db = Cluster::new();
    db.create(ROWS, true, 0);
    for first in [GetFault::TruncatedBody, GetFault::Range] {
        db.bucket().clear();
        db.bucket().malformed = [first, GetFault::TruncatedBody].into();
        let error = db.error(COUNT);
        let gets = db.gets();
        assert_eq!(gets.len(), VERIFY_ATTEMPTS, "{error}");
        assert_eq!(gets[0], gets[1]);
        assert!(error.contains("S3 response body"), "{error}");
    }
}

#[test]
fn storage_report_by_prefix_after_reset() {
    let db = Cluster::new();
    let mut profiles = db.json("SHOW paradedb.s3_profiles");
    for (name, prefix) in [
        ("sibling", "primary"),
        ("local", "secondary"),
        ("alias", "primary-long"),
        ("root", "/"),
        ("test", "/primary-long/"),
    ] {
        profiles[name] = profiles["test"].clone();
        profiles[name]["prefix"] = prefix.into();
    }
    db.restart_with(&format!("paradedb.s3_profiles='{profiles}'"));
    db.create(1, true, 0);
    db.sql(RESET);
    db.sql(
        "CREATE TABLE nearby AS TABLE docs;
         CREATE INDEX local_idx ON nearby USING paradedb (id, body)
         WITH (s3_profile='local', s3_min_segment_size='1GB', mutable_segment_rows=0)",
    );
    let objects = db.objects();
    assert_eq!(objects.len(), 1);
    assert!(objects[0].key.starts_with("/search-test/primary-long/"));
    let size = objects[0].data.len();
    let pages = db.number("SELECT pg_relation_size('idx')");
    let local = db.number("SELECT pg_relation_size('local_idx')");
    let usage = |name| db.sql(&format!("SELECT * FROM pdb.s3_storage('{name}')"));
    for name in ["test", "alias", "root"] {
        assert_eq!(usage(name), format!("{size}|0|{pages}"), "{name}");
    }
    assert_eq!(usage("sibling"), "0|0|0");
    assert_eq!(usage("local"), format!("0|0|{local}"));
    db.sql("DROP TABLE docs");
    assert_eq!(usage("test"), format!("0|{size}|0"));
    assert_eq!(usage("sibling"), "0|0|0");
}
