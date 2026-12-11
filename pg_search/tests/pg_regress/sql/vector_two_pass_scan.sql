-- =====================================================================
-- End-to-end verification for two-pass VectorClusterScanExec +
-- VectorScoreExec, non-Top-K exact VectorScoreExec, and DSM-shared
-- parallel/MPP vector routing (#7496).
-- =====================================================================

CREATE EXTENSION IF NOT EXISTS pg_search;

SET max_parallel_workers_per_gather = 0;
SET paradedb.global_mutable_segment_rows = 0;
SET paradedb.vector_clustering_threshold = 40;
SET paradedb.vector_cluster_max_probe = 100000;
SET paradedb.enable_join_custom_scan = on;

-- Mixed quantized-IVF + flat + NULL-vector + 1:N fan-out + BM25 fixture.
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

-- Second, small flat segment (< vector_clustering_threshold) for mixed-format coverage.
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

ANALYZE vtp_parents, vtp_children;

-- Helper comparing JoinScan against PostgreSQL oracle (`enable_join_custom_scan = off`)
-- and asserting required / forbidden tokens in EXPLAIN ANALYZE output.
CREATE FUNCTION vtp_assert_case(
    case_name text,
    setup_sql text,
    query_sql text,
    required_tokens text[],
    forbidden_tokens text[] DEFAULT ARRAY[]::text[]
) RETURNS void LANGUAGE plpgsql AS $$
DECLARE
    oracle_rows text;
    actual_rows text;
    plan_text text := '';
    line text;
    tok text;
BEGIN
    PERFORM set_config('paradedb.enable_join_custom_scan', 'off', true);
    EXECUTE 'SELECT COALESCE(json_agg(t)::text, ''[]'') FROM (' || query_sql || ') t'
        INTO oracle_rows;

    PERFORM set_config('paradedb.enable_join_custom_scan', 'on', true);
    IF setup_sql IS NOT NULL AND setup_sql <> '' THEN
        EXECUTE setup_sql;
    END IF;

    FOR line IN EXECUTE 'EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, BUFFERS OFF, SUMMARY OFF) ' || query_sql LOOP
        plan_text := plan_text || line || E'\n';
    END LOOP;

    FOREACH tok IN ARRAY required_tokens LOOP
        IF position(tok IN plan_text) = 0 THEN
            RAISE EXCEPTION 'case % missing token % in plan:\n%', case_name, tok, plan_text;
        END IF;
    END LOOP;

    FOREACH tok IN ARRAY forbidden_tokens LOOP
        IF position(tok IN plan_text) > 0 THEN
            RAISE EXCEPTION 'case % unexpectedly contained token % in plan:\n%', case_name, tok, plan_text;
        END IF;
    END LOOP;

    EXECUTE 'SELECT COALESCE(json_agg(t)::text, ''[]'') FROM (' || query_sql || ') t'
        INTO actual_rows;

    IF actual_rows IS DISTINCT FROM oracle_rows THEN
        RAISE EXCEPTION 'case % diverged from oracle.\nexpected: %\nactual:   %\nplan:\n%',
            case_name, oracle_rows, actual_rows, plan_text;
    END IF;

    RESET paradedb.vector_join_probe_mode;
    RESET paradedb.hash_join_filter_pushdown;
    RESET paradedb.enable_rank_join;
    RESET paradedb.rank_join_min_rows;
    RESET paradedb.vector_rank_join_unscored_selectivity_threshold;
END;
$$;

-- =====================================================================
-- 1. Two-pass VectorClusterScanExec + VectorScoreExec matrix
-- =====================================================================

SELECT vtp_assert_case(
    'composite_join_key',
    '',
    $$SELECT c.id, p.pk
      FROM vtp_children c
      JOIN vtp_parents p ON p.id = c.parent_id AND p.tenant_id = c.tenant_id
      WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all() AND p.category = 'alpha'
      ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, c.id, p.pk
      LIMIT 6$$,
    ARRAY['ParadeDB Join Scan', 'VectorClusterScan:', 'VectorScoreExec:', 'mode=two_pass']
);

SELECT vtp_assert_case(
    'residual_join_filter',
    '',
    $$SELECT c.id, p.pk
      FROM vtp_children c
      JOIN vtp_parents p ON p.id = c.parent_id AND (c.id + p.pk) % 2 = 0
      WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all() AND p.category = 'alpha'
      ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, c.id, p.pk
      LIMIT 6$$,
    ARRAY['ParadeDB Join Scan', 'VectorClusterScan:', 'VectorScoreExec:', 'mode=two_pass']
);

SELECT vtp_assert_case(
    'hash_join_filter_pushdown_off_rank_join_off',
    $$SET paradedb.hash_join_filter_pushdown = 'off'; SET paradedb.enable_rank_join = false;$$,
    $$SELECT c.id, p.pk
      FROM vtp_children c
      JOIN vtp_parents p ON p.id = c.parent_id
      WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all() AND p.category = 'beta'
      ORDER BY c.vec <=> '[0,1,0]'::pdb.vector, c.id, p.pk
      LIMIT 6$$,
    ARRAY['ParadeDB Join Scan', 'VectorClusterScan:', 'VectorScoreExec:', 'mode=two_pass']
);

SELECT vtp_assert_case(
    'probe_mode_two_pass',
    $$SET paradedb.vector_join_probe_mode = 'two_pass';$$,
    $$SELECT c.id, p.pk
      FROM vtp_children c
      JOIN vtp_parents p ON p.id = c.parent_id
      WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all() AND p.category = 'alpha'
      ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, c.id, p.pk
      LIMIT 6$$,
    ARRAY['ParadeDB Join Scan', 'VectorClusterScan:', 'VectorScoreExec:', 'mode=two_pass']
);

SELECT vtp_assert_case(
    'probe_mode_lazy_topk',
    $$SET paradedb.vector_join_probe_mode = 'lazy_topk';$$,
    $$SELECT c.id, p.pk
      FROM vtp_children c
      JOIN vtp_parents p ON p.id = c.parent_id
      WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all() AND p.category = 'alpha'
      ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, c.id
      LIMIT 6$$,
    ARRAY['ParadeDB Join Scan', 'PgSearchScan:', 'lazy_sort='],
    ARRAY['VectorClusterScan:']
);

-- Default auto-mode crossover (`paradedb.vector_rank_join_unscored_selectivity_threshold = 0.40`):
-- 6/23 (~26%) selects two-pass `VectorClusterScanExec` + `VectorScoreExec`;
-- 13/23 (~57%) selects `RankJoinExec`.
SELECT vtp_assert_case(
    'auto_below_vector_selectivity_threshold',
    $$SET paradedb.rank_join_min_rows = 1;$$,
    $$SELECT c.id, p.pk
      FROM vtp_children c
      JOIN vtp_parents p ON p.id = c.parent_id
      WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all() AND p.category = 'alpha'
      ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, c.id
      LIMIT 6$$,
    ARRAY['ParadeDB Join Scan', 'VectorClusterScan:', 'VectorScoreExec:', 'mode=two_pass'],
    ARRAY['RankJoinExec:']
);

SELECT vtp_assert_case(
    'auto_above_vector_selectivity_threshold',
    $$SET paradedb.rank_join_min_rows = 1;$$,
    $$SELECT c.id, p.pk
      FROM vtp_children c
      JOIN vtp_parents p ON p.id = c.parent_id
      WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all() AND p.category IN ('alpha', 'beta')
      ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, c.id
      LIMIT 6$$,
    ARRAY['ParadeDB Join Scan', 'RankJoinExec:'],
    ARRAY['VectorClusterScan:']
);

SELECT vtp_assert_case(
    'left_join_preserved_side',
    $$SET paradedb.vector_join_probe_mode = 'two_pass';$$,
    $$SELECT c.id, p.pk
      FROM vtp_children c
      LEFT JOIN vtp_parents p ON p.id = c.parent_id AND p.category = 'alpha' AND p.id @@@ pdb.all()
      WHERE c.id @@@ pdb.all()
      ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, c.id, p.pk
      LIMIT 8$$,
    ARRAY['ParadeDB Join Scan', 'VectorClusterScan:', 'VectorScoreExec:', 'mode=two_pass']
);

SELECT vtp_assert_case(
    'semi_join_in_subquery',
    $$SET paradedb.vector_join_probe_mode = 'two_pass';$$,
    $$SELECT c.id, c.parent_id
      FROM vtp_children c
      WHERE c.id @@@ pdb.all()
        AND c.parent_id IN (
            SELECT p.id FROM vtp_parents p
            WHERE p.id @@@ pdb.all() AND p.category = 'alpha'
        )
      ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, c.id
      LIMIT 6$$,
    ARRAY['ParadeDB Join Scan', 'VectorClusterScan:', 'VectorScoreExec:', 'mode=two_pass']
);

SELECT vtp_assert_case(
    'one_to_many_fanout_dedup',
    $$SET paradedb.vector_join_probe_mode = 'two_pass';$$,
    $$SELECT c.id, p.pk
      FROM vtp_children c
      JOIN vtp_parents p ON p.id = c.parent_id
      WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all() AND p.id = 2
      ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, c.id, p.pk
      LIMIT 12$$,
    ARRAY['ParadeDB Join Scan', 'VectorClusterScan:', 'VectorScoreExec:', 'vector_score_deduped_rows=']
);

SELECT vtp_assert_case(
    'deferred_string_tie_breaker',
    $$SET paradedb.vector_join_probe_mode = 'two_pass';$$,
    $$SELECT c.id, p.pk
      FROM vtp_children c
      JOIN vtp_parents p ON p.id = c.parent_id
      WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all() AND p.category = 'alpha'
      ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, c.label ASC, c.id ASC, p.pk ASC
      LIMIT 6$$,
    ARRAY['ParadeDB Join Scan', 'VectorClusterScan:', 'VectorScoreExec:', 'mode=two_pass']
);

SELECT vtp_assert_case(
    'cross_table_tie_breaker',
    $$SET paradedb.vector_join_probe_mode = 'two_pass';$$,
    $$SELECT c.id, p.pk
      FROM vtp_children c
      JOIN vtp_parents p ON p.id = c.parent_id
      WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all()
      ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, p.category ASC, c.id ASC, p.pk ASC
      LIMIT 8$$,
    ARRAY['ParadeDB Join Scan', 'VectorClusterScan:', 'VectorScoreExec:', 'mode=two_pass']
);

SELECT vtp_assert_case(
    'underfilled_limit_exceeds_matches',
    $$SET paradedb.vector_join_probe_mode = 'two_pass';$$,
    $$SELECT c.id, p.pk
      FROM vtp_children c
      JOIN vtp_parents p ON p.id = c.parent_id
      WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all() AND p.id = 3
      ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, c.id, p.pk
      LIMIT 50$$,
    ARRAY['ParadeDB Join Scan', 'VectorClusterScan:', 'VectorScoreExec:']
);

SELECT vtp_assert_case(
    'empty_build_side',
    $$SET paradedb.vector_join_probe_mode = 'two_pass';$$,
    $$SELECT c.id, p.pk
      FROM vtp_children c
      JOIN vtp_parents p ON p.id = c.parent_id
      WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all() AND p.category = 'nonexistent'
      ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, c.id, p.pk
      LIMIT 5$$,
    ARRAY['ParadeDB Join Scan', 'VectorClusterScan:', 'Clusters: probed=0 total=0', 'output_rows=0']
);

SELECT vtp_assert_case(
    'lateral_rescan',
    $$SET paradedb.vector_join_probe_mode = 'two_pass'; SET paradedb.planner_warnings = 'off';$$,
    $$SELECT d.tenant, sub.cid
      FROM (VALUES (1), (2)) AS d(tenant)
      CROSS JOIN LATERAL (
          SELECT c.id AS cid
          FROM vtp_children c
          JOIN vtp_parents p ON p.id = c.parent_id AND p.tenant_id = c.tenant_id
          WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all() AND p.tenant_id = d.tenant
          ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, c.id
          LIMIT 3
      ) sub
      ORDER BY d.tenant, sub.cid$$,
    ARRAY['ParadeDB Join Scan', 'VectorClusterScan:', 'VectorScoreExec:']
);
RESET paradedb.planner_warnings;

-- Uncommitted MVCC DELETE check inside a rolled-back transaction.
BEGIN;
DELETE FROM vtp_children WHERE id = (
    SELECT c.id
    FROM vtp_children c
    JOIN vtp_parents p ON p.id = c.parent_id AND p.tenant_id = c.tenant_id
    WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all() AND p.category = 'alpha'
    ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, c.id, p.pk
    LIMIT 1
);
SELECT vtp_assert_case(
    'mvcc_uncommitted_delete',
    '',
    $$SELECT c.id, p.pk
      FROM vtp_children c
      JOIN vtp_parents p ON p.id = c.parent_id AND p.tenant_id = c.tenant_id
      WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all() AND p.category = 'alpha'
      ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, c.id, p.pk
      LIMIT 6$$,
    ARRAY['ParadeDB Join Scan', 'VectorClusterScan:', 'VectorScoreExec:']
);
ROLLBACK;

-- =====================================================================
-- 2. Non-Top-K exact VectorScoreExec matrix
-- =====================================================================

SELECT vtp_assert_case(
    'desc_default_nulls_first',
    '',
    $$SELECT c.id, p.pk
      FROM vtp_children c
      JOIN vtp_parents p ON p.id = c.parent_id
      WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all() AND p.category = 'alpha'
      ORDER BY c.vec <=> '[1,0,0]'::pdb.vector DESC, c.id, p.pk
      LIMIT 8$$,
    ARRAY['ParadeDB Join Scan', 'VectorScoreExec:', 'mode=exact'],
    ARRAY['VectorClusterScan:']
);

SELECT vtp_assert_case(
    'desc_nulls_last',
    '',
    $$SELECT c.id, p.pk
      FROM vtp_children c
      JOIN vtp_parents p ON p.id = c.parent_id
      WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all() AND p.category = 'alpha'
      ORDER BY c.vec <=> '[1,0,0]'::pdb.vector DESC NULLS LAST, c.id, p.pk
      LIMIT 8$$,
    ARRAY['ParadeDB Join Scan', 'VectorScoreExec:', 'mode=exact'],
    ARRAY['VectorClusterScan:']
);

SELECT vtp_assert_case(
    'asc_nulls_first',
    '',
    $$SELECT c.id, p.pk
      FROM vtp_children c
      JOIN vtp_parents p ON p.id = c.parent_id
      WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all() AND p.category = 'alpha'
      ORDER BY c.vec <=> '[1,0,0]'::pdb.vector ASC NULLS FIRST, c.id, p.pk
      LIMIT 8$$,
    ARRAY['ParadeDB Join Scan', 'VectorScoreExec:', 'mode=exact'],
    ARRAY['VectorClusterScan:']
);

SELECT vtp_assert_case(
    'secondary_vector_sort_key',
    '',
    $$SELECT c.id, p.pk
      FROM vtp_children c
      JOIN vtp_parents p ON p.id = c.parent_id
      WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all()
      ORDER BY p.category ASC, c.vec <=> '[1,0,0]'::pdb.vector ASC, c.id, p.pk
      LIMIT 12$$,
    ARRAY['ParadeDB Join Scan', 'VectorScoreExec:', 'mode=exact'],
    ARRAY['VectorClusterScan:']
);

SELECT vtp_assert_case(
    'unbounded_no_limit_with_nulls',
    '',
    $$WITH ranked AS MATERIALIZED (
          SELECT c.id, p.pk
          FROM vtp_children c
          JOIN vtp_parents p ON p.id = c.parent_id
          WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all() AND p.id = 6
          ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, c.id, p.pk
      )
      SELECT id, pk FROM ranked$$,
    ARRAY['ParadeDB Join Scan', 'VectorScoreExec:', 'mode=exact'],
    ARRAY['VectorClusterScan:']
);

SELECT vtp_assert_case(
    'bm25_score_projected_with_vector_order',
    '',
    $$SELECT c.id, round(pdb.score(c.id)::numeric, 3)::int
      FROM vtp_children c
      JOIN vtp_parents p ON p.id = c.parent_id
      WHERE c.body @@@ 'vector search' AND p.id @@@ pdb.all() AND p.category = 'alpha'
      ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, c.id, p.pk
      LIMIT 6$$,
    ARRAY['ParadeDB Join Scan', 'VectorScoreExec:', 'mode=exact'],
    ARRAY['VectorClusterScan:']
);

SELECT vtp_assert_case(
    'bm25_score_tie_breaker_same_table',
    '',
    $$SELECT c.id, p.pk
      FROM vtp_children c
      JOIN vtp_parents p ON p.id = c.parent_id
      WHERE c.body @@@ 'vector search' AND p.id @@@ pdb.all() AND p.category = 'alpha'
      ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, pdb.score(c.id) DESC, c.id, p.pk
      LIMIT 6$$,
    ARRAY['ParadeDB Join Scan', 'VectorScoreExec:', 'mode=exact'],
    ARRAY['VectorClusterScan:']
);

SELECT vtp_assert_case(
    'window_function_over_vector_order',
    '',
    $$SELECT c.id, (COUNT(*) OVER ())::int
      FROM vtp_children c
      JOIN vtp_parents p ON p.id = c.parent_id
      WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all() AND p.category = 'alpha'
      ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, c.id, p.pk
      LIMIT 6$$,
    ARRAY['ParadeDB Join Scan', 'VectorScoreExec:', 'mode=exact'],
    ARRAY['VectorClusterScan:']
);

SELECT vtp_assert_case(
    'nullable_right_side_left_join_nulls_last',
    '',
    $$SELECT p.pk, c.id
      FROM vtp_parents p
      LEFT JOIN vtp_children c ON p.id = c.parent_id AND c.id @@@ pdb.all()
      WHERE p.id @@@ pdb.all() AND p.id IN (3, 99)
      ORDER BY c.vec <=> '[1,0,0]'::pdb.vector ASC NULLS LAST, p.pk, c.id
      LIMIT 15$$,
    ARRAY['ParadeDB Join Scan', 'VectorScoreExec:', 'mode=exact'],
    ARRAY['VectorClusterScan:']
);

SELECT vtp_assert_case(
    'nullable_right_side_left_join_nulls_first',
    '',
    $$SELECT p.pk, c.id
      FROM vtp_parents p
      LEFT JOIN vtp_children c ON p.id = c.parent_id AND c.id @@@ pdb.all()
      WHERE p.id @@@ pdb.all() AND p.id IN (3, 99)
      ORDER BY c.vec <=> '[1,0,0]'::pdb.vector ASC NULLS FIRST, p.pk, c.id
      LIMIT 15$$,
    ARRAY['ParadeDB Join Scan', 'VectorScoreExec:', 'mode=exact'],
    ARRAY['VectorClusterScan:']
);

-- =====================================================================
-- 3. Parallel MPP & DSM-shared VectorRouter matrix
-- =====================================================================

SET paradedb.vector_clustering_threshold = 30;
SET paradedb.enable_range_partitioned_join = on;
SET max_parallel_workers = 8;
SET min_parallel_table_scan_size = 0;
SET parallel_setup_cost = 0;
SET parallel_tuple_cost = 0;

CREATE TABLE vtp_mpp_p (id int PRIMARY KEY, tenant_id int NOT NULL, category text NOT NULL);
INSERT INTO vtp_mpp_p
SELECT g, 1 + (g % 2), CASE WHEN g % 2 = 0 THEN 'alpha' ELSE 'beta' END
FROM generate_series(1, 30) g;

CREATE TABLE vtp_mpp_c (
    id int PRIMARY KEY,
    tenant_id int NOT NULL,
    parent_id int NOT NULL,
    vec pdb.vector(3) NOT NULL
);
INSERT INTO vtp_mpp_c
SELECT g, 1 + (g % 2), 1 + (g % 30),
       ARRAY[((g % 13) + 1)::real, ((g % 7) + 1)::real, ((g % 5) + 1)::real]::pdb.vector
FROM generate_series(1, 180) g;
INSERT INTO vtp_mpp_c
SELECT g, 1 + (g % 2), 1 + (g % 30),
       ARRAY[((g % 11) + 1)::real, ((g % 5) + 1)::real, ((g % 3) + 1)::real]::pdb.vector
FROM generate_series(181, 360) g;

SET max_parallel_maintenance_workers = 0;
CREATE INDEX vtp_mpp_p_idx ON vtp_mpp_p
    USING paradedb (id, tenant_id, (category::pdb.literal))
    WITH (target_segment_count = 3, partition_by = 'id');
CREATE INDEX vtp_mpp_c_idx ON vtp_mpp_c
    USING paradedb (id, tenant_id, parent_id, vec pdb.vector_cosine_ops)
    WITH (target_segment_count = 3, partition_by = 'parent_id');
RESET max_parallel_maintenance_workers;
ANALYZE vtp_mpp_p, vtp_mpp_c;

-- Verify parallel MPP with both leader_participation = on and off.
SET max_parallel_workers_per_gather = 2;

SET parallel_leader_participation = on;
SELECT vtp_assert_case(
    'mpp_two_pass_co_partitioned_leader_on',
    $$SET paradedb.vector_join_probe_mode = 'two_pass';$$,
    $$SELECT c.id, p.id
      FROM vtp_mpp_c c JOIN vtp_mpp_p p ON p.id = c.parent_id
      WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all() AND p.category = 'alpha'
      ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, c.id, p.id
      LIMIT 8$$,
    ARRAY['VectorClusterScan:', 'VectorScoreExec:']
);
SELECT vtp_assert_case(
    'mpp_two_pass_composite_leader_on',
    $$SET paradedb.vector_join_probe_mode = 'auto';$$,
    $$SELECT c.id, p.id
      FROM vtp_mpp_c c JOIN vtp_mpp_p p ON p.id = c.parent_id AND p.tenant_id = c.tenant_id
      WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all() AND p.category = 'alpha'
      ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, c.id, p.id
      LIMIT 8$$,
    ARRAY['VectorClusterScan:', 'VectorScoreExec:']
);
SELECT vtp_assert_case(
    'mpp_lazy_topk_dsm_router_leader_on',
    $$SET paradedb.vector_join_probe_mode = 'lazy_topk';$$,
    $$SELECT c.id, p.id
      FROM vtp_mpp_c c JOIN vtp_mpp_p p ON p.id = c.parent_id
      WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all() AND p.category = 'alpha'
      ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, c.id
      LIMIT 8$$,
    ARRAY['PgSearchScan:', 'lazy_sort='],
    ARRAY['VectorClusterScan:']
);

SET parallel_leader_participation = off;
SELECT vtp_assert_case(
    'mpp_two_pass_co_partitioned_leader_off',
    $$SET paradedb.vector_join_probe_mode = 'two_pass';$$,
    $$SELECT c.id, p.id
      FROM vtp_mpp_c c JOIN vtp_mpp_p p ON p.id = c.parent_id
      WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all() AND p.category = 'alpha'
      ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, c.id, p.id
      LIMIT 8$$,
    ARRAY['VectorClusterScan:', 'VectorScoreExec:']
);
SELECT vtp_assert_case(
    'mpp_two_pass_composite_leader_off',
    $$SET paradedb.vector_join_probe_mode = 'auto';$$,
    $$SELECT c.id, p.id
      FROM vtp_mpp_c c JOIN vtp_mpp_p p ON p.id = c.parent_id AND p.tenant_id = c.tenant_id
      WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all() AND p.category = 'alpha'
      ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, c.id, p.id
      LIMIT 8$$,
    ARRAY['VectorClusterScan:', 'VectorScoreExec:']
);
SELECT vtp_assert_case(
    'mpp_lazy_topk_dsm_router_leader_off',
    $$SET paradedb.vector_join_probe_mode = 'lazy_topk';$$,
    $$SELECT c.id, p.id
      FROM vtp_mpp_c c JOIN vtp_mpp_p p ON p.id = c.parent_id
      WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all() AND p.category = 'alpha'
      ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, c.id
      LIMIT 8$$,
    ARRAY['PgSearchScan:', 'lazy_sort='],
    ARRAY['VectorClusterScan:']
);

-- Hash-partitioned MPP two-pass vector joins (`PartitionMode::Partitioned` across
-- `NetworkShuffleExec`, with cross-stage `VectorScoreExec` / `SegmentedTopKExec` `T`
-- propagation and remote build dynamic filter completion).
SET paradedb.enable_range_partitioned_join = off;
SET paradedb.hash_join_single_partition_threshold_rows = 0;

SET parallel_leader_participation = on;
SELECT vtp_assert_case(
    'mpp_two_pass_hash_partitioned_leader_on',
    $$SET paradedb.vector_join_probe_mode = 'two_pass';$$,
    $$SELECT c.id, p.id
      FROM vtp_mpp_c c JOIN vtp_mpp_p p ON p.id = c.parent_id
      WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all() AND p.category = 'alpha'
      ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, c.id, p.id
      LIMIT 8$$,
    ARRAY['VectorClusterScan:', 'VectorScoreExec:', 'mode=Partitioned', 'NetworkShuffleExec']
);
SELECT vtp_assert_case(
    'mpp_two_pass_hash_partitioned_empty_build',
    $$SET paradedb.vector_join_probe_mode = 'two_pass';$$,
    $$SELECT c.id, p.id
      FROM vtp_mpp_c c JOIN vtp_mpp_p p ON p.id = c.parent_id
      WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all() AND p.category = 'nonexistent'
      ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, c.id, p.id
      LIMIT 8$$,
    ARRAY['VectorClusterScan:', 'VectorScoreExec:', 'mode=Partitioned', 'NetworkShuffleExec']
);
SELECT vtp_assert_case(
    'mpp_two_pass_hash_partitioned_cross_table_tie_breaker',
    $$SET paradedb.vector_join_probe_mode = 'two_pass';$$,
    $$SELECT c.id, p.id
      FROM vtp_mpp_c c JOIN vtp_mpp_p p ON p.id = c.parent_id
      WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all()
      ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, p.category ASC, c.id ASC, p.id ASC
      LIMIT 8$$,
    ARRAY['VectorClusterScan:', 'VectorScoreExec:', 'mode=Partitioned', 'NetworkShuffleExec']
);

SET parallel_leader_participation = off;
SELECT vtp_assert_case(
    'mpp_two_pass_hash_partitioned_leader_off',
    $$SET paradedb.vector_join_probe_mode = 'two_pass';$$,
    $$SELECT c.id, p.id
      FROM vtp_mpp_c c JOIN vtp_mpp_p p ON p.id = c.parent_id
      WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all() AND p.category = 'alpha'
      ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, c.id, p.id
      LIMIT 8$$,
    ARRAY['VectorClusterScan:', 'VectorScoreExec:', 'mode=Partitioned', 'NetworkShuffleExec']
);

RESET paradedb.hash_join_single_partition_threshold_rows;
SET paradedb.enable_range_partitioned_join = on;

-- Parallel BaseScan vector Top-K using unified `vector_routing_slots[0]` with leader off/on.
DO $$
DECLARE
    serial_rows text;
    par_rows text;
    plan_text text;
    line text;
    lp text;
BEGIN
    PERFORM set_config('max_parallel_workers_per_gather', '0', true);
    SELECT json_agg(t)::text INTO serial_rows FROM (
        SELECT id, parent_id FROM vtp_mpp_c
        WHERE id @@@ pdb.all()
        ORDER BY vec <=> '[1,0,0]'::pdb.vector, id
        LIMIT 8
    ) t;

    FOREACH lp IN ARRAY ARRAY['on', 'off'] LOOP
        PERFORM set_config('max_parallel_workers_per_gather', '2', true);
        PERFORM set_config('parallel_leader_participation', lp, true);

        plan_text := '';
        FOR line IN EXECUTE $q$
            EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, BUFFERS OFF, SUMMARY OFF)
            SELECT id, parent_id FROM vtp_mpp_c
            WHERE id @@@ pdb.all()
            ORDER BY vec <=> '[1,0,0]'::pdb.vector, id
            LIMIT 8
        $q$ LOOP
            plan_text := plan_text || line || E'\n';
        END LOOP;

        IF position('Vector Search:' IN plan_text) = 0 THEN
            RAISE EXCEPTION 'parallel BaseScan (leader=%) missing Vector Search:\n%', lp, plan_text;
        END IF;

        SELECT json_agg(t)::text INTO par_rows FROM (
            SELECT id, parent_id FROM vtp_mpp_c
            WHERE id @@@ pdb.all()
            ORDER BY vec <=> '[1,0,0]'::pdb.vector, id
            LIMIT 8
        ) t;

        IF par_rows IS DISTINCT FROM serial_rows THEN
            RAISE EXCEPTION 'parallel BaseScan (leader=%) diverged:\nexpected: %\nactual: %', lp, serial_rows, par_rows;
        END IF;
    END LOOP;
END;
$$;

RESET max_parallel_workers_per_gather;
RESET parallel_leader_participation;
RESET min_parallel_table_scan_size;
RESET parallel_setup_cost;
RESET parallel_tuple_cost;
RESET paradedb.global_mutable_segment_rows;
RESET paradedb.vector_clustering_threshold;
RESET paradedb.vector_cluster_max_probe;
RESET paradedb.enable_join_custom_scan;
RESET paradedb.enable_range_partitioned_join;

DROP FUNCTION vtp_assert_case(text, text, text, text[], text[]);
DROP TABLE vtp_children, vtp_parents, vtp_mpp_c, vtp_mpp_p;
