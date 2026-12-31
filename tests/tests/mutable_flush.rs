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

use anyhow::Result;
use rstest::*;
use sqlx::{AssertSqlSafe, Executor, PgConnection};
use std::time::{Duration, Instant};
use tests::fixtures::*;

#[rstest]
#[async_std::test]
async fn periodic_sweep_discovers_idle_indexes_across_databases(database: Db) -> Result<()> {
    let other = Db::new().await;
    let mut conn = database.connection().await;
    let mut other_conn = other.connection().await;
    for conn in [&mut conn, &mut other_conn] {
        conn.execute("CREATE EXTENSION IF NOT EXISTS pg_search")
            .await?;
        conn.execute(
            "CREATE TABLE sweep_a (id bigint PRIMARY KEY, body text);
             CREATE TABLE sweep_b (LIKE sweep_a INCLUDING ALL);
             CREATE TABLE sweep_no_background_layers (LIKE sweep_a INCLUDING ALL);
             CREATE INDEX sweep_a_idx ON sweep_a USING paradedb (id, body)
                 WITH (mutable_segment_rows = 10000);
             CREATE INDEX sweep_b_idx ON sweep_b USING paradedb (id, body)
                 WITH (mutable_segment_rows = 10000);
             CREATE INDEX sweep_no_background_layers_idx ON sweep_no_background_layers USING paradedb (id, body)
                 WITH (mutable_segment_rows = 10000, background_layer_sizes = '0');
             INSERT INTO sweep_a VALUES (1, 'batch');
             INSERT INTO sweep_b VALUES (1, 'batch');
             INSERT INTO sweep_no_background_layers VALUES (1, 'batch');",
        )
        .await?;
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM sweep_a WHERE body ||| 'batch'")
            .fetch_one(&mut *conn)
            .await?;
        assert_eq!(count, 1);
    }
    conn.execute("SELECT pg_reload_conf()").await?;
    let mut writer = database.connection().await;
    writer
        .execute("BEGIN; INSERT INTO sweep_a VALUES (2, 'aborted')")
        .await?;
    let mut worker_pids = Vec::new();
    for phase in 0..2 {
        if phase == 1 {
            let stopped: bool = sqlx::query_scalar(
                "SELECT bool_and(pg_terminate_backend(pid)) FROM pg_stat_activity
                 WHERE backend_type = 'pg_search mutable sweep launcher'",
            )
            .fetch_one(&mut conn)
            .await?;
            assert!(stopped);
            for conn in [&mut conn, &mut other_conn] {
                conn.execute("INSERT INTO sweep_a VALUES (3, 'batch'); INSERT INTO sweep_b VALUES (3, 'batch'); INSERT INTO sweep_no_background_layers VALUES (3, 'batch')").await?;
            }
        }
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let mut drained = true;
            for conn in [&mut conn, &mut other_conn] {
                let mutable: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM
                       (SELECT * FROM pdb.index_info('sweep_a_idx')
                        UNION ALL SELECT * FROM pdb.index_info('sweep_b_idx')
                        UNION ALL SELECT * FROM pdb.index_info('sweep_no_background_layers_idx')) i
                     WHERE visible AND mutable",
                )
                .fetch_one(&mut *conn)
                .await?;
                drained &= mutable == 0;
                let visible: i64 =
                    sqlx::query_scalar("SELECT count(*) FROM sweep_a WHERE body ||| 'batch'")
                        .fetch_one(&mut *conn)
                        .await?;
                assert_eq!(visible, if phase == 0 { 1 } else { 2 });
                let aborted: i64 =
                    sqlx::query_scalar("SELECT count(*) FROM sweep_a WHERE body ||| 'aborted'")
                        .fetch_one(&mut *conn)
                        .await?;
                assert_eq!(aborted, 0);
            }
            if drained {
                break;
            }
            anyhow::ensure!(
                Instant::now() < deadline,
                "idle mutable segments did not drain in phase {phase}"
            );
            async_std::task::sleep(Duration::from_millis(50)).await;
        }
        let mut current_pids = Vec::new();
        for conn in [&mut conn, &mut other_conn] {
            let pids: Vec<i32> = sqlx::query_scalar(
                "SELECT pid FROM pg_stat_activity WHERE backend_type='pg_search mutable sweep'
                 AND datname=current_database() ORDER BY pid",
            )
            .fetch_all(&mut *conn)
            .await?;
            assert_eq!(pids.len(), 1);
            current_pids.push(pids[0]);
        }
        if phase == 0 {
            worker_pids = current_pids;
            writer.execute("ROLLBACK").await?;
            async_std::task::sleep(Duration::from_secs(2)).await;
        } else {
            assert_eq!(
                current_pids, worker_pids,
                "launcher restart replaced database workers"
            );
        }
    }
    for conn in [&mut conn, &mut other_conn] {
        // Remove the deliberately aborted heap row before checking every indexed CTID.
        conn.execute("VACUUM (INDEX_CLEANUP ON) sweep_a").await?;
        let mutable: i64 = sqlx::query_scalar("SELECT count(*) FROM pdb.index_info('sweep_no_background_layers_idx') WHERE visible AND mutable").fetch_one(&mut *conn).await?;
        assert_eq!(mutable, 0);
        for index in [
            "sweep_a_idx",
            "sweep_b_idx",
            "sweep_no_background_layers_idx",
        ] {
            let passed: Option<bool> = sqlx::query_scalar("SELECT bool_and(passed) FROM pdb.verify_index($1::text::regclass, heapallindexed => true)").bind(index).fetch_one(&mut *conn).await?;
            assert_eq!(passed, Some(true));
        }
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let idle: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM pg_stat_activity
             WHERE backend_type = 'pg_search mutable sweep' AND datname=current_database()
               AND wait_event_type = 'Extension' AND xact_start IS NULL AND backend_xmin IS NULL
               AND NOT EXISTS (SELECT FROM pg_locks WHERE pid = pg_stat_activity.pid AND relation IS NOT NULL))"
        ).fetch_one(&mut conn).await?;
        if idle {
            break;
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "database worker never waited without a transaction, xmin or relation locks"
        );
        async_std::task::sleep(Duration::from_millis(20)).await;
    }
    let other_name: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(&mut other_conn)
        .await?;
    drop(other_conn);
    conn.execute(AssertSqlSafe(format!(
        "DROP DATABASE \"{}\"",
        other_name.replace('"', "\"\"")
    )))
    .await?;
    Ok(())
}

