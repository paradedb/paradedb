// Copyright (c) 2023-2026 ParadeDB, Inc.
//
// This file is part of ParadeDB - Postgres for Search and Analytics
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// This program is distributed in the hope that it will be useful
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with this program. If not, see <http://www.gnu.org/licenses/>.

use rstest::*;
use sqlx::PgConnection;
use tests::fixtures::*;

#[rstest]
fn verify_index(mut conn: PgConnection) {
    SimpleProductsTable::setup().execute(&mut conn);
    let (count,) =
        "SELECT count(*) FROM pdb.verify_index('paradedb.bm25_search_paradedb_idx') WHERE NOT passed"
            .fetch_one::<(i64,)>(&mut conn);
    assert_eq!(count, 0);
}

#[rstest]
fn vacuum_full(mut conn: PgConnection) {
    SimpleProductsTable::setup().execute(&mut conn);
    "DELETE FROM paradedb.bm25_search WHERE id IN (1, 2, 3, 4, 5)".execute(&mut conn);

    "VACUUM FULL".execute(&mut conn);
}

#[rstest]
fn create_and_drop_builtin_index(mut conn: PgConnection) {
    // Test to ensure that dropping non-search indexes works correctly, as our event
    // trigger will need to skip indexes we didn't create.

    "CREATE TABLE test_table (id SERIAL PRIMARY KEY, value TEXT NOT NULL)".execute(&mut conn);

    "CREATE INDEX test_table_value_idx ON test_table(value)".execute(&mut conn);

    "DROP INDEX test_table_value_idx CASCADE".execute(&mut conn);

    let index_count = "SELECT COUNT(*) FROM pg_indexes WHERE indexname = 'test_table_value_idx'"
        .fetch_one::<(i64,)>(&mut conn)
        .0;

    assert_eq!(
        index_count, 0,
        "Index should no longer exist after dropping with CASCADE"
    );

    "DROP TABLE IF EXISTS test_table CASCADE".execute(&mut conn);
}

#[rstest]
fn bulk_insert_segments_behavior(mut conn: PgConnection) {
    let mutable_segment_rows = 10;
    format!(
        r#"
        SET maintenance_work_mem = '1GB';
        SET work_mem = '1GB';
        DROP TABLE IF EXISTS test_table;
        CREATE TABLE test_table (id SERIAL PRIMARY KEY, value TEXT NOT NULL);

        CREATE INDEX idxtest_table ON public.test_table
        USING paradedb (id, value)
        WITH (
            mutable_segment_rows = {mutable_segment_rows}
        );
    "#
    )
    .execute(&mut conn);

    // Insert less than the mutable segments size, and confirm that we have 1 segment.
    format!(
        "INSERT INTO test_table (value) SELECT md5(random()::text) FROM generate_series(1, {})",
        1
    )
    .execute(&mut conn);
    let nsegments = "SELECT COUNT(*) FROM pdb.index_info('idxtest_table');"
        .fetch_one::<(i64,)>(&mut conn)
        .0 as usize;
    assert_eq!(nsegments, 1);

    // Insert more than the mutable segments size, and confirm that it fills the first mutable
    // segment, and then produces one additional (immutable) segment.
    format!(
        "INSERT INTO test_table (value) SELECT md5(random()::text) FROM generate_series(1, {})",
        4 * mutable_segment_rows
    )
    .execute(&mut conn);
    let nsegments = "SELECT COUNT(*) FROM pdb.index_info('idxtest_table');"
        .fetch_one::<(i64,)>(&mut conn)
        .0 as usize;
    assert_eq!(nsegments, 2);
}

#[rstest]
fn vacuum_mints_new_immutable_segment_id(mut conn: PgConnection) {
    r#"
        DROP TABLE IF EXISTS vacuum_cow_table;
        CREATE TABLE vacuum_cow_table (id INT PRIMARY KEY, body TEXT NOT NULL);
        INSERT INTO vacuum_cow_table SELECT g, 'hello ' || g FROM generate_series(1, 10) g;
        CREATE INDEX vacuum_cow_idx ON vacuum_cow_table
        USING paradedb (id, body)
        WITH (mutable_segment_rows = 0, layer_sizes = '0', background_layer_sizes = '0');
    "#
    .execute(&mut conn);

    let (seg0, docs0, deleted0) =
        "SELECT segno, num_docs::bigint, num_deleted::bigint FROM pdb.index_info('vacuum_cow_idx')"
            .fetch_one::<(String, i64, i64)>(&mut conn);
    assert_eq!((docs0, deleted0), (10, 0));

    // First partial delete + VACUUM must mint a new immutable SegmentId and GC the retired entry.
    "DELETE FROM vacuum_cow_table WHERE id <= 3".execute(&mut conn);
    "VACUUM vacuum_cow_table".execute(&mut conn);

    let (seg1, docs1, deleted1) =
        "SELECT segno, num_docs::bigint, num_deleted::bigint FROM pdb.index_info('vacuum_cow_idx')"
            .fetch_one::<(String, i64, i64)>(&mut conn);
    assert_ne!(seg1, seg0);
    assert_eq!((docs1, deleted1), (7, 3));
    let (total_entries,) = "SELECT count(*) FROM pdb.index_info('vacuum_cow_idx', true)"
        .fetch_one::<(i64,)>(&mut conn);
    assert_eq!(total_entries, 1);

    // Second partial delete + VACUUM must mint a third distinct immutable SegmentId.
    "DELETE FROM vacuum_cow_table WHERE id <= 6".execute(&mut conn);
    "VACUUM vacuum_cow_table".execute(&mut conn);

    let (seg2, docs2, deleted2) =
        "SELECT segno, num_docs::bigint, num_deleted::bigint FROM pdb.index_info('vacuum_cow_idx')"
            .fetch_one::<(String, i64, i64)>(&mut conn);
    assert_ne!(seg2, seg0);
    assert_ne!(seg2, seg1);
    assert_eq!((docs2, deleted2), (4, 6));
    let (total_entries,) = "SELECT count(*) FROM pdb.index_info('vacuum_cow_idx', true)"
        .fetch_one::<(i64,)>(&mut conn);
    assert_eq!(total_entries, 1);

    let (verified,) =
        "SELECT bool_and(passed) FROM pdb.verify_index('vacuum_cow_idx', heapallindexed => true)"
            .fetch_one::<(bool,)>(&mut conn);
    assert!(verified);
    let (matches,) = "SELECT count(*) FROM vacuum_cow_table WHERE body @@@ 'hello'"
        .fetch_one::<(i64,)>(&mut conn);
    assert_eq!(matches, 4);

    // Deleting the remaining rows retires and reclaims the final copy-on-write successor.
    "DELETE FROM vacuum_cow_table".execute(&mut conn);
    "VACUUM vacuum_cow_table".execute(&mut conn);
    let (remaining,) = "SELECT count(*) FROM pdb.index_info('vacuum_cow_idx', true)"
        .fetch_one::<(i64,)>(&mut conn);
    assert_eq!(remaining, 0);
}
