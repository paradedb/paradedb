-- pdb.boolean builds the same query as paradedb.boolean.
\i common/common_setup.sql

CALL pdb.create_paradedb_test_table(schema_name => 'public', table_name => 'boolean_items');
CREATE INDEX boolean_items_idx ON boolean_items
USING paradedb (id, description, category, rating);

SELECT pdb.boolean(must => ARRAY['shoes']::pdb.query[], should => ARRAY['running']::pdb.query[]);

-- One field: the clauses search the column on the left-hand side. A should clause next to a
-- must clause only adds to the score.
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT id, pdb.score(id) FROM boolean_items
WHERE description @@@ pdb.boolean(must => ARRAY[pdb.match('shoes')], should => ARRAY[pdb.match('running')])
ORDER BY id;
SELECT id, description, pdb.score(id) FROM boolean_items
WHERE description @@@ pdb.boolean(must => ARRAY[pdb.match('shoes')], should => ARRAY[pdb.match('running')])
ORDER BY id;

-- Text clauses are parsed like the right-hand side of field @@@ 'text'.
SELECT id, pdb.score(id) FROM boolean_items
WHERE description @@@ pdb.boolean(must => ARRAY['shoes']::pdb.query[], should => ARRAY['running']::pdb.query[])
ORDER BY id;

-- minimum_should_match
SELECT id, description, pdb.score(id) FROM boolean_items
WHERE description @@@ pdb.boolean(
    should => ARRAY['sleek', 'running', 'shoes']::pdb.query[],
    minimum_should_match => 2
)
ORDER BY id;

-- must_not
SELECT id, description FROM boolean_items
WHERE description @@@ pdb.boolean(must => ARRAY['shoes']::pdb.query[], must_not => ARRAY['running']::pdb.query[])
ORDER BY id;

-- The whole row: each clause names its field in a query string.
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT id, pdb.score(id) FROM boolean_items
WHERE boolean_items @@@ pdb.boolean(
    must => ARRAY['category:footwear']::pdb.query[],
    should => ARRAY['description:shoes']::pdb.query[]
)
ORDER BY id;
SELECT id, description, category, pdb.score(id) FROM boolean_items
WHERE boolean_items @@@ pdb.boolean(
    must => ARRAY['category:footwear']::pdb.query[],
    should => ARRAY['description:shoes']::pdb.query[]
)
ORDER BY id;

-- Compare the rows and scores with the V1 builder on the same data.
SET paradedb.planner_warnings = 'off';
SELECT count(*) AS mismatches FROM (
    (SELECT id, pdb.score(id) FROM boolean_items
     WHERE id @@@ paradedb.boolean(
         must => ARRAY[paradedb.match('description', 'shoes')],
         should => ARRAY[paradedb.match('description', 'running')])
     EXCEPT
     SELECT id, pdb.score(id) FROM boolean_items
     WHERE description @@@ pdb.boolean(must => ARRAY[pdb.match('shoes')], should => ARRAY[pdb.match('running')]))
    UNION ALL
    (SELECT id, pdb.score(id) FROM boolean_items
     WHERE description @@@ pdb.boolean(must => ARRAY[pdb.match('shoes')], should => ARRAY[pdb.match('running')])
     EXCEPT
     SELECT id, pdb.score(id) FROM boolean_items
     WHERE id @@@ paradedb.boolean(
         must => ARRAY[paradedb.match('description', 'shoes')],
         should => ARRAY[paradedb.match('description', 'running')]))
) AS diff;

SELECT count(*) AS mismatches FROM (
    (SELECT id, pdb.score(id) FROM boolean_items
     WHERE id @@@ paradedb.boolean(
         should => ARRAY[paradedb.match('description', 'sleek'), paradedb.match('description', 'running'),
                         paradedb.match('description', 'shoes')],
         minimum_should_match => 2)
     EXCEPT
     SELECT id, pdb.score(id) FROM boolean_items
     WHERE description @@@ pdb.boolean(
         should => ARRAY[pdb.match('sleek'), pdb.match('running'), pdb.match('shoes')],
         minimum_should_match => 2))
    UNION ALL
    (SELECT id, pdb.score(id) FROM boolean_items
     WHERE description @@@ pdb.boolean(
         should => ARRAY[pdb.match('sleek'), pdb.match('running'), pdb.match('shoes')],
         minimum_should_match => 2)
     EXCEPT
     SELECT id, pdb.score(id) FROM boolean_items
     WHERE id @@@ paradedb.boolean(
         should => ARRAY[paradedb.match('description', 'sleek'), paradedb.match('description', 'running'),
                         paradedb.match('description', 'shoes')],
         minimum_should_match => 2))
) AS diff;

