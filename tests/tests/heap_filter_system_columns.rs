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

//! Heap filters must see the fetched tuple's system columns, whether the
//! query references them directly (#7037) or a search rewrite adds them (#7733).

use rstest::*;
use sqlx::{PgConnection, Row};
use tests::fixtures::*;

const BASE_SCAN: &str = "Custom Scan (ParadeDB Base Scan)";
const JOIN_SCAN: &str = "Custom Scan (ParadeDB Join Scan)";

fn setup(conn: &mut PgConnection) {
    r#"
    SET max_parallel_workers_per_gather = 0;

    CREATE TABLE heap_filter_a (id int PRIMARY KEY, val text, note text);
    CREATE TABLE heap_filter_b (id int PRIMARY KEY, a_id int, val text);
    INSERT INTO heap_filter_a SELECT i, 'val ' || i, 'n' FROM generate_series(1, 5) i;
    -- In insertion order, b.id 14 is at (0,1), 13 at (0,2), 12 at (0,3) and 11 at (0,4).
    INSERT INTO heap_filter_b VALUES (14, 99, 'val 14'), (13, 3, 'val 13'), (12, 2, 'val 12'), (11, 1, 'val 11');

    CREATE INDEX heap_filter_a_idx ON heap_filter_a USING paradedb (id, val);
    CREATE INDEX heap_filter_b_idx ON heap_filter_b USING paradedb (id, a_id, val);
    ANALYZE heap_filter_a;
    ANALYZE heap_filter_b;
    "#
    .execute(conn);
}

/// Rows as raw column values. sqlx cannot decode `tid`, and the comparison
/// only needs equal bytes.
fn fetch_raw(query: &str, conn: &mut PgConnection) -> Vec<Vec<Option<Vec<u8>>>> {
    query
        .fetch_dynamic(conn)
        .iter()
        .map(|row| {
            (0..row.len())
                .map(|i| {
                    let value = row.try_get_raw(i).expect("column should exist");
                    // `as_bytes` fails only for NULL.
                    value.as_bytes().ok().map(<[u8]>::to_vec)
                })
                .collect()
        })
        .collect()
}

#[derive(Clone, Copy)]
enum HeapFilterCase {
    JoinCtidGreater,
    JoinCtidLess,
    JoinTableoid,
    BaseCtidGreater,
}

#[rstest]
#[case::join_ctid_greater(HeapFilterCase::JoinCtidGreater)]
#[case::join_ctid_less(HeapFilterCase::JoinCtidLess)]
#[case::join_tableoid(HeapFilterCase::JoinTableoid)]
#[case::base_ctid_greater(HeapFilterCase::BaseCtidGreater)]
fn heap_filter_system_columns_match_postgres(#[case] case: HeapFilterCase, mut conn: PgConnection) {
    setup(&mut conn);

    let (query, scan, scan_guc, expected_rows) = match case {
        HeapFilterCase::JoinCtidGreater => (
            // The query from the issue: b.id 13 is at (0,2), which the filter excludes.
            r#"
            SELECT a.id, b.id AS b_id, b.ctid AS b_ctid
            FROM heap_filter_a a JOIN heap_filter_b b ON a.id = b.a_id
            WHERE a.val ||| 'val' AND b.ctid > '(0,2)'::tid
            ORDER BY a.id LIMIT 10
            "#,
            JOIN_SCAN,
            "paradedb.enable_join_custom_scan",
            2,
        ),
        HeapFilterCase::JoinCtidLess => (
            // b.id 13 at (0,2) is the only matched row before (0,3).
            r#"
            SELECT a.id, b.id AS b_id, b.ctid AS b_ctid
            FROM heap_filter_a a JOIN heap_filter_b b ON a.id = b.a_id
            WHERE a.val ||| 'val' AND b.ctid < '(0,3)'::tid
            ORDER BY a.id LIMIT 10
            "#,
            JOIN_SCAN,
            "paradedb.enable_join_custom_scan",
            1,
        ),
        HeapFilterCase::JoinTableoid => (
            r#"
            SELECT a.id, b.id AS b_id
            FROM heap_filter_a a JOIN heap_filter_b b ON a.id = b.a_id
            WHERE a.val ||| 'val' AND b.tableoid = 'heap_filter_b'::regclass
            ORDER BY a.id LIMIT 10
            "#,
            JOIN_SCAN,
            "paradedb.enable_join_custom_scan",
            3,
        ),
        HeapFilterCase::BaseCtidGreater => (
            r#"
            SELECT id, ctid
            FROM heap_filter_b
            WHERE val ||| 'val' AND ctid > '(0,2)'::tid
            ORDER BY id
            "#,
            BASE_SCAN,
            "paradedb.enable_custom_scan",
            2,
        ),
    };

    format!("SET {scan_guc} = on; DISCARD PLANS;").execute(&mut conn);
    let plan: Vec<String> = format!("EXPLAIN (COSTS OFF) {query}").fetch_scalar(&mut conn);
    let plan = plan.join("\n");
    assert!(plan.contains(scan), "{plan}");
    let paradedb_rows = fetch_raw(query, &mut conn);

    format!("SET {scan_guc} = off; DISCARD PLANS;").execute(&mut conn);
    let plan: Vec<String> = format!("EXPLAIN (COSTS OFF) {query}").fetch_scalar(&mut conn);
    let plan = plan.join("\n");
    assert!(!plan.contains(scan), "{plan}");
    let postgres_rows = fetch_raw(query, &mut conn);

    assert_eq!(postgres_rows.len(), expected_rows, "{query}");
    assert_eq!(paradedb_rows, postgres_rows, "{query}");
}

