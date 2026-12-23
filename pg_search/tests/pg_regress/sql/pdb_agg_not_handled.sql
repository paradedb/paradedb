\i common/common_setup.sql
-- The error of a pdb.agg() call that no ParadeDB scan handled repeats the planner's reason.
SET paradedb.planner_warnings = 'warning';

CREATE TABLE pah_products (
    id SERIAL PRIMARY KEY,
    description TEXT
);
INSERT INTO pah_products (description) VALUES
    ('High-performance laptop for professionals'),
    ('Compact and powerful ultrabook'),
    ('Business laptop with great keyboard'),
    ('Stylish convertible laptop'),
    ('Gaming laptop with RTX graphics');
CREATE INDEX pah_products_idx ON pah_products USING paradedb (id, description);

CREATE TABLE pah_reviews (
    id SERIAL PRIMARY KEY,
    product_id INTEGER,
    score INTEGER
);
INSERT INTO pah_reviews (product_id, score) VALUES
    (1, 95), (1, 70), (2, 88), (3, 91), (5, 65);
CREATE INDEX pah_reviews_idx ON pah_reviews USING paradedb (id, product_id, score);

-- The LIMIT is on the outer SELECT, not on the SELECT with the window aggregate.
EXPLAIN (COSTS OFF)
SELECT * FROM (
    SELECT p.id, pdb.agg('{"avg": {"field": "score"}}'::jsonb) OVER () AS avg_score
    FROM pah_products p
    JOIN pah_reviews r ON p.id = r.product_id
    WHERE p.description ||| 'laptop'
) s
LIMIT 5;

SELECT * FROM (
    SELECT p.id, pdb.agg('{"avg": {"field": "score"}}'::jsonb) OVER () AS avg_score
    FROM pah_products p
    JOIN pah_reviews r ON p.id = r.product_id
    WHERE p.description ||| 'laptop'
) s
LIMIT 5;

-- A cached generic plan is a copy of the planned statement. Its error repeats the reason until
-- another statement is planned.
SET plan_cache_mode = force_generic_plan;
PREPARE pah_outer_limit(text) AS
SELECT * FROM (
    SELECT p.id, pdb.agg('{"avg": {"field": "score"}}'::jsonb) OVER () AS avg_score
    FROM pah_products p
    JOIN pah_reviews r ON p.id = r.product_id
    WHERE p.description ||| $1
) s
LIMIT 5;
EXECUTE pah_outer_limit('laptop');
EXECUTE pah_outer_limit('laptop');
SELECT 1;
EXECUTE pah_outer_limit('laptop');
DEALLOCATE pah_outer_limit;
RESET plan_cache_mode;

-- The LIMIT is in the SELECT with the window aggregate, but it is not a constant or a parameter.
EXPLAIN (COSTS OFF)
SELECT * FROM (
    SELECT p.id, pdb.agg('{"avg": {"field": "score"}}'::jsonb) OVER () AS avg_score
    FROM pah_products p
    JOIN pah_reviews r ON p.id = r.product_id
    WHERE p.description ||| 'laptop'
    LIMIT (SELECT 5)
) s;

SELECT * FROM (
    SELECT p.id, pdb.agg('{"avg": {"field": "score"}}'::jsonb) OVER () AS avg_score
    FROM pah_products p
    JOIN pah_reviews r ON p.id = r.product_id
    WHERE p.description ||| 'laptop'
    LIMIT (SELECT 5)
) s;

-- The planner runs this function while it folds constants, and the function plans its query on
-- each call.
-- The warnings of that query are not reasons for the outer statement.
CREATE FUNCTION pah_nested() RETURNS integer IMMUTABLE LANGUAGE plpgsql AS $$
BEGIN
    EXECUTE 'SELECT 1 FROM pah_products p JOIN pah_reviews r ON p.id = r.product_id '
        || 'WHERE p.description ||| ''laptop''';
    RETURN 5;
