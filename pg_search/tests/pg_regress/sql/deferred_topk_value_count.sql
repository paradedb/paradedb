-- Tests keeping dictionary-backed columns deferred through `topk_as_agg` and
-- `pdb.agg(value_count)` / SQL `COUNT(col)` on both single-partition and MPP plans.

CREATE EXTENSION IF NOT EXISTS pg_search;

SET max_parallel_workers_per_gather = 0;
SET enable_indexscan TO off;
SET paradedb.enable_join_custom_scan = on;
SET paradedb.enable_aggregate_custom_scan = on;

DROP TABLE IF EXISTS dtvc_posts CASCADE;
DROP TABLE IF EXISTS dtvc_users CASCADE;

-- `owner_key` / `user_key` intentionally have no unique constraint so the join
-- has `Expansion::Yes`, which previously pulled `body` back into `eager=[body]`.
CREATE TABLE dtvc_users (
    id INTEGER PRIMARY KEY,
    user_key INTEGER,
    reputation INTEGER,
    handle TEXT COLLATE "C"
);

CREATE TABLE dtvc_posts (
    id INTEGER PRIMARY KEY,
    owner_key INTEGER,
    created_at INTEGER,
    body TEXT COLLATE "C",
    tags TEXT[]
);

CREATE INDEX dtvc_users_idx ON dtvc_users
USING paradedb (id, user_key, reputation, (handle::pdb.literal));

CREATE INDEX dtvc_posts_idx ON dtvc_posts
USING paradedb (id, owner_key, created_at, (body::pdb.literal), (tags::pdb.literal));

-- Three separate insert batches create three Tantivy segments with overlapping
-- `created_at` values, NULLs, and tied `body` strings across segments.
SET paradedb.global_mutable_segment_rows = 0;

INSERT INTO dtvc_users (id, user_key, reputation, handle) VALUES
    (1, 10, 100, 'u_charlie'),
    (2, 20, 100, 'u_alpha'),
    (3, 20, 100, 'u_bravo'),
    (4, 30, 10,  'u_low'),
    (5, 40, 100, NULL);

-- Segment 0
INSERT INTO dtvc_posts (id, owner_key, created_at, body, tags) VALUES
    (1,  10, 300, 'seg0_delta',  ARRAY['a', 'b']),
    (2,  10, 300, 'seg0_alpha',  ARRAY['c']),
    (3,  20, 300, NULL,          NULL),
    (4,  10, 200, 'shared_mid',  ARRAY['d']),
    (5,  40, 100, 'seg0_old',    ARRAY[]::text[]),
    (6,  30, 500, 'filtered_out', ARRAY['x']);

-- Segment 1 (contains rows that tie and beat Segment 0 on `created_at`)
INSERT INTO dtvc_posts (id, owner_key, created_at, body, tags) VALUES
    (7,  10, 400, 'seg1_bravo',  ARRAY['e']),
    (8,  20, 300, 'seg1_echo',   ARRAY['f', 'g']),
    (9,  10, 300, 'seg1_charlie', ARRAY['h']),
    (10, 10, NULL, 'seg1_null_ts', ARRAY['i']),
    (11, 40, 200, 'shared_mid',  ARRAY['j']);

-- Segment 2 (contains the newest row, ties at 300, and NULL body)
INSERT INTO dtvc_posts (id, owner_key, created_at, body, tags) VALUES
    (12, 10, 400, 'seg2_zulu',   ARRAY['k']),
    (13, 10, 300, 'seg2_foxtrot', ARRAY['l']),
    (14, 10, 300, NULL,          ARRAY['m']),
    (15, 20, 100, 'seg2_old',    ARRAY['n']),
    (16, 50, 400, 'unmatched',   ARRAY['o']);

RESET paradedb.global_mutable_segment_rows;

-- =============================================================================
-- 1. Fan-out join + deferred tiebreaker + pdb.agg(value_count) OVER () (Single)
--    `body` stays `fetch=[body]` (not `eager=[body]`), `TantivyDecodeExec` sits
--    above `AggregateExec(Partial)` decoding only the `topk_as_agg` state slots.
-- =============================================================================

EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT p.id, p.created_at, p.body,
       pdb.agg('{"value_count":{"field":"p.body"}}', true) OVER () AS agg
FROM dtvc_posts p
INNER JOIN dtvc_users u ON u.user_key = p.owner_key
WHERE p.id @@@ pdb.all()
  AND u.reputation >= 50
ORDER BY p.created_at DESC NULLS LAST, p.body DESC NULLS LAST, p.id ASC
LIMIT 6 OFFSET 1;

SELECT p.id, p.created_at, p.body,
       pdb.agg('{"value_count":{"field":"p.body"}}', true) OVER () AS agg
FROM dtvc_posts p
INNER JOIN dtvc_users u ON u.user_key = p.owner_key
WHERE p.id @@@ pdb.all()
  AND u.reputation >= 50
ORDER BY p.created_at DESC NULLS LAST, p.body DESC NULLS LAST, p.id ASC
LIMIT 6 OFFSET 1;

-- Same query with deferred decode disabled must return identical rows and count.
SET paradedb.defer_string_decode = off;

SELECT p.id, p.created_at, p.body,
       pdb.agg('{"value_count":{"field":"p.body"}}', true) OVER () AS agg
