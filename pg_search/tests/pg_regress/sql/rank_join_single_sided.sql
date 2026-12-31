-- Regression tests for single-sided non-score fast-field column ordering in RankJoinExec
-- (2-way and 3-way joins across all table positions, ASC/DESC, and NULL handling).

CREATE EXTENSION IF NOT EXISTS pg_search;
SET max_parallel_workers_per_gather = 0;
SET paradedb.enable_custom_scan = on;
SET paradedb.enable_join_custom_scan = on;
SET paradedb.enable_rank_join = on;
SET paradedb.rank_join_min_rows = 0;

DROP TABLE IF EXISTS rj_comments CASCADE;
DROP TABLE IF EXISTS rj_posts CASCADE;
DROP TABLE IF EXISTS rj_users CASCADE;

CREATE TABLE rj_users (
    id INT PRIMARY KEY,
    bio TEXT NOT NULL,
    reputation INT
) WITH (autovacuum_enabled = false);

CREATE TABLE rj_posts (
    id INT PRIMARY KEY,
    user_id INT NOT NULL,
    title TEXT NOT NULL,
    views INT
) WITH (autovacuum_enabled = false);

CREATE TABLE rj_comments (
    id INT PRIMARY KEY,
    post_id INT NOT NULL,
    body TEXT NOT NULL,
    upvotes INT
) WITH (autovacuum_enabled = false);

CREATE INDEX rj_users_bm25 ON rj_users USING paradedb (id, bio, reputation);
CREATE INDEX rj_posts_bm25 ON rj_posts USING paradedb (id, user_id, title, views);
CREATE INDEX rj_comments_bm25 ON rj_comments USING paradedb (id, post_id, body, upvotes);

SET paradedb.global_mutable_segment_rows = 0;

INSERT INTO rj_users
SELECT i,
       CASE WHEN i % 2 = 0 THEN 'rust database search' ELSE 'postgres indexing' END,
       CASE WHEN i % 10 = 0 THEN NULL ELSE (i * 37) % 100 - 20 END
FROM generate_series(1, 25) i;
INSERT INTO rj_users
SELECT i,
       CASE WHEN i % 2 = 0 THEN 'rust database search' ELSE 'postgres indexing' END,
       CASE WHEN i % 10 = 0 THEN NULL ELSE (i * 37) % 100 - 20 END
FROM generate_series(26, 50) i;

INSERT INTO rj_posts
SELECT i,
       ((i * 7) % 50) + 1,
       CASE WHEN i % 3 = 0 THEN 'fast columnar query' ELSE 'bm25 ranking' END,
       CASE WHEN i % 12 = 0 THEN NULL ELSE (i * 53) % 200 - 50 END
FROM generate_series(1, 50) i;
INSERT INTO rj_posts
SELECT i,
       ((i * 7) % 50) + 1,
       CASE WHEN i % 3 = 0 THEN 'fast columnar query' ELSE 'bm25 ranking' END,
       CASE WHEN i % 12 = 0 THEN NULL ELSE (i * 53) % 200 - 50 END
FROM generate_series(51, 100) i;

INSERT INTO rj_comments
SELECT i,
       ((i * 11) % 100) + 1,
       CASE WHEN i % 4 != 0 THEN 'helpful comment' ELSE 'great post' END,
       CASE WHEN i % 15 = 0 THEN NULL ELSE (i * 71) % 300 - 100 END
FROM generate_series(1, 75) i;
INSERT INTO rj_comments
SELECT i,
       ((i * 11) % 100) + 1,
       CASE WHEN i % 4 != 0 THEN 'helpful comment' ELSE 'great post' END,
       CASE WHEN i % 15 = 0 THEN NULL ELSE (i * 71) % 300 - 100 END
FROM generate_series(76, 150) i;

RESET paradedb.global_mutable_segment_rows;
ANALYZE rj_users, rj_posts, rj_comments;

-- ============================================================
-- Test 1: 3-table join ordered by 1st table (u.reputation DESC NULLS LAST)
-- Shape: Inner RankJoinExec(u [SA], p [RA]) -> Outer RankJoinExec(inner [SA], c [RA])
-- ============================================================
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT u.id AS u_id, p.id AS p_id, c.id AS c_id, u.reputation
FROM rj_users u
JOIN rj_posts p ON u.id = p.user_id
JOIN rj_comments c ON p.id = c.post_id
WHERE u.bio @@@ 'rust' AND p.title @@@ 'bm25' AND c.body @@@ 'helpful'
ORDER BY u.reputation DESC NULLS LAST, u.id ASC, p.id ASC, c.id ASC
LIMIT 5;

SELECT u.id AS u_id, p.id AS p_id, c.id AS c_id, u.reputation
FROM rj_users u
JOIN rj_posts p ON u.id = p.user_id
JOIN rj_comments c ON p.id = c.post_id
WHERE u.bio @@@ 'rust' AND p.title @@@ 'bm25' AND c.body @@@ 'helpful'
ORDER BY u.reputation DESC NULLS LAST, u.id ASC, p.id ASC, c.id ASC
LIMIT 5;

-- ============================================================
-- Test 2: 3-table join ordered by 2nd table (p.views ASC NULLS LAST)
-- Shape: Inner RankJoinExec(u [RA], p [SA]) -> Outer RankJoinExec(inner [SA], c [RA])
-- ============================================================
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT u.id AS u_id, p.id AS p_id, c.id AS c_id, p.views
FROM rj_users u
JOIN rj_posts p ON u.id = p.user_id
JOIN rj_comments c ON p.id = c.post_id
WHERE u.bio @@@ 'rust' AND p.title @@@ 'bm25' AND c.body @@@ 'helpful'
ORDER BY p.views ASC NULLS LAST, u.id ASC, p.id ASC, c.id ASC
LIMIT 5;

SELECT u.id AS u_id, p.id AS p_id, c.id AS c_id, p.views
FROM rj_users u
JOIN rj_posts p ON u.id = p.user_id
JOIN rj_comments c ON p.id = c.post_id
WHERE u.bio @@@ 'rust' AND p.title @@@ 'bm25' AND c.body @@@ 'helpful'
ORDER BY p.views ASC NULLS LAST, u.id ASC, p.id ASC, c.id ASC
LIMIT 5;

-- ============================================================
-- Test 3: 3-table join ordered by 3rd table (c.upvotes DESC NULLS FIRST)
-- Shape: Outer RankJoinExec(Inner RankJoinExec(u [RA], p [RA]) [cascading RA], c [SA])
-- ============================================================
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT u.id AS u_id, p.id AS p_id, c.id AS c_id, c.upvotes
FROM rj_users u
JOIN rj_posts p ON u.id = p.user_id
JOIN rj_comments c ON p.id = c.post_id
WHERE u.bio @@@ 'rust' AND p.title @@@ 'bm25' AND c.body @@@ 'helpful'
ORDER BY c.upvotes DESC NULLS FIRST, u.id ASC, p.id ASC, c.id ASC
LIMIT 5;

SELECT u.id AS u_id, p.id AS p_id, c.id AS c_id, c.upvotes
FROM rj_users u
JOIN rj_posts p ON u.id = p.user_id
JOIN rj_comments c ON p.id = c.post_id
WHERE u.bio @@@ 'rust' AND p.title @@@ 'bm25' AND c.body @@@ 'helpful'
ORDER BY c.upvotes DESC NULLS FIRST, u.id ASC, p.id ASC, c.id ASC
LIMIT 5;