#[rstest]
#[async_std::test]
async fn periodic_sweep_skips_a_ddl_locked_index(database: Db) -> Result<()> {
    let mut conn = database.connection().await;
    conn.execute(
        "CREATE EXTENSION IF NOT EXISTS pg_search;
                  CREATE TABLE sweep_locked (id bigint PRIMARY KEY, body text);
                  CREATE TABLE sweep_available (LIKE sweep_locked INCLUDING ALL);
                  CREATE INDEX sweep_locked_idx ON sweep_locked USING paradedb(id,body);
                  CREATE INDEX sweep_available_idx ON sweep_available USING paradedb(id,body)
                      WITH(mutable_segment_rows=10000)",
    )
    .await?;
    let mut ddl = database.connection().await;
    ddl.execute("BEGIN; DROP INDEX sweep_locked_idx").await?;
    conn.execute("INSERT INTO sweep_available VALUES(1,'batch')")
        .await?;
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let mutable: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pdb.index_info('sweep_available_idx') WHERE visible AND mutable",
        )
        .fetch_one(&mut conn)
        .await?;
        if mutable == 0 {
            break;
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "a DDL lock on another index blocked the sweep"
        );
        async_std::task::sleep(Duration::from_millis(20)).await;
    }
    let held: bool = sqlx::query_scalar("SELECT EXISTS(SELECT FROM pg_locks WHERE pid=pg_backend_pid() AND locktype='relation' AND mode='AccessExclusiveLock' AND granted)").fetch_one(&mut ddl).await?;
    assert!(held);
    ddl.execute("ROLLBACK").await?;
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM sweep_available WHERE body ||| 'batch'")
            .fetch_one(&mut conn)
            .await?;
    assert_eq!(count, 1);
    let passed: Option<bool> = sqlx::query_scalar("SELECT bool_and(passed) FROM pdb.verify_index('sweep_available_idx', heapallindexed=>true)").fetch_one(&mut conn).await?;
    assert_eq!(passed, Some(true));
    Ok(())
}

