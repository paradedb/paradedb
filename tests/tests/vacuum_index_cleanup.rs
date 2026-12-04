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
use rstest::rstest;
use sqlx::Connection;
use std::time::Duration;
use tests::fixtures::*;

/// `CREATE INDEX` waits for a transaction that wrote to the table. That transaction must still
/// get every lock on the table that it gets without the `vacuum_index_cleanup` hook.
#[rstest]
#[async_std::test]
async fn create_index_holds_no_lock_while_it_waits_for_a_writer(database: Db) -> Result<()> {
    let mut writer = database.connection().await;
    "CREATE EXTENSION pg_search CASCADE;
     CREATE TABLE vic_writer (id integer, body text);"
        .execute(&mut writer);
    let mut builder = database.connection().await;
    let mut observer = database.connection().await;
    "SET statement_timeout = '30s'".execute(&mut writer);
    "SET statement_timeout = '30s'".execute(&mut builder);
    let (builder_pid,): (i32,) = "SELECT pg_backend_pid()".fetch_one(&mut builder);

    let mut transaction = writer.begin().await?;
    sqlx::query("INSERT INTO vic_writer VALUES (1, 'row')")
        .execute(&mut *transaction)
        .await?;
    let pending = async_std::task::spawn(async move {
        sqlx::query("CREATE INDEX vic_writer_idx ON vic_writer USING paradedb (id, body)")
            .execute(&mut builder)
            .await
    });
    async_std::future::timeout(Duration::from_secs(10), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT FROM pg_locks
                 WHERE pid = $1 AND relation = 'vic_writer'::regclass AND NOT granted)",
            )
            .bind(builder_pid)
            .fetch_one(&mut observer)
            .await?;
            if waiting {
                return Ok::<_, sqlx::Error>(());
            }
            async_std::task::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;

    // `ANALYZE` asks for the lock that `ALTER TABLE ... SET (vacuum_index_cleanup)` needs.
    sqlx::query("ANALYZE vic_writer")
        .execute(&mut *transaction)
        .await?;
    transaction.commit().await?;
    pending.await?;

    let (reloptions,): (Vec<String>,) =
        "SELECT reloptions FROM pg_class WHERE relname = 'vic_writer'".fetch_one(&mut observer);
    assert_eq!(reloptions, ["vacuum_index_cleanup=on"]);
    Ok(())
}
