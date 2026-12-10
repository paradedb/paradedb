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
use sqlx::{Connection, PgConnection};
use std::time::Duration;
use tests::fixtures::*;

#[rstest]
fn only_one_index_allowed(mut conn: PgConnection) {
    r#"
    CALL paradedb.create_paradedb_test_table(
      schema_name => 'public',
      table_name => 'mock_items'
    )
    "#
    .execute(&mut conn);

    r#"
    CREATE INDEX index_one ON public.mock_items
    USING paradedb (id, description);
    "#
    .execute(&mut conn);

    let result = r#"
    CREATE INDEX index_two ON public.mock_items
    USING paradedb (id, description);
    "#
    .execute_result(&mut conn);

    match result {
        Ok(_) => panic!("created a second index"),
        Err(e) => {
            let msg = format!("{e}");
            assert!(
                msg.contains("a relation may only have one ParadeDB index"),
                "{msg}"
            );
        }
    }
}

#[rstest]
#[case::commit(true)]
#[case::rollback(false)]
#[async_std::test]
async fn overlapping_create_index(database: Db, #[case] commit_first: bool) -> anyhow::Result<()> {
    let mut first = database.connection().await;
    "CREATE EXTENSION pg_search;
     CREATE TABLE items (id integer PRIMARY KEY, body text) WITH (vacuum_index_cleanup = on);
     INSERT INTO items VALUES (1, 'row');"
        .execute(&mut first);

    let mut observer = database.connection().await;
    // A SQL advisory lock on the same table OID must not block either build.
    "SELECT pg_advisory_lock('items'::regclass::oid::bigint)".execute(&mut observer);

    let mut second = database.connection().await;
    "SET statement_timeout = '30s'".execute(&mut first);
    "SET statement_timeout = '30s'".execute(&mut second);
    let (second_pid,): (i32,) = "SELECT pg_backend_pid()".fetch_one(&mut second);
    let (first_pid,): (i32,) = "SELECT pg_backend_pid()".fetch_one(&mut first);
    let mut transaction = first.begin().await?;
    sqlx::query("CREATE INDEX index_one ON items USING paradedb (id, body)")
        .execute(&mut *transaction)
        .await?;

    let pending = async_std::task::spawn(async move {
        sqlx::query("CREATE INDEX index_two ON items USING paradedb (id, body)")
            .execute(&mut second)
            .await
    });
    async_std::future::timeout(Duration::from_secs(10), async {
        loop {
            let blocked: bool = sqlx::query_scalar("SELECT $1 = ANY(pg_blocking_pids($2))")
                .bind(first_pid)
                .bind(second_pid)
                .fetch_one(&mut observer)
                .await?;
            if blocked {
                return Ok::<_, sqlx::Error>(());
            }
            async_std::task::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("second CREATE INDEX did not wait for the first transaction"))??;

    let expected = if commit_first {
        transaction.commit().await?;
        let error = pending.await.expect_err("created a second index");
        let message = error.to_string();
        assert!(
            message.contains("a relation may only have one ParadeDB index"),
            "{message}"
        );
        "index_one"
    } else {
        transaction.rollback().await?;
        pending.await?;
        "index_two"
    };
    let indexes: Vec<String> = sqlx::query_scalar(
        "SELECT c.relname::text FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid
         JOIN pg_am a ON a.oid = c.relam
         WHERE i.indrelid = 'items'::regclass AND a.amname = 'paradedb'",
    )
    .fetch_all(&mut observer)
    .await?;
    assert_eq!(indexes, [expected]);
    Ok(())
}