-- Verify identical results with RankJoin disabled (HashJoinExec baseline)
SET paradedb.enable_rank_join = off;

SELECT u.id AS u_id, p.id AS p_id, c.id AS c_id, u.reputation
FROM rj_users u
JOIN rj_posts p ON u.id = p.user_id
JOIN rj_comments c ON p.id = c.post_id
WHERE u.bio @@@ 'rust' AND p.title @@@ 'bm25' AND c.body @@@ 'helpful'
ORDER BY u.reputation DESC NULLS LAST, u.id ASC, p.id ASC, c.id ASC
LIMIT 5;

SELECT u.id AS u_id, p.id AS p_id, c.id AS c_id, p.views
FROM rj_users u
JOIN rj_posts p ON u.id = p.user_id
JOIN rj_comments c ON p.id = c.post_id
WHERE u.bio @@@ 'rust' AND p.title @@@ 'bm25' AND c.body @@@ 'helpful'
ORDER BY p.views ASC NULLS LAST, u.id ASC, p.id ASC, c.id ASC
LIMIT 5;

SELECT u.id AS u_id, p.id AS p_id, c.id AS c_id, c.upvotes
FROM rj_users u
JOIN rj_posts p ON u.id = p.user_id
JOIN rj_comments c ON p.id = c.post_id
WHERE u.bio @@@ 'rust' AND p.title @@@ 'bm25' AND c.body @@@ 'helpful'
ORDER BY c.upvotes DESC NULLS FIRST, u.id ASC, p.id ASC, c.id ASC
LIMIT 5;

-- ============================================================
-- Test 4: With MPP enabled, verify that disabling RankJoin uses MPP (DistributedExec),
-- whereas enabling RankJoin requires a single df-d task (Maximum(1)), preventing MPP
-- distribution so in-memory dynamic filters work.
-- ============================================================
SET paradedb.mpp_min_rows = 0;
SET max_parallel_workers_per_gather = 3;
SET max_parallel_workers = 8;
SET min_parallel_table_scan_size = 0;
SET parallel_setup_cost = 0;
SET parallel_tuple_cost = 0;

-- Baseline with RankJoin disabled: plans DistributedExec across the 2 segments
SET paradedb.enable_rank_join = off;

EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT u.id AS u_id, p.id AS p_id, c.id AS c_id, u.reputation
FROM rj_users u
JOIN rj_posts p ON u.id = p.user_id
JOIN rj_comments c ON p.id = c.post_id
WHERE u.bio @@@ 'rust' AND p.title @@@ 'bm25' AND c.body @@@ 'helpful'
ORDER BY u.reputation DESC NULLS LAST, u.id ASC, p.id ASC, c.id ASC
LIMIT 5;

SELECT u.id AS u_id, p.id AS p_id, c.id AS c_id, u.reputation
FROM rj_users u
JOIN rj_posts p ON u.id = p.user_id
JOIN rj_comments c ON p.id = c.post_id
WHERE u.bio @@@ 'rust' AND p.title @@@ 'bm25' AND c.body @@@ 'helpful'
ORDER BY u.reputation DESC NULLS LAST, u.id ASC, p.id ASC, c.id ASC
LIMIT 5;

-- With RankJoin enabled: plans single-task RankJoinExec (no DistributedExec)
SET paradedb.enable_rank_join = on;

EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT u.id AS u_id, p.id AS p_id, c.id AS c_id, u.reputation
FROM rj_users u
JOIN rj_posts p ON u.id = p.user_id
JOIN rj_comments c ON p.id = c.post_id
WHERE u.bio @@@ 'rust' AND p.title @@@ 'bm25' AND c.body @@@ 'helpful'
ORDER BY u.reputation DESC NULLS LAST, u.id ASC, p.id ASC, c.id ASC
LIMIT 5;

SELECT u.id AS u_id, p.id AS p_id, c.id AS c_id, u.reputation
FROM rj_users u
JOIN rj_posts p ON u.id = p.user_id
JOIN rj_comments c ON p.id = c.post_id
WHERE u.bio @@@ 'rust' AND p.title @@@ 'bm25' AND c.body @@@ 'helpful'
ORDER BY u.reputation DESC NULLS LAST, u.id ASC, p.id ASC, c.id ASC
LIMIT 5;

-- ============================================================
-- Test 5: 3-table disjunctive (OR) join ordered by 3rd table (c.upvotes DESC NULLS LAST)
-- Shape: ScanMode::Tagged leaves + single-sided RankJoinExec with root JoinFilter
-- ============================================================
SET max_parallel_workers_per_gather = 0;
SET paradedb.enable_rank_join = on;

EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT u.id AS u_id, p.id AS p_id, c.id AS c_id, c.upvotes
FROM rj_users u
JOIN rj_posts p ON u.id = p.user_id
JOIN rj_comments c ON p.id = c.post_id
WHERE u.bio @@@ 'rust' OR p.title @@@ 'bm25' OR c.body @@@ 'helpful'
ORDER BY c.upvotes DESC NULLS LAST, u.id ASC, p.id ASC, c.id ASC
LIMIT 5;

SELECT u.id AS u_id, p.id AS p_id, c.id AS c_id, c.upvotes
FROM rj_users u
JOIN rj_posts p ON u.id = p.user_id
JOIN rj_comments c ON p.id = c.post_id
WHERE u.bio @@@ 'rust' OR p.title @@@ 'bm25' OR c.body @@@ 'helpful'
ORDER BY c.upvotes DESC NULLS LAST, u.id ASC, p.id ASC, c.id ASC
LIMIT 5;

-- Verify identical results with RankJoin disabled (HashJoinExec baseline)
SET paradedb.enable_rank_join = off;

SELECT u.id AS u_id, p.id AS p_id, c.id AS c_id, c.upvotes
FROM rj_users u
JOIN rj_posts p ON u.id = p.user_id
JOIN rj_comments c ON p.id = c.post_id
WHERE u.bio @@@ 'rust' OR p.title @@@ 'bm25' OR c.body @@@ 'helpful'
ORDER BY c.upvotes DESC NULLS LAST, u.id ASC, p.id ASC, c.id ASC
LIMIT 5;

-- ============================================================
-- Test 6: RankJoinRule expression shapes and eligibility gates
--
-- When RankJoinRule falls back to HashJoinExec, EXPLAIN emits a WARNING saying why.
-- ============================================================
SET paradedb.enable_rank_join = on;
SET paradedb.rank_join_min_rows = 0;
SET paradedb.planner_warnings = 'warning';

-- 6a: Weighted additive score expression -> plans RankJoinExec
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT u.id AS u_id, p.id AS p_id
FROM rj_users u
JOIN rj_posts p ON u.id = p.user_id
WHERE u.bio @@@ 'rust' AND p.title @@@ 'bm25'
ORDER BY 2.0 * pdb.score(u.id) + 3.0 * pdb.score(p.id) DESC
LIMIT 5;

-- 6b: Non-constant multiplicative score expression -> declines to HashJoinExec
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT u.id AS u_id, p.id AS p_id
FROM rj_users u
JOIN rj_posts p ON u.id = p.user_id
WHERE u.bio @@@ 'rust' AND p.title @@@ 'bm25'
ORDER BY pdb.score(u.id) * pdb.score(p.id) DESC
LIMIT 5;

