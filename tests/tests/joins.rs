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
use serde_json::Value;
use sqlx::PgConnection;
use tests::fixtures::*;

#[rstest]
fn semijoin_worker_deduplication(mut conn: PgConnection) {
    if pg_major_version(&mut conn) < 19 {
        return;
    }

    r#"
    CREATE TABLE semi_worker_p (id int PRIMARY KEY, company_id int NOT NULL, description text);
    CREATE TABLE semi_worker_c (id int PRIMARY KEY, name text);
    CREATE TABLE semi_worker_d (id int PRIMARY KEY, company_id int NOT NULL, name text);
    INSERT INTO semi_worker_p
        SELECT i, i % 500, CASE WHEN i % 3 = 0 THEN 'widget' ELSE 'gadget' END
        FROM generate_series(1, 20000) i;
    INSERT INTO semi_worker_c SELECT i, 'company ' || i FROM generate_series(0, 499) i;
    INSERT INTO semi_worker_d
        SELECT i, i % 40, CASE WHEN i % 2 = 0 THEN 'Engineering' ELSE 'Sales' END
        FROM generate_series(1, 20000) i;
    CREATE INDEX semi_worker_p_company ON semi_worker_p (company_id);
    CREATE INDEX semi_worker_p_idx ON semi_worker_p USING paradedb (id, company_id, description);
    CREATE INDEX semi_worker_c_idx ON semi_worker_c USING paradedb (id, name);
    CREATE INDEX semi_worker_d_idx ON semi_worker_d USING paradedb (id, company_id, name);
    ANALYZE semi_worker_p;
    ANALYZE semi_worker_c;
    ANALYZE semi_worker_d;
    SET max_parallel_workers_per_gather = 4;
    SET min_parallel_table_scan_size = 0;
    SET min_parallel_index_scan_size = 0;
    SET parallel_setup_cost = 0;
    SET parallel_tuple_cost = 0;
    SET enable_sort = off;
    SET enable_incremental_sort = off;
    SET enable_hashjoin = off;
    SET enable_mergejoin = off;
    SET enable_memoize = off;
    SET enable_material = off;
    SET paradedb.enable_join_custom_scan = off;
    "#
    .execute(&mut conn);

    let query = r#"
        SELECT p.id
        FROM semi_worker_p p
        WHERE p.company_id IN (
            SELECT c.id FROM semi_worker_c c
            JOIN semi_worker_d d ON d.company_id = c.id
            WHERE d.name ||| 'Engineering'
        ) AND p.description ||| 'widget'
        LIMIT 20000
    "#;
    let (plan,): (Value,) =
        format!("EXPLAIN (FORMAT JSON, COSTS OFF) {query}").fetch_one(&mut conn);
    let native_plan = plan.to_string();
    // Both sides of Gather must deduplicate, or this misses the worker relation.
    assert!(
        native_plan.matches("\"Strategy\":\"Hashed\"").count() >= 2,
        "{plan}"
    );
    assert!(native_plan.contains("\"Node Type\":\"Gather\""), "{plan}");

    let mut expected: Vec<(i32,)> = query.fetch(&mut conn);
    expected.sort_unstable();
    let reference: Vec<_> = (1..=20000)
        .filter(|id| id % 3 == 0 && id % 500 < 40 && (id % 500) % 2 == 0)
        .map(|id| (id,))
        .collect();
    assert_eq!(expected, reference);

    "SET paradedb.enable_join_custom_scan = on".execute(&mut conn);
    let plan: Vec<(String,)> = format!("EXPLAIN (COSTS OFF) {query}").fetch(&mut conn);
    assert!(
        plan.iter()
            .any(|(line,)| line.contains("ParadeDB Join Scan")),
        "{plan:?}"
    );
    let mut actual: Vec<(i32,)> = query.fetch(&mut conn);
    actual.sort_unstable();
    assert_eq!(actual, expected);
}