SELECT count(*) AS mismatches FROM (
    (SELECT id, pdb.score(id) FROM boolean_items
     WHERE id @@@ paradedb.boolean(
         must => ARRAY[paradedb.parse('category:footwear')],
         should => ARRAY[paradedb.parse('description:shoes')],
         must_not => ARRAY[paradedb.parse('description:running')])
     EXCEPT
     SELECT id, pdb.score(id) FROM boolean_items
     WHERE boolean_items @@@ pdb.boolean(
         must => ARRAY['category:footwear']::pdb.query[],
         should => ARRAY['description:shoes']::pdb.query[],
         must_not => ARRAY['description:running']::pdb.query[]))
    UNION ALL
    (SELECT id, pdb.score(id) FROM boolean_items
     WHERE boolean_items @@@ pdb.boolean(
         must => ARRAY['category:footwear']::pdb.query[],
         should => ARRAY['description:shoes']::pdb.query[],
         must_not => ARRAY['description:running']::pdb.query[])
     EXCEPT
     SELECT id, pdb.score(id) FROM boolean_items
     WHERE id @@@ paradedb.boolean(
         must => ARRAY[paradedb.parse('category:footwear')],
         should => ARRAY[paradedb.parse('description:shoes')],
         must_not => ARRAY[paradedb.parse('description:running')]))
) AS diff;

-- A boost of a compound query.
SELECT count(*) AS mismatches FROM (
    (SELECT id, pdb.score(id) FROM boolean_items
     WHERE id @@@ paradedb.boost(2, paradedb.boolean(
         should => ARRAY[paradedb.match('description', 'shoes'), paradedb.match('category', 'footwear')]))
     EXCEPT
     SELECT id, pdb.score(id) FROM boolean_items
     WHERE boolean_items @@@ pdb.boolean(
         should => ARRAY['description:shoes', 'category:footwear']::pdb.query[])::pdb.boost(2))
    UNION ALL
    (SELECT id, pdb.score(id) FROM boolean_items
     WHERE boolean_items @@@ pdb.boolean(
         should => ARRAY['description:shoes', 'category:footwear']::pdb.query[])::pdb.boost(2)
     EXCEPT
     SELECT id, pdb.score(id) FROM boolean_items
     WHERE id @@@ paradedb.boost(2, paradedb.boolean(
         should => ARRAY[paradedb.match('description', 'shoes'), paradedb.match('category', 'footwear')])))
) AS diff;
RESET paradedb.planner_warnings;

-- A boolean query casts to pdb.boost and pdb.const like any pdb.query.
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT id, pdb.score(id) FROM boolean_items
WHERE boolean_items @@@ pdb.boolean(should => ARRAY['description:shoes', 'category:footwear']::pdb.query[])::pdb.boost(2)
ORDER BY id;
SELECT id, pdb.score(id) FROM boolean_items
WHERE boolean_items @@@ pdb.boolean(should => ARRAY['description:shoes', 'category:footwear']::pdb.query[])::pdb.boost(2)
ORDER BY id;
SELECT id, pdb.score(id) FROM boolean_items
WHERE boolean_items @@@ pdb.boolean(should => ARRAY['description:shoes', 'category:footwear']::pdb.query[])::pdb.const(1)
ORDER BY id;

-- Next to other predicates, and as a Top K by score.
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT id, pdb.score(id) FROM boolean_items
WHERE description @@@ pdb.boolean(must => ARRAY['shoes']::pdb.query[], should => ARRAY['running']::pdb.query[])
  AND rating >= 4
ORDER BY pdb.score(id) DESC, id
LIMIT 2;
SELECT id, pdb.score(id) FROM boolean_items
WHERE description @@@ pdb.boolean(must => ARRAY['shoes']::pdb.query[], should => ARRAY['running']::pdb.query[])
  AND rating >= 4
ORDER BY pdb.score(id) DESC, id
LIMIT 2;

-- A clause can be another boolean query.
SELECT id, pdb.score(id) FROM boolean_items
WHERE description @@@ pdb.boolean(should => ARRAY[
    pdb.boolean(must => ARRAY['running', 'shoes']::pdb.query[]),
    pdb.match('keyboard')
])
ORDER BY id;

-- A fielded boolean whose clauses could also read as V1 queries keeps its field. It scores like
-- the clause alone, in a custom plan and in a generic plan.
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT id, pdb.score(id) FROM boolean_items
WHERE description @@@ pdb.boolean(should => ARRAY[pdb.all()])
ORDER BY id LIMIT 3;
SELECT id, pdb.score(id) FROM boolean_items
WHERE description @@@ pdb.boolean(should => ARRAY[pdb.all()])
ORDER BY id LIMIT 3;
SELECT id, pdb.score(id) FROM boolean_items WHERE description @@@ pdb.all() ORDER BY id LIMIT 3;
PREPARE boolean_all(pdb.query) AS
SELECT id, pdb.score(id) FROM boolean_items WHERE description @@@ $1 ORDER BY id LIMIT 3;
SET plan_cache_mode = force_generic_plan;
EXECUTE boolean_all(pdb.boolean(should => ARRAY[pdb.all()]));
RESET plan_cache_mode;
DEALLOCATE boolean_all;

