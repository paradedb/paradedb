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

//! A parallel build's workers report what they are doing as their `query` in `pg_stat_activity`,
//! which a second backend reads while the build runs.

use anyhow::Result;
use rstest::*;
use sqlx::PgConnection;
use std::cell::Cell;
use std::time::{Duration, Instant};
use tests::fixtures::*;

/// The table's sizes, smallest first. A build that ends between two reads of `pg_stat_activity`
/// is retried on the next size, four times larger.
const SIZES: [i64; 3] = [200_000, 800_000, 3_200_000];

async fn setup(conn: &mut PgConnection) {
    sqlx::query("CREATE EXTENSION IF NOT EXISTS pg_search;")
        .execute(&mut *conn)
        .await
        .expect("create extension");
    sqlx::query("CREATE TABLE build_status (id BIGINT, emb pdb.vector(64));")
        .execute(&mut *conn)
        .await
        .expect("create table");
    for setting in [
        "SET max_parallel_maintenance_workers = 3;",
        "SET maintenance_work_mem = '256MB';",
    ] {
        sqlx::query(setting).execute(&mut *conn).await.expect("set");
    }
}

/// The number of connections that add rows in parallel. Most of the insert time is the cast
/// to `pdb.vector`, and one connection uses only one core.
const WRITERS: i64 = 8;

/// Adds the rows with ids `first..=last`.
async fn add_rows(database: &Db, first: i64, last: i64) {
    let rows_per_writer = (last - first + WRITERS) / WRITERS;
    let writers = (0..WRITERS).map(|writer| async move {
        let writer_first = first + writer * rows_per_writer;
        let writer_last = (writer_first + rows_per_writer - 1).min(last);
        let mut conn = database.connection().await;
        sqlx::query(
            r#"
            INSERT INTO build_status
            SELECT i, (SELECT array_agg(random()::real) FROM generate_series(1, 64) d WHERE d > i * 0)::pdb.vector(64)
            FROM generate_series($1::bigint, $2::bigint) i;
            "#,
        )
        .bind(writer_first)
        .bind(writer_last)
        .execute(&mut conn)
        .await
        .expect("add rows");
    });
    futures::future::join_all(writers).await;

    let mut conn = database.connection().await;
    sqlx::query("ANALYZE build_status;")
        .execute(&mut conn)
        .await
        .expect("analyze");
}

/// Builds the index on `builder` while `watcher` reads the lines of the builder's workers until the
/// build returns. Returns the lines, the builder's `query` each time a line was read, and the
/// build's time.
async fn watched_build(
    builder: &mut PgConnection,
    watcher: &mut PgConnection,
    builder_pid: i32,
) -> (Vec<String>, Vec<String>, Duration) {
    let done = Cell::new(false);
    let build = async {
        let started = Instant::now();
        sqlx::query(
            "CREATE INDEX build_status_idx ON build_status USING paradedb (id, emb)
             WITH (partition_by = 'emb', target_segment_count = 4);",
        )
        .execute(&mut *builder)
        .await
        .expect("build");
        done.set(true);
        started.elapsed()
    };
    let watch = async {
        let mut lines = Vec::new();
        let mut leader_queries = Vec::new();
        while !done.get() {
            let rows: Vec<(String, String)> = sqlx::query_as(
                "SELECT worker.query, leader.query
                 FROM pg_stat_activity worker
                 JOIN pg_stat_activity leader ON leader.pid = worker.leader_pid
                 WHERE worker.leader_pid = $1 AND worker.query LIKE 'pg_search build:%';",
            )
            .bind(builder_pid)
            .fetch_all(&mut *watcher)
            .await
            .expect("read pg_stat_activity");
            for (line, leader_query) in rows {
                lines.push(line);
                leader_queries.push(leader_query);
            }
            async_std::task::sleep(Duration::from_millis(10)).await;
        }
        (lines, leader_queries)
    };
    let (elapsed, (lines, leader_queries)) = futures::join!(build, watch);
    (lines, leader_queries, elapsed)
}

