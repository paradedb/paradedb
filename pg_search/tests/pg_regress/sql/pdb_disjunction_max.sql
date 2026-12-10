-- pdb.disjunction_max builds the same query as paradedb.disjunction_max.
\i common/common_setup.sql

CALL pdb.create_paradedb_test_table(schema_name => 'public', table_name => 'dismax_items');
CREATE INDEX dismax_items_idx ON dismax_items
USING paradedb (id, description, category, rating);

SELECT pdb.disjunction_max(ARRAY['shoes', 'running']::pdb.query[], 0.5);

-- One field: the disjuncts search the column on the left-hand side.
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT id, pdb.score(id) FROM dismax_items
WHERE description @@@ pdb.disjunction_max(ARRAY[pdb.match('shoes'), pdb.match('running')], 0.5)
ORDER BY id;
SELECT id, description, pdb.score(id) FROM dismax_items
WHERE description @@@ pdb.disjunction_max(ARRAY[pdb.match('shoes'), pdb.match('running')], 0.5)
ORDER BY id;

-- Text disjuncts are parsed like the right-hand side of field @@@ 'text'.
SELECT id, pdb.score(id) FROM dismax_items
WHERE description @@@ pdb.disjunction_max(ARRAY['shoes', 'running']::pdb.query[], 0.5)
ORDER BY id;

-- The whole row: each disjunct names its field in a query string.
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT id, pdb.score(id) FROM dismax_items
WHERE dismax_items @@@ pdb.disjunction_max(ARRAY['description:shoes', 'category:footwear']::pdb.query[], 0.3)
ORDER BY id;
SELECT id, description, category, pdb.score(id) FROM dismax_items
WHERE dismax_items @@@ pdb.disjunction_max(ARRAY['description:shoes', 'category:footwear']::pdb.query[], 0.3)
ORDER BY id;

-- Compare the rows and scores with the V1 builder on the same data.
SET paradedb.planner_warnings = 'off';
SELECT count(*) AS mismatches FROM (
    (SELECT id, pdb.score(id) FROM dismax_items
     WHERE id @@@ paradedb.disjunction_max(
         ARRAY[paradedb.match('description', 'shoes'), paradedb.match('description', 'running')], 0.5)
     EXCEPT
     SELECT id, pdb.score(id) FROM dismax_items
     WHERE description @@@ pdb.disjunction_max(ARRAY[pdb.match('shoes'), pdb.match('running')], 0.5))
    UNION ALL
    (SELECT id, pdb.score(id) FROM dismax_items
     WHERE description @@@ pdb.disjunction_max(ARRAY[pdb.match('shoes'), pdb.match('running')], 0.5)
     EXCEPT
     SELECT id, pdb.score(id) FROM dismax_items
     WHERE id @@@ paradedb.disjunction_max(
         ARRAY[paradedb.match('description', 'shoes'), paradedb.match('description', 'running')], 0.5))
) AS diff;

SELECT count(*) AS mismatches FROM (
    (SELECT id, pdb.score(id) FROM dismax_items
     WHERE id @@@ paradedb.disjunction_max(
         ARRAY[paradedb.parse('description:shoes'), paradedb.parse('category:footwear')], 0.3)
     EXCEPT
     SELECT id, pdb.score(id) FROM dismax_items
     WHERE dismax_items @@@ pdb.disjunction_max(ARRAY['description:shoes', 'category:footwear']::pdb.query[], 0.3))
    UNION ALL
    (SELECT id, pdb.score(id) FROM dismax_items
     WHERE dismax_items @@@ pdb.disjunction_max(ARRAY['description:shoes', 'category:footwear']::pdb.query[], 0.3)
     EXCEPT
     SELECT id, pdb.score(id) FROM dismax_items
     WHERE id @@@ paradedb.disjunction_max(
         ARRAY[paradedb.parse('description:shoes'), paradedb.parse('category:footwear')], 0.3))
) AS diff;

-- Without a tie breaker, only the best disjunct counts.
SELECT count(*) AS mismatches FROM (
    (SELECT id, pdb.score(id) FROM dismax_items
     WHERE id @@@ paradedb.disjunction_max(ARRAY[
         paradedb.boost(2, paradedb.match('description', 'shoes')), paradedb.match('description', 'running')])
     EXCEPT
     SELECT id, pdb.score(id) FROM dismax_items
     WHERE description @@@ pdb.disjunction_max(ARRAY[pdb.match('shoes')::pdb.boost(2), pdb.match('running')]))
    UNION ALL
    (SELECT id, pdb.score(id) FROM dismax_items
     WHERE description @@@ pdb.disjunction_max(ARRAY[pdb.match('shoes')::pdb.boost(2), pdb.match('running')])
     EXCEPT
     SELECT id, pdb.score(id) FROM dismax_items
     WHERE id @@@ paradedb.disjunction_max(ARRAY[
         paradedb.boost(2, paradedb.match('description', 'shoes')), paradedb.match('description', 'running')]))
) AS diff;
SELECT id, pdb.score(id) FROM dismax_items
WHERE description @@@ pdb.disjunction_max(ARRAY[pdb.match('shoes')::pdb.boost(2), pdb.match('running')])
ORDER BY id;

