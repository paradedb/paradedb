\pset format unaligned
SET max_parallel_workers_per_gather = 0;
CREATE TABLE dismax_items (id int PRIMARY KEY, sku text, title text, description text);
INSERT INTO dismax_items VALUES
    (1, 'fox', 'cat', 'cat'),
    (2, 'fox', 'fox', 'fox'),
    (3, 'cat', 'fox', 'cat'),
    (4, 'cat', 'cat', 'fox'),
    (5, NULL, NULL, NULL);
CREATE INDEX dismax_idx ON dismax_items USING paradedb (id, (sku::pdb.literal), title, description);

-- Equal field statistics make the max, tie increment and sum directly comparable.
SELECT id, pdb.score(id) FROM dismax_items
WHERE (title ||| 'fox' OR description ||| 'fox')::pdb.dismax ORDER BY id;
SELECT id, pdb.score(id) FROM dismax_items
WHERE (title ||| 'fox' OR description ||| 'fox')::pdb.dismax(1) ORDER BY id;
SELECT id, pdb.score(id) FROM dismax_items
WHERE title ||| 'fox' OR description ||| 'fox' ORDER BY id;

SELECT id, pdb.score(id) FROM dismax_items WHERE (title ||| 'fox')::pdb.dismax ORDER BY id;
SELECT id, pdb.score(id) FROM dismax_items WHERE (title ||| 'fox' OR false)::pdb.dismax(0.1) ORDER BY id;

PREPARE weighted(text) AS
SELECT id, pdb.score(id) FROM dismax_items
WHERE (sku ||| $1::pdb.boost(50) OR title ||| $1::pdb.boost(20) OR description ||| $1)::pdb.dismax(0.1)
ORDER BY pdb.score(id) DESC, id LIMIT 4;
SELECT bool_or(line LIKE '%TopKScanExecState%') AS top_k,
       bool_or(line LIKE '%"disjunction_max"%') AS dismax
FROM explain_redact_oid($$EXECUTE weighted('fox')$$) AS plan(line);
EXECUTE weighted('fox');
SET plan_cache_mode = force_generic_plan;
EXECUTE weighted('fox');
EXECUTE weighted('cat');
EXECUTE weighted(NULL);
DEALLOCATE weighted;
PREPARE nullable(text) AS SELECT id FROM dismax_items
WHERE (title ||| $1 OR description ||| 'fox')::pdb.dismax ORDER BY id;
PREPARE negated(text) AS SELECT id FROM dismax_items
WHERE NOT ((sku ||| $1 OR description ||| 'fox')::pdb.dismax) ORDER BY id;
PREPARE plain_negated(text) AS SELECT id FROM dismax_items WHERE NOT (sku ||| $1) ORDER BY id;
PREPARE single_field(text) AS SELECT id, pdb.score(id) FROM dismax_items
WHERE (sku === $1::pdb.boost(10))::pdb.dismax ORDER BY id;
EXECUTE single_field('fox');
EXECUTE plain_negated('fox');
EXECUTE plain_negated(NULL);
EXECUTE nullable(NULL);
EXECUTE negated(NULL);
EXECUTE negated('fox');
SET plan_cache_mode = force_custom_plan;
EXECUTE single_field('fox');
EXECUTE plain_negated('fox');
EXECUTE plain_negated(NULL);
EXECUTE nullable(NULL);
EXECUTE negated(NULL);
EXECUTE negated('fox');
DEALLOCATE nullable;
DEALLOCATE plain_negated;
DEALLOCATE single_field;
RESET plan_cache_mode;

SET client_min_messages = error;
SELECT id FROM dismax_items WHERE NOT (id @@@ paradedb.term('sku', 'fox')) ORDER BY id;
SELECT id FROM dismax_items
WHERE NOT (id @@@ paradedb.disjunction_max(ARRAY[paradedb.term('sku', 'fox')])) ORDER BY id;

-- The outer OR adds to the score of the group. A self-join may disappear during planning.
SELECT id, pdb.score(id) FROM dismax_items a
WHERE ((title @@@ pdb.term('fox')::pdb.const(10) OR description @@@ pdb.match('fox')::pdb.const(4))::pdb.dismax(0.25)
       OR sku @@@ pdb.term('fox')::pdb.const(2))
  AND EXISTS (SELECT FROM dismax_items b WHERE b.id = a.id)
ORDER BY id;

SET paradedb.enable_custom_scan = off;
SET enable_indexscan = off;
SET enable_indexonlyscan = off;
SET enable_bitmapscan = off;
SELECT id FROM dismax_items WHERE (title ||| 'fox' OR description ||| 'fox')::pdb.dismax ORDER BY id;
EXECUTE negated(NULL);
EXECUTE negated('fox');
DEALLOCATE negated;
RESET paradedb.enable_custom_scan;
RESET client_min_messages;

SELECT id FROM dismax_items WHERE (title ||| 'fox' OR description ||| 'fox')::pdb.dismax(-0.1);
SELECT id FROM dismax_items WHERE (title ||| 'fox' OR description ||| 'fox')::pdb.dismax(1.1);
SELECT id FROM dismax_items WHERE (title ||| 'fox' OR description ||| 'fox')::pdb.dismax(NaN);
SELECT id FROM dismax_items WHERE (title ||| 'fox' OR description ||| 'fox')::pdb.dismax(0,1);
SELECT id FROM dismax_items WHERE (title ||| 'fox' OR description ||| 'fox'::pdb.boost(-1))::pdb.dismax;
SELECT id FROM dismax_items WHERE (title ||| 'fox'::pdb.const(-1))::pdb.dismax;
\set VERBOSITY default
SELECT id FROM dismax_items WHERE (title::pdb.simple ||| 'fox' OR description ||| 'fox')::pdb.dismax;
\set VERBOSITY terse
SELECT id FROM dismax_items WHERE (title ||| 'fox' AND description ||| 'fox')::pdb.dismax;
SELECT id FROM dismax_items WHERE (title ||| 'fox' OR id = 2)::pdb.dismax;
SELECT a.id FROM dismax_items a, dismax_items b WHERE (a.title ||| 'fox' OR b.title ||| 'fox')::pdb.dismax;
SELECT id FROM dismax_items WHERE (title ||| 'fox' OR description ||| random()::text)::pdb.dismax;
DROP TABLE dismax_items;
