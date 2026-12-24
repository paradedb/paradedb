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
use sqlx::{Connection, Executor, PgConnection};
use tests::fixtures::*;

#[rstest]
fn aborted_segments_not_visible(mut conn: PgConnection) {
    r#"
        SET max_parallel_maintenance_workers = 0;
        SET parallel_leader_participation = false;
        DROP TABLE IF EXISTS test_table;
        CREATE TABLE test_table (id SERIAL PRIMARY KEY, value TEXT NOT NULL);
        INSERT INTO test_table (value) VALUES ('committed');

        CREATE INDEX idxtest_table ON public.test_table
        USING paradedb (id, value);
    "#
    .execute(&mut conn);

    // there's one segment, from CREATE INDEX
    let (pre_update_visible_segments,) =
        "SELECT count(*) FROM pdb.index_info('idxtest_table')".fetch_one::<(i64,)>(&mut conn);

    assert_eq!(pre_update_visible_segments, 1);

    // this will do a merge_on_insert, creating a new segment, even tho its contents will not be
    // visible (because the xact aborted), the segment itself will be
    "BEGIN; UPDATE test_table SET value = 'aborted'; ABORT".execute(&mut conn);

    // so that means this will return two segments.  The original one made by CREATE INDEX and
    // the segment from above
    let (post_visible_segments,) =
        "SELECT count(*) FROM pdb.index_info('idxtest_table', true)".fetch_one::<(i64,)>(&mut conn);
    assert_eq!(post_visible_segments, 2);

    // and even tho this will search both segments, it will not return the row from the aborted xact
    let (count,) =
        "SELECT count(*) FROM test_table WHERE value ||| 'aborted'".fetch_one::<(i64,)>(&mut conn);
    assert_eq!(count, 0);

    // because it's supposed to only return rows from live segments
    let (count,) = "SELECT count(*) FROM test_table WHERE value ||| 'committed'"
        .fetch_one::<(i64,)>(&mut conn);
    assert_eq!(count, 1);
}

#[rstest]
fn search_error_caught_in_subtransaction(mut conn: PgConnection) {
    r#"
        DROP TABLE IF EXISTS subxact_table;
        CREATE TABLE subxact_table (id INT PRIMARY KEY, body TEXT, n INT);
        INSERT INTO subxact_table SELECT g, 'hello world', g % 7 FROM generate_series(1, 1000) g;
        CREATE INDEX subxact_idx ON subxact_table USING paradedb (id, body, n);
    "#
    .execute(&mut conn);

    // A subtransaction abort releases the scan's buffer pins before it frees the scan, so the
    // scan's buffers are dropped after their pins are gone.
    "BEGIN".execute(&mut conn);
    r#"
        DO $$
        BEGIN
            PERFORM id, 10 / (n - n) FROM subxact_table WHERE id @@@ pdb.all()::pdb.const(0);
        EXCEPTION WHEN division_by_zero THEN NULL;
        END $$
    "#
    .execute(&mut conn);

    let (count,) = "SELECT count(*) FROM subxact_table WHERE id @@@ pdb.all()::pdb.const(0)"
        .fetch_one::<(i64,)>(&mut conn);
    assert_eq!(count, 1000);
    "COMMIT".execute(&mut conn);
}

