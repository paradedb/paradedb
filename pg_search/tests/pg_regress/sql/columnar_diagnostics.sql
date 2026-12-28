-- When a field has no columnar storage, the warning or error shows the index. Its HINT shows how
-- to add columnar storage and keep the tokenizer and its options.
-- pg_search looks up the citext type once per backend. Create citext before the first index.
CREATE EXTENSION IF NOT EXISTS citext;
SET max_parallel_workers_per_gather = 0;
SET paradedb.enable_aggregate_custom_scan = on;
\set VERBOSITY default

CREATE TABLE columnar_diag (
    id int PRIMARY KEY,
    title text,
    category text,
    body text COLLATE "C",
    metadata jsonb
);
INSERT INTO columnar_diag VALUES
    (1, 'Product A', 'electronics', 'running databases', '{"color": "Blue"}'),
    (2, 'Product B', 'electronics', 'a database', '{"size": "M"}'),
    (3, 'Product A', 'books', 'database design', '{"color": "Red"}');
CREATE INDEX columnar_diag_idx ON columnar_diag
USING paradedb (id, title, (category::pdb.unicode_words('columnar=true')),
                (body::pdb.simple('stemmer=english')), metadata);

-- GROUP BY a column without columnar storage.
EXPLAIN (COSTS OFF)
SELECT title, COUNT(*) FROM columnar_diag
WHERE category ||| 'electronics' GROUP BY title ORDER BY title;

-- An aggregate over a column without columnar storage.
EXPLAIN (COSTS OFF)
SELECT COUNT(title) FROM columnar_diag WHERE category ||| 'electronics';

-- Top K ordered by a column without columnar storage, first or after a columnar one.
EXPLAIN (COSTS OFF)
SELECT id FROM columnar_diag WHERE body ||| 'database' ORDER BY body LIMIT 1;
EXPLAIN (COSTS OFF)
SELECT id FROM columnar_diag WHERE body ||| 'database' ORDER BY id, body LIMIT 1;

-- A columnar column sorted by lower(). The HINT adds the expression, not columnar storage.
EXPLAIN (COSTS OFF)
SELECT id FROM columnar_diag WHERE body ||| 'database' ORDER BY lower(category) LIMIT 1;

-- pdb.exists() on a path of a JSON column without columnar storage.
SELECT id FROM columnar_diag WHERE (metadata->'color') @@@ pdb.exists();

-- pdb.agg() over a stemmed column without columnar storage.
SELECT pdb.agg('{"terms": {"field": "body"}}') FROM columnar_diag WHERE body ||| 'database';

SELECT id FROM columnar_diag WHERE body ||| 'databases' ORDER BY id;
SELECT id FROM columnar_diag WHERE metadata->>'color' ||| 'blue' ORDER BY id;

-- Recreate the index as the HINTs show. Every query above then uses the index, and the search
-- results stay the same.
DROP INDEX columnar_diag_idx;
CREATE INDEX columnar_diag_idx ON columnar_diag
USING paradedb (id, (title::pdb.unicode_words('columnar=true')),
                (category::pdb.unicode_words('columnar=true')),
                (body::pdb.simple('stemmer=english', 'columnar=true')),
                (metadata::pdb.unicode_words('columnar=true')));
EXPLAIN (COSTS OFF)
SELECT title, COUNT(*) FROM columnar_diag
WHERE category ||| 'electronics' GROUP BY title ORDER BY title;
SELECT title, COUNT(*) FROM columnar_diag
WHERE category ||| 'electronics' GROUP BY title ORDER BY title;
EXPLAIN (COSTS OFF)
SELECT COUNT(title) FROM columnar_diag WHERE category ||| 'electronics';
SELECT COUNT(title) FROM columnar_diag WHERE category ||| 'electronics';
EXPLAIN (COSTS OFF)
SELECT id FROM columnar_diag WHERE body ||| 'database' ORDER BY body LIMIT 1;
SELECT id FROM columnar_diag WHERE body ||| 'database' ORDER BY body LIMIT 1;
SELECT id FROM columnar_diag WHERE (metadata->'color') @@@ pdb.exists() ORDER BY id;
SELECT pdb.agg('{"terms": {"field": "body"}}') FROM columnar_diag WHERE body ||| 'database';
SELECT id FROM columnar_diag WHERE body ||| 'databases' ORDER BY id;
SELECT id FROM columnar_diag WHERE metadata->>'color' ||| 'blue' ORDER BY id;
DROP TABLE columnar_diag;

