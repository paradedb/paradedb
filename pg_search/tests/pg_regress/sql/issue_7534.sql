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
EXECUTE null_limit(NULL);
EXECUTE null_offset(NULL, 1);
EXECUTE null_offset(1, NULL);

SET plan_cache_mode = force_custom_plan;
EXECUTE null_limit(NULL);

RESET plan_cache_mode;
DEALLOCATE null_limit;
DEALLOCATE null_offset;
DROP TABLE issue_7534;
