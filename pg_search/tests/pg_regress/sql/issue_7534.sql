-- In a generic plan, a NULL LIMIT parameter means no limit, as it does in
-- PostgreSQL. A TopK scan must return every match instead of raising an error.
-- https://github.com/paradedb/paradedb/issues/7534

CREATE EXTENSION IF NOT EXISTS pg_search;

CREATE TABLE issue_7534 (id int PRIMARY KEY, body text);
INSERT INTO issue_7534 VALUES (1, 'hello'), (2, 'hello other'), (3, 'goodbye');
CREATE INDEX issue_7534_idx ON issue_7534 USING paradedb (id, body);
ANALYZE issue_7534;

PREPARE null_limit(int) AS
SELECT id, pdb.score(id) AS score
FROM issue_7534
WHERE body ||| 'hello'
ORDER BY score DESC
LIMIT $1;

PREPARE null_offset(int, int) AS
SELECT id, pdb.score(id) AS score
FROM issue_7534
WHERE body ||| 'hello'
ORDER BY score DESC
LIMIT $1 OFFSET $2;

SET plan_cache_mode = force_generic_plan;

EXPLAIN (COSTS OFF) EXECUTE null_limit(NULL);
EXECUTE null_limit(20);
EXECUTE null_limit(1);
-- An unbounded scan must read past the first chunk.
SET paradedb.max_topk_chunk_size = 1;
EXECUTE null_limit(NULL);
EXECUTE null_offset(NULL, 1);
RESET paradedb.max_topk_chunk_size;
EXECUTE null_offset(1, NULL);

-- A NULL offset must preserve the finite TopK bound.
DO $$
DECLARE
    plan_line text;
BEGIN
    FOR plan_line IN EXECUTE 'EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF) EXECUTE null_offset(1, NULL)' LOOP
        IF trim(plan_line) = 'TopK Limit: 1' THEN
            RETURN;
        END IF;
    END LOOP;
    RAISE EXCEPTION 'expected TopK Limit: 1 for LIMIT 1 OFFSET NULL';
END;
$$;
SET plan_cache_mode = force_custom_plan;
EXECUTE null_limit(NULL);

RESET plan_cache_mode;
DEALLOCATE null_limit;
DEALLOCATE null_offset;
DROP TABLE issue_7534;
