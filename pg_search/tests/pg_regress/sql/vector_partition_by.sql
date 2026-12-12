-- A vector index is partitioned by its vector field or not at all, unless
-- paradedb.vector_allow_scalar_partition is on. Each range partition of a scalar `partition_by` gets its own
-- clusters, while the router and the probe budget assume the segments partition the vector space,
-- so recall holds only for queries that filter to one partition.

\set VERBOSITY default

CREATE EXTENSION IF NOT EXISTS vector;
CREATE EXTENSION IF NOT EXISTS pg_search;

CREATE TABLE vpb (
    id        int PRIMARY KEY,
    tenant_id int,
    embedding vector(3)
);

INSERT INTO vpb
SELECT g, g % 4, ARRAY[g::real, (g % 7)::real, 1.0]::vector(3)
FROM generate_series(1, 40) g;

-- ============================================================
-- Rejected: any scalar partition_by with the setting off
-- ============================================================
CREATE INDEX vpb_idx ON vpb USING paradedb (id, tenant_id, embedding vector_l2_ops)
WITH (partition_by = 'tenant_id');

CREATE INDEX vpb_idx ON vpb USING paradedb (id, tenant_id, embedding vector_l2_ops)
WITH (partition_by = 'tenant_id, id');

CREATE INDEX vpb_idx ON vpb USING paradedb (id, tenant_id, embedding vector_l2_ops)
WITH (partition_by = 'ctid');

CREATE INDEX CONCURRENTLY vpb_idx ON vpb USING paradedb (id, tenant_id, embedding vector_l2_ops)
WITH (partition_by = 'tenant_id');

-- A failed CONCURRENTLY build leaves an invalid index behind.
SELECT count(*) FROM pg_class WHERE relname = 'vpb_idx';
DROP INDEX IF EXISTS vpb_idx;

-- ============================================================
-- Accepted: unset, empty, and the vector field
-- ============================================================
CREATE INDEX vpb_idx ON vpb USING paradedb (id, tenant_id, embedding vector_l2_ops);
SELECT count(*) > 0 AS built FROM pdb.index_info('vpb_idx');
DROP INDEX vpb_idx;

CREATE INDEX vpb_idx ON vpb USING paradedb (id, tenant_id, embedding vector_l2_ops)
WITH (partition_by = '');
SELECT count(*) > 0 AS built FROM pdb.index_info('vpb_idx');
DROP INDEX vpb_idx;

CREATE INDEX vpb_idx ON vpb USING paradedb (id, tenant_id, embedding vector_l2_ops)
WITH (partition_by = 'embedding');
SELECT count(*) > 0 AS built FROM pdb.index_info('vpb_idx');
DROP INDEX vpb_idx;

-- ============================================================
-- Allowed: a scalar partition_by with the setting on
-- ============================================================
CREATE TABLE vpb_tenants (id int PRIMARY KEY, name text);
INSERT INTO vpb_tenants VALUES (0, 'zero'), (1, 'one'), (2, 'two'), (3, 'three');
CREATE INDEX vpb_tenants_idx ON vpb_tenants USING paradedb (id, name);

SET paradedb.vector_allow_scalar_partition = on;
CREATE INDEX vpb_idx ON vpb USING paradedb (id, tenant_id, embedding vector_l2_ops)
WITH (partition_by = 'tenant_id');
SELECT count(*) > 0 AS built FROM pdb.index_info('vpb_idx');

-- A vector Top K that filters to one partition runs. The second query is the exact answer.
EXPLAIN (COSTS OFF)
SELECT id FROM vpb WHERE tenant_id = 1 AND id @@@ pdb.all()
ORDER BY embedding <-> '[1,0,0]' LIMIT 3;
SELECT id FROM vpb WHERE tenant_id = 1 AND id @@@ pdb.all()
ORDER BY embedding <-> '[1,0,0]' LIMIT 3;
SELECT id FROM vpb WHERE tenant_id = 1 ORDER BY embedding <-> '[1,0,0]' LIMIT 3;

-- ============================================================
-- Query time: the setting is checked again when a query plans
-- ============================================================
RESET paradedb.vector_allow_scalar_partition;

-- A base scan vector Top K with a search predicate is refused.
SELECT id FROM vpb WHERE id @@@ pdb.all() ORDER BY embedding <-> '[1,0,0]' LIMIT 3;

-- A join scan vector Top K is refused.
SET paradedb.enable_join_custom_scan = on;
SELECT v.id
FROM vpb v JOIN vpb_tenants t ON v.tenant_id = t.id
WHERE t.name ||| 'one two three'
ORDER BY v.embedding <-> '[1,0,0]', v.id
LIMIT 3;
RESET paradedb.enable_join_custom_scan;

-- Without a search predicate, PostgreSQL sorts the rows and the answer is exact.
EXPLAIN (COSTS OFF)
SELECT id FROM vpb ORDER BY embedding <-> '[1,0,0]' LIMIT 3;
SELECT id FROM vpb ORDER BY embedding <-> '[1,0,0]' LIMIT 3;

-- First remedy: turn the setting on, for queries that each filter to one partition.
SET paradedb.vector_allow_scalar_partition = on;
SELECT id FROM vpb WHERE id @@@ pdb.all() ORDER BY embedding <-> '[1,0,0]' LIMIT 3;
RESET paradedb.vector_allow_scalar_partition;

-- Second remedy: partition by the vector field.
ALTER INDEX vpb_idx RESET (partition_by);
REINDEX INDEX vpb_idx;
SELECT id FROM vpb WHERE id @@@ pdb.all() ORDER BY embedding <-> '[1,0,0]' LIMIT 3;

DROP INDEX vpb_idx;
DROP TABLE vpb_tenants;
DROP TABLE vpb;