#[rstest]
#[tokio::test]
async fn cleanup_lock_wait_cancelled_then_retried(database: Db) -> anyhow::Result<()> {
    let mut reader = database.connection().await;
    let mut vacuum = database.connection().await;
    reader
        .execute(
            r#"
            CREATE EXTENSION IF NOT EXISTS pg_search;
            DROP TABLE IF EXISTS cleanup_wait;
            CREATE TABLE cleanup_wait (id INT PRIMARY KEY, body TEXT);
            INSERT INTO cleanup_wait SELECT g, 'hello world' FROM generate_series(1, 5000) g;
            CREATE INDEX cleanup_wait_idx ON cleanup_wait USING paradedb (id, body);
            "#,
        )
        .await?;

    delete_and_wait_for_vacuum(&mut reader, "DELETE FROM cleanup_wait WHERE id <= 100").await?;

    // An open search holds cleanup admission, so VACUUM waits until the timeout cancels it.
    reader.execute("BEGIN").await?;
    reader
        .execute(
            "DECLARE c CURSOR FOR SELECT id FROM cleanup_wait WHERE id @@@ pdb.all()::pdb.const(0)",
        )
        .await?;
    reader.execute("FETCH 1 FROM c").await?;

    let held: bool = sqlx::query_scalar("SELECT EXISTS(SELECT FROM pg_locks WHERE pid=pg_backend_pid() AND locktype='page' AND relation='cleanup_wait_idx'::regclass AND mode='ShareLock' AND granted)").fetch_one(&mut reader).await?;
    assert!(held, "cursor did not retain cleanup admission");
    vacuum.execute("SET statement_timeout = '1s'").await?;
    let err = vacuum
        .execute("VACUUM cleanup_wait")
        .await
        .expect_err("VACUUM should wait for the cleanup lock and time out");
    let code = err.as_database_error().and_then(|e| e.code());
    assert_eq!(code.as_deref(), Some("57014"), "{err}");

    // The same backend takes the cleanup lock again once the search is gone.
    reader.execute("COMMIT").await?;
    vacuum.execute("RESET statement_timeout").await?;
    vacuum
        .execute("DELETE FROM cleanup_wait WHERE id <= 200")
        .await?;
    vacuum.execute("VACUUM cleanup_wait").await?;
    Ok(())
}