/// A count as the line prints it: exact below a thousand, else one decimal and K, M or B.
fn is_count(count: &str) -> bool {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    match count.strip_suffix(['K', 'M', 'B']) {
        Some(scaled) => scaled
            .split_once('.')
            .is_some_and(|(whole, tenth)| digits(whole) && tenth.len() == 1 && digits(tenth)),
        None => digits(count),
    }
}

/// `k/n` with `1 <= k <= n`.
fn is_ordinal(ordinal: &str) -> bool {
    ordinal
        .split_once('/')
        .and_then(|(k, n)| Some((k.parse::<usize>().ok()?, n.parse::<usize>().ok()?)))
        .is_some_and(|(k, n)| 1 <= k && k <= n)
}

/// The words a merge phase shows after `clustering` or `merging`.
const MERGE_PHASES: [&str; 11] = [
    "document mapping",
    "inverted index",
    "fast fields",
    "document store",
    "vectors",
    "training",
    "assigning",
    "writing vectors",
    "statistics",
    "tuple map",
    "custom components",
];

/// A worker's line: who it is, the segment and partition while they exist, its phase with the merge
/// phase of a segment it builds, and the rows the phase counts.
fn is_build_line(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("pg_search build: ") else {
        return false;
    };
    let mut parts = rest.split(", ").peekable();
    if !parts
        .next()
        .and_then(|worker| worker.strip_prefix("worker "))
        .is_some_and(is_ordinal)
    {
        return false;
    }
    if let Some(segment) = parts.peek().and_then(|part| part.strip_prefix("segment ")) {
        if segment.len() != 8 || !segment.bytes().all(|b| b.is_ascii_hexdigit()) {
            return false;
        }
        parts.next();
    }
    if let Some(partition) = parts
        .peek()
        .and_then(|part| part.strip_prefix("partition "))
    {
        if !is_ordinal(partition) {
            return false;
        }
        parts.next();
    }
    let (Some(phase), rows, None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    let counted = rows
        .and_then(|rows| rows.strip_suffix(" rows"))
        .is_some_and(|rows| match rows.split_once(" of ") {
            Some((done, total)) => is_count(done) && is_count(total),
            None => is_count(rows),
        });
    match phase.split_once(": ") {
        Some(("clustering" | "merging", merge)) => counted && MERGE_PHASES.contains(&merge),
        Some(_) => false,
        None => match phase {
            "waiting" => rows.is_none(),
            "scanning" | "indexing" | "committing" | "clustering" | "merging" => counted,
            _ => false,
        },
    }
}

#[rstest]
#[async_std::test]
async fn workers_report_their_build_status(database: Db) -> Result<()> {
    let mut builder = database.connection().await;
    let mut watcher = database.connection().await;
    setup(&mut builder).await;
    let (builder_pid,): (i32,) = sqlx::query_as("SELECT pg_backend_pid();")
        .fetch_one(&mut builder)
        .await?;

    let mut rows = 0;
    for size in SIZES {
        add_rows(&database, rows + 1, size).await;
        rows = size;
        let (lines, leader_queries, elapsed) =
            watched_build(&mut builder, &mut watcher, builder_pid).await;
        if let Some(line) = lines.iter().find(|line| !is_build_line(line)) {
            panic!("malformed build line: {line:?}");
        }
        if let Some(query) = leader_queries
            .iter()
            .find(|query| !query.starts_with("CREATE INDEX build_status_idx"))
        {
            panic!("the leader's query is not its statement: {query:?}");
        }
        if !lines.is_empty() {
            return Ok(());
        }
        assert!(
            elapsed < Duration::from_secs(1),
            "no worker reported its build status while {rows} rows built for {elapsed:?}"
        );
        sqlx::query("DROP INDEX build_status_idx;")
            .execute(&mut builder)
            .await?;
    }
    panic!("no worker reported its build status, up to {rows} rows");
}
