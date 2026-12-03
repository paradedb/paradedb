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

use async_std::task::block_on;
use rstest::*;
use sqlx::PgConnection;
use std::thread::sleep;
use std::time::{Duration, Instant};
use tests::fixtures::*;

const TOAST_REPETITIONS: usize = 1000;
const BACKGROUND_MERGE_TIMEOUT: Duration = Duration::from_secs(30);
const BACKGROUND_MERGE_POLL_INTERVAL: Duration = Duration::from_millis(10);

fn setup(database: &Db, cache: bool) -> PgConnection {
    let mut conn = block_on(database.connection());
    format!(
        "CREATE EXTENSION IF NOT EXISTS pg_search CASCADE;
         SET max_parallel_workers_per_gather = 0;
         SET enable_indexscan = off;
         SET paradedb.enable_mutable_segment_cache = {cache}"
    )
    .execute(&mut conn);
    conn
}

#[rstest]
fn vacuum_retains_deferred_ctids(
    #[from(serial)] _serial: SerialGuard,
    database: Db,
    #[values(false, true)] defer_all: bool,
    #[values(1, 100)] mutable_segment_rows: usize,
) {
    let mut conn = setup(&database, true);
    format!(
        "CREATE TABLE toast_vacuum (id int PRIMARY KEY, message text)
             WITH (autovacuum_enabled = false, toast.autovacuum_enabled = false);
         ALTER TABLE toast_vacuum ALTER COLUMN message SET STORAGE EXTERNAL;
         CREATE INDEX toast_vacuum_idx ON toast_vacuum USING paradedb (id, message)
             WITH (mutable_segment_rows = {mutable_segment_rows},
                   layer_sizes = '0', background_layer_sizes = '0')"
    )
    .execute(&mut conn);
    for id in 1..=4 {
        format!("INSERT INTO toast_vacuum VALUES ({id}, 'token ' || repeat(md5('{id}'), {TOAST_REPETITIONS}))")
            .execute(&mut conn);
    }
    "DELETE FROM toast_vacuum WHERE id <= 2".execute(&mut conn);
    let mut snapshot = setup(&database, true);
    "BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT txid_current()".execute(&mut snapshot);
    format!("DELETE FROM toast_vacuum WHERE id = 3 OR ({defer_all} AND id = 4)").execute(&mut conn);
    "VACUUM (INDEX_CLEANUP ON) toast_vacuum".execute(&mut conn);
    let (surviving, deferred, indexed, bounded): (i64, i64, i64, bool) = format!(
        "SELECT sum(num_docs)::bigint,
                coalesce(sum(num_docs) FILTER (WHERE mutable), 0)::bigint,
                coalesce(sum(num_docs) FILTER (WHERE NOT mutable), 0)::bigint,
                bool_and(num_docs <= {mutable_segment_rows}) FILTER (WHERE mutable)
         FROM paradedb.index_info('toast_vacuum_idx')"
    )
    .fetch_one(&mut conn);
    assert_eq!(surviving, 2);
    assert_eq!(deferred, if defer_all { 2 } else { 1 });
    assert_eq!(indexed, if defer_all { 0 } else { 1 });
    assert!(bounded);
    let query = "SELECT id FROM toast_vacuum WHERE message ||| 'token' ORDER BY id";
    assert_eq!(query.fetch_scalar::<i32>(&mut snapshot), vec![3, 4]);
    "INSERT INTO toast_vacuum VALUES (5, 'token newest')".execute(&mut conn);
    let expected = if defer_all { vec![5] } else { vec![4, 5] };
    assert_eq!(query.fetch_scalar::<i32>(&mut conn), expected);
    "ROLLBACK".execute(&mut snapshot);
    "VACUUM (INDEX_CLEANUP ON) toast_vacuum".execute(&mut conn);
    let (mutable,): (i64,) =
        "SELECT count(*) FROM paradedb.index_info('toast_vacuum_idx') WHERE mutable"
            .fetch_one(&mut conn);
    assert_eq!(mutable, 0);
    assert_eq!(query.fetch_scalar::<i32>(&mut conn), expected);
}

