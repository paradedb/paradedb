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

//! `CREATE INDEX CONCURRENTLY` commits between its phases, so anything the validation pass
//! leaves behind outlives the transaction that owns it. Rows have to reach the index through
//! `aminsert` for that pass to run at all, which takes a second backend writing during the
//! build.

use anyhow::Result;
use rstest::*;
use sqlx::{Executor, PgConnection};
use tests::fixtures::*;

const ROWS: i64 = 60_000;

async fn setup(conn: &mut PgConnection) {
    sqlx::query("CREATE EXTENSION IF NOT EXISTS pg_search CASCADE;")
        .execute(&mut *conn)
        .await
        .expect("create extension");

    sqlx::query(
        r#"
        CREATE TABLE cic_writes (
            id BIGSERIAL PRIMARY KEY,
            body TEXT,
            touched BIGINT DEFAULT 0
        );
        "#,
    )
    .execute(&mut *conn)
    .await
    .expect("create table");

    sqlx::query(
        r#"
        INSERT INTO cic_writes (body)
        SELECT 'lorem ipsum ' || i || ' ' || repeat('padding here ', 8)
        FROM generate_series(1, $1) i;
        "#,
    )
    .bind(ROWS)
    .execute(&mut *conn)
    .await
    .expect("seed rows");
}

#[rstest]
#[async_std::test]
async fn writes_during_a_concurrent_build(database: Db) -> Result<()> {
    let mut builder = database.connection().await;
    let mut writer = database.connection().await;
    setup(&mut builder).await;

    let build = async {
        sqlx::query(
            r#"
            CREATE INDEX CONCURRENTLY cic_writes_idx ON cic_writes
            USING paradedb (id, body);
            "#,
        )
        .execute(&mut builder)
        .await
        .expect("concurrent build");
    };

    let churn = async {
        for round in 0..40 {
            sqlx::query("UPDATE cic_writes SET body = body || ' revised' WHERE id % 53 = $1;")
                .bind(round % 53)
                .execute(&mut writer)
                .await
                .expect("indexed update");
            sqlx::query(
                "INSERT INTO cic_writes (body) SELECT 'late row ' || g
                 FROM generate_series(1, 50) g;",
            )
            .execute(&mut writer)
            .await
            .expect("insert");
        }
    };

    futures::join!(build, churn);

    let mut conn = database.connection().await;
    let (indexed,): (i64,) =
        sqlx::query_as("SELECT count(*) FROM cic_writes WHERE id @@@ pdb.all();")
            .fetch_one(&mut conn)
            .await
            .expect("count via index");
    let (actual,): (i64,) = sqlx::query_as("SELECT count(*) FROM cic_writes;")
        .fetch_one(&mut conn)
        .await
        .expect("count via heap");
    assert_eq!(
        indexed, actual,
        "the index has to hold exactly the table's rows"
    );

    Ok(())
}