#[rstest]
fn joins_return_correct_results(mut conn: PgConnection) -> Result<(), sqlx::Error> {
    r#"
    DROP TABLE IF EXISTS a;
    DROP TABLE IF EXISTS b;
    CREATE TABLE a (
        id bigint,
        value text
    );
    CREATE TABLE b (
        id bigint,
        value text
    );
    
    INSERT INTO public.a VALUES (1, 'beer wine');
    INSERT INTO public.a VALUES (2, 'beer wine');
    INSERT INTO public.a VALUES (3, 'cheese');
    INSERT INTO public.a VALUES (4, 'food stuff');
    INSERT INTO public.a VALUES (5, 'only_in_a');

    INSERT INTO public.b VALUES (1, 'beer');
    INSERT INTO public.b VALUES (2, 'wine');
    INSERT INTO public.b VALUES (3, 'cheese');
    INSERT INTO public.b VALUES (4, 'wine beer cheese');
                            -- mind the gap
    INSERT INTO public.b VALUES (6, 'only_in_b');

-- loading all this extra data makes the test take too long on CI
--    INSERT INTO a (id, value) SELECT x, md5(random()::text) FROM generate_series(7, 10000) x;
--    INSERT INTO b (id, value) SELECT x, md5(random()::text) FROM generate_series(7, 10000) x;
        
    CREATE INDEX idxa ON public.a USING paradedb (id, value);
    CREATE INDEX idxb ON public.b USING paradedb (id, value);
    "#
    .execute(&mut conn);

    type RowType = (Option<i64>, Option<i64>, Option<String>, Option<String>);
    // the pg_search queries also ORDER BY pdb.score() to ensure we get a paradedb CustomScan
    let queries = [
        [
            "select a.id, b.id, a.value a, b.value b from a left join b on a.id = b.id where a.value ||| 'beer'   or b.value ||| 'wine'   or a.value ||| 'only_in_a' or b.value ||| 'only_in_b' order by a.id, b.id, pdb.score(a.id), pdb.score(b.id);",
            "select a.id, b.id, a.value a, b.value b from a left join b on a.id = b.id where a.value ilike '%beer%' or b.value ilike '%wine%' or a.value   = 'only_in_a' or b.value ||| 'only_in_b' order by a.id, b.id;",
        ],
        [
            "select a.id, b.id, a.value a, b.value b from a right join b on a.id = b.id where a.value ||| 'beer'   or b.value ||| 'wine'   or a.value ||| 'only_in_a' or b.value ||| 'only_in_b' order by a.id, b.id, pdb.score(a.id), pdb.score(b.id);",
            "select a.id, b.id, a.value a, b.value b from a right join b on a.id = b.id where a.value ilike '%beer%' or b.value ilike '%wine%' or a.value   = 'only_in_a' or b.value ||| 'only_in_b' order by a.id, b.id;",
        ],
        [
            "select a.id, b.id, a.value a, b.value b from a inner join b on a.id = b.id where a.value ||| 'beer'   or b.value ||| 'wine'   or a.value ||| 'only_in_a' or b.value ||| 'only_in_b' order by a.id, b.id, pdb.score(a.id), pdb.score(b.id);",
            "select a.id, b.id, a.value a, b.value b from a inner join b on a.id = b.id where a.value ilike '%beer%' or b.value ilike '%wine%' or a.value   = 'only_in_a' or b.value ||| 'only_in_b' order by a.id, b.id;",
        ],
        [
            "select a.id, b.id, a.value a, b.value b from a full join b on a.id = b.id where a.value ||| 'beer'   or b.value ||| 'wine'   or a.value ||| 'only_in_a' or b.value ||| 'only_in_b' order by a.id, b.id, pdb.score(a.id), pdb.score(b.id);",
            "select a.id, b.id, a.value a, b.value b from a full join b on a.id = b.id where a.value ilike '%beer%' or b.value ilike '%wine%' or a.value   = 'only_in_a' or b.value ||| 'only_in_b' order by a.id, b.id;",
        ],
    ];

    for [pg_search, postgres] in queries {
        eprintln!("pg_search: {pg_search:?}");
        eprintln!("postgres: {postgres:?}");

        let (pg_search_plan,) =
            format!("EXPLAIN (ANALYZE, FORMAT JSON) {pg_search}").fetch_one::<(Value,)>(&mut conn);
        eprintln!("pg_search_plan: {pg_search_plan:#?}");
        assert!(format!("{pg_search_plan:?}").contains("ParadeDB Base Scan"));

        let pg_search = pg_search.fetch_result::<RowType>(&mut conn)?;
        let postgres = postgres.fetch_result::<RowType>(&mut conn)?;

        assert_eq!(pg_search, postgres);
    }

    Ok(())
}

#[rstest]
fn snippet_from_join(mut conn: PgConnection) -> Result<(), sqlx::Error> {
    r#"
    CREATE TABLE a (
        id bigint,
        value text
    );
    CREATE TABLE b (
        id bigint,
        value text
    );

    INSERT INTO a (id, value) VALUES (1, 'beer'), (2, 'wine'), (3, 'cheese');
    INSERT INTO b (id, value) VALUES (1, 'beer'), (2, 'wine'), (3, 'cheese');

    CREATE INDEX idxa ON a USING paradedb (id, value);
    CREATE INDEX idxb ON b USING paradedb (id, value);
    "#
    .execute(&mut conn);

    let (snippet, ) = r#"select pdb.snippet(a.value) from a left join b on a.id = b.id where a.value ||| 'beer';"#
        .fetch_one::<(String,)>(&mut conn);
    assert_eq!(snippet, String::from("<b>beer</b>"));

    let (snippet, ) = r#"select pdb.snippet(b.value) from a left join b on a.id = b.id where a.value ||| 'beer' and b.value ||| 'beer';"#
        .fetch_one::<(String,)>(&mut conn);
    assert_eq!(snippet, String::from("<b>beer</b>"));

    // NB:  the result of this is wrong for now...
    let results = r#"select a.id, b.id, pdb.snippet(a.value), pdb.snippet(b.value) from a left join b on a.id = b.id where a.value ||| 'beer' or b.value ||| 'wine' order by a.id, b.id;"#
        .fetch_result::<(i64, i64, Option<String>, Option<String>)>(&mut conn)?;

    // ... this is what we'd actually expect from the above query
    let expected = vec![
        (1, 1, Some(String::from("<b>beer</b>")), None),
        (2, 2, None, Some(String::from("<b>wine</b>"))),
    ];

    assert_eq!(results, expected);

    Ok(())
}