-- A term set across fields scores every match 1, like a constant DisMax query or a constant
-- query string.
SELECT count(*) FROM dismax_items
WHERE id @@@ paradedb.term_set(ARRAY[
    paradedb.term('rating', 4), paradedb.term('category', 'footwear'), paradedb.term('category', 'toys')]);
SELECT count(*) AS mismatches FROM (
    (SELECT id, pdb.score(id) FROM dismax_items
     WHERE id @@@ paradedb.term_set(ARRAY[
         paradedb.term('rating', 4), paradedb.term('category', 'footwear'), paradedb.term('category', 'toys')])
     EXCEPT
     SELECT id, pdb.score(id) FROM dismax_items
     WHERE dismax_items @@@ pdb.disjunction_max(
         ARRAY['rating: IN [4]', 'category: IN [footwear toys]']::pdb.query[])::pdb.const(1))
    UNION ALL
    (SELECT id, pdb.score(id) FROM dismax_items
     WHERE dismax_items @@@ pdb.disjunction_max(
         ARRAY['rating: IN [4]', 'category: IN [footwear toys]']::pdb.query[])::pdb.const(1)
     EXCEPT
     SELECT id, pdb.score(id) FROM dismax_items
     WHERE id @@@ paradedb.term_set(ARRAY[
         paradedb.term('rating', 4), paradedb.term('category', 'footwear'), paradedb.term('category', 'toys')]))
) AS diff;
SELECT count(*) AS mismatches FROM (
    (SELECT id, pdb.score(id) FROM dismax_items
     WHERE id @@@ paradedb.term_set(ARRAY[
         paradedb.term('rating', 4), paradedb.term('category', 'footwear'), paradedb.term('category', 'toys')])
     EXCEPT
     SELECT id, pdb.score(id) FROM dismax_items
     WHERE dismax_items @@@ 'rating: IN [4] OR category: IN [footwear toys]'::pdb.const(1))
    UNION ALL
    (SELECT id, pdb.score(id) FROM dismax_items
     WHERE dismax_items @@@ 'rating: IN [4] OR category: IN [footwear toys]'::pdb.const(1)
     EXCEPT
     SELECT id, pdb.score(id) FROM dismax_items
     WHERE id @@@ paradedb.term_set(ARRAY[
         paradedb.term('rating', 4), paradedb.term('category', 'footwear'), paradedb.term('category', 'toys')]))
) AS diff;
RESET paradedb.planner_warnings;

-- A DisMax query casts to pdb.boost and pdb.const like any pdb.query.
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT id, pdb.score(id) FROM dismax_items
WHERE description @@@ pdb.disjunction_max(ARRAY['shoes', 'running']::pdb.query[], 0.5)::pdb.boost(2)
ORDER BY id;
SELECT id, pdb.score(id) FROM dismax_items
WHERE description @@@ pdb.disjunction_max(ARRAY['shoes', 'running']::pdb.query[], 0.5)::pdb.boost(2)
ORDER BY id;
SELECT id, pdb.score(id) FROM dismax_items
WHERE description @@@ pdb.disjunction_max(ARRAY['shoes', 'running']::pdb.query[], 0.5)::pdb.const(1)
ORDER BY id;

-- Top K by score.
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT id, pdb.score(id) FROM dismax_items
WHERE dismax_items @@@ pdb.disjunction_max(ARRAY['description:shoes', 'category:footwear']::pdb.query[], 0.3)
ORDER BY pdb.score(id) DESC, id
LIMIT 3;
SELECT id, pdb.score(id) FROM dismax_items
WHERE dismax_items @@@ pdb.disjunction_max(ARRAY['description:shoes', 'category:footwear']::pdb.query[], 0.3)
ORDER BY pdb.score(id) DESC, id
LIMIT 3;

-- A disjunct can be another DisMax query.
SELECT id, pdb.score(id) FROM dismax_items
WHERE description @@@ pdb.disjunction_max(ARRAY[
    pdb.disjunction_max(ARRAY['shoes', 'running']::pdb.query[], 0.5),
    pdb.match('keyboard')
])
ORDER BY id;

