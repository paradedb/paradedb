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
SELECT id FROM record_items WHERE body @@@ ('running' ##>1##> 'shoes') ORDER BY id;
DROP INDEX record_idx;

CREATE INDEX record_idx ON record_items USING paradedb (id, (body::pdb.simple('record=freq')));
SELECT name, record FROM pdb.schema('record_idx') WHERE name = 'body';
SELECT id, pdb.score(id) FROM record_items WHERE body ||| 'running' ORDER BY id;
SELECT id FROM record_items WHERE body ### 'running shoes' ORDER BY id;
DROP INDEX record_idx;

-- literal_normalized defaults to basic. The value is case-insensitive.
CREATE INDEX record_idx ON record_items USING paradedb (id, (body::pdb.literal_normalized));
SELECT name, record FROM pdb.schema('record_idx') WHERE name = 'body';
DROP INDEX record_idx;
CREATE INDEX record_idx ON record_items USING paradedb (id, (body::pdb.literal_normalized('record=Position')));
SELECT name, record FROM pdb.schema('record_idx') WHERE name = 'body';
DROP INDEX record_idx;

-- The same index with the V1 option gives the same scores.
SET paradedb.planner_warnings = 'off';
SET client_min_messages = error;
CREATE INDEX record_idx ON record_items
USING bm25 (id, body) WITH (key_field = 'id', text_fields = '{"body": {"tokenizer": {"type": "default"}, "record": "basic"}}');
RESET client_min_messages;
SELECT name, record FROM pdb.schema('record_idx') WHERE name = 'body';
SELECT id, pdb.score(id) FROM record_items WHERE body ||| 'running' ORDER BY id;
DROP INDEX record_idx;
RESET paradedb.planner_warnings;

SELECT 'a'::pdb.simple('record=offsets')::text[];
SELECT 'a'::pdb.simple('record=basic', 'record=freq')::text[];
DROP TABLE record_items;

-- expand_dots

CREATE TABLE expand_dots_items (id serial PRIMARY KEY, metadata jsonb);
INSERT INTO expand_dots_items (metadata) VALUES
    ('{"a.b": "dotted"}'),
    ('{"a": {"b": "nested"}}');

-- By default, the key a.b becomes the path a, b, the same as the nested key.
CREATE INDEX expand_dots_idx ON expand_dots_items USING paradedb (id, metadata);
SELECT name, expand_dots FROM pdb.schema('expand_dots_idx') WHERE name = 'metadata';
SELECT id FROM expand_dots_items WHERE id @@@ pdb.parse('metadata.a.b:dotted OR metadata.a.b:nested') ORDER BY id;
DROP INDEX expand_dots_idx;

CREATE INDEX expand_dots_idx ON expand_dots_items
USING paradedb (id, (metadata::pdb.unicode_words('expand_dots=false')));
SELECT name, expand_dots FROM pdb.schema('expand_dots_idx') WHERE name = 'metadata';
SELECT id FROM expand_dots_items WHERE id @@@ pdb.parse('metadata.a.b:dotted OR metadata.a.b:nested') ORDER BY id;
SELECT id FROM expand_dots_items WHERE id @@@ pdb.parse('metadata.a\.b:dotted') ORDER BY id;
SELECT id FROM expand_dots_items WHERE metadata @@@ 'a\.b:dotted' ORDER BY id;
SELECT id FROM expand_dots_items WHERE metadata->'a'->>'b' ||| 'nested' ORDER BY id;
DROP INDEX expand_dots_idx;

-- The same index with the V1 option.
SET paradedb.planner_warnings = 'off';
SET client_min_messages = error;
CREATE INDEX expand_dots_idx ON expand_dots_items
USING bm25 (id, metadata) WITH (key_field = 'id', json_fields = '{"metadata": {"expand_dots": false}}');
RESET client_min_messages;
SELECT name, expand_dots FROM pdb.schema('expand_dots_idx') WHERE name = 'metadata';
SELECT id FROM expand_dots_items WHERE id @@@ pdb.parse('metadata.a.b:dotted OR metadata.a.b:nested') ORDER BY id;
SELECT id FROM expand_dots_items WHERE id @@@ pdb.parse('metadata.a\.b:dotted') ORDER BY id;
DROP INDEX expand_dots_idx;
RESET paradedb.planner_warnings;

-- Other casts, and expand_dots=true.
CREATE INDEX expand_dots_idx ON expand_dots_items
USING paradedb (id, (metadata::pdb.literal_normalized('expand_dots=false')));
SELECT name, expand_dots FROM pdb.schema('expand_dots_idx') WHERE name = 'metadata';
DROP INDEX expand_dots_idx;
CREATE INDEX expand_dots_idx ON expand_dots_items
USING paradedb (id, (metadata::pdb.unicode_words('expand_dots=true')));
SELECT name, expand_dots FROM pdb.schema('expand_dots_idx') WHERE name = 'metadata';
DROP INDEX expand_dots_idx;

-- expand_dots is only for JSON.
CREATE TABLE expand_dots_text (id serial PRIMARY KEY, body text);
CREATE INDEX expand_dots_text_idx ON expand_dots_text
USING paradedb (id, (body::pdb.unicode_words('expand_dots=false')));
SELECT 'a.b'::pdb.unicode_words('expand_dots=yes')::text[];

DROP TABLE expand_dots_text;
DROP TABLE expand_dots_items;
