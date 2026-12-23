\i common/common_setup.sql
-- An error with a sure fix has a HINT.
\set VERBOSITY default

-- A phrase query on a field indexed without token positions.
CREATE TABLE qeh_positions (id serial8 PRIMARY KEY, t text);
INSERT INTO qeh_positions (t) VALUES ('AAABBB'), ('BBBAAA');
CREATE INDEX qeh_positions_idx ON qeh_positions USING paradedb (id, (t::pdb.ngram(3,3)));
SELECT * FROM qeh_positions WHERE t @@@ pdb.phrase('aaa');

DROP INDEX qeh_positions_idx;
CREATE INDEX qeh_positions_idx ON qeh_positions USING paradedb (id, (t::pdb.ngram(2,3)));
SELECT * FROM qeh_positions WHERE t @@@ pdb.phrase('aaa');

DROP INDEX qeh_positions_idx;
CREATE INDEX qeh_positions_idx ON qeh_positions USING paradedb (id, (t::pdb.ngram(3,3,'prefix_only=true')));
SELECT * FROM qeh_positions WHERE t @@@ pdb.phrase('aaa');

-- A field that is not text.
SELECT * FROM qeh_positions WHERE id @@@ pdb.phrase('1');

-- The index that the HINT of the fixed-size ngram gives makes the query work.
DROP INDEX qeh_positions_idx;
CREATE INDEX qeh_positions_idx ON qeh_positions USING paradedb (id, (t::pdb.ngram(3,3,'positions=true')));
SELECT * FROM qeh_positions WHERE t @@@ pdb.phrase('aaa') ORDER BY id;
DROP TABLE qeh_positions;

-- An unknown field keeps the parser's cause. Malformed syntax keeps its own error.
CREATE TABLE qeh_parse (id int PRIMARY KEY, fixed_precision numeric(10,2), title text, created date);
INSERT INTO qeh_parse VALUES (1, 1.23, 'alpha', '2026-01-01'), (2, 2.34, 'beta', '2026-01-02');
CREATE INDEX qeh_parse_idx ON qeh_parse USING paradedb (id, fixed_precision, title, created);
SELECT id FROM qeh_parse WHERE id @@@ pdb.parse('missing:123 OR alpha') ORDER BY id;
SELECT id FROM qeh_parse WHERE id @@@ pdb.parse('alpha AND (') ORDER BY id;
SELECT id FROM qeh_parse WHERE id @@@ pdb.parse('title:"alpha"*') ORDER BY id;
-- The search that the HINT gives.
SELECT id FROM qeh_parse WHERE title @@@ pdb.phrase_prefix(ARRAY['alpha']) ORDER BY id;

\set VERBOSITY terse

-- A histogram interval of zero is an invalid parameter, not an internal error.
SELECT pdb.agg('{"histogram": {"field": "id", "interval": 0}}') FROM qeh_parse WHERE id @@@ pdb.all();
\set VERBOSITY sqlstate
SELECT pdb.agg('{"histogram": {"field": "id", "interval": 0}}') FROM qeh_parse WHERE id @@@ pdb.all();
\set VERBOSITY terse
SELECT pdb.agg('{"histogram": {"field": "id", "interval": 1}}') FROM qeh_parse WHERE id @@@ pdb.all();
SELECT pdb.agg('{"date_histogram": {"field": "created", "fixed_interval": "0d"}}') FROM qeh_parse WHERE id @@@ pdb.all();
DROP TABLE qeh_parse;

-- A term without a field also searches a field that is not indexed for search.
CREATE TABLE qeh_unindexed (id int PRIMARY KEY, amount numeric(10,2));
INSERT INTO qeh_unindexed VALUES (1, 1.23);
CREATE INDEX qeh_unindexed_idx ON qeh_unindexed USING paradedb (id, amount)
WITH (numeric_fields = '{"amount":{"indexed":false,"fast":true}}');
SELECT id FROM qeh_unindexed WHERE id @@@ pdb.parse('1.234') ORDER BY id;
DROP TABLE qeh_unindexed;

-- The error lists the first 20 fields of a wide index.
DO $$
BEGIN
    EXECUTE format('CREATE TABLE qeh_wide (id int PRIMARY KEY, %s)',
        (SELECT string_agg(format('c%s text', lpad(i::text, 2, '0')), ', ') FROM generate_series(1, 22) i));
    EXECUTE format('CREATE INDEX qeh_wide_idx ON qeh_wide USING paradedb (id, %s)',
        (SELECT string_agg(format('c%s', lpad(i::text, 2, '0')), ', ') FROM generate_series(1, 22) i));
END;
$$;
SELECT id FROM qeh_wide WHERE id @@@ pdb.parse('missing:x');
DROP TABLE qeh_wide;

\i common/common_cleanup.sql