#[rstest]
fn joinscan_self_join_matches_fallback(mut conn: PgConnection) -> Result<(), sqlx::Error> {
    r#"
    SET paradedb.enable_custom_scan = on;
    SET paradedb.enable_join_custom_scan = on;
    SET max_parallel_workers_per_gather = 0;
    SET enable_indexscan = off;

    DROP TABLE IF EXISTS dup_items;
    CREATE TABLE dup_items (
        id integer PRIMARY KEY,
        grp integer,
        body text,
        side text,
        ord text
    );

    INSERT INTO dup_items (id, grp, body, side, ord) VALUES
        (100, 1, 'left token', 'a', 'z100'),
        (200, 1, 'left token', 'a', 'z200'),
        (300, 1, 'left token', 'a', 'z300'),
        (1,   1, 'right token', 'b', 'a001'),
        (2,   1, 'right token', 'b', 'a002'),
        (3,   1, 'right token', 'b', 'a003'),
        (400, 2, 'left token', 'a', 'z400'),
        (500, 2, 'left token', 'a', 'z500'),
        (4,   2, 'right token', 'b', 'a004'),
        (5,   2, 'right token', 'b', 'a005');

    CREATE INDEX dup_items_idx ON dup_items USING paradedb (id, grp, body, (ord::pdb.unicode_words('columnar=true')), (side::pdb.unicode_words('columnar=true')));

    ANALYZE dup_items;
    "#
    .execute(&mut conn);

    let query = r#"
        SELECT a.ord AS a_ord, b.ord AS b_ord, a.id AS a_id, b.id AS b_id
        FROM dup_items a
        JOIN dup_items b ON a.grp = b.grp
        WHERE a.body ||| 'left'
          AND b.body ||| 'right'
        ORDER BY b.ord ASC, a.id ASC
        LIMIT 3
    "#;

    let explain_lines: Vec<String> =
        format!("EXPLAIN (COSTS OFF, VERBOSE) {query}").fetch_scalar(&mut conn);
    let explain = explain_lines.join("\n");

    assert!(
        explain.contains("Custom Scan (ParadeDB Join Scan)"),
        "{explain}"
    );
    assert!(explain.contains("VisibilityFilterExec"), "{explain}");
    assert!(explain.contains("TantivyDecodeExec"), "{explain}");
    assert!(explain.contains("SegmentedTopKExec"), "{explain}");

    type Row = (String, String, i32, i32);

    "SET paradedb.enable_join_custom_scan = on;".execute(&mut conn);
    let joinscan_rows = query.fetch_result::<Row>(&mut conn)?;

    "SET paradedb.enable_join_custom_scan = off".execute_and_discard_plans(&mut conn);
    let fallback_rows = query.fetch_result::<Row>(&mut conn)?;

    assert_eq!(joinscan_rows, fallback_rows);
    assert_eq!(
        joinscan_rows,
        vec![
            ("z100".into(), "a001".into(), 100, 1),
            ("z200".into(), "a001".into(), 200, 1),
            ("z300".into(), "a001".into(), 300, 1),
        ]
    );

    Ok(())
}

