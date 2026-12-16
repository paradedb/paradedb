CREATE EXTENSION IF NOT EXISTS pg_search;

CREATE TABLE issue_7263_t (id int8 PRIMARY KEY, grp int4, b int8, body text);
INSERT INTO issue_7263_t VALUES
    (1234567890123456789, 1, 1234567890123456789, 'payment failed'),
    (1234567890123456001, 1, NULL, 'payment ok'),
    (-9223372036854775807, 2, -9223372036854775807, 'payment refunded'),
    (1, 3, NULL, 'payment pending');
CREATE INDEX issue_7263_t_idx ON issue_7263_t USING paradedb (id, grp, b, body);

SET max_parallel_workers_per_gather = 0;
SET paradedb.enable_aggregate_custom_scan TO on;

-- min(int8) and max(int8) run in the DataFusion aggregate backend, not Tantivy's f64 stats
EXPLAIN (COSTS OFF)
SELECT max(id), min(id) FROM issue_7263_t WHERE body ||| 'payment';
EXPLAIN (COSTS OFF)
SELECT grp, max(b) FROM issue_7263_t WHERE body ||| 'payment' GROUP BY grp;

SELECT max(id), min(id) FROM issue_7263_t WHERE body ||| 'payment';
SELECT grp, max(id), min(b) FROM issue_7263_t WHERE body ||| 'payment' GROUP BY grp ORDER BY grp;
SELECT max(b), min(b) FROM issue_7263_t WHERE body ||| 'nomatch';
SELECT * FROM issue_7263_t
WHERE id = (SELECT max(id) FROM issue_7263_t WHERE body ||| 'payment');
-- 1234567890123456788 rounds to the same f64 as the real maximum
SELECT grp FROM issue_7263_t WHERE body ||| 'payment'
GROUP BY grp HAVING max(id) = 1234567890123456788 ORDER BY grp;
SELECT grp FROM issue_7263_t WHERE body ||| 'payment'
GROUP BY grp HAVING max(id) = 1234567890123456789 ORDER BY grp;

-- Parity
SET paradedb.enable_aggregate_custom_scan TO off;
SELECT max(id), min(id) FROM issue_7263_t WHERE body ||| 'payment';
SELECT grp, max(id), min(b) FROM issue_7263_t WHERE body ||| 'payment' GROUP BY grp ORDER BY grp;
SELECT max(b), min(b) FROM issue_7263_t WHERE body ||| 'nomatch';
SELECT * FROM issue_7263_t
WHERE id = (SELECT max(id) FROM issue_7263_t WHERE body ||| 'payment');
SELECT grp FROM issue_7263_t WHERE body ||| 'payment'
GROUP BY grp HAVING max(id) = 1234567890123456788 ORDER BY grp;
SELECT grp FROM issue_7263_t WHERE body ||| 'payment'
GROUP BY grp HAVING max(id) = 1234567890123456789 ORDER BY grp;

RESET paradedb.enable_aggregate_custom_scan;
RESET max_parallel_workers_per_gather;
DROP TABLE issue_7263_t;
