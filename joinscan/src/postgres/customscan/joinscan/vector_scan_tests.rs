// Copyright (c) 2023-2026 ParadeDB, Inc.
//
// This file is part of ParadeDB - Postgres for Search and Analytics
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with this program. If not, see <http://www.gnu.org/licenses/>.

//! Parameterized `#[pg_test]` coverage for two-pass `VectorClusterScanExec` + `VectorScoreExec`,
//! non-Top-K exact `VectorScoreExec`, and DSM-shared parallel/MPP vector routing.

#[pgrx::pg_schema]
mod tests {
    use pgrx::prelude::*;

    /// Mixed quantized-IVF + flat + NULL-vector + 1:N fan-out + BM25 fixture.
    ///
    /// - First insert (240 rows, `vector_clustering_threshold = 40`) produces quantized IVF
    ///   segments (`[1, 1]`).
    /// - Second insert (20 rows, `global_mutable_segment_rows = 0`) produces a small flat segment,
    ///   exercising mixed-format indexes in one query.
    /// - Rows `id % 25 = 0` carry `NULL` vectors to verify `NULLS FIRST` / `NULLS LAST`.
    /// - Rows with equal `(id % 12)` share identical direction vectors to exercise tie-breakers.
    /// - `vtp_parents` has duplicate rows for `id = 2` (1:N fan-out) and an unmatched parent `id = 99`
    ///   (nullable right side on `LEFT JOIN`).
    const SETUP_SERIAL: &str = "
        SET max_parallel_workers_per_gather = 0;
        SET paradedb.global_mutable_segment_rows = 0;
        SET paradedb.vector_clustering_threshold = 40;
        SET paradedb.vector_cluster_max_probe = 100000;
        SET paradedb.enable_join_custom_scan = on;

        CREATE TABLE vtp_parents (
            pk int PRIMARY KEY,
            id int NOT NULL,
            tenant_id int NOT NULL,
            category text NOT NULL
        );
        INSERT INTO vtp_parents (pk, id, tenant_id, category)
        SELECT g, g, 1 + (g % 2),
               CASE WHEN g % 3 = 0 THEN 'alpha'
                    WHEN g % 3 = 1 THEN 'beta'
                    ELSE 'gamma' END
        FROM generate_series(1, 20) g;
        -- 1:N fan-out for parent id = 2 (same tenant_id = 1, multiple parent rows).
        INSERT INTO vtp_parents (pk, id, tenant_id, category) VALUES
            (101, 2, 1, 'fanout'),
            (102, 2, 1, 'fanout'),
            (103, 99, 1, 'orphan');

        CREATE TABLE vtp_children (
            id int PRIMARY KEY,
            tenant_id int NOT NULL,
            parent_id int NOT NULL,
            label text NOT NULL,
            body text NOT NULL,
            vec pdb.vector(3)
        );
        INSERT INTO vtp_children (id, tenant_id, parent_id, label, body, vec)
        SELECT
            g,
            1 + (g % 2),
            1 + (g % 20),
            'lbl_' || lpad(((260 - g) % 17)::text, 2, '0'),
            CASE WHEN g % 2 = 0 THEN 'vector search rank' ELSE 'vector plain' END,
            CASE WHEN g % 25 = 0 THEN NULL
                 ELSE ARRAY[
                     ((g % 12) + 1)::real,
                     (((g / 3) % 7) + 1)::real,
                     ((g % 5) + 1)::real
                 ]::pdb.vector
            END
        FROM generate_series(1, 240) g;

        CREATE INDEX vtp_parents_idx ON vtp_parents
            USING paradedb (pk, id, tenant_id, (category::pdb.literal));
        CREATE INDEX vtp_children_idx ON vtp_children
            USING paradedb (
                id,
                tenant_id,
                parent_id,
                (label::pdb.literal),
                body,
                vec pdb.vector_cosine_ops
            );

        -- Add a second, small flat segment (< vector_clustering_threshold) to test mixed segments.
        INSERT INTO vtp_children (id, tenant_id, parent_id, label, body, vec)
        SELECT
            g,
            1 + (g % 2),
            1 + (g % 20),
            'lbl_' || lpad(((260 - g) % 17)::text, 2, '0'),
            'vector flat search',
            CASE WHEN g = 250 THEN NULL
                 ELSE ARRAY[
                     ((g % 12) + 1)::real,
                     1.0::real,
                     ((g % 4) + 1)::real
                 ]::pdb.vector
            END
        FROM generate_series(241, 260) g;