#[rstest]
fn joinscan_self_join_duplicate_name_sort_matches_fallback(
    mut conn: PgConnection,
) -> Result<(), sqlx::Error> {
    r#"
    SET paradedb.enable_custom_scan = on;
    SET paradedb.enable_join_custom_scan = on;
    SET max_parallel_workers_per_gather = 0;
    SET enable_indexscan = off;

    DROP TABLE IF EXISTS dup_items;
    CREATE TABLE dup_items (
        id integer PRIMARY KEY,
        grp integer,
        body text,
        side text,
        ord text
    );

    INSERT INTO dup_items (id, grp, body, side, ord) VALUES
        (100, 1, 'left token', 'a', 'z100'),
        (200, 1, 'left token', 'a', 'z200'),
        (300, 1, 'left token', 'a', 'z300'),
        (1,   1, 'right token', 'b', 'a001'),
        (2,   1, 'right token', 'b', 'a002'),
        (3,   1, 'right token', 'b', 'a003'),
        (400, 2, 'left token', 'a', 'z400'),
        (500, 2, 'left token', 'a', 'z500'),
        (4,   2, 'right token', 'b', 'a004'),
        (5,   2, 'right token', 'b', 'a005');

    CREATE INDEX dup_items_idx ON dup_items USING paradedb (id, grp, body, (ord::pdb.unicode_words('columnar=true')), (side::pdb.unicode_words('columnar=true')));

    ANALYZE dup_items;
    "#
    .execute(&mut conn);

    let query = r#"
        SELECT a.ord AS a_ord, b.ord AS b_ord, a.id AS a_id, b.id AS b_id
        FROM dup_items a
        JOIN dup_items b ON a.grp = b.grp
        WHERE a.body ||| 'left'
          AND b.body ||| 'right'
        ORDER BY a.ord ASC, b.ord ASC
        LIMIT 3
    "#;

    let explain_lines: Vec<String> =
        format!("EXPLAIN (COSTS OFF, VERBOSE) {query}").fetch_scalar(&mut conn);
    let explain = explain_lines.join("\n");

    assert!(
        explain.contains("Custom Scan (ParadeDB Join Scan)"),
        "{explain}"
    );
    assert!(explain.contains("VisibilityFilterExec"), "{explain}");
    // Cross-scan self-join sorts decline SegmentedTopKExec (to avoid O(segments^2) buckets)
    // and fall back to eager decoding on the fanned-out scans plus SortExec.
    assert!(explain.contains("SortExec: TopK(fetch=3)"), "{explain}");
    assert!(!explain.contains("SegmentedTopKExec"), "{explain}");
    // Regression guard: both sort keys must appear at distinct physical indices.
    // A single-key collapse would silently return wrong ordering.
    assert!(
        explain.contains("ord@3") && explain.contains("ord@1"),
        "Expected both sort keys at distinct physical indices in plan:\n{explain}"
    );
    // Regression guard: non-sort, non-join columns are deferred to PostgreSQL heap fetch
    // via CTID and must appear as NULL in DataFusion's top ProjectionExec.
    assert!(
        explain.contains("NULL as col_3") && explain.contains("NULL as col_4"),
        "Expected non-sort/non-join columns to be deferred as NULL:\n{explain}"
    );

    type Row = (String, String, i32, i32);

    "SET paradedb.enable_join_custom_scan = on;".execute(&mut conn);
    let joinscan_rows = query.fetch_result::<Row>(&mut conn)?;

    "SET paradedb.enable_join_custom_scan = off".execute_and_discard_plans(&mut conn);
    let fallback_rows = query.fetch_result::<Row>(&mut conn)?;

    assert_eq!(joinscan_rows, fallback_rows);
    assert_eq!(
        fallback_rows,
        vec![
            ("z100".into(), "a001".into(), 100, 1),
            ("z100".into(), "a002".into(), 100, 2),
            ("z100".into(), "a003".into(), 100, 3),
        ]
    );

    Ok(())
}