-- 6c: Gate 1 rejection (constant-score pdb.all() leg in two-sided score sum) -> HashJoinExec
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT u.id AS u_id, p.id AS p_id
FROM rj_users u
JOIN rj_posts p ON u.id = p.user_id
WHERE u.id @@@ pdb.all() AND p.title @@@ 'bm25'
ORDER BY pdb.score(u.id) + pdb.score(p.id) DESC
LIMIT 5;

-- 6d: Gate 2 rejection (100x boost imbalance between scored legs) -> HashJoinExec
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT u.id AS u_id, p.id AS p_id
FROM rj_users u
JOIN rj_posts p ON u.id = p.user_id
WHERE u.bio @@@ 'rust'::pdb.boost(100) AND p.title @@@ 'bm25'
ORDER BY pdb.score(u.id) + pdb.score(p.id) DESC
LIMIT 5;

-- 6d-multi: Gate 2 (`SCORE_BALANCE_THRESHOLD = 0.20`) with multi-branch OR on one side.
--
-- Across `disjunct_queries` (`ScanMode::Disjunctive`) and `SearchQueryInput::Boolean.should`,
-- a matching document only needs to satisfy one disjunct, so `score_max` takes the maximum
-- branch scale rather than summing `1.0` per branch. Both 5 and 6+ unboosted OR branches
-- on `p` paired with 1 branch on `u` pass Gate 2 and plan `RankJoinExec`.

-- 5 OR branches on `p` vs 1 on `u` -> RankJoinExec
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT u.id AS u_id, p.id AS p_id
FROM rj_users u
JOIN rj_posts p ON u.id = p.user_id
WHERE u.bio @@@ 'rust'
   OR p.title @@@ 'bm25'
   OR p.title @@@ 'ranking'
   OR p.title @@@ 'fast'
   OR p.title @@@ 'columnar'
   OR p.title @@@ 'query'
ORDER BY pdb.score(u.id) + pdb.score(p.id) DESC, u.id ASC, p.id ASC
LIMIT 5;

-- 6 OR branches on `p` vs 1 on `u` -> RankJoinExec
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT u.id AS u_id, p.id AS p_id
FROM rj_users u
JOIN rj_posts p ON u.id = p.user_id
WHERE u.bio @@@ 'rust'
   OR p.title @@@ 'bm25'
   OR p.title @@@ 'ranking'
   OR p.title @@@ 'fast'
   OR p.title @@@ 'columnar'
   OR p.title @@@ 'query'
   OR p.title @@@ 'extra'
ORDER BY pdb.score(u.id) + pdb.score(p.id) DESC, u.id ASC, p.id ASC
LIMIT 5;

-- Same 6 OR branches on `p` with a 2x weight on `u` in ORDER BY -> RankJoinExec
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT u.id AS u_id, p.id AS p_id
FROM rj_users u
JOIN rj_posts p ON u.id = p.user_id
WHERE u.bio @@@ 'rust'
   OR p.title @@@ 'bm25'
   OR p.title @@@ 'ranking'
   OR p.title @@@ 'fast'
   OR p.title @@@ 'columnar'
   OR p.title @@@ 'query'
   OR p.title @@@ 'extra'
ORDER BY 2.0 * pdb.score(u.id) + pdb.score(p.id) DESC, u.id ASC, p.id ASC
LIMIT 5;

-- 6e: Single-sided score sort over cross-table OR -> rejected (HashJoinExec)
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT u.id AS u_id, p.id AS p_id
FROM rj_users u
JOIN rj_posts p ON u.id = p.user_id
WHERE u.bio @@@ 'rust' OR p.title @@@ 'bm25'
ORDER BY pdb.score(u.id) DESC
LIMIT 5;

-- 6f: Gate 3 unscored RA selectivity (< 0.08 uses HashJoinExec(fetch=K) over lazy_sort probe vs >= 0.08 uses RankJoinExec when rank_join_min_rows > 0)
SET paradedb.rank_join_min_rows = 1;

-- Selective build side (u.id <= 1 matches 1/50 = 0.02 < 0.08) with fast-field sort -> HashJoinExec(fetch=5) + lazy_sort probe
EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, BUFFERS OFF, SUMMARY OFF)
SELECT u.id AS u_id, p.id AS p_id
FROM rj_users u
JOIN rj_posts p ON u.id = p.user_id
WHERE u.id <= 1 AND p.title @@@ 'bm25'
ORDER BY p.views DESC NULLS LAST, p.id ASC
LIMIT 5;

SELECT u.id AS u_id, p.id AS p_id
FROM rj_users u
JOIN rj_posts p ON u.id = p.user_id
WHERE u.id <= 1 AND p.title @@@ 'bm25'
ORDER BY p.views DESC NULLS LAST, p.id ASC
LIMIT 5;

-- Selective build side (u.id <= 1 matches 1/50 = 0.02 < 0.08) with BM25 score sort -> HashJoinExec(fetch=5) + lazy_sort probe
EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, BUFFERS OFF, SUMMARY OFF)
SELECT u.id AS u_id, p.id AS p_id
FROM rj_users u
JOIN rj_posts p ON u.id = p.user_id
WHERE u.id <= 1 AND p.title @@@ 'bm25'
ORDER BY pdb.score(p.id) DESC, p.id ASC
LIMIT 5;

SELECT u.id AS u_id, p.id AS p_id
FROM rj_users u
JOIN rj_posts p ON u.id = p.user_id
WHERE u.id <= 1 AND p.title @@@ 'bm25'
ORDER BY pdb.score(p.id) DESC, p.id ASC
LIMIT 5;

-- Same query with build size above `hash_join_inlist_max_distinct_values` (= 0) -> still plans
-- HashJoinExec(fetch=5) over lazy_sort probe with HashTableLookupExpr pushdown
SET paradedb.hash_join_inlist_max_distinct_values = 0;

EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, BUFFERS OFF, SUMMARY OFF)
SELECT u.id AS u_id, p.id AS p_id
FROM rj_users u
JOIN rj_posts p ON u.id = p.user_id
WHERE u.id <= 1 AND p.title @@@ 'bm25'
ORDER BY pdb.score(p.id) DESC, p.id ASC
LIMIT 5;

SELECT u.id AS u_id, p.id AS p_id
FROM rj_users u
JOIN rj_posts p ON u.id = p.user_id
WHERE u.id <= 1 AND p.title @@@ 'bm25'
ORDER BY pdb.score(p.id) DESC, p.id ASC
LIMIT 5;

RESET paradedb.hash_join_inlist_max_distinct_values;

-- Non-selective RA side (u.bio @@@ 'rust' matches 25/50 = 0.50 >= 0.08) -> RankJoinExec
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT u.id AS u_id, p.id AS p_id
FROM rj_users u
JOIN rj_posts p ON u.id = p.user_id
WHERE u.bio @@@ 'rust' AND p.title @@@ 'bm25'
ORDER BY p.views DESC NULLS LAST
LIMIT 5;

-- 6g: Disjunctive (cross-table OR) two-sided score join with a per-table pushdown filter.
--
-- When a cross-table OR (`u.bio @@@ 'rust' OR p.title @@@ 'bm25'`) is combined with a
-- single-table pushdown filter on one input (e.g. `p.user_id = ANY(...)` or `p.views >= 0`),
-- `with_elided_disjunctive_tags` preserves `base_query` on `ScanMode::Disjunctive` so
-- `RankJoinExec` still plans and intersects the disjunct union with `base_query`.
SET paradedb.rank_join_min_rows = 0;