        ANALYZE vtp_parents, vtp_children;";

    fn explain(query: &str) -> Vec<String> {
        Spi::connect(|client| {
            client
                .select(
                    &format!(
                        "EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, BUFFERS OFF, SUMMARY OFF) {query}"
                    ),
                    None,
                    &[],
                )
                .unwrap()
                .map(|row| row.get::<String>(1).unwrap().unwrap())
                .collect()
        })
    }

    fn query_pairs(query: &str) -> Vec<(Option<i32>, Option<i32>)> {
        Spi::connect(|client| {
            client
                .select(query, None, &[])
                .unwrap()
                .map(|row| (row.get::<i32>(1).unwrap(), row.get::<i32>(2).unwrap()))
                .collect()
        })
    }

    fn run_oracle(query: &str) -> Vec<(Option<i32>, Option<i32>)> {
        Spi::run("SET paradedb.enable_join_custom_scan = off;").unwrap();
        let expected = query_pairs(query);
        Spi::run("SET paradedb.enable_join_custom_scan = on;").unwrap();
        expected
    }

    fn assert_join_matches_oracle(
        case_name: &str,
        setup_gucs: &str,
        query: &str,
        required_plan_tokens: &[&str],
        forbidden_plan_tokens: &[&str],
    ) -> Vec<String> {
        let expected = run_oracle(query);
        if !setup_gucs.is_empty() {
            Spi::run(setup_gucs).unwrap();
        }
        let lines = explain(query);
        let plan_text = lines.join("\n");
        for token in required_plan_tokens {
            assert!(
                plan_text.contains(token),
                "case `{case_name}` missing `{token}` in EXPLAIN:\n{plan_text}"
            );
        }
        for token in forbidden_plan_tokens {
            assert!(
                !plan_text.contains(token),
                "case `{case_name}` unexpectedly contained `{token}` in EXPLAIN:\n{plan_text}"
            );
        }
        let actual = query_pairs(query);
        assert_eq!(
            actual, expected,
            "case `{case_name}` results diverged from Postgres oracle.\nPlan:\n{plan_text}"
        );
        Spi::run(
            "RESET paradedb.vector_join_probe_mode;
             RESET paradedb.hash_join_filter_pushdown;
             RESET paradedb.enable_rank_join;
             RESET paradedb.rank_join_min_rows;
             RESET paradedb.vector_rank_join_unscored_selectivity_threshold;",
        )
        .unwrap();
        lines
    }

