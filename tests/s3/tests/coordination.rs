// Copyright (c) 2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0

use s3_tests::*;

const BATCH: usize = ROWS / 4;

#[test]
fn publication_rejects_a_different_mask_with_the_same_count() {
    let db = Cluster::new();
    db.create(0, true, 0);
    db.insert(1, BATCH);
    db.insert(BATCH + 1, 2 * BATCH);
    db.sql(&format!("DELETE FROM docs WHERE id IN (1, {})", BATCH + 2));
    db.sql(VACUUM);
    db.sql(
        "CREATE FUNCTION pg_temp.check_stale_mask(regclass) RETURNS void
            AS '$libdir/pg_search', 'test_s3_stale_mask_publication_wrapper' LANGUAGE c STRICT;
            SELECT pg_temp.check_stale_mask('idx')",
    );
    assert_eq!(db.number(MERGE), 2);
}