#[rstest]
#[tokio::test]
async fn vacuum_waits_only_for_readers_of_the_previous_view(database: Db) -> anyhow::Result<()> {
    use std::time::{Duration, Instant};

    let mut observer = database.connection().await;
    let mut reader = database.connection().await;
    let mut vacuum = database.connection().await;
    let mut late_reader = database.connection().await;
    observer.execute(
        "CREATE EXTENSION IF NOT EXISTS pg_search; \
         CREATE TABLE cleanup_admission (id int PRIMARY KEY, body text) WITH (autovacuum_enabled=false); \
         CREATE INDEX cleanup_admission_idx ON cleanup_admission USING paradedb (id,body) \
         WITH (mutable_segment_rows=0, layer_sizes='0', background_layer_sizes='0')",
    ).await?;
    // Parallel BaseScan needs separate segments to distribute to workers.
    for start in (1..=5000).step_by(1000) {
        sqlx::query("INSERT INTO cleanup_admission SELECT g, 'hello world' FROM generate_series($1::int, $1+999) g")
            .bind(start)
            .execute(&mut observer)
            .await?;
    }
    delete_and_wait_for_vacuum(
        &mut observer,
        "DELETE FROM cleanup_admission WHERE id <= 100",
    )
    .await?;
    reader.execute("SET statement_timeout='10s'; BEGIN; DECLARE c CURSOR FOR SELECT id FROM cleanup_admission WHERE id @@@ pdb.all()::pdb.const(0); FETCH 1 FROM c").await?;
    let held_page = "SELECT page FROM pg_locks WHERE pid=pg_backend_pid() AND locktype='page'
                     AND relation='cleanup_admission_idx'::regclass AND mode='ShareLock' AND granted";
    let old_page: i32 = sqlx::query_scalar(held_page).fetch_one(&mut reader).await?;
    vacuum.execute("SET statement_timeout='10s'").await?;
    let vacuum_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut vacuum)
        .await?;
    let vacuum_task = tokio::spawn(async move { vacuum.execute("VACUUM cleanup_admission").await });
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let queued: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM pg_locks WHERE pid=$1 AND locktype='page' AND page=$2 \
             AND relation='cleanup_admission_idx'::regclass AND mode='ExclusiveLock' AND NOT granted)",
        )
        .bind(vacuum_pid)
        .bind(old_page)
        .fetch_one(&mut observer)
        .await?;
        if queued {
            break;
        }
        if vacuum_task.is_finished() {
            anyhow::bail!(
                "VACUUM finished before queueing for reader admission: {:?}",
                vacuum_task.await?
            );
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "VACUUM did not queue for reader admission"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // Keep the new cursor open until VACUUM returns to catch a wait on both locks.
    late_reader.execute("SET statement_timeout='3s'; BEGIN; DECLARE fresh CURSOR FOR SELECT id FROM cleanup_admission WHERE id @@@ pdb.all()::pdb.const(0); FETCH 1 FROM fresh").await?;
    let late_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM cleanup_admission WHERE id @@@ pdb.all()::pdb.const(0)",
    )
    .fetch_one(&mut late_reader)
    .await?;
    assert_eq!(late_count, 4900);
    let fresh_page: i32 = sqlx::query_scalar(held_page)
        .fetch_one(&mut late_reader)
        .await?;
    assert_ne!(fresh_page, old_page);
    assert!(!vacuum_task.is_finished());
    let nested: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM cleanup_admission WHERE id @@@ pdb.all()::pdb.const(0)",
    )
    .fetch_one(&mut reader)
    .await?;
    assert_eq!(nested, 4900);
    let version: i32 = sqlx::query_scalar("SELECT current_setting('server_version_num')::int")
        .fetch_one(&mut reader)
        .await?;
    reader
        .execute(if version >= 160000 {
            "SET debug_parallel_query=on"
        } else {
            "SET force_parallel_mode=on"
        })
        .await?;
    reader.execute("SET paradedb.enable_aggregate_custom_scan=false; SET max_parallel_workers_per_gather=2; SET parallel_setup_cost=0; SET parallel_tuple_cost=0; SET min_parallel_table_scan_size=0; SET min_parallel_index_scan_size=0; SET paradedb.min_rows_per_worker=0").await?;
    for custom in [false, true] {
        reader
            .execute(if custom {
                "SET paradedb.enable_custom_scan=true"
            } else {
                "SET paradedb.enable_custom_scan=false"
            })
            .await?;
        let plan: Vec<String> = sqlx::query_scalar("EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF) SELECT id FROM cleanup_admission WHERE id @@@ pdb.all()::pdb.const(0)")
            .fetch_all(&mut reader).await?;
        let expected_scan = if custom {
            "Parallel Custom Scan (ParadeDB Base Scan)"
        } else {
            // A single-copy Gather can launch a worker for a serial Index Scan.
            "Parallel Index Scan using cleanup_admission_idx"
        };
        assert!(
            plan.iter().any(|line| line.contains(expected_scan)),
            "unexpected cleanup admission plan: {plan:?}"
        );
        assert!(
            plan.iter().any(|line| line
                .split_once("Workers Launched:")
                .is_some_and(|(_, count)| count.trim().parse::<u32>().is_ok_and(|n| n > 0))),
            "parallel reader was not exercised: {plan:?}"
        );
        let mut ids: Vec<i32> = sqlx::query_scalar(
            "SELECT id FROM cleanup_admission WHERE id @@@ pdb.all()::pdb.const(0)",
        )
        .fetch_all(&mut reader)
        .await?;
        ids.sort_unstable();
        assert_eq!(ids, (101..=5000).collect::<Vec<_>>());
    }
    reader.execute("FETCH 1 FROM c; COMMIT").await?;
    vacuum_task.await??;
    let next_id: i32 = sqlx::query_scalar("FETCH 1 FROM fresh")
        .fetch_one(&mut late_reader)
        .await?;
    assert!((101..=5000).contains(&next_id));
    late_reader.execute("COMMIT").await?;
    let locks: i64 = sqlx::query_scalar("SELECT count(*) FROM pg_locks WHERE locktype='page' AND relation='cleanup_admission_idx'::regclass")
        .fetch_one(&mut observer).await?;
    assert_eq!(locks, 0);
    let passed: Option<bool> = sqlx::query_scalar("SELECT bool_and(passed) FROM pdb.verify_index('cleanup_admission_idx',heapallindexed=>true)")
        .fetch_one(&mut observer).await?;
    assert_eq!(passed, Some(true));
    Ok(())
}

