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
use async_std::prelude::Stream;
use async_std::stream::StreamExt;
use async_std::task::block_on;
use bytes::Bytes;
use rand::RngExt;
use sqlx::{
    AssertSqlSafe, ConnectOptions, Connection, Decode, Error, Executor, FromRow, PgConnection,
    Postgres, Type,
    postgres::PgRow,
    testing::{TestArgs, TestContext, TestSupport},
};
use std::cell::RefCell;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

thread_local! {
    // The `conn` fixture drops its `Db` before the test body runs, so drop test
    // databases when the test thread exits.
    // Create databases on the test thread, not in spawned async tasks: executor
    // worker threads can outlive the test and delay this cleanup.
    static TEST_DATABASES: TestDatabases = const { TestDatabases(RefCell::new(Vec::new())) };
}

struct TestDatabases(RefCell<Vec<String>>);

fn drop_test_databases(db_names: Vec<String>) {
    if db_names.is_empty() {
        return;
    }
    // Wait for the drops, so that the process cannot exit before they finish.
    block_on(async_std::task::spawn(async move {
        for db_name in db_names {
            if let Err(err) = Postgres::cleanup_test(&db_name).await {
                // A panic in a destructor during unwind or TLS teardown aborts the process.
                eprintln!("could not drop test database {db_name}: {err}");
            }
        }
    }));
}

/// Drops all temporary databases registered on the current test thread immediately rather than
/// deferring to thread exit, so serialized tests do not overlap `DROP DATABASE` checkpoints with
/// the next test case.
pub(crate) fn cleanup_current_thread_databases() {
    let db_names = TEST_DATABASES
        .try_with(|databases| databases.0.take())
        .unwrap_or_default();
    drop_test_databases(db_names);
}

impl Drop for TestDatabases {
    fn drop(&mut self) {
        drop_test_databases(self.0.take());
    }
}

fn lost_connection(e: &Error) -> bool {
    use crate::fixtures::fault_grace::{TransientKind, classify_transient};
    classify_transient(e) == Some(TransientKind::ConnectionLost)
}

/// Awaits `$op`, retrying lost connections per [`crate::fixtures::fault_grace::FaultRetry`].
/// Panics on any other error. The async twin of `fault_grace::retry_transient`, without a pool.
macro_rules! tolerate_transient_setup {
    ($what:literal, $op:expr) => {{
        let mut retry = crate::fixtures::fault_grace::FaultRetry::default();
        loop {
            match $op.await {
                Ok(value) => {
                    retry.note_resolved();
                    break value;
                }
                Err(err) => {
                    if !lost_connection(&err) {
                        panic!(concat!($what, ": {:#?}"), err);
                    }
                    if let Err(reason) = retry.record($what, &err) {
                        panic!("{}", reason);
                    }
                }
            }
        }
    }};
}

/// A test database. It is dropped when the thread that created it exits.
pub struct Db {
    context: TestContext<Postgres>,
}

