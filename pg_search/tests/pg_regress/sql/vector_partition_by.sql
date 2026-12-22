-- A vector index is partitioned by its vector field or not at all, unless
-- paradedb.vector_allow_scalar_partition is on when it is built. Each range partition of a scalar
-- `partition_by` gets its own clusters, while the router and the probe budget assume the segments
-- partition the vector space, so recall holds only for queries that filter to one partition.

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
SET paradedb.vector_allow_scalar_partition = on;
CREATE INDEX vpb_idx ON vpb USING paradedb (id, tenant_id, embedding vector_l2_ops)
WITH (partition_by = 'tenant_id');
SELECT count(*) > 0 AS built FROM pdb.index_info('vpb_idx');
RESET paradedb.vector_allow_scalar_partition;

-- The setting is read at build time only: a vector Top K that filters to one partition runs
-- with it off. The second query is the exact answer.
EXPLAIN (COSTS OFF)
SELECT id FROM vpb WHERE tenant_id = 1 AND id @@@ pdb.all()
ORDER BY embedding <-> '[1,0,0]' LIMIT 3;
SELECT id FROM vpb WHERE tenant_id = 1 AND id @@@ pdb.all()
ORDER BY embedding <-> '[1,0,0]' LIMIT 3;
SELECT id FROM vpb WHERE tenant_id = 1 ORDER BY embedding <-> '[1,0,0]' LIMIT 3;

-- REINDEX builds again, so it needs the setting too.
REINDEX INDEX vpb_idx;
SET paradedb.vector_allow_scalar_partition = on;
REINDEX INDEX vpb_idx;
RESET paradedb.vector_allow_scalar_partition;

DROP INDEX vpb_idx;
DROP TABLE vpb;