#[rstest]
fn merge_defers_unsafe_toast(
    #[from(serial)] _serial: SerialGuard,
    database: Db,
    #[values(false, true)] same_database: bool,
    #[values(false, true)] cache: bool,
) {
    let mut conn = setup(&database, cache);
    let (target,): (i32,) =
        "SELECT greatest(current_setting('paradedb.global_target_segment_count')::int, 1)"
            .fetch_one(&mut conn);
    format!(
        "CREATE TABLE toast_merge (id int PRIMARY KEY, message text)
             WITH (autovacuum_enabled = false, toast.autovacuum_enabled = false);
         ALTER TABLE toast_merge ALTER COLUMN message SET STORAGE EXTERNAL;
         CREATE INDEX toast_merge_idx ON toast_merge USING paradedb (id, message)
             WITH (mutable_segment_rows = 2, target_segment_count = 1,
                   layer_sizes = '0', background_layer_sizes = '0');
         INSERT INTO toast_merge
             SELECT i, 'token ' || repeat(md5(i::text), {TOAST_REPETITIONS}) FROM generate_series(1, 2) i"
    )
    .execute(&mut conn);
    // Multiple mutable segments trigger foreground merging once layers are enabled.
    "ALTER INDEX toast_merge_idx SET (mutable_segment_rows = 1)".execute(&mut conn);
    for id in 3..=6 {
        format!("INSERT INTO toast_merge VALUES ({id}, 'token newest')").execute(&mut conn);
    }
    let (toast_relation,): (String,) =
        "SELECT reltoastrelid::regclass::text FROM pg_class WHERE oid = 'toast_merge'::regclass"
            .fetch_one(&mut conn);
    let other_database = if same_database {
        None
    } else {
        Some(block_on(Db::new()))
    };
    let mut snapshot = setup(other_database.as_ref().unwrap_or(&database), cache);
    "BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT txid_current()".execute(&mut snapshot);
    "DELETE FROM toast_merge WHERE id = 1".execute(&mut conn);
    format!("VACUUM {toast_relation}").execute(&mut conn);
    let (toast_values,): (i64,) = format!("SELECT count(DISTINCT chunk_id) FROM {toast_relation}")
        .fetch_one(if same_database {
            &mut snapshot
        } else {
            &mut conn
        });
    assert_eq!(toast_values, if same_database { 2 } else { 1 });
    "ALTER INDEX toast_merge_idx SET (mutable_segment_rows = 0, layer_sizes = '100mb')"
        .execute(&mut conn);
    for id in 7..=target + 7 {
        format!("INSERT INTO toast_merge VALUES ({id}, 'token newest')").execute(&mut conn);
    }
    let (mutable, deferred): (i64, i64) =
        "SELECT count(*), sum(num_docs)::bigint FROM paradedb.index_info('toast_merge_idx') WHERE mutable"
            .fetch_one(&mut conn);
    assert_eq!((mutable, deferred), (1, 1));
    let query = "SELECT id FROM toast_merge WHERE message ||| 'token' ORDER BY id";
    assert_eq!(
        query.fetch_scalar::<i32>(&mut conn),
        (2..=target + 7).collect::<Vec<_>>()
    );
    if same_database {
        assert_eq!(
            query.fetch_scalar::<i32>(&mut snapshot),
            (1..=6).collect::<Vec<_>>()
        );
    }
    "ROLLBACK".execute(&mut snapshot);
    "VACUUM toast_merge".execute(&mut conn);
    for id in target + 8..=2 * target + 8 {
        format!("INSERT INTO toast_merge VALUES ({id}, 'token newest')").execute(&mut conn);
    }
    let (mutable,): (i64,) =
        "SELECT count(*) FROM paradedb.index_info('toast_merge_idx') WHERE mutable"
            .fetch_one(&mut conn);
    assert_eq!(mutable, 0);
    assert_eq!(
        query.fetch_scalar::<i32>(&mut conn),
        (2..=2 * target + 8).collect::<Vec<_>>()
    );
}