fn assert_heap_filter_plan(query: &str, scan: &str, conn: &mut PgConnection) {
    let plan = format!("EXPLAIN (COSTS OFF) {query}")
        .fetch_scalar::<String>(conn)
        .join("\n");
    assert!(plan.contains(scan), "{plan}");
    assert!(plan.contains("\"heap_filter\""), "{plan}");
}

#[rstest]
fn boolean_tests_on_default_text_index(mut conn: PgConnection) {
    // Reproduce #7733 without an extra search condition or tokenizer options.
    r#"
    CREATE TEMP TABLE items (id bigint PRIMARY KEY, body text NOT NULL);
    INSERT INTO items VALUES (1, 'shoes'), (2, 'laces');
    CREATE INDEX ON items USING paradedb (id, body);
    "#
    .execute(&mut conn);

    let ids = "SELECT id FROM items WHERE NOT (body &&& 'shoes') ORDER BY id"
        .fetch_scalar::<i64>(&mut conn);
    assert_eq!(ids, [2]);
    for test in ["IS FALSE", "IS NOT TRUE"] {
        let query = format!("SELECT id FROM items WHERE (body &&& 'shoes') {test} ORDER BY id");
        assert_heap_filter_plan(&query, BASE_SCAN, &mut conn);
        assert_eq!(query.fetch_scalar::<i64>(&mut conn), ids, "{test}");
    }
}

#[rstest]
#[case::is_true("(body &&& 'shoes') IS TRUE", &[1])]
#[case::is_false("(body &&& 'shoes') IS FALSE", &[2])]
#[case::is_unknown("(body &&& 'shoes') IS UNKNOWN", &[3])]
#[case::is_not_true("(body &&& 'shoes') IS NOT TRUE", &[2, 3])]
#[case::not("NOT (body &&& 'shoes')", &[2])]
#[case::not_is_false("NOT ((body &&& 'shoes') IS FALSE)", &[1, 3])]
#[case::or_unknown("((body &&& 'shoes') OR id = 2) IS UNKNOWN", &[3])]
#[case::and_not_false("((body &&& 'shoes') AND id <> 1) IS NOT FALSE", &[3])]
#[case::distinct("(body &&& 'shoes') IS DISTINCT FROM TRUE", &[2, 3])]
fn nullable_search_test(#[case] predicate: &str, #[case] ids: &[i32], mut conn: PgConnection) {
    // The columnar field lets the search distinguish a missing value from a non-match.
    r#"
    CREATE TABLE items (id int PRIMARY KEY, body text);
    INSERT INTO items VALUES (1, 'shoes'), (2, 'laces'), (3, NULL);
    CREATE INDEX ON items USING paradedb (id, (body::pdb.unicode_words('columnar=true')));
    "#
    .execute(&mut conn);

    let query = format!("SELECT id FROM items WHERE {predicate} ORDER BY id");
    let actual = query.as_str().fetch_scalar::<i32>(&mut conn);

    // For these single-word inputs, equality supplies the same three truth
    // values without calling the search operator in the reference query.
    "SET paradedb.enable_custom_scan = off; DISCARD PLANS;".execute(&mut conn);
    let expected = query.replace("&&&", "=").fetch_scalar::<i32>(&mut conn);
    let without_custom_scan = query.fetch_scalar::<i32>(&mut conn);
    assert_eq!(expected, ids, "{predicate}");
    assert_eq!(actual, expected, "{predicate}");
    assert_eq!(without_custom_scan, expected, "{predicate}");
}

#[rstest]
fn aggregate_heap_filter_with_correlated_argument(mut conn: PgConnection) {
    setup(&mut conn);
    "SET jit = off".execute(&mut conn);

    // PG16 evaluates b.id separately. The filter needs a heap slot even though
    // COALESCE short-circuits before reading xmin for these rows.
    // PG19 would simplify "xmin IS NULL" away.
    let query = r#"
        SELECT count(*) FROM heap_filter_b b
        WHERE b.val ||| 'val'
          AND COALESCE((SELECT b.id > 12), b.xmin = '0'::xid) IS TRUE
    "#;
    assert_heap_filter_plan(query, "Custom Scan (ParadeDB Aggregate Scan)", &mut conn);
    assert_eq!(query.fetch_scalar::<i64>(&mut conn), [2]);
}