impl Db {
    pub async fn new() -> Self {
        static CLEANUP: std::sync::Once = std::sync::Once::new();
        // Earlier test binaries may leave databases whose persistent workers still hold slots.
        CLEANUP.call_once(|| {
            block_on(async {
                let url = dotenvy::var("DATABASE_URL").expect("DATABASE_URL must be set");
                let mut conn =
                    tolerate_transient_setup!("test cleanup connection", PgConnection::connect(&url));
                let exists: bool =
                    sqlx::query_scalar("SELECT to_regclass('_sqlx_test.databases') IS NOT NULL")
                        .fetch_one(&mut conn)
                        .await
                        .expect("test database registry");
                if !exists {
                    return;
                }
                let names: Vec<String> =
                    sqlx::query_scalar("SELECT d.db_name FROM _sqlx_test.databases d WHERE NOT EXISTS (SELECT FROM pg_stat_activity a WHERE a.datname=d.db_name AND a.backend_type <> 'pg_search mutable sweep')")
                        .fetch_all(&mut conn)
                        .await
                        .expect("test database names");
                for name in names {
                    let command =
                        format!("DROP DATABASE IF EXISTS \"{}\"", name.replace('"', "\"\""));
                    if conn.execute(AssertSqlSafe(command)).await.is_ok() {
                        sqlx::query("DELETE FROM _sqlx_test.databases WHERE db_name=$1")
                            .bind(name)
                            .execute(&mut conn)
                            .await
                            .expect("test database cleanup record");
                    }
                }
            });
        });
        let path =
            // timestamp
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("current time should be retrievable")
                .as_micros()
                .to_string()

                // plus the current thread name, which is typically going to be the test name
                + &std::thread::current()
                .name()
                .map(String::from)
                .unwrap_or_else(|| {
                    // or a random 7-letter "word"
                    rand::rng()
                        .sample_iter(&rand::distr::Alphanumeric)
                        .take(7)
                        .map(char::from)
                        .collect()
                });

        let args = TestArgs::new(Box::leak(path.into_boxed_str()));
        let context = tolerate_transient_setup!(
            "could not create test database",
            Postgres::test_context(&args)
        );

        TEST_DATABASES.with(|databases| databases.0.borrow_mut().push(context.db_name.clone()));
        Self { context }
    }

    pub async fn connection(&self) -> PgConnection {
        tolerate_transient_setup!(
            "failed to connect to test database",
            self.context.connect_opts.connect()
        )
    }
}

pub trait ConnExt {
    fn deallocate_all(&mut self) -> Result<(), sqlx::Error>;
}

impl ConnExt for PgConnection {
    /// Deallocate all cached prepared statements.  Akin to Postgres' `DEALLOCATE ALL` command
    /// but also does the right thing for the sql [`PgConnection`] internals.
    fn deallocate_all(&mut self) -> Result<(), Error> {
        async_std::task::block_on(async { self.clear_cached_statements().await })
    }
}