-- Baseline without a per-table filter (`base_query = All`) -> plans RankJoinExec
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT u.id AS u_id, p.id AS p_id
FROM rj_users u
JOIN rj_posts p ON u.id = p.user_id
WHERE u.bio @@@ 'rust' OR p.title @@@ 'bm25'
ORDER BY pdb.score(u.id) + pdb.score(p.id) DESC, u.id ASC, p.id ASC
LIMIT 5;

-- With a per-table TermSet filter (`p.user_id = ANY(...)`) pushed into `p`'s `base_query` -> plans RankJoinExec
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT u.id AS u_id, p.id AS p_id
FROM rj_users u
JOIN rj_posts p ON u.id = p.user_id
WHERE (u.bio @@@ 'rust' OR p.title @@@ 'bm25')
  AND p.user_id = ANY(ARRAY[2, 4, 6])
ORDER BY pdb.score(u.id) + pdb.score(p.id) DESC, u.id ASC, p.id ASC
LIMIT 5;

SELECT u.id AS u_id, p.id AS p_id
FROM rj_users u
JOIN rj_posts p ON u.id = p.user_id
WHERE (u.bio @@@ 'rust' OR p.title @@@ 'bm25')
  AND p.user_id = ANY(ARRAY[2, 4, 6])
ORDER BY pdb.score(u.id) + pdb.score(p.id) DESC, u.id ASC, p.id ASC
LIMIT 5;

-- With a per-table Range filter (`p.views >= 0`) pushed into `p`'s `base_query` -> plans RankJoinExec
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT u.id AS u_id, p.id AS p_id
FROM rj_users u
JOIN rj_posts p ON u.id = p.user_id
WHERE (u.bio @@@ 'rust' OR p.title @@@ 'bm25')
  AND p.views >= 0
ORDER BY pdb.score(u.id) + pdb.score(p.id) DESC, u.id ASC, p.id ASC
LIMIT 5;

SELECT u.id AS u_id, p.id AS p_id
FROM rj_users u
JOIN rj_posts p ON u.id = p.user_id
WHERE (u.bio @@@ 'rust' OR p.title @@@ 'bm25')
  AND p.views >= 0
ORDER BY pdb.score(u.id) + pdb.score(p.id) DESC, u.id ASC, p.id ASC
LIMIT 5;

-- Verify identical results with RankJoin disabled (HashJoinExec baseline)
SET paradedb.enable_rank_join = off;

SELECT u.id AS u_id, p.id AS p_id
FROM rj_users u
JOIN rj_posts p ON u.id = p.user_id
WHERE (u.bio @@@ 'rust' OR p.title @@@ 'bm25')
  AND p.user_id = ANY(ARRAY[2, 4, 6])
ORDER BY pdb.score(u.id) + pdb.score(p.id) DESC, u.id ASC, p.id ASC
LIMIT 5;

SELECT u.id AS u_id, p.id AS p_id
FROM rj_users u
JOIN rj_posts p ON u.id = p.user_id
WHERE (u.bio @@@ 'rust' OR p.title @@@ 'bm25')
  AND p.views >= 0
ORDER BY pdb.score(u.id) + pdb.score(p.id) DESC, u.id ASC, p.id ASC
LIMIT 5;

SET paradedb.enable_rank_join = on;
RESET paradedb.planner_warnings;

-- ============================================================
-- Test 7: MPP range co-partitioned RankJoinExec
-- - Single-stage co-partitioned 2-way and 3-way joins use RankJoinExec(mode=Partitioned)
--   under DistributedExec.
-- - Multi-key 3-way joins that cannot co-partition into a single stage still use
--   RankJoinExec, falling back to mode=CollectLeft (single partition).
-- ============================================================
DROP INDEX rj_users_bm25, rj_posts_bm25, rj_comments_bm25;

ALTER TABLE rj_comments ADD COLUMN user_id INT;
UPDATE rj_comments c SET user_id = p.user_id FROM rj_posts p WHERE c.post_id = p.id;
ANALYZE rj_users, rj_posts, rj_comments;

SET max_parallel_maintenance_workers = 0;

CREATE INDEX rj_users_bm25 ON rj_users USING paradedb (id, bio, reputation)
WITH (target_segment_count = 3, partition_by = 'id');

CREATE INDEX rj_posts_bm25 ON rj_posts USING paradedb (id, user_id, title, views)
WITH (target_segment_count = 3, partition_by = 'user_id,id');

CREATE INDEX rj_comments_bm25 ON rj_comments USING paradedb (id, post_id, user_id, body, upvotes)
WITH (target_segment_count = 3, partition_by = 'user_id,post_id');

SET paradedb.enable_range_partitioned_join = on;
SET paradedb.enable_rank_join = on;
SET paradedb.rank_join_min_rows = 0;
SET paradedb.mpp_min_rows = 0;
SET max_parallel_workers_per_gather = 3;
SET max_parallel_workers = 8;
SET min_parallel_table_scan_size = 0;
SET parallel_setup_cost = 0;
SET parallel_tuple_cost = 0;

-- 7a: 2-way range co-partitioned single-sided RankJoinExec -> DistributedExec with mode=Partitioned
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT u.id AS u_id, p.id AS p_id, p.views
FROM rj_users u
JOIN rj_posts p ON u.id = p.user_id
WHERE u.bio @@@ 'rust' AND p.title @@@ 'bm25'
ORDER BY p.views DESC NULLS LAST, u.id ASC, p.id ASC
LIMIT 5;

SELECT u.id AS u_id, p.id AS p_id, p.views
FROM rj_users u
JOIN rj_posts p ON u.id = p.user_id
WHERE u.bio @@@ 'rust' AND p.title @@@ 'bm25'
ORDER BY p.views DESC NULLS LAST, u.id ASC, p.id ASC
LIMIT 5;

-- 7b: 2-way range co-partitioned disjunctive (OR) two-sided score RankJoinExec -> DistributedExec with mode=Partitioned
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT u.id AS u_id, p.id AS p_id
FROM rj_users u
JOIN rj_posts p ON u.id = p.user_id
WHERE u.bio @@@ 'rust' OR p.title @@@ 'bm25'
ORDER BY pdb.score(u.id) + pdb.score(p.id) DESC, u.id ASC, p.id ASC
LIMIT 5;

SELECT u.id AS u_id, p.id AS p_id
FROM rj_users u
JOIN rj_posts p ON u.id = p.user_id
WHERE u.bio @@@ 'rust' OR p.title @@@ 'bm25'
ORDER BY pdb.score(u.id) + pdb.score(p.id) DESC, u.id ASC, p.id ASC
LIMIT 5;

-- 7c: 3-way range co-partitioned join on shared key (user_id) -> DistributedExec with mode=Partitioned
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT u.id AS u_id, p.id AS p_id, c.id AS c_id, u.reputation
FROM rj_users u
JOIN rj_posts p ON u.id = p.user_id
JOIN rj_comments c ON u.id = c.user_id
WHERE u.bio @@@ 'rust' AND p.title @@@ 'bm25' AND c.body @@@ 'helpful'
ORDER BY u.reputation DESC NULLS LAST, u.id ASC, p.id ASC, c.id ASC
LIMIT 5;