-- With pdb in search_path, the HINT still writes the tokenizer as pdb.<name>. It also
-- shows a column that has an alias or an expression. It writes the expression as
-- pg_get_indexdef does, before the planner folds constants and inlines SQL functions.
CREATE FUNCTION columnar_diag_up(t text) RETURNS text IMMUTABLE LANGUAGE sql AS $$ SELECT upper(t) $$;
CREATE TABLE columnar_diag_expr (id int PRIMARY KEY, lt text, ng text, ci citext, meta jsonb);
INSERT INTO columnar_diag_expr VALUES (1, 'Foo Bar', 'abcdef', 'AbC', '{"color": "Blue"}');
CREATE INDEX columnar_diag_expr_idx ON columnar_diag_expr
USING paradedb (id, (lower(lt)::pdb.simple('alias=lt_lower')),
                ((lt || ('a' || 'b'))::pdb.simple('alias=lt_ab')),
                (columnar_diag_up(lt)::pdb.simple('alias=lt_up')),
                (ng::pdb.ngram(3, 5, 'alias=ng3')), ci,
                (meta::pdb.simple('stemmer=english')));
SELECT pg_get_indexdef('columnar_diag_expr_idx'::regclass);
SET search_path = public, pdb;
SELECT id FROM columnar_diag_expr WHERE lower(lt) @@@ pdb.exists();
SELECT id FROM columnar_diag_expr WHERE (lt || ('a' || 'b')) @@@ pdb.exists();
SELECT id FROM columnar_diag_expr WHERE columnar_diag_up(lt) @@@ pdb.exists();
SELECT id FROM columnar_diag_expr WHERE ng @@@ pdb.exists();
SELECT id FROM columnar_diag_expr WHERE (meta->'color') @@@ pdb.exists();
RESET search_path;
-- A citext column has no tokenizer to add 'columnar=true' to, so the HINT asks for a feature
-- request.
SELECT id FROM columnar_diag_expr WHERE ci @@@ pdb.exists();

-- Recreate the index as the HINTs show. The queries above then find the row.
DROP INDEX columnar_diag_expr_idx;
CREATE INDEX columnar_diag_expr_idx ON columnar_diag_expr
USING paradedb (id, (lower(lt)::pdb.simple('alias=lt_lower', 'columnar=true')),
                ((lt || ('a'::text || 'b'::text))::pdb.simple('alias=lt_ab', 'columnar=true')),
                (columnar_diag_up(lt)::pdb.simple('alias=lt_up', 'columnar=true')),
                (ng::pdb.ngram('3', '5', 'alias=ng3', 'columnar=true')), ci,
                (meta::pdb.simple('stemmer=english', 'columnar=true')));
SELECT id FROM columnar_diag_expr WHERE lower(lt) @@@ pdb.exists();
SELECT id FROM columnar_diag_expr WHERE (lt || ('a' || 'b')) @@@ pdb.exists();
SELECT id FROM columnar_diag_expr WHERE columnar_diag_up(lt) @@@ pdb.exists();
SELECT id FROM columnar_diag_expr WHERE ng @@@ pdb.exists();
SELECT id FROM columnar_diag_expr WHERE (meta->'color') @@@ pdb.exists();
DROP TABLE columnar_diag_expr;
DROP FUNCTION columnar_diag_up;