#[rstest]
#[async_std::test]
async fn concurrent_build_compacts_mutable_segments_during_validation(database: Db) -> Result<()> {
    let mut builder = database.connection().await;
    let mut writer = database.connection().await;
    let mut observer = database.connection().await;

    sqlx::query("CREATE EXTENSION IF NOT EXISTS pg_search CASCADE;")
        .execute(&mut builder)
        .await
        .expect("create pg_search");
    sqlx::query("CREATE EXTENSION IF NOT EXISTS vector;")
        .execute(&mut builder)
        .await
        .expect("create vector");

    sqlx::query(
        r#"
        CREATE TABLE cic_vector_writes (
            id BIGSERIAL PRIMARY KEY,
            body TEXT,
            embedding vector(8)
        );
        "#,
    )
    .execute(&mut builder)
    .await
    .expect("create table");

    sqlx::query(
        r#"
        INSERT INTO cic_vector_writes (body, embedding)
        SELECT
            'seed doc ' || i || ' ' || repeat('concurrent payload ', 6),
            ARRAY[
                ((i % 13)::real) / 13.0,
                ((i % 17)::real) / 17.0,
                ((i % 19)::real) / 19.0,
                ((i % 23)::real) / 23.0,
                ((i % 29)::real) / 29.0,
                ((i % 31)::real) / 31.0,
                ((i % 37)::real) / 37.0,
                ((i % 41)::real) / 41.0
            ]::vector
        FROM generate_series(1, 60000) i;
        "#,
    )
    .execute(&mut builder)
    .await
    .expect("seed rows");

    let build = async {
        sqlx::query(
            r#"
            CREATE INDEX CONCURRENTLY cic_vector_writes_idx ON cic_vector_writes
            USING paradedb (id, body, embedding vector_l2_ops)
            WITH (mutable_segment_rows = 20, background_layer_sizes = '100kb, 1mb, 10mb');
            "#,
        )
        .execute(&mut builder)
        .await
        .expect("concurrent vector build");
    };

    let churn = async {
        let mut saw_validation = false;
        let mut phase1_batches = 0i64;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while std::time::Instant::now() < deadline {
            let phase: Option<String> = sqlx::query_scalar(
                r#"
                SELECT p.phase
                FROM pg_stat_progress_create_index p
                JOIN pg_class c ON c.oid = p.index_relid
                JOIN pg_index i ON i.indexrelid = c.oid
                WHERE c.relname = 'cic_vector_writes_idx'
                  AND i.indisready
                  AND NOT i.indisvalid;
                "#,
            )
            .fetch_optional(&mut observer)
            .await
            .expect("poll progress");

            if let Some(phase) = phase
                && phase.starts_with("index validation:")
            {
                saw_validation = true;
                break;
            }
            let done: Option<bool> = sqlx::query_scalar(
                "SELECT i.indisvalid FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid WHERE c.relname = 'cic_vector_writes_idx';",
            )
            .fetch_optional(&mut observer)
            .await
            .expect("poll valid");
            if done == Some(true) {
                break;
            }
            if phase1_batches < 10 {
                sqlx::query(
                    r#"
                    INSERT INTO cic_vector_writes (body, embedding)
                    SELECT
                        'phase1 missed row ' || $1 || ' ' || g || ' ' || repeat('replay ', 4),
                        ARRAY[0.3, 0.4, 0.5, 0.6, 0.7, 0.8, 0.1, 0.2]::vector
                    FROM generate_series(1, 500) g;
                    "#,
                )
                .bind(phase1_batches)
                .execute(&mut writer)
                .await
                .expect("phase1 insert");
                phase1_batches += 1;
            } else {
                async_std::task::sleep(std::time::Duration::from_millis(5)).await;
            }
        }

        let mut written_batches = 0i64;
        if saw_validation {
            loop {
                let validating: bool = sqlx::query_scalar(
                    r#"
                    SELECT EXISTS (
                        SELECT 1
                        FROM pg_stat_progress_create_index p
                        JOIN pg_class c ON c.oid = p.index_relid
                        JOIN pg_index i ON i.indexrelid = c.oid
                        WHERE c.relname = 'cic_vector_writes_idx'
                          AND i.indisready
                          AND NOT i.indisvalid
                          AND p.phase LIKE 'index validation:%'
                    );
                    "#,
                )
                .fetch_one(&mut observer)
                .await
                .expect("check validating");
                if !validating {
                    break;
                }
                sqlx::query(
                    r#"
                    INSERT INTO cic_vector_writes (body, embedding)
                    SELECT
                        'late concurrent row ' || $1 || ' ' || g,
                        ARRAY[0.5, 0.25, 0.75, 0.125, 0.5, 0.25, 0.75, 0.125]::vector
                    FROM generate_series(1, 20) g;
                    "#,
                )
                .bind(written_batches)
                .execute(&mut writer)
                .await
                .expect("concurrent insert during validation");
                written_batches += 1;
                if written_batches >= 120 {
                    break;
                }
            }
        }
        (saw_validation, written_batches)
    };

    let (_, (saw_validation, written_batches)) = futures::join!(build, churn);
    assert!(saw_validation, "test must observe validate_index() running");
    assert!(
        written_batches >= 20,
        "expected at least 20 mutable write batches during validate_index(), got {written_batches}"
    );

    let mut conn = database.connection().await;
    let (mutable_after_build, total_after_build): (i64, i64) = sqlx::query_as(
        r#"
        SELECT
            count(*) FILTER (WHERE visible AND mutable),
            count(*) FILTER (WHERE visible)
        FROM paradedb.index_info('cic_vector_writes_idx');
        "#,
    )
    .fetch_one(&mut conn)
    .await
    .expect("index_info");
    let expected_uncompacted_mutable = (written_batches + 1) / 2;
    assert!(
        mutable_after_build < expected_uncompacted_mutable / 2,
        "mutable segments accumulated without compaction during validate_index(): \
         mutable_after_build={mutable_after_build}, total_after_build={total_after_build}, \
         written_batches={written_batches}, expected_uncompacted_mutable={expected_uncompacted_mutable}"
    );

    let (indexed,): (i64,) =
        sqlx::query_as("SELECT count(*) FROM cic_vector_writes WHERE id @@@ pdb.all();")
            .fetch_one(&mut conn)
            .await
            .expect("count via index");
    let (actual,): (i64,) = sqlx::query_as("SELECT count(*) FROM cic_vector_writes;")
        .fetch_one(&mut conn)
        .await
        .expect("count via heap");
    assert_eq!(indexed, actual);

    let (late_hits,): (i64,) =
        sqlx::query_as("SELECT count(*) FROM cic_vector_writes WHERE body ||| 'late';")
            .fetch_one(&mut conn)
            .await
            .expect("text query");
    assert_eq!(late_hits, written_batches * 20);

    let knn_ids: Vec<i64> = sqlx::query_scalar(
        r#"
        SELECT id
        FROM cic_vector_writes
        ORDER BY embedding <-> '[0.5, 0.25, 0.75, 0.125, 0.5, 0.25, 0.75, 0.125]'::vector
        LIMIT 10;
        "#,
    )
    .fetch_all(&mut conn)
    .await
    .expect("vector knn query");
    assert_eq!(knn_ids.len(), 10);

    let verified: bool = sqlx::query_scalar(
        "SELECT bool_and(passed) FROM pdb.verify_index('cic_vector_writes_idx', heapallindexed => true);",
    )
    .fetch_one(&mut conn)
    .await
    .expect("verify_index");
    assert!(verified);

    Ok(())
}