#[allow(dead_code)]
pub trait Query
where
    Self: AsRef<str> + Sized,
{
    fn execute(self, connection: &mut PgConnection) {
        block_on(async { self.execute_async(connection).await })
    }

    /// Use after changing planner settings when repeating the same query.
    /// SQLx caches prepared statements, and SET alone can leave the old plan in use.
    fn execute_and_discard_plans(self, connection: &mut PgConnection) {
        format!("{}; DISCARD PLANS;", self.as_ref()).execute(connection);
    }

    #[allow(async_fn_in_trait)]
    async fn execute_async(self, connection: &mut PgConnection) {
        connection
            .execute(AssertSqlSafe(self.as_ref()))
            .await
            .expect("query execution should succeed");
    }

    fn execute_result(self, connection: &mut PgConnection) -> Result<(), sqlx::Error> {
        block_on(async { connection.execute(AssertSqlSafe(self.as_ref())).await })?;
        Ok(())
    }

    fn fetch<T>(self, connection: &mut PgConnection) -> Vec<T>
    where
        T: for<'r> FromRow<'r, <Postgres as sqlx::Database>::Row> + Send + Unpin,
    {
        block_on(async {
            sqlx::query_as::<_, T>(AssertSqlSafe(self.as_ref()))
                .fetch_all(connection)
                .await
                .unwrap_or_else(|e| panic!("{e}:  error in query '{}'", self.as_ref()))
        })
    }

    fn fetch_retry<T>(
        self,
        connection: &mut PgConnection,
        retries: u32,
        delay_ms: u64,
        validate: fn(&[T]) -> bool,
    ) -> Vec<T>
    where
        T: for<'r> FromRow<'r, <Postgres as sqlx::Database>::Row> + Send + Unpin,
    {
        for attempt in 0..retries {
            match block_on(async {
                sqlx::query_as::<_, T>(AssertSqlSafe(self.as_ref()))
                    .fetch_all(&mut *connection)
                    .await
                    .map_err(anyhow::Error::from)
            }) {
                Ok(result) => {
                    if validate(&result) {
                        return result;
                    } else if attempt < retries - 1 {
                        block_on(async_std::task::sleep(Duration::from_millis(delay_ms)));
                    }
                }
                Err(_) if attempt < retries - 1 => {
                    block_on(async_std::task::sleep(Duration::from_millis(delay_ms)));
                }
                Err(e) => panic!("Fetch attempt {}/{} failed: {}", attempt + 1, retries, e),
            }
        }
        panic!("Exhausted retries for query '{}'", self.as_ref());
    }

    fn fetch_dynamic(self, connection: &mut PgConnection) -> Vec<PgRow> {
        block_on(async {
            sqlx::query(AssertSqlSafe(self.as_ref()))
                .fetch_all(connection)
                .await
                .unwrap_or_else(|e| panic!("{e}:  error in query '{}'", self.as_ref()))
        })
    }

    /// Like [`Query::fetch_dynamic`], but surfaces the `sqlx::Error` instead of panicking.
    fn fetch_dynamic_result(
        self,
        connection: &mut PgConnection,
    ) -> Result<Vec<PgRow>, sqlx::Error> {
        block_on(async {
            sqlx::query(AssertSqlSafe(self.as_ref()))
                .fetch_all(connection)
                .await
        })
    }

    fn fetch_scalar<T>(self, connection: &mut PgConnection) -> Vec<T>
    where
        T: Type<Postgres> + for<'a> Decode<'a, sqlx::Postgres> + Send + Unpin,
    {
        block_on(async {
            sqlx::query_scalar(AssertSqlSafe(self.as_ref()))
                .fetch_all(connection)
                .await
                .unwrap_or_else(|e| panic!("{e}:  error in query '{}'", self.as_ref()))
        })
    }

    fn fetch_one<T>(self, connection: &mut PgConnection) -> T
    where
        T: for<'r> FromRow<'r, <Postgres as sqlx::Database>::Row> + Send + Unpin,
    {
        block_on(async {
            sqlx::query_as::<_, T>(AssertSqlSafe(self.as_ref()))
                .fetch_one(connection)
                .await
                .unwrap_or_else(|e| panic!("{e}:  error in query '{}'", self.as_ref()))
        })
    }

    /// Like [`Query::fetch_one`], but surfaces the `sqlx::Error` instead of panicking.
    fn fetch_one_result<T>(self, connection: &mut PgConnection) -> Result<T, sqlx::Error>
    where
        T: for<'r> FromRow<'r, <Postgres as sqlx::Database>::Row> + Send + Unpin,
    {
        block_on(async {
            sqlx::query_as::<_, T>(AssertSqlSafe(self.as_ref()))
                .fetch_one(connection)
                .await
        })
    }

    fn fetch_result<T>(self, connection: &mut PgConnection) -> Result<Vec<T>, sqlx::Error>
    where
        T: for<'r> FromRow<'r, <Postgres as sqlx::Database>::Row> + Send + Unpin,
    {
        block_on(async {
            sqlx::query_as::<_, T>(AssertSqlSafe(self.as_ref()))
                .fetch_all(connection)
                .await
        })
    }

    fn fetch_collect<T, B>(self, connection: &mut PgConnection) -> B
    where
        T: for<'r> FromRow<'r, <Postgres as sqlx::Database>::Row> + Send + Unpin,
        B: FromIterator<T>,
    {
        self.fetch(connection).into_iter().collect::<B>()
    }
}

impl Query for String {}
impl Query for &String {}
impl Query for &str {}

pub trait DisplayAsync: Stream<Item = Result<Bytes, sqlx::Error>> + Sized {
    fn to_csv(self) -> String {
        let mut csv_str = String::new();
        let mut stream = Box::pin(self);

        while let Some(chunk) = block_on(stream.as_mut().next()) {
            let chunk = chunk.expect("chunk should be valid for DisplayAsync");
            csv_str.push_str(&String::from_utf8_lossy(&chunk));
        }

        csv_str
    }
}

impl<T> DisplayAsync for T where T: Stream<Item = Result<Bytes, sqlx::Error>> + Send + Sized {}