-- A field that the deprecated text_fields option configures. The error shows the field and the
-- index, but no tokenizer.
CREATE TABLE columnar_diag_v1 (id int PRIMARY KEY, body text);
INSERT INTO columnar_diag_v1 VALUES (1, 'running fast');
SET client_min_messages = error;
CREATE INDEX columnar_diag_v1_idx ON columnar_diag_v1 USING bm25 (id, body)
WITH (key_field = 'id', text_fields = '{"body": {"tokenizer": {"type": "default", "stemmer": "English"}, "fast": false}}');
RESET client_min_messages;
SELECT id FROM columnar_diag_v1 WHERE body @@@ pdb.exists();
DROP TABLE columnar_diag_v1;

-- pdb.json_dynamic takes no columnar option, so the HINT asks for a feature request.
CREATE TABLE columnar_diag_dyn (id int PRIMARY KEY, c jsonb, tag text);
INSERT INTO columnar_diag_dyn VALUES (1, '{"k": "Red"}', 'x');
CREATE INDEX columnar_diag_dyn_idx ON columnar_diag_dyn
USING paradedb (id, (c::pdb.json_dynamic('match_key(k)=simple')), tag);
EXPLAIN (COSTS OFF)
SELECT c->>'k', COUNT(*) FROM columnar_diag_dyn WHERE tag ||| 'x' GROUP BY 1;
DROP TABLE columnar_diag_dyn;

-- Top K ordered by columns that the index doesn't have. The HINT adds the column.
CREATE TABLE columnar_diag_add (
    id int PRIMARY KEY,
    body text,
    price int,
    name text COLLATE "C",
    added timestamptz
);
INSERT INTO columnar_diag_add VALUES
    (1, 'shoes', 10, 'b', '2026-01-02'),
    (2, 'shoes', 5, 'a', '2026-01-01');
CREATE INDEX columnar_diag_add_idx ON columnar_diag_add USING paradedb (id, body);
EXPLAIN (COSTS OFF)
SELECT id FROM columnar_diag_add WHERE body ||| 'shoes' ORDER BY price LIMIT 1;
EXPLAIN (COSTS OFF)
SELECT id FROM columnar_diag_add WHERE body ||| 'shoes' ORDER BY id, name LIMIT 1;
EXPLAIN (COSTS OFF)
SELECT id FROM columnar_diag_add WHERE body ||| 'shoes' ORDER BY added LIMIT 1;
SELECT id FROM columnar_diag_add WHERE body ||| 'shoes' ORDER BY price LIMIT 1;
SELECT id FROM columnar_diag_add WHERE body ||| 'shoes' ORDER BY name LIMIT 1;
SELECT id FROM columnar_diag_add WHERE body ||| 'shoes' ORDER BY added LIMIT 1;
-- Recreate the index as the HINTs show. Top K then uses it, and the results stay the same.
DROP INDEX columnar_diag_add_idx;
CREATE INDEX columnar_diag_add_idx ON columnar_diag_add
USING paradedb (id, body, price, (name::pdb.literal), added);
EXPLAIN (COSTS OFF)
SELECT id FROM columnar_diag_add WHERE body ||| 'shoes' ORDER BY price LIMIT 1;
EXPLAIN (COSTS OFF)
SELECT id FROM columnar_diag_add WHERE body ||| 'shoes' ORDER BY id, name LIMIT 1;
EXPLAIN (COSTS OFF)
SELECT id FROM columnar_diag_add WHERE body ||| 'shoes' ORDER BY added LIMIT 1;
SELECT id FROM columnar_diag_add WHERE body ||| 'shoes' ORDER BY price LIMIT 1;
SELECT id FROM columnar_diag_add WHERE body ||| 'shoes' ORDER BY name LIMIT 1;
SELECT id FROM columnar_diag_add WHERE body ||| 'shoes' ORDER BY added LIMIT 1;
DROP TABLE columnar_diag_add;