#[rstest]
fn joinscan_self_join_multi_segment_sort_matches_fallback(
    mut conn: PgConnection,
) -> Result<(), sqlx::Error> {
    // Multi-segment self-join with distinct per-segment term dictionaries.
    // Previously, SegmentedTopKExec keyed buckets by indexrelid rather than scan
    // identity, causing wrong ordering serially (cross-scan sort) and an
    // out-of-bounds panic under parallel/MPP execution.
    r#"
    DROP TABLE IF EXISTS sj;
    CREATE TABLE sj (id int PRIMARY KEY, ref_id int, author text);
    CREATE INDEX sj_idx ON sj USING paradedb (id, ref_id, (author::pdb.literal));
    SET paradedb.global_mutable_segment_rows = 0;
    INSERT INTO sj
        SELECT i, (i * 7919) % 400 + 1, 'a' || lpad((i % 53)::text, 2, '0')
        FROM generate_series(1, 200) i;
    INSERT INTO sj
        SELECT i, (i * 7919) % 400 + 1, 'a' || lpad((i % 31 + 40)::text, 2, '0')
        FROM generate_series(201, 400) i;
    ANALYZE sj;
    "#
    .execute(&mut conn);

    // Case 1 (serial): cross-scan sort across both aliases of the self-join.
    let serial_query = r#"
        SELECT a.id, a.author, b.author
        FROM sj a JOIN sj b ON a.ref_id = b.id
        WHERE a.id @@@ pdb.all()
        ORDER BY a.author, b.author DESC, a.id
        LIMIT 5
    "#;
    r#"
    SET paradedb.enable_custom_scan = on;
    SET paradedb.enable_join_custom_scan = on;
    SET max_parallel_workers_per_gather = 0
    "#
    .execute_and_discard_plans(&mut conn);
    let serial_explain = format!("EXPLAIN (COSTS OFF, VERBOSE) {serial_query}")
        .fetch_scalar::<String>(&mut conn)
        .join("\n");
    assert!(
        serial_explain.contains("Custom Scan (ParadeDB Join Scan)"),
        "{serial_explain}"
    );
    // Only one side (`a`) remains deferred into SegmentedTopKExec; the fanned-out
    // self-join side (`b`) is decoded eagerly so SegmentedTopKExec never mixes
    // ordinals from two scans of the same index.
    assert!(
        serial_explain.contains("SegmentedTopKExec")
            && serial_explain.contains("table=a, segments=2, fetch=[author]")
            && serial_explain.contains("table=b, segments=2, eager=[author]"),
        "{serial_explain}"
    );
    let serial_joinscan = serial_query.fetch_result::<(i32, String, String)>(&mut conn)?;
    "SET paradedb.enable_join_custom_scan = off".execute_and_discard_plans(&mut conn);
    let serial_fallback = serial_query.fetch_result::<(i32, String, String)>(&mut conn)?;
    assert_eq!(serial_joinscan, serial_fallback);
    assert_eq!(serial_joinscan.len(), 5);

    // Case 2 (parallel / MPP): single-side deferred sort on the multi-segment self-join.
    let parallel_query = r#"
        SELECT a.id, a.author
        FROM sj a JOIN sj b ON a.ref_id = b.id
        WHERE a.id @@@ pdb.all()
        ORDER BY a.author DESC, a.id
        LIMIT 5
    "#;
    r#"
    SET paradedb.enable_join_custom_scan = on;
    SET max_parallel_workers_per_gather = 2;
    SET paradedb.mpp_min_rows = 0
    "#
    .execute_and_discard_plans(&mut conn);
    let parallel_explain = format!("EXPLAIN (COSTS OFF, VERBOSE) {parallel_query}")
        .fetch_scalar::<String>(&mut conn)
        .join("\n");
    assert!(
        parallel_explain.contains("Custom Scan (ParadeDB Join Scan)"),
        "{parallel_explain}"
    );
    assert!(
        parallel_explain.contains("DistributedExec")
            && parallel_explain.contains("SegmentedTopKExec"),
        "{parallel_explain}"
    );
    let parallel_joinscan = parallel_query.fetch_result::<(i32, String)>(&mut conn)?;
    "SET paradedb.enable_join_custom_scan = off".execute_and_discard_plans(&mut conn);
    let parallel_fallback = parallel_query.fetch_result::<(i32, String)>(&mut conn)?;
    assert_eq!(parallel_joinscan, parallel_fallback);
    assert_eq!(parallel_joinscan.len(), 5);

    Ok(())
}