SELECT u.id AS u_id, p.id AS p_id, c.id AS c_id, u.reputation
FROM rj_users u
JOIN rj_posts p ON u.id = p.user_id
JOIN rj_comments c ON u.id = c.user_id
WHERE u.bio @@@ 'rust' AND p.title @@@ 'bm25' AND c.body @@@ 'helpful'
ORDER BY u.reputation DESC NULLS LAST, u.id ASC, p.id ASC, c.id ASC
LIMIT 5;

-- 7d: 3-way join on different keys (u.id = p.user_id and p.id = c.post_id) cannot co-partition
-- in a single stage -> still plans RankJoinExec, falling back to mode=CollectLeft (1 partition)
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT u.id AS u_id, p.id AS p_id, c.id AS c_id, u.reputation
FROM rj_users u
JOIN rj_posts p ON u.id = p.user_id
JOIN rj_comments c ON p.id = c.post_id
WHERE u.bio @@@ 'rust' AND p.title @@@ 'bm25' AND c.body @@@ 'helpful'
ORDER BY u.reputation DESC NULLS LAST, u.id ASC, p.id ASC, c.id ASC
LIMIT 5;

SELECT u.id AS u_id, p.id AS p_id, c.id AS c_id, u.reputation
FROM rj_users u
JOIN rj_posts p ON u.id = p.user_id
JOIN rj_comments c ON p.id = c.post_id
WHERE u.bio @@@ 'rust' AND p.title @@@ 'bm25' AND c.body @@@ 'helpful'
ORDER BY u.reputation DESC NULLS LAST, u.id ASC, p.id ASC, c.id ASC
LIMIT 5;

-- Verify identical results for 7a, 7b, 7c with RankJoin disabled (HashJoinExec baseline)
SET paradedb.enable_rank_join = off;

SELECT u.id AS u_id, p.id AS p_id, p.views
FROM rj_users u
JOIN rj_posts p ON u.id = p.user_id
WHERE u.bio @@@ 'rust' AND p.title @@@ 'bm25'
ORDER BY p.views DESC NULLS LAST, u.id ASC, p.id ASC
LIMIT 5;

SELECT u.id AS u_id, p.id AS p_id
FROM rj_users u
JOIN rj_posts p ON u.id = p.user_id
WHERE u.bio @@@ 'rust' OR p.title @@@ 'bm25'
ORDER BY pdb.score(u.id) + pdb.score(p.id) DESC, u.id ASC, p.id ASC
LIMIT 5;

SELECT u.id AS u_id, p.id AS p_id, c.id AS c_id, u.reputation
FROM rj_users u
JOIN rj_posts p ON u.id = p.user_id
JOIN rj_comments c ON u.id = c.user_id
WHERE u.bio @@@ 'rust' AND p.title @@@ 'bm25' AND c.body @@@ 'helpful'
ORDER BY u.reputation DESC NULLS LAST, u.id ASC, p.id ASC, c.id ASC
LIMIT 5;

-- ============================================================
-- Test 8: Mark joins (LeftMark / RightMark) for LEFT JOIN + cross-table OR
-- and OR EXISTS, covering RankJoinExec (high P_any), RightMark HashJoinExec +
-- lazy_sort + disjunctive dynamic filter pushdown (low P_any), N-table chains,
-- empty build sides, NULL foreign keys, COUNT(*), and negative non-lowering cases.
-- ============================================================
SET max_parallel_workers_per_gather = 0;
SET paradedb.enable_aggregate_custom_scan = on;
SET paradedb.enable_join_custom_scan = on;

-- Make rj_comments.user_id NULL for a few rows so NULL foreign keys are covered.
UPDATE rj_comments SET user_id = NULL WHERE id % 20 = 0;
ANALYZE rj_comments;

-- 8a: Unprojected unique-key LEFT JOIN + OR with high P_any -> RankJoinExec (LeftMark)
SET paradedb.enable_rank_join = on;
SET paradedb.rank_join_min_rows = 0;

EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT p.id, p.views
FROM rj_posts p
LEFT JOIN rj_users u ON u.id = p.user_id
WHERE (p.title @@@ 'fast' OR u.bio @@@ 'rust')
  AND p.views >= 0
ORDER BY p.views DESC NULLS LAST, p.id ASC
LIMIT 5;

SELECT p.id, p.views
FROM rj_posts p
LEFT JOIN rj_users u ON u.id = p.user_id
WHERE (p.title @@@ 'fast' OR u.bio @@@ 'rust')
  AND p.views >= 0
ORDER BY p.views DESC NULLS LAST, p.id ASC
LIMIT 5;

-- 8b: Same query with low-P_any threshold -> RightMark HashJoinExec + lazy_sort + disjunctive dynamic filter
SET paradedb.rank_join_min_rows = 1;
SET paradedb.rank_join_unscored_selectivity_threshold = 1.0;

EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT p.id, p.views
FROM rj_posts p
LEFT JOIN rj_users u ON u.id = p.user_id
WHERE (p.title @@@ 'fast' OR u.bio @@@ 'rust')
  AND p.views >= 0
ORDER BY p.views DESC NULLS LAST, p.id ASC
LIMIT 5;

SELECT p.id, p.views
FROM rj_posts p
LEFT JOIN rj_users u ON u.id = p.user_id
WHERE (p.title @@@ 'fast' OR u.bio @@@ 'rust')
  AND p.views >= 0
ORDER BY p.views DESC NULLS LAST, p.id ASC
LIMIT 5;

-- 8c: 3-table chained LEFT JOIN + OR (with NULL user_id rows) -> chained Mark joins
-- First with RankJoinExec, then with RightMark HashJoinExec + lazy_sort, then COUNT(*).
SET paradedb.rank_join_min_rows = 0;
RESET paradedb.rank_join_unscored_selectivity_threshold;

EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT c.id, c.upvotes
FROM rj_comments c
LEFT JOIN rj_posts p ON p.id = c.post_id
LEFT JOIN rj_users u ON u.id = c.user_id
WHERE (c.body @@@ 'great' OR p.title @@@ 'fast' OR u.bio @@@ 'rust')
  AND c.upvotes >= 0
ORDER BY c.upvotes DESC NULLS LAST, c.id ASC
LIMIT 5;

SELECT c.id, c.upvotes
FROM rj_comments c
LEFT JOIN rj_posts p ON p.id = c.post_id
LEFT JOIN rj_users u ON u.id = c.user_id
WHERE (c.body @@@ 'great' OR p.title @@@ 'fast' OR u.bio @@@ 'rust')
  AND c.upvotes >= 0
ORDER BY c.upvotes DESC NULLS LAST, c.id ASC
LIMIT 5;

SET paradedb.rank_join_min_rows = 1;
SET paradedb.rank_join_unscored_selectivity_threshold = 1.0;

EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT c.id, c.upvotes
FROM rj_comments c
LEFT JOIN rj_posts p ON p.id = c.post_id
LEFT JOIN rj_users u ON u.id = c.user_id
WHERE (c.body @@@ 'great' OR p.title @@@ 'fast' OR u.bio @@@ 'rust')
  AND c.upvotes >= 0
ORDER BY c.upvotes DESC NULLS LAST, c.id ASC
LIMIT 5;

SELECT c.id, c.upvotes
FROM rj_comments c
LEFT JOIN rj_posts p ON p.id = c.post_id
LEFT JOIN rj_users u ON u.id = c.user_id
WHERE (c.body @@@ 'great' OR p.title @@@ 'fast' OR u.bio @@@ 'rust')
  AND c.upvotes >= 0