-- A join or a DISTINCT runs on the DataFusion backend. Its warning and its pdb.agg() error give
-- the same HINT.
CREATE TABLE columnar_diag_a (id int PRIMARY KEY, t text, s text, k jsonb);
CREATE TABLE columnar_diag_b (id int PRIMARY KEY, a_id int, t text);
INSERT INTO columnar_diag_a VALUES
    (1, 'x', 'running shoes', '{"c": "red"}'),
    (2, 'y', 'run fast', '{"c": "blue"}');
INSERT INTO columnar_diag_b VALUES (1, 1, 'x'), (2, 2, 'x');
CREATE INDEX columnar_diag_a_idx ON columnar_diag_a
USING paradedb (id, t, (s::pdb.simple('stemmer=english')), k);
CREATE INDEX columnar_diag_b_idx ON columnar_diag_b USING paradedb (id, a_id, t);
SELECT a.t, COUNT(*) FROM columnar_diag_a a JOIN columnar_diag_b b ON a.id = b.a_id
WHERE b.t ||| 'x' GROUP BY a.t ORDER BY a.t;
SELECT a.id, a.t, COUNT(*) FROM columnar_diag_a a JOIN columnar_diag_b b ON a.id = b.a_id
WHERE b.t ||| 'x' GROUP BY a.id ORDER BY a.id;
SELECT COUNT(a.s) FROM columnar_diag_a a JOIN columnar_diag_b b ON a.id = b.a_id
WHERE b.t ||| 'x';
SELECT DISTINCT t FROM columnar_diag_a WHERE s ||| 'run' ORDER BY t;
SELECT pdb.agg('{"terms": {"field": "s"}}')
FROM columnar_diag_a a JOIN columnar_diag_b b ON a.id = b.a_id WHERE b.t ||| 'x';
SELECT pdb.agg('{"terms": {"field": "a.t"}}')
FROM columnar_diag_a a JOIN columnar_diag_b b ON a.id = b.a_id WHERE b.t ||| 'x';
SELECT pdb.agg('{"terms": {"field": "k.c"}}')
FROM columnar_diag_a a JOIN columnar_diag_b b ON a.id = b.a_id WHERE b.t ||| 'x';
-- The same HINT for a window function.
SELECT id, pdb.combine_agg(pdb.agg('{"terms": {"field": "s"}}')) OVER ()
FROM columnar_diag_a WHERE s ||| 'run' GROUP BY id ORDER BY id;
SELECT a.id, pdb.combine_agg(pdb.agg('{"terms": {"field": "a.t"}}')) OVER ()
FROM columnar_diag_a a JOIN columnar_diag_b b ON a.id = b.a_id WHERE b.t ||| 'x' GROUP BY a.id ORDER BY a.id;
SELECT a.id, pdb.agg('{"terms": {"field": "a.t"}}') OVER ()
FROM columnar_diag_a a JOIN columnar_diag_b b ON a.id = b.a_id WHERE b.t ||| 'x' ORDER BY a.id LIMIT 1;
SELECT a.id, COUNT(a.t) OVER ()
FROM columnar_diag_a a JOIN columnar_diag_b b ON a.id = b.a_id WHERE b.t ||| 'x' ORDER BY a.id LIMIT 1;
SELECT a.id, COUNT(*) FILTER (WHERE a.t = 'x') OVER () + 1 AS n
FROM columnar_diag_a a JOIN columnar_diag_b b ON a.id = b.a_id WHERE b.t ||| 'x' ORDER BY a.id LIMIT 1;
-- Recreate the index as the HINTs show. The DataFusion backend then runs every query above, and
-- the search results stay the same.
DROP INDEX columnar_diag_a_idx;
CREATE INDEX columnar_diag_a_idx ON columnar_diag_a
USING paradedb (id, (t::pdb.unicode_words('columnar=true')),
                (s::pdb.simple('stemmer=english', 'columnar=true')),
                (k::pdb.unicode_words('columnar=true')));
