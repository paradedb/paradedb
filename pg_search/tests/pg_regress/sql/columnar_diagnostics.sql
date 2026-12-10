-- A field without columnar storage gets a diagnostic that names the index and a HINT
-- that adds columnar storage and keeps the tokenizer and its options.
\set VERBOSITY default
SET max_parallel_workers_per_gather = 0;
SET paradedb.enable_aggregate_custom_scan = on;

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

-- Top K ordered by a column without columnar storage.
EXPLAIN (COSTS OFF)
SELECT id FROM columnar_diag WHERE body ||| 'database' ORDER BY body LIMIT 1;

-- pdb.exists() on a path of a JSON column without columnar storage.
SELECT id FROM columnar_diag WHERE (metadata->'color') @@@ pdb.exists();

-- The index from the hints: every query above uses the index, and search results stay the same.
DROP INDEX columnar_diag_idx;
CREATE INDEX columnar_diag_idx ON columnar_diag
USING paradedb (id, (title::pdb.unicode_words('columnar=true')),
                (category::pdb.unicode_words('columnar=true')),
                ((body)::pdb.simple('stemmer=english', 'columnar=true')),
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
SELECT id FROM columnar_diag WHERE body ||| 'databases' ORDER BY id;
SELECT id FROM columnar_diag WHERE (metadata->'color') @@@ pdb.exists() ORDER BY id;

DROP TABLE columnar_diag;
RESET paradedb.enable_aggregate_custom_scan;
RESET max_parallel_workers_per_gather;
