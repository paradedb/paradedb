-- Multi-term phrase, phrase_prefix, regex_phrase, and proximity queries on
-- single-token fields (`pdb.literal`, `pdb.literal_normalized`) require indexed
-- positions, while single-term phrases continue to work via TermQuery (#7972).

\i common/common_setup.sql

CREATE TABLE phrase_literal_test (
    id int PRIMARY KEY,
    body text
);
INSERT INTO phrase_literal_test VALUES (1, 'running shoes');

-- Default pdb.literal_normalized (record=basic, no positions indexed).
CREATE INDEX phrase_literal_idx ON phrase_literal_test
    USING paradedb (id, (body::pdb.literal_normalized));

-- Single-term phrases and single-term prefix queries need no positions.
SELECT id FROM phrase_literal_test WHERE body ### 'running shoes' ORDER BY id;
SELECT id FROM phrase_literal_test WHERE body @@@ pdb.phrase('running shoes') ORDER BY id;
SELECT id FROM phrase_literal_test WHERE body @@@ pdb.phrase(ARRAY['running shoes']) ORDER BY id;
SELECT id FROM phrase_literal_test WHERE body ### ARRAY['running shoes'] ORDER BY id;
SELECT id FROM phrase_literal_test WHERE body @@@ pdb.phrase_prefix(ARRAY['running']) ORDER BY id;

-- Multi-term phrases and position-based queries fail with PositionsRequired.
SELECT id FROM phrase_literal_test WHERE body @@@ pdb.phrase(ARRAY['running', 'shoes']) ORDER BY id;
SELECT id FROM phrase_literal_test WHERE body ### ARRAY['running', 'shoes'] ORDER BY id;
SELECT id FROM phrase_literal_test WHERE body @@@ pdb.phrase_prefix(ARRAY['running', 'sh']) ORDER BY id;
SELECT id FROM phrase_literal_test WHERE body @@@ pdb.regex_phrase(ARRAY['run.*', 'sh.*']) ORDER BY id;
SELECT id FROM phrase_literal_test WHERE body @@@ ('running' ## 1 ## 'shoes') ORDER BY id;
DROP INDEX phrase_literal_idx;

-- Default pdb.literal (record=basic, no positions indexed).
CREATE INDEX phrase_literal_idx ON phrase_literal_test
    USING paradedb (id, (body::pdb.literal));

SELECT id FROM phrase_literal_test WHERE body ### 'running shoes' ORDER BY id;
SELECT id FROM phrase_literal_test WHERE body @@@ pdb.phrase(ARRAY['running', 'shoes']) ORDER BY id;
SELECT id FROM phrase_literal_test WHERE body ### ARRAY['running', 'shoes'] ORDER BY id;
DROP INDEX phrase_literal_idx;

-- Multi-token search_tokenizer on a record=basic literal_normalized field.
CREATE INDEX phrase_literal_idx ON phrase_literal_test
    USING paradedb (id, (body::pdb.literal_normalized('search_tokenizer=simple')));

SELECT id FROM phrase_literal_test WHERE body ### 'running shoes' ORDER BY id;
SELECT id FROM phrase_literal_test WHERE body ### 'running' ORDER BY id;
DROP INDEX phrase_literal_idx;

-- Explicit record=position enables position-based queries without error.
CREATE INDEX phrase_literal_idx ON phrase_literal_test
    USING paradedb (id, (body::pdb.literal_normalized('record=position')));

SELECT id FROM phrase_literal_test WHERE body ### 'running shoes' ORDER BY id;
SELECT id FROM phrase_literal_test WHERE body @@@ pdb.phrase(ARRAY['running', 'shoes']) ORDER BY id;
DROP INDEX phrase_literal_idx;

DROP TABLE phrase_literal_test;