#[rstest]
#[async_std::test]
async fn abandoned_invalid_index_is_not_merged(database: Db) -> Result<()> {
    let mut conn = database.connection().await;
    sqlx::query("CREATE EXTENSION IF NOT EXISTS pg_search CASCADE;")
        .execute(&mut conn)
        .await
        .expect("create extension");

    conn.execute(
        r#"
        CREATE TABLE abandoned_invalid (id BIGSERIAL PRIMARY KEY, body TEXT);
        CREATE INDEX abandoned_invalid_idx ON abandoned_invalid USING paradedb (id, body)
            WITH (mutable_segment_rows = 5, layer_sizes = '0', background_layer_sizes = '100kb, 1mb');
        "#,
    )
    .await
    .expect("create table and index");

    conn.execute(
        r#"
        UPDATE pg_index SET indisvalid = false WHERE indexrelid = 'abandoned_invalid_idx'::regclass;
        ALTER INDEX abandoned_invalid_idx SET (mutable_segment_rows = 5);
        "#,
    )
    .await
    .expect("mark index invalid");

    for round in 0..10 {
        sqlx::query(
            "INSERT INTO abandoned_invalid (body) SELECT 'abandoned ' || $1 || ' ' || g FROM generate_series(1, 5) g;",
        )
        .bind(round)
        .execute(&mut conn)
        .await
        .expect("insert into invalid index");
    }

    async_std::task::sleep(std::time::Duration::from_millis(2500)).await;

    conn.execute(
        r#"
        BEGIN;
        UPDATE pg_index SET indisvalid = true WHERE indexrelid = 'abandoned_invalid_idx'::regclass;
        ALTER INDEX abandoned_invalid_idx SET (mutable_segment_rows = 5);
        "#,
    )
    .await
    .expect("restore valid");

    let (mutable_count, immutable_count): (i64, i64) = sqlx::query_as(
        r#"
        SELECT
            count(*) FILTER (WHERE visible AND mutable),
            count(*) FILTER (WHERE visible AND NOT mutable)
        FROM paradedb.index_info('abandoned_invalid_idx');
        "#,
    )
    .fetch_one(&mut conn)
    .await
    .expect("index_info");
    conn.execute("ROLLBACK;").await.expect("rollback");

    assert!(
        mutable_count >= 5,
        "abandoned invalid index must keep its mutable segments unmerged, got {mutable_count}"
    );
    assert_eq!(
        immutable_count, 0,
        "abandoned invalid index must not produce merged immutable segments"
    );

    Ok(())
}