#[rstest]
fn joinscan_cross_table_duplicate_output_name_matches_fallback(
    mut conn: PgConnection,
) -> Result<(), sqlx::Error> {
    r#"
    SET max_parallel_workers_per_gather = 0;
    SET enable_indexscan = off;

    DROP TABLE IF EXISTS misbind_products CASCADE;
    DROP TABLE IF EXISTS misbind_suppliers CASCADE;

    CREATE TABLE misbind_products (
        id INTEGER PRIMARY KEY,
        name TEXT,
        description TEXT,
        supplier_id INTEGER
    );

    CREATE TABLE misbind_suppliers (
        id INTEGER PRIMARY KEY,
        name TEXT,
        info TEXT
    );

    INSERT INTO misbind_products (id, name, description, supplier_id) VALUES
        (1,  'a_item', 'wireless product one',      1),
        (2,  'b_item', 'wireless product two',      2),
        (3,  'c_item', 'wireless product three',    3),
        (4,  'd_item', 'wireless product four',     4),
        (5,  'e_item', 'wireless product five',     5),
        (6,  'f_item', 'wireless product six',      6),
        (7,  'g_item', 'wireless product seven',    7),
        (8,  'h_item', 'wireless product eight',    8),
        (9,  'i_item', 'wireless product nine',     9),
        (10, 'j_item', 'wireless product ten',      10),
        (11, 'k_item', 'wireless product eleven',   11),
        (12, 'l_item', 'wireless product twelve',   12),
        (13, 'm_item', 'wireless product thirteen', 13),
        (14, 'n_item', 'wireless product fourteen', 14),
        (15, 'o_item', 'wireless product fifteen',  15);

    INSERT INTO misbind_suppliers (id, name, info) VALUES
        (1,  'zzz_sup', 'electronics supplier one'),
        (2,  'yyy_sup', 'electronics supplier two'),
        (3,  'xxx_sup', 'electronics supplier three'),
        (4,  'www_sup', 'electronics supplier four'),
        (5,  'vvv_sup', 'electronics supplier five'),
        (6,  'uuu_sup', 'electronics supplier six'),
        (7,  'ttt_sup', 'electronics supplier seven'),
        (8,  'sss_sup', 'electronics supplier eight'),
        (9,  'rrr_sup', 'electronics supplier nine'),
        (10, 'qqq_sup', 'electronics supplier ten'),
        (11, 'ppp_sup', 'electronics supplier eleven'),
        (12, 'ooo_sup', 'electronics supplier twelve'),
        (13, 'nnn_sup', 'electronics supplier thirteen'),
        (14, 'mmm_sup', 'electronics supplier fourteen'),
        (15, 'lll_sup', 'electronics supplier fifteen');

    CREATE INDEX misbind_products_bm25 ON misbind_products
    USING paradedb (id, (name::pdb.unicode_words('columnar=true')), (description::pdb.unicode_words('columnar=true')), supplier_id);

    CREATE INDEX misbind_suppliers_bm25 ON misbind_suppliers
    USING paradedb (id, (name::pdb.unicode_words('columnar=true')), info);

    ANALYZE misbind_products;
    ANALYZE misbind_suppliers;
    "#
    .execute(&mut conn);

    // Both tables have a column called `name`. Ordering by p.name (a fast field)
    // while s.name is also a fast field exposes the duplicate-name misbinding bug
    // where JoinScan was sorting on the wrong physical column index.
    let query = r#"
        SELECT p.name AS p_name, s.name AS s_name
        FROM misbind_products p
        JOIN misbind_suppliers s ON p.supplier_id = s.id
        WHERE p.description ||| 'wireless' AND s.info ||| 'electronics'
        ORDER BY p.name ASC
        LIMIT 10
    "#;

    type Row = (String, String);

    "SET paradedb.enable_custom_scan = on; SET paradedb.enable_join_custom_scan = on"
        .execute_and_discard_plans(&mut conn);
    let joinscan_rows = query.fetch_result::<Row>(&mut conn)?;

    "SET paradedb.enable_custom_scan = off; SET paradedb.enable_join_custom_scan = off"
        .execute_and_discard_plans(&mut conn);
    let fallback_rows = query.fetch_result::<Row>(&mut conn)?;

    assert_eq!(
        joinscan_rows, fallback_rows,
        "JoinScan returned different rows than Postgres fallback -- likely a column misbinding bug"
    );

    r#"
    SET paradedb.enable_custom_scan = on;
    SET paradedb.enable_join_custom_scan = on;
    DROP TABLE IF EXISTS misbind_products CASCADE;
    DROP TABLE IF EXISTS misbind_suppliers CASCADE;
    RESET max_parallel_workers_per_gather;
    RESET enable_indexscan;
    "#
    .execute(&mut conn);

    Ok(())
}

#[rstest]
fn joinscan_nullable_numeric_composite_sort_matches_fallback(
    mut conn: PgConnection,
) -> Result<(), sqlx::Error> {
    // Regression test for https://github.com/paradedb/paradedb/issues/5560:
    // ORDER BY a nullable NUMERIC composite field crashed SegmentedTopKExec with
    // "RowConverter column schema mismatch, expected BinaryView got Utf8View".
    // NULL sort keys were materialized as Utf8View nulls while the NUMERIC
    // column (a Bytes fast field) was declared BinaryView to the RowConverter.
    r#"
    SET paradedb.enable_custom_scan = on;
    SET paradedb.enable_join_custom_scan = on;
    SET max_parallel_workers_per_gather = 0;
    SET enable_hashjoin = off;
    SET enable_mergejoin = off;
    SET enable_nestloop = off;

    DROP TABLE IF EXISTS nn_parent;
    DROP TABLE IF EXISTS nn_child;
    DROP TYPE IF EXISTS nn_ps;
    CREATE TABLE nn_parent (id int PRIMARY KEY, kind text, score_num numeric);
    CREATE TABLE nn_child  (id bigint PRIMARY KEY, parent_id bigint);

    -- deterministic scores (not random()) so Join Scan and fallback results compare equal
    INSERT INTO nn_parent
    SELECT g,
           CASE WHEN g % 3 = 0 THEN 'novel' ELSE 'manga' END,
           CASE WHEN g % 4 = 0 THEN NULL ELSE ((g * 37) % 1000)::numeric / 1000 END
    FROM generate_series(1, 2000) g;
    INSERT INTO nn_child SELECT g, ((g * 7) % 2000) + 1 FROM generate_series(1, 400) g;

    CREATE TYPE nn_ps AS (kind pdb.literal_normalized, score_num numeric);
    CREATE INDEX nn_parent_bm25 ON nn_parent USING paradedb (id, (ROW(kind, score_num)::nn_ps));
    CREATE INDEX nn_child_bm25 ON nn_child USING paradedb (id, parent_id);
    ANALYZE nn_parent;
    ANALYZE nn_child;
    "#
    .execute(&mut conn);

    // NULLS LAST exercises the crash; NULLS FIRST forces NULL rows into the
    // final top-k so their sort placement is verified too. The p.id tiebreaker
    // is evaluated directly; a deferred second key remains uncovered until #5567.
    for nulls in ["LAST", "FIRST"] {
        let query = format!(
            r#"
            SELECT p.id
            FROM nn_parent p JOIN nn_child c ON c.parent_id = p.id
            WHERE p.kind @@@ pdb.term('manga') AND c.id @@@ pdb.all()
            ORDER BY p.score_num DESC NULLS {nulls}, p.id
            LIMIT 5
            "#
        );

        let explain_lines: Vec<String> =
            format!("EXPLAIN (COSTS OFF, VERBOSE) {query}").fetch_scalar(&mut conn);
        let explain = explain_lines.join("\n");
        assert!(
            explain.contains("Custom Scan (ParadeDB Join Scan)"),
            "{explain}"
        );
        assert!(explain.contains("SegmentedTopKExec"), "{explain}");

        "SET paradedb.enable_join_custom_scan = on".execute_and_discard_plans(&mut conn);
        let joinscan_rows = query.as_str().fetch_result::<(i32,)>(&mut conn)?;

        "SET paradedb.enable_join_custom_scan = off".execute_and_discard_plans(&mut conn);
        let fallback_rows = query.as_str().fetch_result::<(i32,)>(&mut conn)?;

        "SET paradedb.enable_join_custom_scan = on;".execute(&mut conn);

        assert_eq!(joinscan_rows, fallback_rows, "NULLS {nulls}");
        assert_eq!(joinscan_rows.len(), 5, "NULLS {nulls}");
    }

    Ok(())
}

