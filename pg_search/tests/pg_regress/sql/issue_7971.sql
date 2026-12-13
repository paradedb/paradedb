-- Issue #7971: a tokenizer cast without options on a ->> expression was indexed
-- as JSON instead of text, crashing CREATE INDEX on a table with rows.
CREATE TABLE issue_7971_items (id integer PRIMARY KEY, metadata jsonb);
INSERT INTO issue_7971_items VALUES (1, '{"k": "red shoes"}'), (2, '{"k": "blue hat"}');

-- Without options: the field must be text, not JSON.
CREATE INDEX issue_7971_idx ON issue_7971_items
USING paradedb (id, ((metadata->>'k')::pdb.simple));
SELECT name, field_type FROM pdb.schema('issue_7971_idx') WHERE name = 'metadata';
SELECT id FROM issue_7971_items WHERE metadata->>'k' ||| 'red' ORDER BY id;

-- With options: same result.
DROP INDEX issue_7971_idx;
CREATE INDEX issue_7971_idx ON issue_7971_items
USING paradedb (id, ((metadata->>'k')::pdb.simple('lowercase=true')));
SELECT name, field_type FROM pdb.schema('issue_7971_idx') WHERE name = 'metadata';
SELECT id FROM issue_7971_items WHERE metadata->>'k' ||| 'red' ORDER BY id;

DROP TABLE issue_7971_items;
