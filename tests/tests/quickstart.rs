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

use async_std::task::block_on;
use rstest::*;
use serde_json::{Value, json};
use sqlx::PgConnection;
use tests::fixtures::*;

#[fixture]
fn conn(database: Db) -> PgConnection {
    let mut conn = block_on(database.connection());
    r#"
    CREATE EXTENSION IF NOT EXISTS pg_search;
    SET log_error_verbosity TO VERBOSE;
    SET paradedb.global_mutable_segment_rows TO 1;
    SET log_min_duration_statement TO 1000;
    "#
    .execute(&mut conn);
    conn
}

#[rstest]
fn quickstart(mut conn: PgConnection) {
    r#"
    CALL paradedb.create_paradedb_test_table(
      schema_name => 'public',
      table_name => 'mock_items'
    );
    "#
    .execute(&mut conn);

    let rows: Vec<(String, i32, String)> = r#"
    SELECT description, rating, category
    FROM mock_items
    LIMIT 3;
    "#
    .fetch(&mut conn);
    assert_eq!(
        rows,
        vec![
            ("Ergonomic metal keyboard".into(), 4, "Electronics".into()),
            ("Plastic Keyboard".into(), 4, "Electronics".into()),
            ("Sleek running shoes".into(), 5, "Footwear".into())
        ]
    );

    r#"
    CREATE INDEX search_idx ON mock_items
    USING paradedb (
      id,
      description,
      embedding pdb.vector_cosine_ops,
      category,
      rating,
      in_stock,
      created_at,
      last_updated_date,
      latest_available_time,
      metadata,
      weight_range
    );
    "#
    .execute(&mut conn);

    let expected = vec![
        ("White jogging shoes".into(), 3, "Footwear".into()),
        ("Generic shoes".into(), 4, "Footwear".into()),
        ("Sleek running shoes".into(), 5, "Footwear".into()),
    ];
    let rows: Vec<(String, i32, String)> = r#"
    SELECT description, rating, category
    FROM mock_items
    WHERE description ||| 'running shoes' AND rating > 2
    ORDER BY rating
    LIMIT 5;
    "#
    .fetch(&mut conn);
    assert_eq!(rows, expected);

    let rows: Vec<(String, i32, String)> = r#"
    SELECT description, rating, category
    FROM mock_items
    WHERE description &&& 'running shoes' AND rating > 2
    ORDER BY rating
    LIMIT 5;
    "#
    .fetch(&mut conn);
    assert_eq!(rows, vec![expected[2].clone()]);

    let expected_scores = vec![
        ("Sleek running shoes".into(), 6.817111),
        ("Generic shoes".into(), 3.8772602),
        ("White jogging shoes".into(), 3.4849067),
    ];
    let rows: Vec<(String, f32)> = r#"
    SELECT description, pdb.score(id)
    FROM mock_items
    WHERE description ||| 'running shoes' AND rating > 2
    ORDER BY score DESC
    LIMIT 5;
    "#
    .fetch(&mut conn);
    assert_eq!(rows, expected_scores);

    let vector_query = r#"
    SELECT description, embedding::real[]
    FROM mock_items
    WHERE description ||| 'running shoes' AND rating > 2
    ORDER BY embedding <=> '[1, 2, 3, 4, 5, 6, 7, 8]'
    LIMIT 5;
    "#;
    let plan = format!("EXPLAIN (FORMAT JSON) {vector_query}")
        .fetch_one::<(Value,)>(&mut conn)
        .0;
    let scan = &plan[0]["Plan"]["Plans"][0];
    assert_eq!(scan["Custom Plan Provider"], "ParadeDB Base Scan");
    assert_eq!(scan["Index"], "search_idx");
    assert_eq!(scan["Exec Method"], "TopKScanExecState");
    assert_eq!(scan["   TopK Order By"], "embedding <=> vector asc");

    let rows: Vec<(String, Vec<f32>)> = vector_query.fetch(&mut conn);
    assert_eq!(
        rows,
        vec![
            (
                "White jogging shoes".into(),
                vec![
                    -0.042016, 0.399574, -0.663812, -0.071006, 0.430261, 0.21037, 0.392919,
                    -0.095506
                ],
            ),
            (
                "Sleek running shoes".into(),
                vec![
                    -0.01708, 0.467566, -0.757486, 0.134082, 0.33933, 0.04403, 0.185394, -0.194613
                ],
            ),
            (
                "Generic shoes".into(),
                vec![
                    -0.28609, 0.368785, -0.810201, 0.011777, 0.132327, 0.199342, 0.056281,
                    -0.255287
                ],
            ),
        ]
    );

    let rows: Vec<(String, i32, String)> = r#"
    SELECT description, rating, category
    FROM mock_items
    WHERE description ||| 'running shoes'
    ORDER BY rating
    LIMIT 5;
    "#
    .fetch(&mut conn);
    assert_eq!(rows, expected);

    let rows: Vec<(String, String, f32)> = r#"
    SELECT description, pdb.snippet(description), pdb.score(id)
    FROM mock_items
    WHERE description ||| 'running shoes' AND rating > 2
    ORDER BY score DESC
    LIMIT 5;
    "#
    .fetch(&mut conn);
    assert_eq!(
        rows.iter()
            .map(|(description, _, score)| (description.clone(), *score))
            .collect::<Vec<_>>(),
        expected_scores
    );
    assert_eq!(
        rows.into_iter()
            .map(|(_, snippet, _)| snippet)
            .collect::<Vec<_>>(),
        vec![
            "Sleek <b>running</b> <b>shoes</b>",
            "Generic <b>shoes</b>",
            "White jogging <b>shoes</b>"
        ]
    );

    let rows: Vec<(String, i32, String, Value)> = r#"
    SELECT description, rating, category, pdb.agg('{"filter": "*"}') OVER ()
    FROM mock_items
    WHERE description ||| 'running shoes'
    ORDER BY rating
    LIMIT 5;
    "#
    .fetch(&mut conn);
    assert_eq!(
        rows.into_iter()
            .map(|(description, rating, category, aggregate)| {
                assert_eq!(aggregate, json!({"doc_count": 3}));
                (description, rating, category)
            })
            .collect::<Vec<_>>(),
        expected
    );
}