FROM dtvc_posts p
INNER JOIN dtvc_users u ON u.user_key = p.owner_key
WHERE p.id @@@ pdb.all()
  AND u.reputation >= 50
ORDER BY p.created_at DESC NULLS LAST, p.body DESC NULLS LAST, p.id ASC
LIMIT 6 OFFSET 1;

RESET paradedb.defer_string_decode;

-- =============================================================================
-- 2. Primary deferred sort key (`prefix_len = 0`), NULLS FIRST, and SQL COUNT(body) OVER ()
-- =============================================================================

EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT p.id, p.body, COUNT(p.body) OVER () AS non_null_bodies
FROM dtvc_posts p
INNER JOIN dtvc_users u ON u.user_key = p.owner_key
WHERE p.id @@@ pdb.all()
  AND u.reputation >= 50
ORDER BY p.body ASC NULLS FIRST, p.id ASC
LIMIT 6;

SELECT p.id, p.body, COUNT(p.body) OVER () AS non_null_bodies
FROM dtvc_posts p
INNER JOIN dtvc_users u ON u.user_key = p.owner_key
WHERE p.id @@@ pdb.all()
  AND u.reputation >= 50
ORDER BY p.body ASC NULLS FIRST, p.id ASC
LIMIT 6;

-- =============================================================================
-- 3. Null-only COUNT(col) / LEFT JOIN: no TantivyDecodeExec needed at all
-- =============================================================================

EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT p.created_at, COUNT(*), COUNT(p.body), COUNT(u.handle)
FROM dtvc_posts p
LEFT JOIN dtvc_users u ON u.user_key = p.owner_key
WHERE p.id @@@ pdb.all()
GROUP BY p.created_at
ORDER BY p.created_at NULLS LAST;

SELECT p.created_at, COUNT(*), COUNT(p.body), COUNT(u.handle)
FROM dtvc_posts p
LEFT JOIN dtvc_users u ON u.user_key = p.owner_key
WHERE p.id @@@ pdb.all()
GROUP BY p.created_at
ORDER BY p.created_at NULLS LAST;

-- =============================================================================
-- 4. Payload-only deferred column stays deferred through plain `FusedTopK`
-- =============================================================================

EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT p.id, p.body, COUNT(p.body) OVER () AS non_null_bodies
FROM dtvc_posts p
INNER JOIN dtvc_users u ON u.user_key = p.owner_key
WHERE p.id @@@ pdb.all()
  AND u.reputation >= 50
ORDER BY p.created_at DESC NULLS LAST, p.id ASC
LIMIT 5;

SELECT p.id, p.body, COUNT(p.body) OVER () AS non_null_bodies
FROM dtvc_posts p
INNER JOIN dtvc_users u ON u.user_key = p.owner_key
WHERE p.id @@@ pdb.all()
  AND u.reputation >= 50
ORDER BY p.created_at DESC NULLS LAST, p.id ASC
LIMIT 5;

-- =============================================================================
-- 5. Guardrails: multi-scan deferred sort and value-reading `cardinality` stay decoded
-- =============================================================================

EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT p.id, p.body, u.handle, COUNT(*) OVER ()
FROM dtvc_posts p
INNER JOIN dtvc_users u ON u.user_key = p.owner_key
WHERE p.id @@@ pdb.all()
  AND u.reputation >= 50
ORDER BY p.body ASC NULLS LAST, u.handle ASC NULLS LAST, p.id ASC
LIMIT 5;

EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT p.id, p.body,
       pdb.agg('{"cardinality":{"field":"p.body"}}', true) OVER () AS card
FROM dtvc_posts p
INNER JOIN dtvc_users u ON u.user_key = p.owner_key
WHERE p.id @@@ pdb.all()
  AND u.reputation >= 50
ORDER BY p.created_at DESC NULLS LAST, p.body DESC NULLS LAST, p.id ASC
LIMIT 5;

-- =============================================================================
-- 6. MPP parallel execution: decode lifts above Partial on workers
-- =============================================================================

SET max_parallel_workers_per_gather TO 3;
SET max_parallel_workers TO 8;
SET min_parallel_table_scan_size TO 0;
SET parallel_setup_cost TO 0;
SET parallel_tuple_cost TO 0;

EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT p.id, p.created_at, p.body,
       pdb.agg('{"value_count":{"field":"p.body"}}', true) OVER () AS agg
FROM dtvc_posts p
INNER JOIN dtvc_users u ON u.user_key = p.owner_key
WHERE p.id @@@ pdb.all()
  AND u.reputation >= 50
ORDER BY p.created_at DESC NULLS LAST, p.body DESC NULLS LAST, p.id ASC
LIMIT 6 OFFSET 1;

SELECT p.id, p.created_at, p.body,
       pdb.agg('{"value_count":{"field":"p.body"}}', true) OVER () AS agg
FROM dtvc_posts p
INNER JOIN dtvc_users u ON u.user_key = p.owner_key
WHERE p.id @@@ pdb.all()
  AND u.reputation >= 50
ORDER BY p.created_at DESC NULLS LAST, p.body DESC NULLS LAST, p.id ASC
LIMIT 6 OFFSET 1;

DROP TABLE dtvc_posts;
DROP TABLE dtvc_users;