    #[pg_test]
    fn two_pass_vector_join_matrix_matches_postgres_oracle() {
        Spi::run(SETUP_SERIAL).unwrap();

        type MatrixCase<'a> = (&'a str, &'a str, &'a str, &'a [&'a str], &'a [&'a str]);
        let cases: &[MatrixCase<'_>] = &[
            (
                "composite_join_key",
                "",
                "SELECT c.id, p.pk
                 FROM vtp_children c
                 JOIN vtp_parents p
                   ON p.id = c.parent_id AND p.tenant_id = c.tenant_id
                 WHERE c.id @@@ pdb.all()
                   AND p.id @@@ pdb.all()
                   AND p.category = 'alpha'
                 ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, c.id, p.pk
                 LIMIT 6",
                &[
                    "ParadeDB Join Scan",
                    "VectorClusterScan:",
                    "VectorScoreExec:",
                    "mode=two_pass",
                ],
                &[],
            ),
            (
                "residual_join_filter",
                "",
                "SELECT c.id, p.pk
                 FROM vtp_children c
                 JOIN vtp_parents p
                   ON p.id = c.parent_id AND (c.id + p.pk) % 2 = 0
                 WHERE c.id @@@ pdb.all()
                   AND p.id @@@ pdb.all()
                   AND p.category = 'alpha'
                 ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, c.id, p.pk
                 LIMIT 6",
                &[
                    "ParadeDB Join Scan",
                    "VectorClusterScan:",
                    "VectorScoreExec:",
                    "mode=two_pass",
                ],
                &[],
            ),
            (
                "hash_join_filter_pushdown_off_and_rank_join_disabled",
                "SET paradedb.hash_join_filter_pushdown = 'off';
                 SET paradedb.enable_rank_join = false;",
                "SELECT c.id, p.pk
                 FROM vtp_children c
                 JOIN vtp_parents p ON p.id = c.parent_id
                 WHERE c.id @@@ pdb.all()
                   AND p.id @@@ pdb.all()
                   AND p.category = 'beta'
                 ORDER BY c.vec <=> '[0,1,0]'::pdb.vector, c.id, p.pk
                 LIMIT 6",
                &[
                    "ParadeDB Join Scan",
                    "VectorClusterScan:",
                    "VectorScoreExec:",
                    "mode=two_pass",
                ],
                &[],
            ),
            (
                "probe_mode_two_pass_override",
                "SET paradedb.vector_join_probe_mode = 'two_pass';",
                "SELECT c.id, p.pk
                 FROM vtp_children c
                 JOIN vtp_parents p ON p.id = c.parent_id
                 WHERE c.id @@@ pdb.all()
                   AND p.id @@@ pdb.all()
                   AND p.category = 'alpha'
                 ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, c.id, p.pk
                 LIMIT 6",
                &[
                    "ParadeDB Join Scan",
                    "VectorClusterScan:",
                    "VectorScoreExec:",
                    "mode=two_pass",
                ],
                &[],
            ),
            (
                "probe_mode_lazy_topk_override",
                "SET paradedb.vector_join_probe_mode = 'lazy_topk';",
                "SELECT c.id, p.pk
                 FROM vtp_children c
                 JOIN vtp_parents p ON p.id = c.parent_id
                 WHERE c.id @@@ pdb.all()
                   AND p.id @@@ pdb.all()
                   AND p.category = 'alpha'
                 ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, c.id
                 LIMIT 6",
                &["ParadeDB Join Scan", "PgSearchScan:", "lazy_sort="],
                &["VectorClusterScan:"],
            ),
            (
                "auto_below_vector_selectivity_threshold",
                "SET paradedb.rank_join_min_rows = 1;",
                "SELECT c.id, p.pk
                 FROM vtp_children c
                 JOIN vtp_parents p ON p.id = c.parent_id
                 WHERE c.id @@@ pdb.all()
                   AND p.id @@@ pdb.all()
                   AND p.category = 'alpha'
                 ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, c.id
                 LIMIT 6",
                &[
                    "ParadeDB Join Scan",
                    "VectorClusterScan:",
                    "VectorScoreExec:",
                    "mode=two_pass",
                ],
                &["RankJoinExec:"],
            ),
            (
                "auto_above_vector_selectivity_threshold",
                "SET paradedb.rank_join_min_rows = 1;",
                "SELECT c.id, p.pk
                 FROM vtp_children c
                 JOIN vtp_parents p ON p.id = c.parent_id
                 WHERE c.id @@@ pdb.all()
                   AND p.id @@@ pdb.all()
                   AND p.category IN ('alpha', 'beta')
                 ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, c.id
                 LIMIT 6",
                &["ParadeDB Join Scan", "RankJoinExec:"],
                &["VectorClusterScan:"],
            ),
            (
                "left_join_preserved_side",
                "SET paradedb.vector_join_probe_mode = 'two_pass';",
                "SELECT c.id, p.pk
                 FROM vtp_children c
                 LEFT JOIN vtp_parents p
                   ON p.id = c.parent_id AND p.category = 'alpha' AND p.id @@@ pdb.all()
                 WHERE c.id @@@ pdb.all()
                 ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, c.id, p.pk
                 LIMIT 8",
                &[
                    "ParadeDB Join Scan",
                    "VectorClusterScan:",
                    "VectorScoreExec:",
                    "mode=two_pass",
                ],
                &[],
            ),
            (
                "deferred_string_tie_breaker",
                "SET paradedb.vector_join_probe_mode = 'two_pass';",
                "SELECT c.id, p.pk
                 FROM vtp_children c
                 JOIN vtp_parents p ON p.id = c.parent_id
                 WHERE c.id @@@ pdb.all()
                   AND p.id @@@ pdb.all()
                   AND p.category = 'alpha'
                 ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, c.label ASC, c.id ASC, p.pk ASC
                 LIMIT 6",
                &[
                    "ParadeDB Join Scan",
                    "VectorClusterScan:",
                    "VectorScoreExec:",
                    "mode=two_pass",
                ],
                &[],
            ),
            (
                "cross_table_tie_breaker",
                "SET paradedb.vector_join_probe_mode = 'two_pass';",
                "SELECT c.id, p.pk
                 FROM vtp_children c
                 JOIN vtp_parents p ON p.id = c.parent_id
                 WHERE c.id @@@ pdb.all()
                   AND p.id @@@ pdb.all()
                 ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, p.category ASC, c.id ASC, p.pk ASC
                 LIMIT 8",
                &[
                    "ParadeDB Join Scan",
                    "VectorClusterScan:",
                    "VectorScoreExec:",
                    "mode=two_pass",
                ],
                &[],
            ),
            (
                "underfilled_limit_exceeds_matches",
                "SET paradedb.vector_join_probe_mode = 'two_pass';",
                "SELECT c.id, p.pk
                 FROM vtp_children c
                 JOIN vtp_parents p ON p.id = c.parent_id
                 WHERE c.id @@@ pdb.all()
                   AND p.id @@@ pdb.all()
                   AND p.id = 3
                 ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, c.id, p.pk
                 LIMIT 50",
                &[
                    "ParadeDB Join Scan",
                    "VectorClusterScan:",
                    "VectorScoreExec:",
                ],
                &[],
            ),
            (
                "semi_join_in_subquery",
                "SET paradedb.vector_join_probe_mode = 'two_pass';",
                "SELECT c.id, c.parent_id
                 FROM vtp_children c
                 WHERE c.id @@@ pdb.all()
                   AND c.parent_id IN (
                       SELECT p.id
                       FROM vtp_parents p
                       WHERE p.id @@@ pdb.all()
                         AND p.category = 'alpha'
                   )
                 ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, c.id
                 LIMIT 6",
                &[
                    "ParadeDB Join Scan",
                    "VectorClusterScan:",
                    "VectorScoreExec:",
                    "mode=two_pass",
                ],
                &[],
            ),
        ];

        for &(name, gucs, sql, required, forbidden) in cases {
            assert_join_matches_oracle(name, gucs, sql, required, forbidden);
        }

        // 1:N fan-out join: verify exact results AND per-batch DocAddress deduplication in
        // `VectorScoreExec`, plus zero `vector_exact_rows` in pass-1 `VectorClusterScan`.
        let fanout_lines = assert_join_matches_oracle(
            "one_to_many_fanout_dedup",
            "SET paradedb.vector_join_probe_mode = 'two_pass';",
            "SELECT c.id, p.pk
             FROM vtp_children c
             JOIN vtp_parents p ON p.id = c.parent_id
             WHERE c.id @@@ pdb.all()
               AND p.id @@@ pdb.all()
               AND p.id = 2
             ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, c.id, p.pk
             LIMIT 12",
            &[
                "ParadeDB Join Scan",
                "VectorClusterScan:",
                "VectorScoreExec:",
                "vector_score_deduped_rows=",
            ],
            &[],
        );
        let cluster_line = fanout_lines
            .iter()
            .find(|l| l.contains("VectorClusterScan:"))
            .expect("VectorClusterScan line present");
        assert!(
            !cluster_line.contains("vector_exact_rows=")
                || cluster_line.contains("vector_exact_rows=0"),
            "pass-1 VectorClusterScan must not read ExactRows:\n{cluster_line}"
        );

        // Empty build side: must return 0 rows without opening any IVF clusters.
        let empty_lines = assert_join_matches_oracle(
            "empty_build_side",
            "SET paradedb.vector_join_probe_mode = 'two_pass';",
            "SELECT c.id, p.pk
             FROM vtp_children c
             JOIN vtp_parents p ON p.id = c.parent_id
             WHERE c.id @@@ pdb.all()
               AND p.id @@@ pdb.all()
               AND p.category = 'nonexistent'
             ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, c.id, p.pk
             LIMIT 5",
            &[
                "ParadeDB Join Scan",
                "VectorClusterScan:",
                "Clusters: probed=0 total=0",
            ],
            &[],
        );
        let empty_text = empty_lines.join("\n");
        assert!(
            empty_text.contains("output_rows=0"),
            "empty build should emit 0 rows:\n{empty_text}"
        );

        // Correlated LATERAL ReScan exercising multiple executions of the same plan.
        assert_join_matches_oracle(
            "lateral_rescan",
            "SET paradedb.vector_join_probe_mode = 'two_pass';",
            "SELECT d.tenant, sub.cid
             FROM (VALUES (1), (2)) AS d(tenant)
             CROSS JOIN LATERAL (
                 SELECT c.id AS cid
                 FROM vtp_children c
                 JOIN vtp_parents p
                   ON p.id = c.parent_id AND p.tenant_id = c.tenant_id
                 WHERE c.id @@@ pdb.all()
                   AND p.id @@@ pdb.all()
                   AND p.tenant_id = d.tenant
                 ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, c.id
                 LIMIT 3
             ) sub
             ORDER BY d.tenant, sub.cid",
            &[
                "ParadeDB Join Scan",
                "VectorClusterScan:",
                "VectorScoreExec:",
            ],
            &[],
        );

        // MVCC uncommitted DELETE visibility check on the top match.
        let top_before = query_pairs(
            "SELECT c.id, p.pk
             FROM vtp_children c
             JOIN vtp_parents p ON p.id = c.parent_id AND p.tenant_id = c.tenant_id
             WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all() AND p.category = 'alpha'
             ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, c.id, p.pk
             LIMIT 1",
        );
        let deleted_id = top_before[0].0.expect("top match should have non-null id");
        Spi::run(&format!(
            "DELETE FROM vtp_children WHERE id = {deleted_id};"
        ))
        .unwrap();
        assert_join_matches_oracle(
            "mvcc_uncommitted_delete",
            "",
            "SELECT c.id, p.pk
             FROM vtp_children c
             JOIN vtp_parents p ON p.id = c.parent_id AND p.tenant_id = c.tenant_id
             WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all() AND p.category = 'alpha'
             ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, c.id, p.pk
             LIMIT 6",
            &[
                "ParadeDB Join Scan",
                "VectorClusterScan:",
                "VectorScoreExec:",
            ],
            &[],
        );
    }

    #[pg_test]
    fn non_topk_exact_vector_score_matrix_matches_postgres_oracle() {
        Spi::run(SETUP_SERIAL).unwrap();

        let cases: &[(&str, &str)] = &[
            (
                "desc_default_nulls_first",
                "SELECT c.id, p.pk
                 FROM vtp_children c
                 JOIN vtp_parents p ON p.id = c.parent_id
                 WHERE c.id @@@ pdb.all()
                   AND p.id @@@ pdb.all()
                   AND p.category = 'alpha'
                 ORDER BY c.vec <=> '[1,0,0]'::pdb.vector DESC, c.id, p.pk
                 LIMIT 8",
            ),
            (
                "desc_nulls_last",
                "SELECT c.id, p.pk
                 FROM vtp_children c
                 JOIN vtp_parents p ON p.id = c.parent_id
                 WHERE c.id @@@ pdb.all()
                   AND p.id @@@ pdb.all()
                   AND p.category = 'alpha'
                 ORDER BY c.vec <=> '[1,0,0]'::pdb.vector DESC NULLS LAST, c.id, p.pk
                 LIMIT 8",
            ),
            (
                "asc_nulls_first",
                "SELECT c.id, p.pk
                 FROM vtp_children c
                 JOIN vtp_parents p ON p.id = c.parent_id
                 WHERE c.id @@@ pdb.all()
                   AND p.id @@@ pdb.all()
                   AND p.category = 'alpha'
                 ORDER BY c.vec <=> '[1,0,0]'::pdb.vector ASC NULLS FIRST, c.id, p.pk
                 LIMIT 8",
            ),
            (
                "secondary_vector_sort_key",
                "SELECT c.id, p.pk
                 FROM vtp_children c
                 JOIN vtp_parents p ON p.id = c.parent_id
                 WHERE c.id @@@ pdb.all()
                   AND p.id @@@ pdb.all()
                 ORDER BY p.category ASC, c.vec <=> '[1,0,0]'::pdb.vector ASC, c.id, p.pk
                 LIMIT 12",
            ),
            (
                "unbounded_no_limit",
                "WITH ranked AS MATERIALIZED (
                     SELECT c.id, p.pk
                     FROM vtp_children c
                     JOIN vtp_parents p ON p.id = c.parent_id
                     WHERE c.id @@@ pdb.all()
                       AND p.id @@@ pdb.all()
                       AND p.id = 6
                     ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, c.id, p.pk
                 )
                 SELECT id, pk FROM ranked",
            ),
            (
                "bm25_score_projected_with_vector_order",
                "SELECT c.id, round(pdb.score(c.id)::numeric, 3)::int
                 FROM vtp_children c
                 JOIN vtp_parents p ON p.id = c.parent_id
                 WHERE c.body @@@ 'vector search'
                   AND p.id @@@ pdb.all()
                   AND p.category = 'alpha'
                 ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, c.id, p.pk
                 LIMIT 6",
            ),
            (
                "bm25_score_tie_breaker_same_table",
                "SELECT c.id, p.pk
                 FROM vtp_children c
                 JOIN vtp_parents p ON p.id = c.parent_id
                 WHERE c.body @@@ 'vector search'
                   AND p.id @@@ pdb.all()
                   AND p.category = 'alpha'
                 ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, pdb.score(c.id) DESC, c.id, p.pk
                 LIMIT 6",
            ),
            (
                "window_function_over_vector_order",
                "SELECT c.id, (COUNT(*) OVER ())::int
                 FROM vtp_children c
                 JOIN vtp_parents p ON p.id = c.parent_id
                 WHERE c.id @@@ pdb.all()
                   AND p.id @@@ pdb.all()
                   AND p.category = 'alpha'
                 ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, c.id, p.pk
                 LIMIT 6",
            ),
            (
                "nullable_right_side_left_join_nulls_last",
                "SELECT p.pk, c.id
                 FROM vtp_parents p
                 LEFT JOIN vtp_children c
                   ON p.id = c.parent_id AND c.id @@@ pdb.all()
                 WHERE p.id @@@ pdb.all()
                   AND p.id IN (3, 99)
                 ORDER BY c.vec <=> '[1,0,0]'::pdb.vector ASC NULLS LAST, p.pk, c.id
                 LIMIT 15",
            ),
            (
                "nullable_right_side_left_join_nulls_first",
                "SELECT p.pk, c.id
                 FROM vtp_parents p
                 LEFT JOIN vtp_children c
                   ON p.id = c.parent_id AND c.id @@@ pdb.all()
                 WHERE p.id @@@ pdb.all()
                   AND p.id IN (3, 99)
                 ORDER BY c.vec <=> '[1,0,0]'::pdb.vector ASC NULLS FIRST, p.pk, c.id
                 LIMIT 15",
            ),
        ];

        for &(name, sql) in cases {
            assert_join_matches_oracle(
                name,
                "",
                sql,
                &["ParadeDB Join Scan", "VectorScoreExec:", "mode=exact"],
                &["VectorClusterScan:"],
            );
        }
    }

    #[pg_test]
    fn parallel_mpp_two_pass_and_dsm_router_matrix() {
        Spi::run(
            "SET paradedb.global_mutable_segment_rows = 0;
             SET paradedb.vector_clustering_threshold = 30;
             SET paradedb.vector_cluster_max_probe = 100000;
             SET paradedb.enable_join_custom_scan = on;
             SET paradedb.enable_range_partitioned_join = on;
             SET max_parallel_workers = 8;
             SET min_parallel_table_scan_size = 0;
             SET parallel_setup_cost = 0;
             SET parallel_tuple_cost = 0;

             CREATE TABLE mpp_vp (id int PRIMARY KEY, tenant_id int NOT NULL, category text NOT NULL);
             INSERT INTO mpp_vp
             SELECT g, 1 + (g % 2), CASE WHEN g % 2 = 0 THEN 'alpha' ELSE 'beta' END
             FROM generate_series(1, 30) g;

             CREATE TABLE mpp_vc (
                 id int PRIMARY KEY,
                 tenant_id int NOT NULL,
                 parent_id int NOT NULL,
                 vec pdb.vector(3) NOT NULL
             );
             INSERT INTO mpp_vc
             SELECT g, 1 + (g % 2), 1 + (g % 30),
                    ARRAY[((g % 13) + 1)::real, ((g % 7) + 1)::real, ((g % 5) + 1)::real]::pdb.vector
             FROM generate_series(1, 180) g;
             INSERT INTO mpp_vc
             SELECT g, 1 + (g % 2), 1 + (g % 30),
                    ARRAY[((g % 11) + 1)::real, ((g % 5) + 1)::real, ((g % 3) + 1)::real]::pdb.vector
             FROM generate_series(181, 360) g;

             CREATE INDEX mpp_vp_idx ON mpp_vp
                 USING paradedb (id, tenant_id, (category::pdb.literal))
                 WITH (target_segment_count = 3, partition_by = 'id');
             CREATE INDEX mpp_vc_idx ON mpp_vc
                 USING paradedb (id, tenant_id, parent_id, vec pdb.vector_cosine_ops)
                 WITH (target_segment_count = 3, partition_by = 'parent_id');
             ANALYZE mpp_vp, mpp_vc;",
        )
        .unwrap();

        let queries: &[(&str, &str, &str, &[&str])] = &[
            (
                "mpp_two_pass_co_partitioned",
                "SET paradedb.vector_join_probe_mode = 'two_pass';",
                "SELECT c.id, p.id
                 FROM mpp_vc c
                 JOIN mpp_vp p ON p.id = c.parent_id
                 WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all() AND p.category = 'alpha'
                 ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, c.id, p.id
                 LIMIT 8",
                &["VectorClusterScan:", "VectorScoreExec:"],
            ),
            (
                "mpp_two_pass_composite_key",
                "SET paradedb.vector_join_probe_mode = 'auto';",
                "SELECT c.id, p.id
                 FROM mpp_vc c
                 JOIN mpp_vp p ON p.id = c.parent_id AND p.tenant_id = c.tenant_id
                 WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all() AND p.category = 'alpha'
                 ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, c.id, p.id
                 LIMIT 8",
                &["VectorClusterScan:", "VectorScoreExec:"],
            ),
            (
                "mpp_lazy_topk_dsm_router",
                "SET paradedb.vector_join_probe_mode = 'lazy_topk';",
                "SELECT c.id, p.id
                 FROM mpp_vc c
                 JOIN mpp_vp p ON p.id = c.parent_id
                 WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all() AND p.category = 'alpha'
                 ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, c.id
                 LIMIT 8",
                &["PgSearchScan:", "lazy_sort="],
            ),
        ];

        for leader_part in ["on", "off"] {
            for &(name, gucs, sql, tokens) in queries {
                Spi::run("SET max_parallel_workers_per_gather = 0;").unwrap();
                let serial = run_oracle(sql);

                Spi::run(&format!(
                    "SET max_parallel_workers_per_gather = 2;
                     SET parallel_leader_participation = {leader_part};
                     {gucs}"
                ))
                .unwrap();
                let lines = explain(sql);
                let plan_text = lines.join("\n");
                for token in tokens {
                    assert!(
                        plan_text.contains(token),
                        "case `{name}` (leader_participation={leader_part}) missing `{token}`:\n{plan_text}"
                    );
                }
                let actual = query_pairs(sql);
                assert_eq!(
                    actual, serial,
                    "case `{name}` (leader_participation={leader_part}) diverged from serial oracle.\nPlan:\n{plan_text}"
                );
                Spi::run("RESET paradedb.vector_join_probe_mode;").unwrap();
            }

            // Parallel BaseScan vector Top-K using unified `vector_routing_slots[0]`: verify both
            // result parity and preserved `Vector Search:` telemetry when leader doesn't participate.
            let base_sql = "SELECT id, parent_id
                            FROM mpp_vc
                            WHERE id @@@ pdb.all()
                            ORDER BY vec <=> '[1,0,0]'::pdb.vector, id
                            LIMIT 8";
            Spi::run("SET max_parallel_workers_per_gather = 0;").unwrap();
            let base_serial = query_pairs(base_sql);

            Spi::run(&format!(
                "SET max_parallel_workers_per_gather = 2;
                 SET parallel_leader_participation = {leader_part};"
            ))
            .unwrap();
            let base_lines = explain(base_sql);
            let base_text = base_lines.join("\n");
            assert!(
                base_text.contains("Vector Search:"),
                "parallel BaseScan (leader_participation={leader_part}) missing Vector Search header:\n{base_text}"
            );
            let base_parallel = query_pairs(base_sql);
            assert_eq!(
                base_parallel, base_serial,
                "parallel BaseScan (leader_participation={leader_part}) diverged from serial"
            );
        }
    }
}
