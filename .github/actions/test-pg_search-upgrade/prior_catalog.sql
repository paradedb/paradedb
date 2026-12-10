-- The action runs this with the new library on the prior catalog, before
-- `ALTER EXTENSION pg_search UPDATE`. It sets `generic_plan` from the prior version.
BEGIN;

CREATE TABLE before_update (id integer PRIMARY KEY, body text NOT NULL);
INSERT INTO before_update VALUES (1, 'running shoes'), (2, 'winter coat');
-- A new alias adds an entry to the typmod cache.
CREATE INDEX before_update_idx ON before_update
USING paradedb (id, body, (body::pdb.simple('alias=before_update_simple')));

SELECT count(*) FROM pdb.indexes();

\if :generic_plan
SET LOCAL plan_cache_mode = force_generic_plan;
PREPARE before_update_fuzzy(pdb.fuzzy) AS
SELECT id FROM before_update WHERE body ||| $1 ORDER BY id;
EXECUTE before_update_fuzzy('shoes');
\endif

-- DROP SCHEMA fires the pgvector compatibility event trigger.
CREATE SCHEMA before_update_schema;
DROP SCHEMA before_update_schema;

ROLLBACK;
