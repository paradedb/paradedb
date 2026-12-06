\i common/common_setup.sql

-- ============================================================================
-- PART 1: Regular numeric column tests (non-JSON)
-- ============================================================================

CREATE TABLE numeric_pushdown(
    id SERIAL PRIMARY KEY,
    text_col TEXT,
    numeric_col NUMERIC,
    float_col FLOAT4,
    int_col INTEGER
);

INSERT INTO numeric_pushdown(text_col, numeric_col, float_col, int_col)
SELECT
    (ARRAY['Alice', 'Bob', 'Charlie', 'David', 'Eve'])[i % 5 + 1],
    (i % 5)::numeric,
    (i % 5)::float4,
    (i % 5)::integer
FROM generate_series(1, 100) i;

CREATE INDEX numeric_pushdown_idx ON numeric_pushdown USING paradedb (
    id, text_col, numeric_col, float_col, int_col
);

EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT * FROM numeric_pushdown
WHERE id @@@ pdb.all()
AND numeric_col = 1
ORDER BY id LIMIT 10;

SELECT * FROM numeric_pushdown
WHERE id @@@ pdb.all()
AND numeric_col = 1
ORDER BY id LIMIT 10;

EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT * FROM numeric_pushdown
WHERE id @@@ pdb.all()
AND numeric_col > 1
ORDER BY id LIMIT 10;

SELECT * FROM numeric_pushdown
WHERE id @@@ pdb.all()
AND numeric_col > 1
ORDER BY id LIMIT 10;

EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT * FROM numeric_pushdown
WHERE id @@@ pdb.all()
AND numeric_col::int > 1
ORDER BY id LIMIT 10;

SELECT * FROM numeric_pushdown
WHERE id @@@ pdb.all()
AND numeric_col::int > 1
ORDER BY id LIMIT 10;

DROP TABLE numeric_pushdown;

-- ============================================================================
-- PART 2: Numeric predicates on JSON fields
-- ============================================================================

CREATE TABLE json_numeric_pushdown (id integer PRIMARY KEY, data jsonb);
INSERT INTO json_numeric_pushdown VALUES
    (1, '{"n": 100}'),
    (2, '{"n": 100.0}'),
    (3, '{"n": -42}'),
    (4, '{"n": 42.5}'),
    (5, '{"n": 9007199254740992}'),
    (6, '{"n": 9007199254740993}'),
    (7, '{"n": 9007199254740994}'),
    (8, '{"n": 18446744073709551614}'),
    (9, '{"n": 18446744073709551615}');
CREATE INDEX json_numeric_pushdown_idx ON json_numeric_pushdown USING paradedb (id, data);

-- Equality and membership include both JSON representations of 100.
EXPLAIN (COSTS OFF)
SELECT id FROM json_numeric_pushdown
WHERE id @@@ pdb.all() AND (data->>'n')::numeric = 100;

SELECT id FROM json_numeric_pushdown
WHERE id @@@ pdb.all() AND (data->>'n')::numeric = 100
ORDER BY id;

SELECT id FROM json_numeric_pushdown
WHERE id @@@ pdb.all() AND (data->>'n')::numeric IN (-42, 42.5, 100, 18446744073709551615)
ORDER BY id;

SELECT id FROM json_numeric_pushdown
WHERE id @@@ pdb.all() AND (data->>'n')::numeric NOT IN (-42, 42.5, 100, 18446744073709551615)
ORDER BY id;

-- Distinguish adjacent integers above the exact float8 range and at the uint64 limit.
SELECT id FROM json_numeric_pushdown
WHERE id @@@ pdb.all() AND (data->>'n')::numeric = 9007199254740993
ORDER BY id;

SELECT id FROM json_numeric_pushdown
WHERE id @@@ pdb.all() AND (data->>'n')::numeric > 18446744073709551614
ORDER BY id;

-- With a mixed numeric JSON fast field, these adjacent integers round to the same float8.
-- Keep the legacy fast-field option for the numeric range: a tokenizer cast changes its result.
DROP INDEX json_numeric_pushdown_idx;
SET client_min_messages = error;
CREATE INDEX json_numeric_columnar_idx ON json_numeric_pushdown
USING paradedb (id, data) WITH (json_fields = '{"data": {"fast": true}}');
RESET client_min_messages;

EXPLAIN (COSTS OFF)
SELECT id FROM json_numeric_pushdown
WHERE id @@@ pdb.all()
  AND (data->>'n')::numeric >= 9007199254740993 AND (data->>'n')::numeric < 9007199254740994;

SELECT id FROM json_numeric_pushdown
WHERE id @@@ pdb.all()
  AND (data->>'n')::numeric >= 9007199254740993 AND (data->>'n')::numeric < 9007199254740994
ORDER BY id;

DROP INDEX json_numeric_columnar_idx;
CREATE INDEX json_numeric_v2_columnar_idx ON json_numeric_pushdown
USING paradedb (id, (data::pdb.unicode_words('columnar=true')));

EXPLAIN (COSTS OFF)
SELECT id FROM json_numeric_pushdown
WHERE id @@@ pdb.all()
  AND (data->>'n')::float8 >= 9007199254740993 AND (data->>'n')::float8 < 9007199254740994;

SELECT id FROM json_numeric_pushdown
WHERE id @@@ pdb.all()
  AND (data->>'n')::float8 >= 9007199254740993 AND (data->>'n')::float8 < 9007199254740994
ORDER BY id;

DROP TABLE json_numeric_pushdown;