#[rstest]
#[async_std::test]
async fn repeated_reindex_concurrently_under_writes_does_not_stall(database: Db) -> Result<()> {
    let mut reindexer = database.connection().await;
    let mut writer = database.connection().await;

    sqlx::query("CREATE EXTENSION IF NOT EXISTS pg_search CASCADE;")
        .execute(&mut reindexer)
        .await
        .expect("create pg_search");
    sqlx::query("CREATE EXTENSION IF NOT EXISTS vector;")
        .execute(&mut reindexer)
        .await
        .expect("create vector");

    reindexer
        .execute(
            r#"
            CREATE TABLE cic_reindex_writes (
                id BIGSERIAL PRIMARY KEY,
                body TEXT,
                embedding vector(8)
            );
            INSERT INTO cic_reindex_writes (body, embedding)
            SELECT
                'reindex seed ' || i,
                ARRAY[0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, ((i % 10)::real) / 10.0]::vector
            FROM generate_series(1, 15000) i;
            CREATE INDEX cic_reindex_writes_idx ON cic_reindex_writes
                USING paradedb (id, body, embedding vector_l2_ops)
                WITH (mutable_segment_rows = 20);
            "#,
        )
        .await
        .expect("setup reindex table");

    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_writer = stop.clone();

    let reindex_loop = async {
        for round in 0..3 {
            async_std::future::timeout(
                std::time::Duration::from_secs(60),
                sqlx::query("REINDEX INDEX CONCURRENTLY cic_reindex_writes_idx;")
                    .execute(&mut reindexer),
            )
            .await
            .unwrap_or_else(|_| panic!("REINDEX CONCURRENTLY round {round} stalled"))
            .expect("reindex concurrently");
        }
        stop.store(true, std::sync::atomic::Ordering::Release);
    };

    let write_loop = async {
        let mut batch = 0i64;
        while !stop_writer.load(std::sync::atomic::Ordering::Acquire) {
            sqlx::query(
                r#"
                INSERT INTO cic_reindex_writes (body, embedding)
                SELECT
                    'reindex live ' || $1 || ' ' || g,
                    ARRAY[0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8, 0.9]::vector
                FROM generate_series(1, 20) g;
                "#,
            )
            .bind(batch)
            .execute(&mut writer)
            .await
            .expect("live insert during reindex");
            batch += 1;
        }
    };

    futures::join!(reindex_loop, write_loop);

    let mut conn = database.connection().await;
    let (indexed,): (i64,) =
        sqlx::query_as("SELECT count(*) FROM cic_reindex_writes WHERE id @@@ pdb.all();")
            .fetch_one(&mut conn)
            .await
            .expect("count via index");
    let (actual,): (i64,) = sqlx::query_as("SELECT count(*) FROM cic_reindex_writes;")
        .fetch_one(&mut conn)
        .await
        .expect("count via heap");
    assert_eq!(indexed, actual);

    let verified: bool = sqlx::query_scalar(
        "SELECT bool_and(passed) FROM pdb.verify_index('cic_reindex_writes_idx', heapallindexed => true);",
    )
    .fetch_one(&mut conn)
    .await
    .expect("verify_index");
    assert!(verified);

    Ok(())
}
