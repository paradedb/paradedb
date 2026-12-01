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

//! The cost of a vector scan's mutable segments in EXPLAIN, read from separate backends: what a
//! rebuild and a shared-cache load report.

use std::sync::Once;

use postgres::{Client, Config, NoTls, SimpleQueryMessage};
use serde_json::Value;

/// A new backend on the test server, with the periodic mutable sweep off so mutable segments
/// stay mutable.
fn connect() -> Client {
    let config = match std::env::var("PG_SEARCH_TEST_DATABASE_URL") {
        Ok(url) => url.parse::<Config>().unwrap(),
        Err(_) => {
            static INITIALIZE: Once = Once::new();
            INITIALIZE.call_once(|| {
                pgrx_tests::run_test(
                    "bootstrap_test_server",
                    None,
                    vec![
                        "shared_preload_libraries='pg_search'",
                        "paradedb.mutable_sweep_interval=0",
                    ],
                )
                .unwrap();
            });
            let mut probe = pgrx_tests::client().unwrap().0;
            let port: String = probe.query_one("SHOW port", &[]).unwrap().get(0);
            let mut config = Config::new();
            config
                .host("127.0.0.1")
                .host("::1")
                .port(port.parse().unwrap())
                .user(&pgrx_tests::get_pg_user())
                .dbname(pgrx_tests::get_pg_dbname());
            config
        }
    };
    let mut client = config.connect(NoTls).unwrap();
    client
        .batch_execute(
            "SET statement_timeout = '60s';
             SET max_parallel_workers_per_gather = 0;
             CREATE EXTENSION IF NOT EXISTS vector;
             CREATE EXTENSION IF NOT EXISTS pg_search;",
        )
        .unwrap();
    let sweep: String = client
        .query_one("SHOW paradedb.mutable_sweep_interval", &[])
        .unwrap()
        .get(0);
    assert_eq!(sweep, "0", "the mutable sweep would merge the fixture away");
    client
}

/// A table whose rows sit in mutable segments: `batches` inserts of `rows` rows, all under the
/// mutable row limit, with merges kept off by a high segment target.
fn mutable_fixture(client: &mut Client, table: &str, batches: i32, rows: i32) {
    client
        .batch_execute(&format!(
            "DROP TABLE IF EXISTS {table};
             CREATE TABLE {table} (id integer PRIMARY KEY, body text, vec vector(64));
             CREATE INDEX {table}_idx ON {table} USING paradedb (id, body, vec vector_l2_ops)
             WITH (mutable_segment_rows = 10000, layer_sizes = '1gb',
                   target_segment_count = 1000, background_layer_sizes = '0');"
        ))
        .unwrap();
    for batch in 0..batches {
        let first = batch * rows + 1;
        client
            .batch_execute(&format!(
                "INSERT INTO {table}
                 SELECT g, 'row ' || g || ' ' || md5(g::text),
                        ARRAY(SELECT ((g * 31 + i * 17) % 101 - 50)::real
                              FROM generate_series(1, 64) i)::vector
                 FROM generate_series({first}, {last}) g",
                last = first + rows - 1
            ))
            .unwrap();
    }
}

/// The index's visible mutable segments and their documents.
fn mutable_segments(client: &mut Client, table: &str) -> (u64, u64) {
    let row = client
        .query_one(
            &format!(
                "SELECT count(*)::bigint, coalesce(sum(num_docs), 0)::bigint
                 FROM paradedb.index_info('{table}_idx') WHERE visible AND mutable"
            ),
            &[],
        )
        .unwrap();
    (row.get::<_, i64>(0) as u64, row.get::<_, i64>(1) as u64)
}

fn query(table: &str) -> String {
    format!(
        "SELECT id FROM {table} WHERE id @@@ pdb.all()
         ORDER BY vec <-> ARRAY(SELECT 1::real FROM generate_series(1, 64))::vector LIMIT 5"
    )
}

/// The `Segments` group of the scan on `table`'s index.
fn segments_group(client: &mut Client, table: &str) -> serde_json::Map<String, Value> {
    let messages = client
        .simple_query(&format!("EXPLAIN (ANALYZE, FORMAT JSON) {}", query(table)))
        .unwrap();
    let plan = messages
        .iter()
        .find_map(|message| match message {
            SimpleQueryMessage::Row(row) => row.get(0),
            _ => None,
        })
        .unwrap();
    let plan: Value = serde_json::from_str(plan).unwrap();
    let mut nodes = vec![&plan[0]["Plan"]];
    while let Some(node) = nodes.pop() {
        if node["Index"] == format!("{table}_idx") {
            return node["Segments"].as_object().unwrap().clone();
        }
        if let Some(children) = node["Plans"].as_array() {
            nodes.extend(children);
        }
    }
    panic!("no scan on {table}_idx: {plan}");
}

fn count(group: &serde_json::Map<String, Value>, key: &str) -> u64 {
    group[key]
        .as_u64()
        .unwrap_or_else(|| panic!("{key}: {group:?}"))
}

/// The first read rebuilds mutable segments from the table; a read in another backend loads
/// them from the shared cache.
#[test]
fn mutable_rebuild_is_cached_across_backends() {
    let mut writer = connect();
    mutable_fixture(&mut writer, "open_cost_cache", 3, 50);
    let (segments, docs) = mutable_segments(&mut writer, "open_cost_cache");
    assert!(
        segments > 0 && docs == 150,
        "{segments} segments, {docs} docs"
    );

    let mut first = connect();
    let group = segments_group(&mut first, "open_cost_cache");
    assert_eq!(count(&group, "Mutable Count"), segments, "{group:?}");
    assert_eq!(count(&group, "Mutable Docs"), docs, "{group:?}");
    assert_eq!(
        count(&group, "Mutable Rebuild Rebuilt"),
        segments,
        "{group:?}"
    );
    assert_eq!(count(&group, "Mutable Rebuild Cached"), 0, "{group:?}");
    assert_eq!(
        count(&group, "Mutable Rebuild Heap Fetches"),
        docs,
        "{group:?}"
    );
    assert!(group.contains_key("Mutable Rebuild Time"), "{group:?}");
    assert!(group.contains_key("Open Time"), "{group:?}");

    let mut second = connect();
    let group = segments_group(&mut second, "open_cost_cache");
    assert_eq!(count(&group, "Mutable Rebuild Rebuilt"), 0, "{group:?}");
    assert_eq!(
        count(&group, "Mutable Rebuild Cached"),
        segments,
        "{group:?}"
    );
    assert_eq!(
        count(&group, "Mutable Rebuild Heap Fetches"),
        0,
        "{group:?}"
    );
}