/// Runs `query` through the join custom scan with `rank_join` on and off, and through PostgreSQL
/// with custom scans off, and asserts all three return the same rows.
fn assert_joinscan_matches_postgres<T>(conn: &mut PgConnection, query: &str) -> Vec<T>
where
    T: for<'r> sqlx::FromRow<'r, sqlx::postgres::PgRow>
        + Send
        + Unpin
        + PartialEq
        + std::fmt::Debug,
{
    "SET paradedb.enable_custom_scan = on; SET paradedb.enable_rank_join = on; DISCARD PLANS;"
        .execute(conn);
    let rank_join = query
        .fetch_result::<T>(conn)
        .unwrap_or_else(|e| panic!("rank_join on: {e}\n{query}"));
    "SET paradedb.enable_rank_join = off; DISCARD PLANS;".execute(conn);
    let hash_join = query
        .fetch_result::<T>(conn)
        .unwrap_or_else(|e| panic!("rank_join off: {e}\n{query}"));
    "SET paradedb.enable_custom_scan = off; DISCARD PLANS;".execute(conn);
    let postgres = query.fetch::<T>(conn);
    "RESET paradedb.enable_custom_scan; RESET paradedb.enable_rank_join; DISCARD PLANS;"
        .execute(conn);

    assert_eq!(rank_join, postgres, "rank_join on\n{query}");
    assert_eq!(hash_join, postgres, "rank_join off\n{query}");
    postgres
}

/// Sets up the shape from https://github.com/paradedb/paradedb/issues/7994: a multi-segment
/// `{prefix}_users` with a deferred `name` column and a vector, joined to `{prefix}_products` on
/// `keys` plus a non-equi `age` condition, and to `{prefix}_orders` on the `products` side of
/// `keys`. Embeddings repeat every `period` rows, so rows tie on distance.
fn setup_deferred_tie_breaker_join(conn: &mut PgConnection, prefix: &str, rows: i32, period: i32) {
    format!(
        r#"
        CREATE TABLE {prefix}_users (
            id BIGINT PRIMARY KEY, tenant INT, name TEXT, age INT, embedding vector(3)
        );
        CREATE TABLE {prefix}_products (id BIGINT PRIMARY KEY, tenant INT, age INT);
        CREATE TABLE {prefix}_orders   (id BIGINT PRIMARY KEY, tenant INT);

        INSERT INTO {prefix}_users
        SELECT i, i % 3, 'bob', i, format('[1,1,%s]', i % {period} + 1)::vector
        FROM generate_series(1, {rows}) i;
        INSERT INTO {prefix}_products SELECT i, i % 3, i + 1 FROM generate_series(1, {rows}) i;
        INSERT INTO {prefix}_orders   SELECT i, i % 3 FROM generate_series(1, {rows}) i;

        CREATE INDEX {prefix}_users_idx ON {prefix}_users
        USING paradedb (id, tenant, (name::pdb.literal), age, embedding vector_cosine_ops)
        WITH (target_segment_count = 2);
        CREATE INDEX {prefix}_products_idx ON {prefix}_products USING paradedb (id, tenant, age);
        CREATE INDEX {prefix}_orders_idx   ON {prefix}_orders   USING paradedb (id, tenant);
        "#
    )
    .execute(conn);

    let (segments,) =
        format!("SELECT count(*) FROM pdb.index_segments('{prefix}_users_idx'::regclass)")
            .fetch_one::<(i64,)>(conn);
    assert!(
        segments > 1,
        "the repro needs more than one segment, got {segments}"
    );
}