#[rstest]
fn background_merge_preserves_deferred_segments(
    #[from(serial)] _serial: SerialGuard,
    database: Db,
) {
    let mut conn = setup(&database, true);
    let (target,): (i32,) =
        "SELECT greatest(current_setting('paradedb.global_target_segment_count')::int, 1)"
            .fetch_one(&mut conn);
    "CREATE TABLE toast_no_progress (id int PRIMARY KEY, message text)
         WITH (autovacuum_enabled = false, toast.autovacuum_enabled = false);
     ALTER TABLE toast_no_progress ALTER COLUMN message SET STORAGE EXTERNAL;
     CREATE INDEX toast_no_progress_idx ON toast_no_progress USING paradedb (id, message)
         WITH (mutable_segment_rows = 1, target_segment_count = 1,
               layer_sizes = '0', background_layer_sizes = '0')"
        .execute(&mut conn);
    for id in 1..=6 {
        format!("INSERT INTO toast_no_progress VALUES ({id}, 'token ' || repeat(md5('{id}'), {TOAST_REPETITIONS}))")
            .execute(&mut conn);
    }
    let mut snapshot = setup(&database, true);
    "BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT txid_current()".execute(&mut snapshot);
    "DELETE FROM toast_no_progress;
     ALTER INDEX toast_no_progress_idx SET (mutable_segment_rows = 0, layer_sizes = '100mb')"
        .execute(&mut conn);
    for id in 7..=target + 8 {
        format!("INSERT INTO toast_no_progress VALUES ({id}, 'token newest')").execute(&mut conn);
    }
    let deferred_query = "SELECT count(*), sum(num_docs)::bigint, array_agg(segno ORDER BY segno)
                          FROM paradedb.index_info('toast_no_progress_idx') WHERE mutable";
    let before: (i64, i64, Vec<String>) = deferred_query.fetch_one(&mut conn);
    assert_eq!((before.0, before.1), (1, 6));

    // An immutable merge proves the worker got past its deferred mutable candidate.
    "ALTER INDEX toast_no_progress_idx SET (layer_sizes = '0')".execute(&mut conn);
    for id in target + 9..=5 * target + 16 {
        format!("INSERT INTO toast_no_progress VALUES ({id}, 'token newest')").execute(&mut conn);
    }
    let (immutable_before, layer_size): (i64, i64) =
        "SELECT count(*), max(byte_size)::bigint FROM paradedb.index_info('toast_no_progress_idx') WHERE NOT mutable"
            .fetch_one(&mut conn);
    format!(
        "ALTER INDEX toast_no_progress_idx SET (background_layer_sizes = '{layer_size} bytes')"
    )
    .execute(&mut conn);
    let last_id = 5 * target + 17;
    format!("INSERT INTO toast_no_progress VALUES ({last_id}, 'token newest')").execute(&mut conn);
    let deadline = Instant::now() + BACKGROUND_MERGE_TIMEOUT;
    loop {
        "SELECT pg_stat_clear_snapshot()".execute(&mut conn);
        let (immutable, idle): (i64, bool) = "SELECT count(*), NOT EXISTS (
                 SELECT FROM pg_stat_activity
                 WHERE backend_type = 'background merger for public.toast_no_progress_idx'
                   AND datname = current_database())
             FROM paradedb.index_info('toast_no_progress_idx') WHERE NOT mutable"
            .fetch_one(&mut conn);
        if immutable < immutable_before && idle {
            break;
        }
        assert!(Instant::now() < deadline, "background merge did not finish");
        sleep(BACKGROUND_MERGE_POLL_INTERVAL);
    }
    let after: (i64, i64, Vec<String>) = deferred_query.fetch_one(&mut conn);
    assert_eq!(after, before);
    let query = "SELECT id FROM toast_no_progress WHERE message ||| 'token' ORDER BY id";
    let expected = (7..=last_id).collect::<Vec<_>>();
    assert_eq!(query.fetch_scalar::<i32>(&mut conn), expected);
    assert_eq!(
        query.fetch_scalar::<i32>(&mut snapshot),
        (1..=6).collect::<Vec<_>>()
    );
    "ROLLBACK".execute(&mut snapshot);
    "VACUUM toast_no_progress".execute(&mut conn);
    let (mutable,): (i64,) =
        "SELECT count(*) FROM paradedb.index_info('toast_no_progress_idx') WHERE mutable"
            .fetch_one(&mut conn);
    assert_eq!(mutable, 0);
    assert_eq!(query.fetch_scalar::<i32>(&mut conn), expected);
}