async fn wait_until_merged(
    conn: &mut PgConnection,
    index: &str,
    timeout: Duration,
) -> Result<bool> {
    let deadline = Instant::now() + timeout;
    loop {
        let merged = sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM pdb.index_info($1::regclass) WHERE visible AND NOT mutable)",
        )
        .bind(index)
        .fetch_one(&mut *conn)
        .await?;
        if merged || Instant::now() >= deadline {
            return Ok(merged);
        }
        async_std::task::sleep(Duration::from_millis(100)).await;
    }
}

/// Background merges evaluate index functions again under a restricted `search_path`. A function
/// that calls another one must name its schema or set its own `search_path`.
#[rstest]
#[case::qualified("public.fold_name", "", true)]
#[case::own_search_path("fold_name", "SET search_path = public", true)]
#[case::unqualified("fold_name", "", false)]
#[async_std::test]
async fn background_merge_restricts_search_path(
    database: Db,
    #[case] helper: &str,
    #[case] setting: &str,
    #[case] merges: bool,
) -> Result<()> {
    let mut conn = database.connection().await;
    conn.execute(AssertSqlSafe(format!(
        "CREATE EXTENSION IF NOT EXISTS pg_search;
         CREATE FUNCTION public.fold_name(t text) RETURNS text LANGUAGE sql IMMUTABLE
             AS 'SELECT lower(t)';
         CREATE SEQUENCE public.failed_lookups;
         CREATE FUNCTION public.clean_name(t text) RETURNS text LANGUAGE plpgsql IMMUTABLE {setting}
         AS $$ BEGIN
             IF to_regproc('{helper}') IS NULL THEN
                 -- Unlike a table, a sequence keeps this when the merge fails.
                 PERFORM nextval('public.failed_lookups');
             END IF;
             RETURN {helper}(t);
         END $$;
         CREATE TABLE nested (id serial PRIMARY KEY, name text);
         CREATE INDEX nested_idx ON nested
             USING paradedb (id, (public.clean_name(name)::pdb.simple('alias=clean_name')))
             WITH (mutable_segment_rows = 10, target_segment_count = 1, layer_sizes = '0');"
    )))
    .await?;
    // The first two statements fill one mutable segment. The third starts another, which
    // launches the merger. Two segments are too few for the insert to merge them itself.
    for _ in 0..3 {
        conn.execute("INSERT INTO nested (name) SELECT 'Name ' || g FROM generate_series(1, 10) g")
            .await?;
    }
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let merged = wait_until_merged(&mut conn, "nested_idx", Duration::ZERO).await?;
        let failed: bool = sqlx::query_scalar("SELECT is_called FROM public.failed_lookups")
            .fetch_one(&mut conn)
            .await?;
        if merged || failed {
            assert_eq!((merged, failed), (merges, !merges));
            break;
        }
        anyhow::ensure!(Instant::now() < deadline, "no background merge ran");
        async_std::task::sleep(Duration::from_millis(100)).await;
    }
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM nested WHERE id @@@ pdb.all()")
        .fetch_one(&mut conn)
        .await?;
    assert_eq!(count, 30);
    Ok(())
}

