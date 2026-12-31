\i common/common_setup.sql
\set VERBOSITY default

CREATE TABLE pah_products (id int, description text);
CREATE TABLE pah_reviews (id int, product_id int, score int);
INSERT INTO pah_products VALUES (1, 'laptop'), (2, 'laptop'), (3, 'tablet');
INSERT INTO pah_reviews VALUES (1, 1, 70), (2, 2, 90), (3, 3, 95);
CREATE INDEX pah_products_idx ON pah_products USING paradedb (id, description);
CREATE INDEX pah_reviews_idx ON pah_reviews USING paradedb (id, product_id, score);

SET paradedb.planner_warnings = 'off';
PREPARE pah_outer_limit AS
SELECT * FROM (
    SELECT p.id, pdb.agg('{"avg": {"field": "score"}}'::jsonb) OVER () AS avg_score
    FROM pah_products p JOIN pah_reviews "r, r" ON p.id = "r, r".product_id
    WHERE p.description ||| 'laptop'
) s LIMIT 5;
EXECUTE pah_outer_limit;
SET paradedb.planner_warnings = 'warning';
EXECUTE pah_outer_limit;
\echo :SQLSTATE
EXECUTE pah_outer_limit;

SELECT * FROM (
    SELECT p.id, pdb.agg('{"avg": {"field": "score"}}'::jsonb) OVER () AS avg_score
    FROM pah_products p JOIN pah_reviews r ON p.id = r.product_id
    WHERE p.description ||| 'laptop'
    LIMIT (SELECT 5)
) s;

-- The cached plan must not use the other query's warning.
EXECUTE pah_outer_limit;
DEALLOCATE pah_outer_limit;

-- The planner folds this function after it records the warning for `s`.
CREATE FUNCTION pah_nested_error() RETURNS int IMMUTABLE LANGUAGE plpgsql AS $$
BEGIN
    PERFORM 1 FROM pah_products p JOIN pah_reviews r ON p.id = r.product_id
    WHERE p.description ||| 'laptop';
    EXECUTE 'SELECT 1 / 0';
    RETURN 0;
EXCEPTION WHEN division_by_zero THEN
    RETURN 5;
END;
$$;
SELECT * FROM (
    SELECT p.id, pdb.agg('{"avg": {"field": "score"}}'::jsonb) OVER () AS avg_score
    FROM pah_products p JOIN pah_reviews r ON p.id = r.product_id
    WHERE p.description ||| 'laptop'
) s
JOIN (SELECT id FROM pah_products WHERE id < pah_nested_error() OFFSET 0) t ON s.id = t.id
LIMIT 5;
DROP FUNCTION pah_nested_error();

-- The aggregate warning in the subquery does not explain the outer window failure.
SELECT p.id, pdb.agg('{"value_count":{"field":"id"}}') OVER (PARTITION BY p.id),
       (SELECT sum(r.score + 1) FROM pah_reviews r WHERE r.id @@@ pdb.all())
FROM pah_products p WHERE p.description ||| 'laptop' ORDER BY p.id LIMIT 2;

SET paradedb.planner_warnings = 'off';
SET paradedb.enable_custom_scan = off;
SET paradedb.enable_join_custom_scan = off;
PREPARE pah_base AS
SELECT id, pdb.agg('{"value_count": {"field": "id"}}'::jsonb) OVER () AS total
FROM pah_products
WHERE description ||| 'laptop'
ORDER BY id LIMIT 2;
PREPARE pah_join AS
SELECT * FROM (
    SELECT p.id, pdb.agg('{"avg": {"field": "score"}}'::jsonb) OVER () AS avg_score
    FROM pah_products p JOIN pah_reviews r ON p.id = r.product_id
    WHERE p.description ||| 'laptop'
    ORDER BY p.id LIMIT 5
) s;
EXECUTE pah_base;
EXECUTE pah_join;
SET paradedb.enable_join_custom_scan = on;
DISCARD PLANS;
EXECUTE pah_join;
SET paradedb.enable_custom_scan = on;
DISCARD PLANS;
EXECUTE pah_base;

DEALLOCATE pah_base;
DEALLOCATE pah_join;
RESET paradedb.enable_custom_scan;
RESET paradedb.enable_join_custom_scan;
RESET paradedb.planner_warnings;
DROP TABLE pah_reviews, pah_products;
\set VERBOSITY terse
\i common/common_cleanup.sql