ORDER BY c.upvotes DESC NULLS LAST, c.id ASC
LIMIT 5;

EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT COUNT(*)
FROM rj_comments c
LEFT JOIN rj_posts p ON p.id = c.post_id
LEFT JOIN rj_users u ON u.id = c.user_id
WHERE (c.body @@@ 'great' OR p.title @@@ 'fast' OR u.bio @@@ 'rust')
  AND c.upvotes >= 0;

SELECT COUNT(*)
FROM rj_comments c
LEFT JOIN rj_posts p ON p.id = c.post_id
LEFT JOIN rj_users u ON u.id = c.user_id
WHERE (c.body @@@ 'great' OR p.title @@@ 'fast' OR u.bio @@@ 'rust')
  AND c.upvotes >= 0;

-- 8d: OR EXISTS (RankJoinExec, RightMark lazy_sort, empty inner table, and COUNT(*))
SET paradedb.rank_join_min_rows = 0;
RESET paradedb.rank_join_unscored_selectivity_threshold;

EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT c.id, c.upvotes
FROM rj_comments c
WHERE (
    c.body @@@ 'great'
    OR EXISTS (SELECT 1 FROM rj_posts p WHERE p.id = c.post_id AND p.title @@@ 'fast')
    OR EXISTS (SELECT 1 FROM rj_users u WHERE u.id = c.user_id AND u.bio @@@ 'rust')
)
  AND c.upvotes >= 0
ORDER BY c.upvotes DESC NULLS LAST, c.id ASC
LIMIT 5;

SELECT c.id, c.upvotes
FROM rj_comments c
WHERE (
    c.body @@@ 'great'
    OR EXISTS (SELECT 1 FROM rj_posts p WHERE p.id = c.post_id AND p.title @@@ 'fast')
    OR EXISTS (SELECT 1 FROM rj_users u WHERE u.id = c.user_id AND u.bio @@@ 'rust')
)
  AND c.upvotes >= 0
ORDER BY c.upvotes DESC NULLS LAST, c.id ASC
LIMIT 5;

SET paradedb.rank_join_min_rows = 1;
SET paradedb.rank_join_unscored_selectivity_threshold = 1.0;

EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT c.id, c.upvotes
FROM rj_comments c
WHERE (
    c.body @@@ 'great'
    OR EXISTS (SELECT 1 FROM rj_posts p WHERE p.id = c.post_id AND p.title @@@ 'nonexistent_term_xyz')
)
  AND c.upvotes >= 0
ORDER BY c.upvotes DESC NULLS LAST, c.id ASC
LIMIT 5;

SELECT c.id, c.upvotes
FROM rj_comments c
WHERE (
    c.body @@@ 'great'
    OR EXISTS (SELECT 1 FROM rj_posts p WHERE p.id = c.post_id AND p.title @@@ 'nonexistent_term_xyz')
)
  AND c.upvotes >= 0
ORDER BY c.upvotes DESC NULLS LAST, c.id ASC
LIMIT 5;

EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT COUNT(*)
FROM rj_comments c
WHERE (
    c.body @@@ 'great'
    OR EXISTS (SELECT 1 FROM rj_posts p WHERE p.id = c.post_id AND p.title @@@ 'fast')
    OR EXISTS (SELECT 1 FROM rj_users u WHERE u.id = c.user_id AND u.bio @@@ 'rust')
)
  AND c.upvotes >= 0;

SELECT COUNT(*)
FROM rj_comments c
WHERE (
    c.body @@@ 'great'
    OR EXISTS (SELECT 1 FROM rj_posts p WHERE p.id = c.post_id AND p.title @@@ 'fast')
    OR EXISTS (SELECT 1 FROM rj_users u WHERE u.id = c.user_id AND u.bio @@@ 'rust')
)
  AND c.upvotes >= 0;

-- OR EXISTS with pdb.score() in SELECT and ORDER BY (planned at UPPERREL_FINAL)
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT c.id, (pdb.score(c.id) > 0) AS has_score
FROM rj_comments c
WHERE c.body @@@ 'helpful'
  AND (
    c.upvotes > 50
    OR EXISTS (SELECT 1 FROM rj_posts p WHERE p.id = c.post_id AND p.title @@@ 'fast')
  )
ORDER BY pdb.score(c.id) DESC, c.id ASC
LIMIT 5;

SELECT c.id, (pdb.score(c.id) > 0) AS has_score
FROM rj_comments c
WHERE c.body @@@ 'helpful'
  AND (
    c.upvotes > 50
    OR EXISTS (SELECT 1 FROM rj_posts p WHERE p.id = c.post_id AND p.title @@@ 'fast')
  )
ORDER BY pdb.score(c.id) DESC, c.id ASC
LIMIT 5;

-- 8e: Negative cases — projected inner column and non-unique right key must NOT lower to Mark
SET paradedb.rank_join_min_rows = 0;
RESET paradedb.rank_join_unscored_selectivity_threshold;

EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT p.id, u.bio
FROM rj_posts p
LEFT JOIN rj_users u ON u.id = p.user_id
WHERE (p.title @@@ 'fast' OR u.bio @@@ 'rust')
  AND p.views >= 0
ORDER BY p.views DESC NULLS LAST, p.id ASC
LIMIT 5;

EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT u.id, u.reputation
FROM rj_users u
LEFT JOIN rj_posts p ON p.user_id = u.id
WHERE (u.bio @@@ 'rust' OR p.title @@@ 'fast')
  AND u.reputation >= 0
ORDER BY u.reputation DESC NULLS LAST, u.id ASC
LIMIT 10;

SELECT u.id, u.reputation
FROM rj_users u
LEFT JOIN rj_posts p ON p.user_id = u.id
WHERE (u.bio @@@ 'rust' OR p.title @@@ 'fast')
  AND u.reputation >= 0
ORDER BY u.reputation DESC NULLS LAST, u.id ASC
LIMIT 10;

-- Mark join nested under a two-sided scored join must decline RankJoinExec
-- (cascading parent RA lookups are not supported for mark joins).
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT p.id, c.id
FROM rj_posts p
LEFT JOIN rj_users u ON u.id = p.user_id
JOIN rj_comments c ON c.post_id = p.id
WHERE p.title @@@ 'bm25' AND c.body @@@ 'helpful'
  AND (c.upvotes > 0 OR u.bio @@@ 'rust')
ORDER BY pdb.score(p.id) + pdb.score(c.id) DESC, p.id, c.id
LIMIT 5;

SELECT p.id, c.id
FROM rj_posts p
LEFT JOIN rj_users u ON u.id = p.user_id
JOIN rj_comments c ON c.post_id = p.id
WHERE p.title @@@ 'bm25' AND c.body @@@ 'helpful'
  AND (c.upvotes > 0 OR u.bio @@@ 'rust')
ORDER BY pdb.score(p.id) + pdb.score(c.id) DESC, p.id, c.id
LIMIT 5;

-- Mark join nested under an inner join: child FilterExec batch size must be capped
-- to LIMIT K (and unobserved mark column propagated for short_circuit / drop_unmatched).
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT p.id
FROM rj_posts p
JOIN rj_comments c ON c.post_id = p.id
WHERE (
    p.title @@@ 'fast'
    OR EXISTS (SELECT 1 FROM rj_users u WHERE u.id = p.user_id AND u.bio @@@ 'rust')
)
  AND c.body @@@ 'helpful'
