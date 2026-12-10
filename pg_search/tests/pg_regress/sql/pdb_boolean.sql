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

-- A generic plan classifies the query at execution time.
PREPARE boolean_param(pdb.query) AS
SELECT id, pdb.score(id) FROM boolean_items WHERE description @@@ $1 ORDER BY id;
SET plan_cache_mode = force_generic_plan;
EXECUTE boolean_param(pdb.boolean(must => ARRAY['shoes']::pdb.query[], should => ARRAY['running']::pdb.query[]));
RESET plan_cache_mode;
DEALLOCATE boolean_param;

-- NOT drops a row whose field is NULL, like other predicates on the field.
CREATE TABLE boolean_nulls (id serial PRIMARY KEY, category text);
INSERT INTO boolean_nulls (category) VALUES ('shoes'), ('boots'), (NULL);
CREATE INDEX boolean_nulls_idx ON boolean_nulls USING paradedb (id, (category::pdb.literal));
SELECT id FROM boolean_nulls WHERE NOT (category @@@ 'shoes OR socks') ORDER BY id;
SELECT id FROM boolean_nulls WHERE NOT (category @@@ pdb.boolean(should => ARRAY['shoes', 'socks']::pdb.query[])) ORDER BY id;
DROP TABLE boolean_nulls;

-- Errors.
SELECT pdb.boolean(must => ARRAY['shoes']::pdb.query[], minimum_should_match => -1);
SELECT pdb.boolean(must => ARRAY['shoes', NULL]::pdb.query[]);
SELECT id FROM boolean_items
WHERE boolean_items @@@ pdb.boolean(must => ARRAY[pdb.term('shoes')]);
SELECT id FROM boolean_items
WHERE description ||| pdb.boolean(must => ARRAY['shoes']::pdb.query[]);

DROP TABLE boolean_items;