EXPLAIN (COSTS OFF)
SELECT a.t, COUNT(*) FROM columnar_diag_a a JOIN columnar_diag_b b ON a.id = b.a_id
WHERE b.t ||| 'x' GROUP BY a.t;
SELECT a.t, COUNT(*) FROM columnar_diag_a a JOIN columnar_diag_b b ON a.id = b.a_id
WHERE b.t ||| 'x' GROUP BY a.t ORDER BY a.t;
EXPLAIN (COSTS OFF)
SELECT a.id, a.t, COUNT(*) FROM columnar_diag_a a JOIN columnar_diag_b b ON a.id = b.a_id
WHERE b.t ||| 'x' GROUP BY a.id;
SELECT a.id, a.t, COUNT(*) FROM columnar_diag_a a JOIN columnar_diag_b b ON a.id = b.a_id
WHERE b.t ||| 'x' GROUP BY a.id ORDER BY a.id;
EXPLAIN (COSTS OFF)
SELECT COUNT(a.s) FROM columnar_diag_a a JOIN columnar_diag_b b ON a.id = b.a_id
WHERE b.t ||| 'x';
SELECT COUNT(a.s) FROM columnar_diag_a a JOIN columnar_diag_b b ON a.id = b.a_id
WHERE b.t ||| 'x';
EXPLAIN (COSTS OFF)
SELECT DISTINCT t FROM columnar_diag_a WHERE s ||| 'run';
SELECT DISTINCT t FROM columnar_diag_a WHERE s ||| 'run' ORDER BY t;
SELECT pdb.agg('{"terms": {"field": "s"}}')
FROM columnar_diag_a a JOIN columnar_diag_b b ON a.id = b.a_id WHERE b.t ||| 'x';
SELECT pdb.agg('{"terms": {"field": "a.t"}}')
FROM columnar_diag_a a JOIN columnar_diag_b b ON a.id = b.a_id WHERE b.t ||| 'x';
SELECT pdb.agg('{"terms": {"field": "k.c"}}')
FROM columnar_diag_a a JOIN columnar_diag_b b ON a.id = b.a_id WHERE b.t ||| 'x';
SELECT id, pdb.combine_agg(pdb.agg('{"terms": {"field": "s"}}')) OVER ()
FROM columnar_diag_a WHERE s ||| 'run' GROUP BY id ORDER BY id;
SELECT a.id, pdb.combine_agg(pdb.agg('{"terms": {"field": "a.t"}}')) OVER ()
FROM columnar_diag_a a JOIN columnar_diag_b b ON a.id = b.a_id WHERE b.t ||| 'x' GROUP BY a.id ORDER BY a.id;
SELECT a.id, pdb.agg('{"terms": {"field": "a.t"}}') OVER ()
FROM columnar_diag_a a JOIN columnar_diag_b b ON a.id = b.a_id WHERE b.t ||| 'x' ORDER BY a.id LIMIT 1;
SELECT a.id, COUNT(a.t) OVER ()
FROM columnar_diag_a a JOIN columnar_diag_b b ON a.id = b.a_id WHERE b.t ||| 'x' ORDER BY a.id LIMIT 1;
SELECT a.id, COUNT(*) FILTER (WHERE a.t = 'x') OVER () + 1 AS n
FROM columnar_diag_a a JOIN columnar_diag_b b ON a.id = b.a_id WHERE b.t ||| 'x' ORDER BY a.id LIMIT 1;
DROP TABLE columnar_diag_a, columnar_diag_b;

-- PostgreSQL can't compute a window over a uuid column that is stored as bytes, so the reason of
-- the join scan is in the DETAIL of an error. The error has the HINT of that reason.
CREATE TABLE columnar_diag_uuid (id int PRIMARY KEY, u uuid, t text);
INSERT INTO columnar_diag_uuid VALUES (1, '11111111-1111-1111-1111-111111111111', 'x');
CREATE INDEX columnar_diag_uuid_idx ON columnar_diag_uuid USING paradedb (id, u, t);
SELECT id, pdb.agg('{"value_count": {"field": "u"}}') OVER (),
       pdb.agg('{"terms": {"field": "t"}}') OVER ()