-- A fielded DisMax query whose disjuncts could also read as V1 queries keeps its field. It scores
-- like the disjunct alone, in a custom plan and in a generic plan.
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT id, pdb.score(id) FROM dismax_items
WHERE description @@@ pdb.disjunction_max(ARRAY[pdb.all()])
ORDER BY id LIMIT 3;
SELECT id, pdb.score(id) FROM dismax_items
WHERE description @@@ pdb.disjunction_max(ARRAY[pdb.all()])
ORDER BY id LIMIT 3;
SELECT id, pdb.score(id) FROM dismax_items WHERE description @@@ pdb.all() ORDER BY id LIMIT 3;
PREPARE dismax_all(pdb.query) AS
SELECT id, pdb.score(id) FROM dismax_items WHERE description @@@ $1 ORDER BY id LIMIT 3;
SET plan_cache_mode = force_generic_plan;
EXECUTE dismax_all(pdb.disjunction_max(ARRAY[pdb.all()]));
RESET plan_cache_mode;
DEALLOCATE dismax_all;

-- Without an index scan, each row is matched on its own, with every field that a disjunct names.
SELECT count(*) FROM dismax_items
WHERE description @@@ pdb.disjunction_max(ARRAY[pdb.parse('category:footwear'), pdb.match('zzzz')]);
WITH c AS MATERIALIZED (SELECT * FROM dismax_items)
SELECT count(*) FROM c
WHERE c.description @@@ pdb.disjunction_max(ARRAY[pdb.parse('category:footwear'), pdb.match('zzzz')]);
WITH c AS MATERIALIZED (SELECT * FROM dismax_items)
SELECT count(*) FROM c
WHERE c.description @@@ pdb.disjunction_max(ARRAY[pdb.parse('category:footwear')::pdb.boost(2)]);

-- A generic plan classifies the query at execution time.
PREPARE dismax_param(pdb.query) AS
SELECT id, pdb.score(id) FROM dismax_items WHERE description @@@ $1 ORDER BY id;
SET plan_cache_mode = force_generic_plan;
EXECUTE dismax_param(pdb.disjunction_max(ARRAY['shoes', 'running']::pdb.query[], 0.5));
RESET plan_cache_mode;
DEALLOCATE dismax_param;

-- No disjuncts match no rows, as in V1.
SET paradedb.planner_warnings = 'off';
SELECT count(*) FROM dismax_items WHERE id @@@ paradedb.disjunction_max(ARRAY[]::paradedb.searchqueryinput[]);
RESET paradedb.planner_warnings;
SELECT count(*) FROM dismax_items
WHERE description @@@ pdb.disjunction_max(ARRAY[]::pdb.query[]);
SELECT count(*) FROM dismax_items
WHERE dismax_items @@@ pdb.disjunction_max(ARRAY[]::pdb.query[]);

-- On a columnar field, NOT drops a row whose field is NULL, like other predicates on the field.
CREATE TABLE dismax_nulls (id serial PRIMARY KEY, category text);
INSERT INTO dismax_nulls (category) VALUES ('shoes'), ('boots'), (NULL);
CREATE INDEX dismax_nulls_idx ON dismax_nulls USING paradedb (id, (category::pdb.literal));
SELECT id FROM dismax_nulls WHERE NOT (category @@@ 'shoes OR socks') ORDER BY id;
SELECT id FROM dismax_nulls WHERE NOT (category @@@ pdb.disjunction_max(ARRAY['shoes', 'socks']::pdb.query[])) ORDER BY id;
DROP TABLE dismax_nulls;

-- Errors.
SELECT pdb.disjunction_max(ARRAY['shoes', NULL]::pdb.query[]);
SELECT pdb.disjunction_max(NULL);
SELECT pdb.disjunction_max(NULL, 0.5);
SELECT pdb.disjunction_max(ARRAY['shoes']::pdb.query[], -0.5);
SELECT pdb.disjunction_max(ARRAY['shoes']::pdb.query[], 1.5);
SELECT pdb.disjunction_max(ARRAY['shoes']::pdb.query[], 'NaN');
SELECT pdb.disjunction_max(ARRAY['shoes']::pdb.query[], 'Infinity');
SELECT pdb.disjunction_max(ARRAY['shoes']::pdb.query[], 1);
SELECT id FROM dismax_items
WHERE dismax_items @@@ pdb.disjunction_max(ARRAY[pdb.term('shoes')]);
SELECT id FROM dismax_items
WHERE description ||| pdb.disjunction_max(ARRAY['shoes', 'running']::pdb.query[]);

DROP TABLE dismax_items;