ORDER BY p.views DESC NULLS LAST, p.id ASC, c.id ASC
LIMIT 5;

SELECT p.id
FROM rj_posts p
JOIN rj_comments c ON c.post_id = p.id
WHERE (
    p.title @@@ 'fast'
    OR EXISTS (SELECT 1 FROM rj_users u WHERE u.id = p.user_id AND u.bio @@@ 'rust')
)
  AND c.body @@@ 'helpful'
ORDER BY p.views DESC NULLS LAST, p.id ASC, c.id ASC
LIMIT 5;

-- Mark join with tied BM25 scores and a secondary tie-breaker on the SA side:
-- RankJoinStream must stream out in SA order without buffering the entire tie group.
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT p.id
FROM rj_posts p
LEFT JOIN rj_users u ON u.id = p.user_id
WHERE p.title @@@ 'fast'
  AND (p.views > 100 OR u.bio @@@ 'rust')
ORDER BY pdb.score(p.id) DESC, p.id ASC
LIMIT 5;

SELECT p.id
FROM rj_posts p
LEFT JOIN rj_users u ON u.id = p.user_id
WHERE p.title @@@ 'fast'
  AND (p.views > 100 OR u.bio @@@ 'rust')
ORDER BY pdb.score(p.id) DESC, p.id ASC
LIMIT 5;

-- 3-table LEFT JOIN + INNER JOIN where p.id shares an EquivalenceClass with c.post_id:
-- extract_orderby must keep the tie-breaker on `p` (matching `pdb.score(p.id)`) so
-- RankJoinExec pushes `(score DESC, p.id ASC)` to `p` and streams in SA order.
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT p.id
FROM rj_posts p
LEFT JOIN rj_users u ON u.id = p.user_id
JOIN rj_comments c ON c.post_id = p.id
WHERE p.title @@@ 'fast' AND c.body @@@ 'helpful'
  AND (c.upvotes > 0 OR u.bio @@@ 'rust')
ORDER BY pdb.score(p.id) DESC, p.id ASC
LIMIT 5;

SELECT p.id
FROM rj_posts p
LEFT JOIN rj_users u ON u.id = p.user_id
JOIN rj_comments c ON c.post_id = p.id
WHERE p.title @@@ 'fast' AND c.body @@@ 'helpful'
  AND (c.upvotes > 0 OR u.bio @@@ 'rust')
ORDER BY pdb.score(p.id) DESC, p.id ASC
LIMIT 5;

-- Volatile OR arm must NOT be placed in RankJoinExec short_circuit / drop_unmatched:
-- a toggling volatile function evaluated twice would disagree and drop inner-matched rows.
-- Use built-in random() in EXPLAIN so the UDF hash is deterministic without user-OID normalization.
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT p.id, p.user_id
FROM rj_posts p
LEFT JOIN rj_users u ON u.id = p.user_id
WHERE (p.views + random() < 0 OR u.bio @@@ 'rust') AND p.views >= 0
ORDER BY p.views DESC NULLS LAST, p.id
LIMIT 100;

CREATE TEMP SEQUENCE rj_flip_seq;
CREATE FUNCTION rj_flip(int) RETURNS boolean LANGUAGE plpgsql VOLATILE
AS $$ BEGIN RETURN nextval('rj_flip_seq') % 2 = 1; END $$;

-- Every post with even user_id and views >= 0 matches u.bio @@@ 'rust' (38 rows),
-- regardless of what rj_flip returns.
SELECT COUNT(*)
FROM (
    SELECT p.id, p.user_id
    FROM rj_posts p
    LEFT JOIN rj_users u ON u.id = p.user_id
    WHERE (rj_flip(p.views) OR u.bio @@@ 'rust') AND p.views >= 0
    ORDER BY p.views DESC NULLS LAST, p.id
    LIMIT 100
) t
WHERE t.user_id % 2 = 0;

DROP FUNCTION rj_flip(int);
DROP SEQUENCE rj_flip_seq;

-- Verify exact results against vanilla PostgreSQL (custom scans OFF)
SET paradedb.enable_join_custom_scan = off;
SET paradedb.enable_aggregate_custom_scan = off;

SELECT p.id, p.views
FROM rj_posts p
LEFT JOIN rj_users u ON u.id = p.user_id
WHERE (p.title @@@ 'fast' OR u.bio @@@ 'rust')
  AND p.views >= 0
ORDER BY p.views DESC NULLS LAST, p.id ASC
LIMIT 5;

SELECT c.id, c.upvotes
FROM rj_comments c
LEFT JOIN rj_posts p ON p.id = c.post_id
LEFT JOIN rj_users u ON u.id = c.user_id
WHERE (c.body @@@ 'great' OR p.title @@@ 'fast' OR u.bio @@@ 'rust')
  AND c.upvotes >= 0
ORDER BY c.upvotes DESC NULLS LAST, c.id ASC
LIMIT 5;

SELECT COUNT(*)
FROM rj_comments c
LEFT JOIN rj_posts p ON p.id = c.post_id
LEFT JOIN rj_users u ON u.id = c.user_id
WHERE (c.body @@@ 'great' OR p.title @@@ 'fast' OR u.bio @@@ 'rust')
  AND c.upvotes >= 0;

SELECT c.id, c.upvotes
FROM rj_comments c
WHERE (
    c.body @@@ 'great'
    OR EXISTS (SELECT 1 FROM rj_posts p WHERE p.id = c.post_id AND p.title @@@ 'nonexistent_term_xyz')
)
  AND c.upvotes >= 0
ORDER BY c.upvotes DESC NULLS LAST, c.id ASC
LIMIT 5;

SELECT c.id, (pdb.score(c.id) > 0) AS has_score
FROM rj_comments c
WHERE c.body @@@ 'helpful'
  AND (
    c.upvotes > 50
    OR EXISTS (SELECT 1 FROM rj_posts p WHERE p.id = c.post_id AND p.title @@@ 'fast')
  )
ORDER BY pdb.score(c.id) DESC, c.id ASC
LIMIT 5;

SELECT u.id, u.reputation
FROM rj_users u
LEFT JOIN rj_posts p ON p.user_id = u.id
WHERE (u.bio @@@ 'rust' OR p.title @@@ 'fast')
  AND u.reputation >= 0
ORDER BY u.reputation DESC NULLS LAST, u.id ASC
LIMIT 10;

SELECT p.id, c.id
FROM rj_posts p
LEFT JOIN rj_users u ON u.id = p.user_id
JOIN rj_comments c ON c.post_id = p.id
WHERE p.title @@@ 'bm25' AND c.body @@@ 'helpful'
  AND (c.upvotes > 0 OR u.bio @@@ 'rust')
ORDER BY pdb.score(p.id) + pdb.score(c.id) DESC, p.id, c.id
LIMIT 5;

SELECT p.id
FROM rj_posts p
JOIN rj_comments c ON c.post_id = p.id
WHERE (
    p.title @@@ 'fast'
    OR EXISTS (SELECT 1 FROM rj_users u WHERE u.id = p.user_id AND u.bio @@@ 'rust')
)
  AND c.body @@@ 'helpful'
ORDER BY p.views DESC NULLS LAST, p.id ASC, c.id ASC
LIMIT 5;