FROM columnar_diag_uuid WHERE t ||| 'x' ORDER BY id LIMIT 1;
DROP INDEX columnar_diag_uuid_idx;
CREATE INDEX columnar_diag_uuid_idx ON columnar_diag_uuid
USING paradedb (id, u, (t::pdb.unicode_words('columnar=true')));
SELECT id, pdb.agg('{"value_count": {"field": "u"}}') OVER (),
       pdb.agg('{"terms": {"field": "t"}}') OVER ()
FROM columnar_diag_uuid WHERE t ||| 'x' ORDER BY id LIMIT 1;
DROP TABLE columnar_diag_uuid;

-- A field of a composite type. The HINT changes the type of the field.
CREATE TYPE columnar_diag_fields AS (summary pdb.simple('stemmer=english'));
CREATE TABLE columnar_diag_comp (id int PRIMARY KEY, summary text);
INSERT INTO columnar_diag_comp VALUES (1, 'running databases');
CREATE INDEX columnar_diag_comp_idx ON columnar_diag_comp
USING paradedb (id, (ROW(summary)::columnar_diag_fields));
SELECT id FROM columnar_diag_comp WHERE summary @@@ pdb.exists();
SELECT id FROM columnar_diag_comp WHERE summary ||| 'run';
DROP INDEX columnar_diag_comp_idx;
ALTER TYPE columnar_diag_fields
    ALTER ATTRIBUTE summary TYPE pdb.simple('stemmer=english', 'columnar=true');
CREATE INDEX columnar_diag_comp_idx ON columnar_diag_comp
USING paradedb (id, (ROW(summary)::columnar_diag_fields));
SELECT id FROM columnar_diag_comp WHERE summary @@@ pdb.exists();
SELECT id FROM columnar_diag_comp WHERE summary ||| 'run';
DROP TABLE columnar_diag_comp;
DROP TYPE columnar_diag_fields;

-- A partitioned table. One warning shows the partitioned index, not the indexes of its
-- partitions.
CREATE TABLE columnar_diag_part (id int, category text, body text COLLATE "C")
PARTITION BY RANGE (id);
CREATE TABLE columnar_diag_part_1 PARTITION OF columnar_diag_part FOR VALUES FROM (0) TO (100);
CREATE TABLE columnar_diag_part_2 PARTITION OF columnar_diag_part FOR VALUES FROM (100) TO (200);
INSERT INTO columnar_diag_part VALUES (1, 'a', 'hello world'), (150, 'a', 'hello there');
CREATE INDEX columnar_diag_part_idx ON columnar_diag_part
USING paradedb (id, (category::pdb.unicode_words('columnar=true')),
                (body::pdb.simple('stemmer=english')));
EXPLAIN (COSTS OFF)
SELECT id FROM columnar_diag_part WHERE category ||| 'a' ORDER BY body LIMIT 1;
SELECT id FROM columnar_diag_part WHERE body @@@ pdb.exists();
-- Recreate the index as the HINT shows. Top K and pdb.exists() then use it.
DROP INDEX columnar_diag_part_idx;
CREATE INDEX columnar_diag_part_idx ON columnar_diag_part
USING paradedb (id, (category::pdb.unicode_words('columnar=true')),
                (body::pdb.simple('stemmer=english', 'columnar=true')));
EXPLAIN (COSTS OFF)
SELECT id FROM columnar_diag_part WHERE category ||| 'a' ORDER BY body LIMIT 1;
SELECT id FROM columnar_diag_part WHERE body @@@ pdb.exists() ORDER BY id;
DROP TABLE columnar_diag_part;

DROP EXTENSION citext;
RESET paradedb.enable_aggregate_custom_scan;
RESET max_parallel_workers_per_gather;