/// An index function that raises an error must not keep the sweep from the other indexes, and must
/// not fail again on every pass.
/// With a constant argument, the function already runs before the sweeper picks segments to merge.
#[rstest]
#[case::merging("public.clean_name(name)")]
#[case::constant_argument("(public.clean_name('X') || name)")]
#[async_std::test]
async fn periodic_sweep_continues_after_a_failing_index(
    database: Db,
    #[case] expression: &str,
) -> Result<()> {
    let mut conn = database.connection().await;
    // `fold_name` isn't on the restricted `search_path`, so sweeping the first index fails.
    // PostgreSQL 17 and later can reject such an index, so the function breaks afterwards.
    conn.execute(AssertSqlSafe(format!(
        "CREATE EXTENSION IF NOT EXISTS pg_search;
         CREATE FUNCTION public.fold_name(t text) RETURNS text LANGUAGE sql IMMUTABLE
             AS 'SELECT lower(t)';
         CREATE FUNCTION public.clean_name(t text) RETURNS text LANGUAGE plpgsql IMMUTABLE
             AS $$ BEGIN RETURN public.fold_name(t); END $$;
         CREATE SEQUENCE public.failures;
         CREATE TABLE failing (id int PRIMARY KEY, name text);
         CREATE INDEX failing_idx ON failing
             USING paradedb (id, ({expression}::pdb.simple('alias=clean_name')));
         CREATE OR REPLACE FUNCTION public.clean_name(t text) RETURNS text LANGUAGE plpgsql
             IMMUTABLE AS $$ BEGIN
                 IF to_regproc('fold_name') IS NULL THEN
                     -- Unlike a table, a sequence keeps this when the sweep fails.
                     PERFORM nextval('public.failures');
                 END IF;
                 RETURN fold_name(t);
             END $$;
         CREATE TABLE healthy (id int PRIMARY KEY, name text);
         CREATE INDEX healthy_idx ON healthy USING paradedb (id, name);
         INSERT INTO failing VALUES (1, 'Name');
         INSERT INTO healthy VALUES (1, 'Name');
         SELECT pg_reload_conf();"
    )))
    .await?;
    // The launcher starts a worker within 30 seconds. A restarted one would need another 30
    // each time.
    assert!(wait_until_merged(&mut conn, "healthy_idx", Duration::from_secs(60)).await?);
    assert!(!wait_until_merged(&mut conn, "failing_idx", Duration::ZERO).await?);

    let failures = "SELECT CASE WHEN is_called THEN last_value ELSE 0 END FROM public.failures";
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut before: i64 = 0;
    while before == 0 {
        anyhow::ensure!(Instant::now() < deadline, "the first index did not fail");
        async_std::task::sleep(Duration::from_millis(100)).await;
        before = sqlx::query_scalar(failures).fetch_one(&mut conn).await?;
    }
    // A segment is swept once two passes find it unchanged.
    conn.execute("INSERT INTO healthy VALUES (2, 'Name')")
        .await?;
    let deadline = Instant::now() + Duration::from_secs(20);
    while sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM pdb.index_info('healthy_idx') WHERE visible AND mutable)",
    )
    .fetch_one(&mut conn)
    .await?
    {
        anyhow::ensure!(Instant::now() < deadline, "the sweeper stopped");
        async_std::task::sleep(Duration::from_millis(100)).await;
    }
    let after: i64 = sqlx::query_scalar(failures).fetch_one(&mut conn).await?;
    assert_eq!(after, before);
    Ok(())
}

/// Both background workers connect as a superuser but must run index functions as the table owner.
#[rstest]
#[case::merger("background merger%", 3)]
#[case::sweeper("pg_search mutable sweep", 1)]
#[async_std::test]
async fn background_workers_run_index_functions_as_the_table_owner(
    database: Db,
    #[case] worker: &str,
    #[case] inserts: usize,
) -> Result<()> {
    let mut conn = database.connection().await;
    let role = format!("background_owner_{}", rand::random::<u32>());
    conn.execute(AssertSqlSafe(format!(
        "CREATE EXTENSION IF NOT EXISTS pg_search;
         CREATE ROLE {role};
         GRANT pg_read_all_stats TO {role};
         GRANT CREATE ON SCHEMA public TO {role};
         SET ROLE {role};
         CREATE FUNCTION public.clean_name(t text) RETURNS text LANGUAGE plpgsql IMMUTABLE AS $$
         BEGIN
             IF current_user <> '{role}' THEN
                 RAISE EXCEPTION 'index function ran as %', current_user;
             END IF;
             -- Otherwise the other worker could merge the rows and hide a failure of this one.
             IF NOT EXISTS (SELECT FROM pg_stat_activity WHERE pid = pg_backend_pid()
                 AND (backend_type = 'client backend' OR backend_type LIKE '{worker}')) THEN
                 RAISE EXCEPTION 'index function ran in another worker';
             END IF;
             RETURN lower(t);
         END $$;
         CREATE TABLE owned (id serial PRIMARY KEY, name text);
         CREATE INDEX owned_idx ON owned
             USING paradedb (id, ((public.clean_name('X') || public.clean_name(name))::pdb.simple('alias=clean_name')))
             WITH (mutable_segment_rows = 10, target_segment_count = 1, layer_sizes = '0');"
    )))
    .await?;
    // Try again when other tests use all worker slots, as nothing else launches the merger.
    let deadline = Instant::now() + Duration::from_secs(90);
    let mut merged = false;
    while !merged && Instant::now() < deadline {
        conn.execute(AssertSqlSafe(format!("SET ROLE {role}; TRUNCATE owned")))
            .await?;
        // Three full segments launch the merger. A single one is left to the sweeper.
        for _ in 0..inserts {
            conn.execute(
                "INSERT INTO owned (name) SELECT 'Name ' || g FROM generate_series(1, 10) g",
            )
            .await?;
        }
        conn.execute("RESET ROLE; SELECT pg_reload_conf()").await?;
        merged = wait_until_merged(&mut conn, "owned_idx", Duration::from_secs(10)).await?;
    }
    conn.execute(AssertSqlSafe(format!(
        "DROP TABLE owned; DROP FUNCTION public.clean_name;
         REVOKE CREATE ON SCHEMA public FROM {role}; DROP ROLE {role};"
    )))
    .await?;
    assert!(merged, "{worker} did not merge as the table owner");
    Ok(())
}

