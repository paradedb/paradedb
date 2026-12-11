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

use pretty_assertions::assert_eq;
use rstest::*;
use sqlx::PgConnection;
use tests::fixtures::*;

#[rstest]
fn mlt_enables_scoring_issue1747(mut conn: PgConnection) {
    SimpleProductsTable::setup().execute(&mut conn);

    let (id,) = "
    SELECT id FROM paradedb.bm25_search WHERE id @@@ pdb.more_like_this(
        key_value => 3,
        min_term_frequency => 1
    ) ORDER BY id LIMIT 1"
        .fetch_one::<(i32,)>(&mut conn);
    assert_eq!(id, 3);
}

#[rstest]
fn mlt_datetime_key(mut conn: PgConnection) {
    r#"
    CREATE TABLE more_like_this_dt (
    id INT PRIMARY KEY,
    created_at TIMESTAMP
    );
    INSERT INTO more_like_this_dt (id, created_at) VALUES
    (1, '2012-01-01 00:00:00'),
    (2, '2013-01-03 00:00:00'),
    (3, '2014-01-02 00:00:00'),
    (4, '2015-01-01 00:00:00');
    "#
    .execute(&mut conn);

    r#"CREATE INDEX test_more_like_this_index on more_like_this_dt USING paradedb (id, created_at);
    "#
    .execute(&mut conn);

    let rows: Vec<i32> = r#"
    SELECT id FROM more_like_this_dt WHERE id @@@ pdb.more_like_this(
        document => '{"created_at": "2013-01-03 00:00:00"}'
    );
    "#
    .fetch_scalar(&mut conn);
    assert_eq!(rows, vec![2]);
}

// Regression test for https://github.com/paradedb/paradedb/issues/5065:
// pdb.more_like_this used to construct its internal SPI SELECT with the key_field
// column name unquoted, so a mixed-case identifier like "Id" was folded to lower
// case and triggered `column "id" does not exist`.
#[rstest]
fn mlt_mixed_case_key_field_issue5065(mut conn: PgConnection) {
    r#"
    CREATE TABLE mlt_mixed_case (
        "Id" SERIAL PRIMARY KEY,
        "Content" TEXT
    );
    INSERT INTO mlt_mixed_case ("Content") VALUES
        ('aaa bbb ccc'),
        ('aaa aaa'),
        ('ddd eee fff'),
        ('aaa aaa');
    CREATE INDEX mlt_mixed_case_idx ON mlt_mixed_case
        USING paradedb ("Id", "Content");
    "#
    .execute(&mut conn);

    let rows: Vec<i32> = r#"
    SELECT "Id" FROM mlt_mixed_case
    WHERE "Id" @@@ pdb.more_like_this(1)
    ORDER BY "Id";
    "#
    .fetch_scalar(&mut conn);
    assert!(
        !rows.is_empty(),
        "more_like_this on a mixed-case key_field should return matches, got none"
    );
    assert!(
        rows.contains(&1),
        "more_like_this(1) should include the seed document, got {rows:?}"
    );
}

#[rstest]
fn mlt_scoring_nested(mut conn: PgConnection) {
    SimpleProductsTable::setup().execute(&mut conn);

    // Boolean must
    let results: SimpleProductsTableVec = r#"
    SELECT * FROM paradedb.bm25_search
    WHERE id @@@
    paradedb.boolean(
        must => paradedb.to_search_query_input(pdb.more_like_this(
            min_doc_frequency => 2,
            min_term_frequency => 1,
            document => '{"description": "keyboard"}'
        ))
    )
    ORDER BY id
    "#
    .fetch_collect(&mut conn);
    assert_eq!(results.id, [1, 2]);

    // Boolean must_not
    let results: SimpleProductsTableVec = r#"
    SELECT * FROM paradedb.bm25_search
    WHERE id @@@
    paradedb.boolean(
        must_not => paradedb.to_search_query_input(pdb.more_like_this(
            min_doc_frequency => 2,
            min_term_frequency => 1,
            document => '{"description": "keyboard"}'
        ))
    )
    ORDER BY id
    "#
    .fetch_collect(&mut conn);
    assert!(results.is_empty());

    // Boolean should
    let results: SimpleProductsTableVec = r#"
    SELECT * FROM paradedb.bm25_search
    WHERE id @@@
    paradedb.boolean(
        should => paradedb.to_search_query_input(pdb.more_like_this(
            min_doc_frequency => 2,
            min_term_frequency => 1,
            document => '{"description": "keyboard"}'
        ))
    )
    ORDER BY id
    "#
    .fetch_collect(&mut conn);
    assert_eq!(results.id, [1, 2]);

    let mlt = r#"pdb.more_like_this(
        min_doc_frequency => 2,
        min_term_frequency => 1,
        document => '{"description": "keyboard"}'
    )"#;
    let score_query = |query: &str| {
        format!(
            "SELECT id, pdb.score(id) FROM paradedb.bm25_search
             WHERE bm25_search @@@ {query} ORDER BY id"
        )
    };
    let scores: Vec<(i32, f32)> = score_query(mlt).fetch(&mut conn);
    assert_eq!(scores.iter().map(|row| row.0).collect::<Vec<_>>(), [1, 2]);
    assert!(scores.iter().all(|row| row.1 > 0.0));

    let boosted: Vec<(i32, f32)> = score_query(&format!("{mlt}::pdb.boost(1.5)")).fetch(&mut conn);
    assert_eq!(boosted.len(), scores.len());
    for ((id, boosted_score), (expected_id, score)) in boosted.iter().zip(&scores) {
        assert_eq!(id, expected_id);
        approx::assert_relative_eq!(*boosted_score, score * 1.5, max_relative = 1e-6);
    }

    let constant: Vec<(i32, f32)> = score_query(&format!("{mlt}::pdb.const(5)")).fetch(&mut conn);
    assert_eq!(constant, [(1, 5.0), (2, 5.0)]);

    // DisjunctionMax
    let results: SimpleProductsTableVec = r#"
    SELECT * FROM paradedb.bm25_search
    WHERE id @@@
    paradedb.disjunction_max(
        disjuncts => ARRAY[
            paradedb.to_search_query_input(pdb.more_like_this(
                min_doc_frequency => 2,
                min_term_frequency => 1,
                document => '{"description": "keyboard"}'
            )),
            paradedb.to_search_query_input(pdb.more_like_this(
                min_doc_frequency => 2,
                min_term_frequency => 1,
                document => '{"description": "shoes"}'
            ))
        ]
    )
    ORDER BY id
    "#
    .fetch_collect(&mut conn);
    assert_eq!(results.id, [1, 2, 3, 4, 5]);

    // Multiple nested
    let results: SimpleProductsTableVec = r#"
    SELECT * FROM paradedb.bm25_search
    WHERE id @@@
    paradedb.boolean(
        must_not => paradedb.parse('description:plastic'),
        should => paradedb.disjunction_max(
            disjuncts => ARRAY[
                paradedb.boost(
                    factor => 3,
                    query => paradedb.to_search_query_input(pdb.more_like_this(
                        min_doc_frequency => 2,
                        min_term_frequency => 1,
                        document => '{"description": "keyboard"}'
                    ))
                ),
                paradedb.to_search_query_input(pdb.more_like_this(
                    min_doc_frequency => 2,
                    min_term_frequency => 1,
                    document => '{"description": "shoes"}'
                ))
            ]
        )
    )
    ORDER BY id
    "#
    .fetch_collect(&mut conn);
    assert_eq!(results.id, [1, 3, 4, 5]);
}
