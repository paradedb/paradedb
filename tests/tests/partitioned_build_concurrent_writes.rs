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

//! A `partition_by` build under `CONCURRENTLY` cuts its partitions from a heap sample, then
//! re-reads the rows it scanned to fill them. Between those two passes other backends keep
//! writing, so the re-read has to land on the versions the scan chose, not on whatever the
//! chain holds by then. These tests race real writers against the build and check the index
//! against the table.

use anyhow::Result;
use rstest::*;
use sqlx::PgConnection;
use tests::fixtures::*;

/// The rows a build has to account for, whatever a concurrent writer does to them.
const ROWS: i64 = 60_000;

async fn setup(conn: &mut PgConnection) {
    sqlx::query("CREATE EXTENSION IF NOT EXISTS pg_search;")
        .execute(&mut *conn)
        .await
        .expect("create extension");

    sqlx::query(
        r#"
        CREATE TABLE cic_race (
            id BIGSERIAL PRIMARY KEY,
            tenant_id BIGINT,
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
        INSERT INTO cic_race (tenant_id, body)
        SELECT (i * 7919) % 500, 'lorem ipsum ' || i || ' ' || repeat('padding here ', 8)
        FROM generate_series(1, $1) i;
        "#,
    )
    .bind(ROWS)
    .execute(&mut *conn)
    .await
    .expect("seed rows");
}

/// Every row of the table has to be in the index, and no row twice.
async fn assert_index_matches_table(conn: &mut PgConnection) {
    let (indexed,): (i64,) =
        sqlx::query_as("SELECT count(*) FROM cic_race WHERE id @@@ pdb.all();")
            .fetch_one(&mut *conn)
            .await
            .expect("count via index");
    let (actual,): (i64,) = sqlx::query_as("SELECT count(*) FROM cic_race;")
        .fetch_one(&mut *conn)
        .await
        .expect("count via heap");
    assert_eq!(
        indexed, actual,
        "the index has to hold exactly the table's rows"
    );

    // A row the build indexed under a stale version would come back with a `body` that
    // disagrees with the heap, which the join below catches.
    let (mismatched,): (i64,) = sqlx::query_as(
        r#"
        SELECT count(*) FROM cic_race t
        WHERE t.id @@@ pdb.all()
          AND t.body <> (SELECT body FROM cic_race h WHERE h.id = t.id);
        "#,
    )
    .fetch_one(&mut *conn)
    .await
    .expect("compare indexed rows to the heap");
    assert_eq!(mismatched, 0, "every indexed row has to match the heap");
}

/// `UPDATE`s of a non-indexed column keep the tuples on their page, so the build's ctids grow
/// HOT chains under it. The re-read has to pick the member its scan saw.
#[rstest]
#[async_std::test]
async fn hot_updates_during_a_concurrent_build(database: Db) -> Result<()> {
    let mut builder = database.connection().await;
    let mut writer = database.connection().await;
    setup(&mut builder).await;

    let build = async {
        sqlx::query(
            r#"
            CREATE INDEX CONCURRENTLY cic_race_idx ON cic_race
            USING paradedb (id, tenant_id, body) WITH (partition_by = 'tenant_id', target_segment_count = 8);
            "#,
        )
        .execute(&mut builder)
        .await
        .expect("concurrent build");
    };

    let churn = async {
        for round in 0..40 {
            sqlx::query("UPDATE cic_race SET touched = touched + 1 WHERE id % 37 = $1;")
                .bind(round % 37)
                .execute(&mut writer)
                .await
                .expect("hot update");
        }
    };

    futures::join!(build, churn);

    let mut conn = database.connection().await;
    assert_index_matches_table(&mut conn).await;
    Ok(())
}

/// `UPDATE`s of an indexed column break the HOT chain and move rows to new ctids, while
/// `INSERT`s and `DELETE`s change the set the build has to cover.
#[rstest]
#[async_std::test]
async fn writes_during_a_concurrent_build(database: Db) -> Result<()> {
    let mut builder = database.connection().await;
    let mut writer = database.connection().await;
    setup(&mut builder).await;

    let build = async {
        sqlx::query(
            r#"
            CREATE INDEX CONCURRENTLY cic_race_idx ON cic_race
            USING paradedb (id, tenant_id, body) WITH (partition_by = 'tenant_id', target_segment_count = 8);
            "#,
        )
        .execute(&mut builder)
        .await
        .expect("concurrent build");
    };

    let churn = async {
        for round in 0..30 {
            sqlx::query("UPDATE cic_race SET body = body || ' revised' WHERE id % 53 = $1;")
                .bind(round % 53)
                .execute(&mut writer)
                .await
                .expect("indexed update");
            sqlx::query(
                "INSERT INTO cic_race (tenant_id, body) SELECT $1, 'late row ' || g
                 FROM generate_series(1, 50) g;",
            )
            .bind(round)
            .execute(&mut writer)
            .await
            .expect("insert");
            sqlx::query("DELETE FROM cic_race WHERE id = $1;")
                .bind(round * 101 + 1)
                .execute(&mut writer)
                .await
                .expect("delete");
        }
    };

    futures::join!(build, churn);

    let mut conn = database.connection().await;
    assert_index_matches_table(&mut conn).await;
    Ok(())
}

#[rstest]
#[async_std::test]
async fn vector_build_streams_rows_past_temp_file_limit_concurrently(database: Db) -> Result<()> {
    let mut conn = database.connection().await;
    sqlx::query("CREATE EXTENSION IF NOT EXISTS pg_search;")
        .execute(&mut conn)
        .await?;
    sqlx::query("CREATE EXTENSION IF NOT EXISTS vector;")
        .execute(&mut conn)
        .await?;
    sqlx::query("SET maintenance_work_mem = '64MB';")
        .execute(&mut conn)
        .await?;
    sqlx::query("SET max_parallel_workers_per_gather = 0;")
        .execute(&mut conn)
        .await?;
    sqlx::query("SET paradedb.vector_clustering_threshold = 1;")
        .execute(&mut conn)
        .await?;
    sqlx::query("SET paradedb.vector_adaptive_probing = off;")
        .execute(&mut conn)
        .await?;
    sqlx::query("SET paradedb.vector_cluster_max_probe = 100000;")
        .execute(&mut conn)
        .await?;
    sqlx::query("CREATE TABLE cic_streamed (id BIGINT, emb vector(64));")
        .execute(&mut conn)
        .await?;
    sqlx::query(
        r#"
        INSERT INTO cic_streamed
        SELECT i, CASE WHEN i % 97 = 0 THEN NULL ELSE (
            SELECT array_agg(
                sin(i * (d + 1) * 0.37)::real + CASE WHEN d = i % 64 THEN 3 ELSE 0 END
                ORDER BY d)
            FROM generate_series(0, 63) d)::vector END
        FROM generate_series(1, 30000) i;
        "#,
    )
    .execute(&mut conn)
    .await?;

    let (query_vector,): (String,) =
        sqlx::query_as("SELECT emb::text FROM cic_streamed WHERE id = 12345;")
            .fetch_one(&mut conn)
            .await?;

    for (workers, set_workers_sql) in [
        (0, "SET max_parallel_maintenance_workers = 0;"),
        (2, "SET max_parallel_maintenance_workers = 2;"),
    ] {
        sqlx::query(set_workers_sql).execute(&mut conn).await?;
        sqlx::query("SET temp_file_limit = '2MB';")
            .execute(&mut conn)
            .await?;
        sqlx::query(
            "CREATE INDEX CONCURRENTLY cic_streamed_idx ON cic_streamed USING paradedb
             (id, emb vector_cosine_ops) WITH (target_segment_count = 2);",
        )
        .execute(&mut conn)
        .await?;

        let (ok,): (bool,) = sqlx::query_as(
            "SELECT count(*) = 2 AND bool_and(vector_format = 'ivf') AND bool_and(quantized)
             AND sum(vector_num_vectors) = 30000 - 309
             FROM pdb.vector_info('cic_streamed_idx', 'emb');",
        )
        .fetch_one(&mut conn)
        .await?;
        assert!(ok, "workers={workers}: expected 2 quantized ivf segments");

        let (streamed,): (Vec<i64>,) = sqlx::query_as(
            "SELECT array_agg(id) FROM (SELECT id FROM cic_streamed
             WHERE id @@@ paradedb.all() ORDER BY emb <=> $1::vector LIMIT 10) q;",
        )
        .bind(&query_vector)
        .fetch_one(&mut conn)
        .await?;
        assert_eq!(streamed.len(), 10);
        assert_eq!(streamed[0], 12345);

        sqlx::query("DROP INDEX cic_streamed_idx;")
            .execute(&mut conn)
            .await?;

        let err = sqlx::query(
            "CREATE INDEX CONCURRENTLY cic_streamed_idx ON cic_streamed USING paradedb
             (id, emb vector_cosine_ops) WITH (target_segment_count = 2, sort_by = 'none');",
        )
        .execute(&mut conn)
        .await
        .expect_err("sort_by = 'none' should exceed 2MB temp_file_limit");
        let code = err
            .as_database_error()
            .and_then(|db| db.code())
            .map(|c| c.into_owned());
        assert_eq!(code.as_deref(), Some("53400"));

        sqlx::query("DROP INDEX IF EXISTS cic_streamed_idx;")
            .execute(&mut conn)
            .await?;
        sqlx::query("SET temp_file_limit = '-1';")
            .execute(&mut conn)
            .await?;
        sqlx::query(
            "CREATE INDEX CONCURRENTLY cic_streamed_idx ON cic_streamed USING paradedb
             (id, emb vector_cosine_ops) WITH (target_segment_count = 2, sort_by = 'none');",
        )
        .execute(&mut conn)
        .await?;
        let (staged,): (Vec<i64>,) = sqlx::query_as(
            "SELECT array_agg(id) FROM (SELECT id FROM cic_streamed
             WHERE id @@@ paradedb.all() ORDER BY emb <=> $1::vector LIMIT 10) q;",
        )
        .bind(&query_vector)
        .fetch_one(&mut conn)
        .await?;
        assert_eq!(staged, streamed);
        sqlx::query("DROP INDEX cic_streamed_idx;")
            .execute(&mut conn)
            .await?;
    }

    Ok(())
}