/// A concurrent index build by a superuser merges rows that arrived meanwhile. On PostgreSQL 15 and
/// 16 that happens after PostgreSQL has switched back from the table owner.
#[rstest]
#[async_std::test]
async fn concurrent_build_runs_index_functions_as_the_table_owner(database: Db) -> Result<()> {
    async fn wait_for_build(conn: &mut PgConnection, pause: i64) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let paused: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT FROM pg_locks l JOIN pg_database d ON d.oid = l.database
                 WHERE d.datname = current_database() AND l.locktype = 'advisory'
                   AND l.objid::bigint = $1 AND NOT l.granted)",
            )
            .bind(pause)
            .fetch_one(&mut *conn)
            .await?;
            if paused {
                return Ok(());
            }
            anyhow::ensure!(
                Instant::now() < deadline,
                "the build never reached pause {pause}"
            );
            async_std::task::sleep(Duration::from_millis(20)).await;
        }
    }

    let mut conn = database.connection().await;
    let role = format!("build_owner_{}", rand::random::<u32>());
    // The build pauses at the rows `1` and `2` until this session releases the lock.
    conn.execute(AssertSqlSafe(format!(
        "CREATE EXTENSION IF NOT EXISTS pg_search;
         CREATE ROLE {role};
         GRANT CREATE ON SCHEMA public TO {role};
         SET ROLE {role};
         CREATE FUNCTION public.clean_name(t text) RETURNS text LANGUAGE plpgsql IMMUTABLE AS $$
         BEGIN
             IF current_user <> '{role}' THEN
                 RAISE EXCEPTION 'index function ran as %', current_user;
             END IF;
             IF t IN ('1', '2') AND current_setting('application_name') = 'concurrent_build' THEN
                 PERFORM pg_advisory_lock_shared(t::bigint), pg_advisory_unlock_shared(t::bigint);
             END IF;
             RETURN lower(t);
         END $$;
         CREATE TABLE built (id serial, name text);
         INSERT INTO built (name) VALUES ('1');
         SELECT pg_advisory_lock(1), pg_advisory_lock(2);"
    )))
    .await?;
    let mut builder = database.connection().await;
    builder
        .execute(
            "SET application_name = 'concurrent_build'; SET max_parallel_maintenance_workers = 0",
        )
        .await?;
    let build = async_std::task::spawn(async move {
        builder
            .execute(
                "CREATE INDEX CONCURRENTLY built_idx ON built
                 USING paradedb (id, (public.clean_name(name)::pdb.simple('alias=clean_name')))
                 WITH (mutable_segment_rows = 10, target_segment_count = 1,
                       background_layer_sizes = '0')",
            )
            .await
    });

    // The build has its snapshot, so it only finds these rows when it validates the index.
    wait_for_build(&mut conn, 1).await?;
    conn.execute("INSERT INTO built (name) VALUES ('2'), ('missed')")
        .await?;
    conn.execute("SELECT pg_advisory_unlock(1)").await?;

    // Enough new segments for the build to merge them before it commits.
    wait_for_build(&mut conn, 2).await?;
    for _ in 0..6 {
        conn.execute("INSERT INTO built (name) SELECT 'during' FROM generate_series(1, 10)")
            .await?;
    }
    conn.execute("SELECT pg_advisory_unlock(2)").await?;
    let built = build.await;

    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM built")
        .fetch_one(&mut conn)
        .await?;
    conn.execute(AssertSqlSafe(format!(
        "RESET ROLE; DROP TABLE built; DROP FUNCTION public.clean_name;
         REVOKE CREATE ON SCHEMA public FROM {role}; DROP ROLE {role};"
    )))
    .await?;
    built?;
    assert_eq!(count, 63);
    Ok(())
}
