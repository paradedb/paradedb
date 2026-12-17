-- Regression test for #8071: pdb.score() in ORDER BY, together with a window
-- function, under a parallel plan.
--
-- With a WindowAgg above Gather Merge, PostgreSQL flattens pdb.score(id) out of
-- the window input target, so Gather Merge did not pass the score up and the
-- WindowAgg tried to evaluate pdb.score() itself, which fails outside a ParadeDB
-- scan.

CREATE EXTENSION IF NOT EXISTS pg_search;

DROP TABLE IF EXISTS issue_8071_posts CASCADE;

CREATE TABLE issue_8071_posts (
    id     BIGINT  PRIMARY KEY GENERATED ALWAYS AS IDENTITY,
    title  TEXT    NOT NULL,
    pinned BOOLEAN NOT NULL DEFAULT false
);

CREATE INDEX issue_8071_posts_idx
    ON issue_8071_posts USING paradedb (id, title)
    WITH (mutable_segment_rows = 256);

INSERT INTO issue_8071_posts (title, pinned)
SELECT 'works on my machine #' || g, (g % 5 = 0)
FROM generate_series(1, 300) AS g;

INSERT INTO issue_8071_posts (title, pinned)
SELECT 'ship to prod on friday #' || g, (g % 3 = 0)
FROM generate_series(1, 300) AS g;

-- A few rows that score higher, so the result shows the ORDER BY on the score.
INSERT INTO issue_8071_posts (title, pinned)
SELECT 'friday friday friday hotfix #' || g, true
FROM generate_series(1, 3) AS g;

-- Force the WindowAgg -> Gather Merge -> Sort -> Parallel Custom Scan plan.
SET max_parallel_workers_per_gather = 2;
SET parallel_setup_cost = 0;
SET parallel_tuple_cost = 0;
SET enable_indexscan TO OFF;

EXPLAIN (VERBOSE, COSTS OFF)
SELECT id, title, pinned, COUNT(*) OVER () AS total
FROM issue_8071_posts
WHERE title &&& 'friday'
ORDER BY pdb.score(id) DESC, pinned ASC, id ASC
LIMIT 20;

SELECT id, title, pinned, COUNT(*) OVER () AS total
FROM issue_8071_posts
WHERE title &&& 'friday'
ORDER BY pdb.score(id) DESC, pinned ASC, id ASC
LIMIT 20;

-- The score can also be selected next to the window function.
SELECT id, pdb.score(id) > 0 AS has_score, COUNT(*) OVER () AS total
FROM issue_8071_posts
WHERE title &&& 'friday'
ORDER BY pdb.score(id) DESC, pinned ASC, id ASC
LIMIT 5;

RESET max_parallel_workers_per_gather;
RESET parallel_setup_cost;
RESET parallel_tuple_cost;
RESET enable_indexscan;

DROP TABLE issue_8071_posts;
