-- Regression test for #8187: a `terms` window `pdb.agg` on one table
-- should include the `null` bucket, matching the aggregate and join window paths.
CREATE EXTENSION IF NOT EXISTS pg_search;

CREATE TABLE facets_8187 (
    id INT PRIMARY KEY,
    body TEXT,
    category TEXT
);

INSERT INTO facets_8187 VALUES
    (1, 'shoe', 'a'),
    (2, 'shoe', 'a'),
    (3, 'shoe', 'b'),
    (4, 'shoe', NULL);

CREATE INDEX facets_8187_idx ON facets_8187
USING paradedb (id, body, (category::pdb.literal));

-- Aggregate path (includes null bucket)
SELECT pdb.agg('{"terms": {"field": "category"}}')
FROM facets_8187
WHERE body @@@ 'shoe';

-- One-table window path (must also include null bucket)
SELECT id, pdb.agg('{"terms": {"field": "category"}}') OVER ()
FROM facets_8187
WHERE body @@@ 'shoe'
ORDER BY id
LIMIT 1;

-- With size limit, sum_other_doc_count must include the null bucket
SELECT id, pdb.agg('{"terms": {"field": "category", "size": 1}}') OVER ()
FROM facets_8187
WHERE body @@@ 'shoe'
ORDER BY id
LIMIT 1;

-- Explicit missing value must be preserved rather than overwritten
SELECT id, pdb.agg('{"terms": {"field": "category", "missing": "__none__"}}') OVER ()
FROM facets_8187
WHERE body @@@ 'shoe'
ORDER BY id
LIMIT 1;

DROP TABLE facets_8187;
