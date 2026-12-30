-- The record and expand_dots options of a tokenizer cast set the same index options as
-- paradedb.field, text_fields and json_fields.
\i common/common_setup.sql

-- record
CREATE TABLE record_items (id serial PRIMARY KEY, body text);
INSERT INTO record_items (body) VALUES ('running shoes running'), ('shoes for running');
CREATE INDEX record_idx ON record_items USING paradedb (id, (body::pdb.simple('record=basic')));
SELECT name, record FROM pdb.schema('record_idx') WHERE name = 'body';
-- Without frequencies, both rows score the same. Without positions, a phrase query fails.
SELECT id, pdb.score(id) FROM record_items WHERE body ||| 'running' ORDER BY id;
SELECT id FROM record_items WHERE body ### 'running shoes' ORDER BY id;
SELECT id FROM record_items WHERE body @@@ '"running shoes"' ORDER BY id;
DROP INDEX record_idx;

CREATE INDEX record_idx ON record_items USING paradedb (id, (body::pdb.simple('record=freq')));
SELECT name, record FROM pdb.schema('record_idx') WHERE name = 'body';
SELECT id, pdb.score(id) FROM record_items WHERE body ||| 'running' ORDER BY id;
DROP INDEX record_idx;

-- literal_normalized defaults to basic. The value is case-insensitive.
CREATE INDEX record_idx ON record_items USING paradedb (id, (body::pdb.literal_normalized('record=Position')));
SELECT name, record FROM pdb.schema('record_idx') WHERE name = 'body';
DROP INDEX record_idx;

SELECT 'a'::pdb.simple('record=basic', 'record=freq')::text[];
SELECT 'a'::pdb.simple('lowercase=true', 'lowercase=false')::text[];
SELECT 'a'::pdb.simple('columnar=true', 'columnar=true')::text[];
SELECT 'a'::pdb.ngram('min=1', 'max=3', 'min=2')::text[];
SELECT 'a'::pdb.literal('alias=x', 'alias=y')::text[];
SELECT 'a'::pdb.simple('expand_dots=true', 'expand_dots=false')::text[];
DROP TABLE record_items;

-- expand_dots
CREATE TABLE expand_dots_items (id serial PRIMARY KEY, metadata jsonb);
INSERT INTO expand_dots_items (metadata) VALUES
    ('{"a.b": "dotted"}'),
    ('{"a": {"b": "nested"}}');

-- The key a.b stays one key, so only the nested key matches the path a.b.
CREATE INDEX expand_dots_idx ON expand_dots_items
USING paradedb (id, (metadata::pdb.unicode_words('expand_dots=false', 'record=basic')));
SELECT name, expand_dots, record FROM pdb.schema('expand_dots_idx') WHERE name = 'metadata';
SELECT id FROM expand_dots_items WHERE id @@@ pdb.parse('metadata.a.b:dotted OR metadata.a.b:nested') ORDER BY id;
SELECT id FROM expand_dots_items WHERE metadata @@@ 'a\.b:dotted' ORDER BY id;
DROP INDEX expand_dots_idx;

-- pdb.literal parses its type modifiers in literal_typmod_in.
CREATE INDEX expand_dots_idx ON expand_dots_items
USING paradedb (id, (metadata::pdb.literal('expand_dots=false')));
SELECT name, expand_dots FROM pdb.schema('expand_dots_idx') WHERE name = 'metadata';
SELECT id FROM expand_dots_items WHERE metadata @@@ 'a\.b:dotted' ORDER BY id;
DROP INDEX expand_dots_idx;

-- expand_dots is only for JSON.
CREATE TABLE expand_dots_text (id serial PRIMARY KEY, body text);
CREATE INDEX expand_dots_text_idx ON expand_dots_text
USING paradedb (id, (body::pdb.unicode_words('expand_dots=false')));

DROP TABLE expand_dots_text;
DROP TABLE expand_dots_items;
