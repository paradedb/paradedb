\i common/common_setup.sql
\set VERBOSITY default

CREATE TABLE qeh_docs (id int PRIMARY KEY, "order" text, created date);
CREATE INDEX qeh_idx ON qeh_docs USING paradedb (id, "order", created);

-- An empty index skips segment collection.
SELECT pdb.agg('{"histogram":{"field":"id","interval":0}}') FROM qeh_docs WHERE id @@@ pdb.all();
\echo :SQLSTATE

INSERT INTO qeh_docs VALUES (1, 'alpha', '2026-01-01'), (2, 'beta', '2026-01-02');
SELECT pdb.agg('{"terms":{"field":"id"},"aggs":{"dates":{"date_histogram":{"field":"created","fixed_interval":"0d"}}}}')
FROM qeh_docs WHERE id @@@ pdb.all();
\echo :SQLSTATE

-- `pdb.phrase_prefix` expects the token after normalization.
SELECT id FROM qeh_docs WHERE id @@@ pdb.parse('order:"ALPHA"*');
SELECT id FROM qeh_docs WHERE "order" @@@ pdb.phrase_prefix(ARRAY['alpha']);
SELECT id FROM qeh_docs WHERE id @@@ pdb.parse('order:""*');
SELECT id FROM qeh_docs WHERE id @@@ pdb.parse('order:"alpha"* AND id:1');
SELECT id FROM qeh_docs WHERE id @@@ pdb.parse('created:bogus');

DROP INDEX qeh_idx;
CREATE INDEX qeh_idx ON qeh_docs USING paradedb (id, ("order"::pdb.ngram(2,3)));
SELECT id FROM qeh_docs WHERE "order" @@@ pdb.phrase('alp');

-- Only the first row matches when the index keeps `prefix_only`.
DROP INDEX qeh_idx;
CREATE INDEX qeh_idx ON qeh_docs USING paradedb
    (id, ("order"::pdb.ngram(3,3,'prefix_only=true','positions=true','record=basic')));
INSERT INTO qeh_docs VALUES (3, 'halfalpha', '2026-01-03');
SELECT id FROM qeh_docs WHERE "order" @@@ pdb.phrase('alp');
DROP INDEX qeh_idx;
CREATE INDEX qeh_idx ON qeh_docs USING paradedb
    (id, ("order"::pdb.ngram(3,3,'prefix_only=true','positions=true','record=position')));
SELECT id FROM qeh_docs WHERE "order" @@@ pdb.phrase('alp');

DROP TABLE qeh_docs;

-- A `pdb.ngram` cast would remove the date rule.
CREATE TABLE qeh_json (id int PRIMARY KEY, m jsonb);
INSERT INTO qeh_json VALUES (1, '{"body":"alpha","created":"2026-01-01"}');
CREATE INDEX qeh_json_idx ON qeh_json USING paradedb
    (id, (m::pdb.json_dynamic('match_key(created)=date','fallback_tokenizer=ngram(3,3)')));
SELECT id FROM qeh_json WHERE id @@@ pdb.parse('m.created:bogus');
SELECT id FROM qeh_json WHERE (m->>'body') @@@ pdb.phrase('alp');
DROP TABLE qeh_json;
\set VERBOSITY terse
\i common/common_cleanup.sql
