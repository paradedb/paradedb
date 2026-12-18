-- Report the scorers selected at execution, including different choices per segment.
CREATE TABLE pruning_docs (id int PRIMARY KEY, body text);
CREATE INDEX pruning_docs_idx ON pruning_docs USING paradedb (id, body)
    WITH (mutable_segment_rows = 0, layer_sizes = '0', background_layer_sizes = '0');
INSERT INTO pruning_docs SELECT i, 'parent enfant juge' FROM generate_series(1, 512) i;

\pset format unaligned
\set analyze 'ANALYZE, COSTS OFF, TIMING OFF, BUFFERS OFF, SUMMARY OFF'
\set ranked 'SELECT id FROM pruning_docs WHERE body ||| ''parent enfant juge'' ORDER BY pdb.score(id) DESC, id LIMIT 10'

SET max_parallel_workers_per_gather = 0;
SET paradedb.disjunction_pruning = 'auto';
SELECT trim(line) FROM explain_redact_oid(:'ranked') AS line WHERE line LIKE '%TopK Pruning%';
SELECT trim(line) FROM explain_redact_oid(:'ranked', :'analyze') AS line WHERE line LIKE '%TopK Pruning%';

-- The same scan runs twice with different terms.
SELECT trim(line) FROM explain_redact_oid($$
    SELECT d.id FROM (VALUES ('parent enfant juge'), ('parent enfant')) AS q(terms)
    CROSS JOIN LATERAL (
        SELECT id FROM pruning_docs WHERE body ||| q.terms ORDER BY pdb.score(id) DESC LIMIT 10
    ) AS d
$$, :'analyze') AS line WHERE line LIKE '%TopK Pruning%';

SET paradedb.disjunction_pruning = 'wand';
SELECT trim(line) FROM explain_redact_oid(:'ranked', :'analyze') AS line WHERE line LIKE '%TopK Pruning%';

SET paradedb.disjunction_pruning = 'maxscore';
SELECT trim(line) FROM explain_redact_oid(:'ranked', :'analyze') AS line WHERE line LIKE '%TopK Pruning%';
SELECT trim(line) FROM explain_redact_oid($$
    SELECT id FROM pruning_docs WHERE id @@@ pdb.all() ORDER BY pdb.score(id) DESC LIMIT 10
$$, :'analyze') AS line WHERE line LIKE '%TopK Pruning%';
SELECT trim(line) FROM explain_redact_oid($$
    SELECT id FROM pruning_docs WHERE body ||| 'missing' ORDER BY pdb.score(id) DESC LIMIT 10
$$, :'analyze') AS line WHERE line LIKE '%TopK Pruning%';
SELECT trim(line) FROM explain_redact_oid($$
    SELECT id FROM pruning_docs WHERE body ||| 'parent enfant juge' ORDER BY id LIMIT 10
$$, :'analyze') AS line WHERE line LIKE '%TopK Pruning%';

-- The second segment has only two matching terms. Have the workers report both strategies.
RESET paradedb.disjunction_pruning;
INSERT INTO pruning_docs VALUES (513, 'parent enfant');
SET max_parallel_workers_per_gather = 2;
SET parallel_leader_participation = off;
SET parallel_setup_cost = 0;
SET parallel_tuple_cost = 0;
SELECT trim(line) FROM explain_redact_oid(:'ranked', :'analyze') AS line
WHERE line LIKE '%TopK Pruning%' OR line LIKE '%Workers Planned%';

DROP TABLE pruning_docs;