SELECT p.id
FROM rj_posts p
LEFT JOIN rj_users u ON u.id = p.user_id
WHERE p.title @@@ 'fast'
  AND (p.views > 100 OR u.bio @@@ 'rust')
ORDER BY pdb.score(p.id) DESC, p.id ASC
LIMIT 5;

SELECT p.id
FROM rj_posts p
LEFT JOIN rj_users u ON u.id = p.user_id
JOIN rj_comments c ON c.post_id = p.id
WHERE p.title @@@ 'fast' AND c.body @@@ 'helpful'
  AND (c.upvotes > 0 OR u.bio @@@ 'rust')
ORDER BY pdb.score(p.id) DESC, p.id ASC
LIMIT 5;

RESET paradedb.enable_join_custom_scan;
RESET paradedb.enable_aggregate_custom_scan;

-- Signed-zero float8 pushdown in mark-join OR arms: -0.0 and +0.0 compare equal in SQL.
DROP TABLE IF EXISTS rj_f0c CASCADE;
DROP TABLE IF EXISTS rj_f0 CASCADE;
CREATE TABLE rj_f0 (id INT PRIMARY KEY, c_id INT, f FLOAT8) WITH (autovacuum_enabled = false);
CREATE TABLE rj_f0c (id INT PRIMARY KEY, body TEXT) WITH (autovacuum_enabled = false);
INSERT INTO rj_f0
SELECT i, i,
       CASE i % 4
           WHEN 0 THEN '-0'::float8
           WHEN 1 THEN '0'::float8
           WHEN 2 THEN 1.0
           ELSE -1.0
       END
FROM generate_series(1, 40) i;
INSERT INTO rj_f0c SELECT i, 'wine' FROM generate_series(1, 10) i;
CREATE INDEX rj_f0_bm25 ON rj_f0 USING paradedb (id, c_id, f);
CREATE INDEX rj_f0c_bm25 ON rj_f0c USING paradedb (id, body);

-- Expected: >= 0 -> 30, > 0 -> 10, <= 0 -> 30, < 0 -> 10, = 0 -> 20, >= -0.0 -> 30, IN (0,1) -> 30
SELECT
    (SELECT COUNT(*) FROM rj_f0 t LEFT JOIN rj_f0c c ON c.id = t.c_id WHERE (t.f >= 0 OR c.body @@@ 'nosuchterm')) AS gte_zero,
    (SELECT COUNT(*) FROM rj_f0 t LEFT JOIN rj_f0c c ON c.id = t.c_id WHERE (t.f > 0 OR c.body @@@ 'nosuchterm')) AS gt_zero,
    (SELECT COUNT(*) FROM rj_f0 t LEFT JOIN rj_f0c c ON c.id = t.c_id WHERE (t.f <= 0 OR c.body @@@ 'nosuchterm')) AS lte_zero,
    (SELECT COUNT(*) FROM rj_f0 t LEFT JOIN rj_f0c c ON c.id = t.c_id WHERE (t.f < 0 OR c.body @@@ 'nosuchterm')) AS lt_zero,
    (SELECT COUNT(*) FROM rj_f0 t LEFT JOIN rj_f0c c ON c.id = t.c_id WHERE (t.f = 0 OR c.body @@@ 'nosuchterm')) AS eq_zero,
    (SELECT COUNT(*) FROM rj_f0 t LEFT JOIN rj_f0c c ON c.id = t.c_id WHERE (t.f >= '-0'::float8 OR c.body @@@ 'nosuchterm')) AS gte_neg_zero,
    (SELECT COUNT(*) FROM rj_f0 t LEFT JOIN rj_f0c c ON c.id = t.c_id WHERE (t.f IN (0, 1) OR c.body @@@ 'nosuchterm')) AS in_zero_one_mark,
    (SELECT COUNT(*) FROM rj_f0 t WHERE t.id @@@ pdb.all() AND t.f IN (0, 1)) AS in_zero_one_scan;

SET paradedb.enable_join_custom_scan = off;
SET paradedb.enable_aggregate_custom_scan = off;
SELECT
    (SELECT COUNT(*) FROM rj_f0 t LEFT JOIN rj_f0c c ON c.id = t.c_id WHERE (t.f >= 0 OR c.body @@@ 'nosuchterm')) AS gte_zero,
    (SELECT COUNT(*) FROM rj_f0 t LEFT JOIN rj_f0c c ON c.id = t.c_id WHERE (t.f > 0 OR c.body @@@ 'nosuchterm')) AS gt_zero,
    (SELECT COUNT(*) FROM rj_f0 t LEFT JOIN rj_f0c c ON c.id = t.c_id WHERE (t.f <= 0 OR c.body @@@ 'nosuchterm')) AS lte_zero,
    (SELECT COUNT(*) FROM rj_f0 t LEFT JOIN rj_f0c c ON c.id = t.c_id WHERE (t.f < 0 OR c.body @@@ 'nosuchterm')) AS lt_zero,
    (SELECT COUNT(*) FROM rj_f0 t LEFT JOIN rj_f0c c ON c.id = t.c_id WHERE (t.f = 0 OR c.body @@@ 'nosuchterm')) AS eq_zero,
    (SELECT COUNT(*) FROM rj_f0 t LEFT JOIN rj_f0c c ON c.id = t.c_id WHERE (t.f >= '-0'::float8 OR c.body @@@ 'nosuchterm')) AS gte_neg_zero,
    (SELECT COUNT(*) FROM rj_f0 t LEFT JOIN rj_f0c c ON c.id = t.c_id WHERE (t.f IN (0, 1) OR c.body @@@ 'nosuchterm')) AS in_zero_one_mark,
    (SELECT COUNT(*) FROM rj_f0 t WHERE t.id @@@ pdb.all() AND t.f IN (0, 1)) AS in_zero_one_scan;
RESET paradedb.enable_join_custom_scan;
RESET paradedb.enable_aggregate_custom_scan;

-- Snippet projections: JoinScan does not evaluate snippets yet (#8266), so
-- single-table OR EXISTS / OR IN quietly declines to BaseScan and multi-table
-- JOIN ... LIMIT warns and falls back to BaseScan (#7171).
SELECT p.id, pdb.snippet(p.title), pdb.snippets(p.title), pdb.snippet_positions(p.title)
FROM rj_posts p
WHERE p.title @@@ 'fast'
  AND (p.views > 100 OR EXISTS (SELECT 1 FROM rj_users u WHERE u.id = p.user_id AND u.bio @@@ 'rust'))
ORDER BY p.id
LIMIT 3;

SELECT p.id, pdb.snippet(p.title), pdb.snippets(p.title), pdb.snippet_positions(p.title)
FROM rj_posts p
WHERE p.title @@@ 'fast'
  AND (p.views > 100 OR p.user_id IN (SELECT u.id FROM rj_users u WHERE u.bio @@@ 'rust'))
ORDER BY p.id
LIMIT 3;

SELECT p.id, pdb.snippet(p.title), pdb.snippets(p.title), pdb.snippet_positions(p.title)
FROM rj_posts p
JOIN rj_users u ON u.id = p.user_id
WHERE p.title @@@ 'fast' AND u.bio @@@ 'rust'
ORDER BY p.id
LIMIT 3;

DROP TABLE rj_f0c, rj_f0;
DROP TABLE rj_comments, rj_posts, rj_users;