END;
$$;
SELECT * FROM (
    SELECT p.id, pdb.agg('{"avg": {"field": "score"}}'::jsonb) OVER () AS avg_score
    FROM pah_products p
    JOIN pah_reviews r ON p.id = r.product_id
    WHERE p.description ||| 'laptop' AND p.id < pah_nested()
) s
LIMIT 5;

-- The function runs after the subquery with the window aggregate is planned, so the reason for
-- that subquery is recorded first and must be kept.
SELECT * FROM (
    SELECT p.id, pdb.agg('{"avg": {"field": "score"}}'::jsonb) OVER () AS avg_score
    FROM pah_products p
    JOIN pah_reviews r ON p.id = r.product_id
    WHERE p.description ||| 'laptop'
) s
JOIN (SELECT id FROM pah_products WHERE id < pah_nested() OFFSET 0) t ON s.id = t.id
LIMIT 5;
DROP FUNCTION pah_nested();

-- The planner folds 1 / 0 and fails while it plans the query of the function. The function
-- catches that error, and the reason for the subquery must still be kept.
CREATE FUNCTION pah_nested_error() RETURNS integer IMMUTABLE LANGUAGE plpgsql AS $$
BEGIN
    EXECUTE 'SELECT 1 / 0';
    RETURN 0;
EXCEPTION WHEN division_by_zero THEN
    RETURN 5;
END;
$$;
SELECT * FROM (
    SELECT p.id, pdb.agg('{"avg": {"field": "score"}}'::jsonb) OVER () AS avg_score
    FROM pah_products p
    JOIN pah_reviews r ON p.id = r.product_id
    WHERE p.description ||| 'laptop'
) s
JOIN (SELECT id FROM pah_products WHERE id < pah_nested_error() OFFSET 0) t ON s.id = t.id
LIMIT 5;
DROP FUNCTION pah_nested_error();

-- The same LIMIT in the SELECT with the window aggregate.
SELECT * FROM (
    SELECT p.id, pdb.agg('{"avg": {"field": "score"}}'::jsonb) OVER () AS avg_score
    FROM pah_products p
    JOIN pah_reviews r ON p.id = r.product_id
    WHERE p.description ||| 'laptop'
    ORDER BY p.id
    LIMIT 5
) s;

-- A scan that is turned off records no warning, so the HINT turns on the settings that are off.
\set VERBOSITY default
SET paradedb.enable_custom_scan = off;
SELECT id, pdb.agg('{"value_count": {"field": "id"}}'::jsonb) OVER () AS total
FROM pah_products
WHERE description ||| 'laptop'
ORDER BY id
LIMIT 2;
-- As the HINT shows, the query then runs.
SET paradedb.enable_custom_scan = on;
SELECT id, pdb.agg('{"value_count": {"field": "id"}}'::jsonb) OVER () AS total
FROM pah_products
WHERE description ||| 'laptop'
ORDER BY id
LIMIT 2;
RESET paradedb.enable_custom_scan;