/// The plan of `query` must have the shape that lost the tie-breaker: deferred fetch and decode
/// between the two joins, under a merge of more than one partition, with the vector Top-K still on
/// the probe-side `users` scan.
fn assert_deferred_tie_breaker_plan(conn: &mut PgConnection, query: &str) {
    let explain = format!("EXPLAIN (COSTS OFF, TIMING OFF) {query}")
        .fetch_scalar::<String>(conn)
        .join("\n");
    for expected in [
        "Custom Scan (ParadeDB Join Scan)",
        "SortPreservingMergeExec",
        "TantivyDecodeExec: decode=[name]",
        "TantivyFetchExec: fetch=[name]",
        "table=u, segments=2, lazy_sort=",
    ] {
        assert!(
            explain.contains(expected),
            "missing {expected:?}:\n{explain}"
        );
    }
}

/// https://github.com/paradedb/paradedb/issues/7994: a three-way join ordered by a vector distance
/// with a `users.id` tie-breaker failed with "SanityCheckPlan: order and distribution requirements
/// stopped holding after physical optimizer rule 'ProjectionPushdown'". After ProjectionPushdown the
/// deferred fetch and decode reported the tie-breaker as `products.id`, which the outer join's
/// projection drops. Caught by `qgen::generated_rank_join`.
///
/// The failure needs all of: `mpp_min_rows = 0`, parallel workers, more than one `users` segment,
/// a LIMIT, a deferred `users` column used above the inner join, the outer join keyed on
/// `products.id`, and the non-equi `age` condition on the inner join.
#[rstest]
fn joinscan_vector_tie_breaker_through_deferred_fetch(mut conn: PgConnection) {
    setup_deferred_tie_breaker_join(&mut conn, "dtb", 10, 10);
    "SET max_parallel_workers_per_gather = 2; SET paradedb.mpp_min_rows = 0;".execute(&mut conn);

    let query = |limit: i32| {
        format!(
            r#"
            SELECT u.id, round((u.embedding <=> '[1,1,1]')::numeric, 5)::float8
            FROM dtb_users u
            JOIN dtb_products p ON u.id = p.id AND u.age < p.age
            JOIN dtb_orders   o ON p.id = o.id
            WHERE u.name IS NOT NULL OR o.id @@@ pdb.all()
            ORDER BY u.embedding <=> '[1,1,1]', u.id
            LIMIT {limit}
            "#
        )
    };

    assert_deferred_tie_breaker_plan(&mut conn, &query(1));
    let top1 = assert_joinscan_matches_postgres::<(i64, f64)>(&mut conn, &query(1));
    assert_eq!(top1.len(), 1);
    let top5 = assert_joinscan_matches_postgres::<(i64, f64)>(&mut conn, &query(5));
    assert_eq!(top5.len(), 5);
}

/// The same shape as `joinscan_vector_tie_breaker_through_deferred_fetch`, with the inner join on
/// two keys and both `users` keys as tie-breakers, so the ordering can need both swapped back from
/// their `products` side, not just one. Distances tie, so the tie-breakers decide the rows.
#[rstest]
fn joinscan_vector_multi_key_tie_breaker_through_deferred_fetch(mut conn: PgConnection) {
    setup_deferred_tie_breaker_join(&mut conn, "dtbm", 20, 5);
    "SET max_parallel_workers_per_gather = 2; SET paradedb.mpp_min_rows = 0;".execute(&mut conn);

    let query = r#"
        SELECT u.id, u.tenant, round((u.embedding <=> '[1,1,1]')::numeric, 5)::float8
        FROM dtbm_users u
        JOIN dtbm_products p ON u.id = p.id AND u.tenant = p.tenant AND u.age < p.age
        JOIN dtbm_orders   o ON p.id = o.id AND p.tenant = o.tenant
        WHERE u.name IS NOT NULL OR o.id @@@ pdb.all()
        ORDER BY u.embedding <=> '[1,1,1]', u.tenant, u.id
        LIMIT 5
    "#;

    assert_deferred_tie_breaker_plan(&mut conn, query);
    let rows = assert_joinscan_matches_postgres::<(i64, i32, f64)>(&mut conn, query);
    assert_eq!(rows.len(), 5);
}