-- Without an index scan, each row is matched on its own, with every field that a clause names.
SELECT count(*) FROM boolean_items
WHERE description @@@ pdb.boolean(should => ARRAY[pdb.parse('category:footwear'), pdb.match('zzzz')]);
WITH c AS MATERIALIZED (SELECT * FROM boolean_items)
SELECT count(*) FROM c
WHERE c.description @@@ pdb.boolean(should => ARRAY[pdb.parse('category:footwear'), pdb.match('zzzz')]);
WITH c AS MATERIALIZED (SELECT * FROM boolean_items)
SELECT count(*) FROM c
WHERE c.description @@@ pdb.boolean(should => ARRAY[pdb.parse('category:footwear')::pdb.boost(2)]);

-- With only must_not clauses, a boolean query matches no rows, as in V1. Add pdb.all() to must
-- to exclude rows from all rows.
SET paradedb.planner_warnings = 'off';
SELECT count(*) FROM boolean_items
WHERE id @@@ paradedb.boolean(must_not => ARRAY[paradedb.match('description', 'shoes')]);
RESET paradedb.planner_warnings;
SELECT count(*) FROM boolean_items
WHERE description @@@ pdb.boolean(must_not => ARRAY['shoes']::pdb.query[]);
SELECT count(*) FROM boolean_items
WHERE boolean_items @@@ pdb.boolean(must => ARRAY[pdb.all()], must_not => ARRAY['description:shoes']::pdb.query[]);
SELECT count(*) FROM boolean_items WHERE NOT (description ||| 'shoes');

-- Without clauses, a boolean query matches no rows, as in V1.
SET paradedb.planner_warnings = 'off';
SELECT count(*) FROM boolean_items WHERE id @@@ paradedb.boolean(should => ARRAY[]::paradedb.searchqueryinput[]);
RESET paradedb.planner_warnings;
SELECT count(*) FROM boolean_items WHERE description @@@ pdb.boolean();
SELECT count(*) FROM boolean_items WHERE boolean_items @@@ pdb.boolean(should => ARRAY[]::pdb.query[]);

-- A boosted clause and a constant-score clause need a cast to pdb.query.
SELECT id, pdb.score(id) FROM boolean_items
WHERE description @@@ pdb.boolean(should => ARRAY['shoes'::pdb.boost(2), 'running'::pdb.const(1)]::pdb.query[])
ORDER BY id;

-- A generic plan classifies the query at execution time.
PREPARE boolean_param(pdb.query) AS
SELECT id, pdb.score(id) FROM boolean_items WHERE description @@@ $1 ORDER BY id;
SET plan_cache_mode = force_generic_plan;
EXECUTE boolean_param(pdb.boolean(must => ARRAY['shoes']::pdb.query[], should => ARRAY['running']::pdb.query[]));
RESET plan_cache_mode;
DEALLOCATE boolean_param;

-- On a columnar field, NOT drops a row whose field is NULL, like other predicates on the field.
CREATE TABLE boolean_nulls (id serial PRIMARY KEY, category text);
INSERT INTO boolean_nulls (category) VALUES ('shoes'), ('boots'), (NULL);
CREATE INDEX boolean_nulls_idx ON boolean_nulls USING paradedb (id, (category::pdb.literal));
SELECT id FROM boolean_nulls WHERE NOT (category @@@ 'shoes OR socks') ORDER BY id;
SELECT id FROM boolean_nulls WHERE NOT (category @@@ pdb.boolean(should => ARRAY['shoes', 'socks']::pdb.query[])) ORDER BY id;
DROP TABLE boolean_nulls;

-- Errors.
SELECT pdb.boolean(must => ARRAY['shoes']::pdb.query[], minimum_should_match => -1);
SELECT pdb.boolean(must => ARRAY['shoes', NULL]::pdb.query[]);
SELECT pdb.boolean(must => NULL);
SELECT pdb.boolean(should => ARRAY['shoes']::pdb.query[], must_not => NULL);
SELECT pdb.boolean(should => ARRAY['shoes'::pdb.boost(2), 'running'::pdb.const(1)]);
SELECT id FROM boolean_items
WHERE boolean_items @@@ pdb.boolean(must => ARRAY[pdb.term('shoes')]);
SELECT id FROM boolean_items
WHERE description ||| pdb.boolean(must => ARRAY['shoes']::pdb.query[]);

DROP TABLE boolean_items;