#[rstest]
#[tokio::test]
async fn vacuum_waits_for_a_parallel_view_across_rescans(database: Db) -> anyhow::Result<()> {
    use std::time::{Duration, Instant};

    async fn wait_until(conn: &mut PgConnection, what: &str, query: String) -> anyhow::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !sqlx::query_scalar::<_, bool>(sqlx::AssertSqlSafe(query.clone()))
            .fetch_one(&mut *conn)
            .await?
        {
            anyhow::ensure!(Instant::now() < deadline, "timed out waiting for {what}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok(())
    }

    let mut observer = database.connection().await;
    let mut reader = database.connection().await;
    let mut vacuum = database.connection().await;
    observer.execute(
        "CREATE EXTENSION IF NOT EXISTS pg_search; \
         CREATE TABLE rescan_admission (id int PRIMARY KEY, body text) WITH (autovacuum_enabled=false); \
         CREATE INDEX rescan_admission_idx ON rescan_admission USING paradedb (id,body) \
         WITH (mutable_segment_rows=0, layer_sizes='0', background_layer_sizes='0')",
    ).await?;
    for start in (1..=5000).step_by(1000) {
        sqlx::query("INSERT INTO rescan_admission SELECT g, 'hello world' FROM generate_series($1::int, $1+999) g")
            .bind(start)
            .execute(&mut observer)
            .await?;
    }
    delete_and_wait_for_vacuum(
        &mut observer,
        "DELETE FROM rescan_admission WHERE id <= 100",
    )
    .await?;

    // The nested loop rescans the Gather once per outer row. Each gate stops the outer side,
    // so the test can act between two scans of the same published view.
    observer
        .execute("SELECT pg_advisory_lock(77), pg_advisory_lock(78)")
        .await?;
    reader
        .execute(
            "SET statement_timeout='20s'; SET parallel_leader_participation=on; \
         SET paradedb.enable_join_custom_scan=false; SET max_parallel_workers_per_gather=2; \
         SET parallel_setup_cost=0; SET parallel_tuple_cost=0; SET min_parallel_table_scan_size=0; \
         SET min_parallel_index_scan_size=0; SET paradedb.min_rows_per_worker=0; \
         SET enable_hashjoin=off; SET enable_mergejoin=off; SET enable_material=off",
        )
        .await?;
    let query = "EXPLAIN (ANALYZE, VERBOSE, COSTS OFF, TIMING OFF, BUFFERS OFF, FORMAT JSON) \
                 SELECT 1 FROM generate_series(1,3) g, rescan_admission r \
                 WHERE r.id @@@ pdb.all()::pdb.const(0) \
                 AND CASE g WHEN 2 THEN pg_advisory_xact_lock_shared(77)::text IS NOT NULL \
                            WHEN 3 THEN pg_advisory_xact_lock_shared(78)::text IS NOT NULL \
                            ELSE true END";

    let reader_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut reader)
        .await?;
    let reader_task = tokio::spawn(async move {
        sqlx::query_scalar::<_, serde_json::Value>(query)
            .fetch_one(&mut reader)
            .await
    });
    let blocked_on = |gate: i32| {
        format!(
            "SELECT EXISTS (SELECT FROM pg_locks WHERE pid={reader_pid} AND locktype='advisory' \
             AND objid={gate} AND NOT granted)"
        )
    };
    wait_until(&mut observer, "the first scan", blocked_on(77)).await?;
    let old_page: i32 = sqlx::query_scalar(
        "SELECT page FROM pg_locks WHERE pid=$1 AND locktype='page' AND mode='ShareLock' \
         AND granted AND relation='rescan_admission_idx'::regclass",
    )
    .bind(reader_pid)
    .fetch_one(&mut observer)
    .await?;

    vacuum.execute("SET statement_timeout='20s'").await?;
    let vacuum_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut vacuum)
        .await?;
    let vacuum_task = tokio::spawn(async move { vacuum.execute("VACUUM rescan_admission").await });
    let vacuum_queued = format!(
        "SELECT EXISTS (SELECT FROM pg_locks WHERE pid={vacuum_pid} AND locktype='page' \
         AND page={old_page} AND mode='ExclusiveLock' AND NOT granted \
         AND relation='rescan_admission_idx'::regclass)"
    );
    wait_until(&mut observer, "VACUUM to queue", vacuum_queued).await?;

    // The leader reopens on the new lock while it still needs the pre-VACUUM view.
    observer.execute("SELECT pg_advisory_unlock(77)").await?;
    wait_until(&mut observer, "the second scan", blocked_on(78)).await?;
    let pages: Vec<i32> = sqlx::query_scalar(
        "SELECT DISTINCT page FROM pg_locks WHERE pid=$1 AND locktype='page' AND mode='ShareLock' \
         AND granted AND relation='rescan_admission_idx'::regclass ORDER BY page",
    )
    .bind(reader_pid)
    .fetch_all(&mut observer)
    .await?;
    assert!(
        pages.contains(&old_page) && pages.len() == 2,
        "the leader must keep page {old_page} after reopening on the other lock: {pages:?}"
    );
    assert!(
        !vacuum_task.is_finished(),
        "VACUUM returned while the query can still rescan its published view"
    );

    observer.execute("SELECT pg_advisory_unlock(78)").await?;
    let plan = reader_task.await??;
    vacuum_task.await??;

    let nested_loop = &plan[0]["Plan"];
    let gather = &nested_loop["Plans"][1];
    let scan = &gather["Plans"][0];
    anyhow::ensure!(
        nested_loop["Node Type"] == "Nested Loop"
            && gather["Node Type"] == "Gather"
            && scan["Custom Plan Provider"] == "ParadeDB Base Scan"
            && scan["Parallel Aware"] == true,
        "expected a nested loop with a parallel Base Scan under Gather: {plan}"
    );
    assert_eq!(nested_loop["Actual Rows"].as_f64(), Some(3.0 * 4900.0));
    assert_eq!(gather["Actual Loops"], 3);
    // Gather reports only the last launch. PostgreSQL accumulates scan loops by
    // worker slot, so a missed middle pass leaves every slot below three loops.
    let launched = &gather["Workers Launched"];
    let workers = &scan["Workers"];
    anyhow::ensure!(
        launched.as_u64().is_some_and(|n| n > 0)
            && workers
                .as_array()
                .is_some_and(|workers| workers.iter().any(|worker| worker["Actual Loops"] == 3)),
        "expected worker participation on all three passes, last launch count was {launched}, \
         Base Scan worker statistics were {workers}"
    );

    let locks: i64 = sqlx::query_scalar("SELECT count(*) FROM pg_locks WHERE locktype='page' AND relation='rescan_admission_idx'::regclass")
        .fetch_one(&mut observer).await?;
    assert_eq!(locks, 0);
    Ok(())
}

async fn delete_and_wait_for_vacuum(
    conn: &mut PgConnection,
    delete: &'static str,
) -> anyhow::Result<()> {
    use std::time::{Duration, Instant};

    // Sampling xmax after commit can include newer transactions.
    let mut tx = conn.begin().await?;
    anyhow::ensure!(
        tx.execute(delete).await?.rows_affected() > 0,
        "fixture deleted no rows"
    );
    let deletion_xid: String = sqlx::query_scalar("SELECT pg_current_xact_id()::xid::text")
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;

    // A cursor must not retain an xmin older than the fixture's committed deletions.
    // A read-only transaction can retain an old snapshot without an assigned XID.
    // Include our own xmin so opening the cursor cannot pin the deletion.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let ready: bool = sqlx::query_scalar(
            "SELECT NOT EXISTS (
                SELECT FROM pg_stat_activity
                WHERE datname = current_database()
                  AND (age(backend_xid) >= age($1::text::xid)
                    OR age(backend_xmin) >= age($1::text::xid))
            )",
        )
        .bind(&deletion_xid)
        .fetch_one(&mut *conn)
        .await?;
        if ready {
            return Ok(());
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "VACUUM horizon did not advance past DELETE transaction {deletion_xid}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