-- Only the Join Scan computes a window over a join.
SET paradedb.enable_join_custom_scan = off;
SELECT * FROM (
    SELECT p.id, pdb.agg('{"avg": {"field": "score"}}'::jsonb) OVER () AS avg_score
    FROM pah_products p
    JOIN pah_reviews r ON p.id = r.product_id
    WHERE p.description ||| 'laptop'
    ORDER BY p.id
    LIMIT 5
) s;
-- The Aggregate Scan setting does not change that, so the HINT leaves it off.
SET paradedb.enable_aggregate_custom_scan = off;
SELECT * FROM (
    SELECT p.id, pdb.agg('{"avg": {"field": "score"}}'::jsonb) OVER () AS avg_score
    FROM pah_products p
    JOIN pah_reviews r ON p.id = r.product_id
    WHERE p.description ||| 'laptop'
    ORDER BY p.id
    LIMIT 5
) s;
SET paradedb.enable_join_custom_scan = on;
SELECT * FROM (
    SELECT p.id, pdb.agg('{"avg": {"field": "score"}}'::jsonb) OVER () AS avg_score
    FROM pah_products p
    JOIN pah_reviews r ON p.id = r.product_id
    WHERE p.description ||| 'laptop'
    ORDER BY p.id
    LIMIT 5
) s;
-- Both settings that this window needs are off.
SET paradedb.enable_custom_scan = off;
SET paradedb.enable_join_custom_scan = off;
SELECT * FROM (
    SELECT p.id, pdb.agg('{"avg": {"field": "score"}}'::jsonb) OVER () AS avg_score
    FROM pah_products p
    JOIN pah_reviews r ON p.id = r.product_id
    WHERE p.description ||| 'laptop'
    ORDER BY p.id
    LIMIT 5
) s;
SET paradedb.enable_custom_scan = on;
SET paradedb.enable_join_custom_scan = on;
SELECT * FROM (
    SELECT p.id, pdb.agg('{"avg": {"field": "score"}}'::jsonb) OVER () AS avg_score
    FROM pah_products p
    JOIN pah_reviews r ON p.id = r.product_id
    WHERE p.description ||| 'laptop'
    ORDER BY p.id
    LIMIT 5
) s;
RESET paradedb.enable_aggregate_custom_scan;
RESET paradedb.enable_join_custom_scan;
RESET paradedb.enable_custom_scan;

-- Without planner warnings, the reason is unknown and the HINT turns them on.
SET paradedb.planner_warnings = 'off';
SELECT * FROM (
    SELECT p.id, pdb.agg('{"avg": {"field": "score"}}'::jsonb) OVER () AS avg_score
    FROM pah_products p
    JOIN pah_reviews r ON p.id = r.product_id
    WHERE p.description ||| 'laptop'
) s
LIMIT 5;
-- As the HINT shows, the error then has the reason.
SET paradedb.planner_warnings = 'warning';
SELECT * FROM (
    SELECT p.id, pdb.agg('{"avg": {"field": "score"}}'::jsonb) OVER () AS avg_score
    FROM pah_products p
    JOIN pah_reviews r ON p.id = r.product_id
    WHERE p.description ||| 'laptop'
) s
LIMIT 5;
\set VERBOSITY terse

-- Aggregates built on the state and final functions of the three pdb.agg() overloads reach
-- each function directly, so all six report the same error.
CREATE AGGREGATE pah_agg(jsonb) (
    SFUNC = pdb.agg_placeholder_agg_placeholder_state,
    STYPE = internal,
    FINALFUNC = pdb.agg_placeholder_agg_placeholder_finalize
);
CREATE AGGREGATE pah_agg_mvcc(jsonb, boolean) (
    SFUNC = pdb.agg_placeholder_with_mvcc_agg_placeholder_with_mvcc_state,
    STYPE = internal,
    FINALFUNC = pdb.agg_placeholder_with_mvcc_agg_placeholder_with_mvcc_finalize
);
CREATE AGGREGATE pah_agg_visibility(jsonb, text) (
    SFUNC = pdb.agg_placeholder_visibility_agg_placeholder_visibility_state,
    STYPE = internal,
    FINALFUNC = pdb.agg_placeholder_visibility_agg_placeholder_visibility_finalize
);

SELECT pah_agg('{}'::jsonb) FROM pah_products WHERE false;
SELECT pah_agg_mvcc('{}'::jsonb, true) FROM pah_products WHERE false;
SELECT pah_agg_visibility('{}'::jsonb, 'transaction') FROM pah_products WHERE false;
SELECT pah_agg('{}'::jsonb) FROM pah_products WHERE id = 1;
SELECT pah_agg_mvcc('{}'::jsonb, true) FROM pah_products WHERE id = 1;
SELECT pah_agg_visibility('{}'::jsonb, 'transaction') FROM pah_products WHERE id = 1;

DROP AGGREGATE pah_agg(jsonb);
DROP AGGREGATE pah_agg_mvcc(jsonb, boolean);
DROP AGGREGATE pah_agg_visibility(jsonb, text);
DROP TABLE pah_reviews;
DROP TABLE pah_products;
RESET paradedb.planner_warnings;
\i common/common_cleanup.sql
