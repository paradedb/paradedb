-- On a quiescent cluster, run psql -X -qAt -f fleet_server/inventory.sql once
-- per database, including template1. Preserve inventories for backups and PITR.
\set ON_ERROR_STOP on
\set QUIET on
BEGIN ISOLATION LEVEL REPEATABLE READ;
SET LOCAL search_path = pg_catalog;
CREATE TEMP TABLE protected_segments (prefix text PRIMARY KEY) ON COMMIT DROP;
DO $$
DECLARE idx record;
BEGIN
    IF EXISTS (SELECT FROM pg_prepared_xacts) OR EXISTS (
        SELECT FROM pg_database WHERE NOT datallowconn AND datname <> 'template0'
    ) THEN
        RAISE EXCEPTION 'unresolved prepared transactions or inaccessible databases';
    END IF;
    FOR idx IN
        SELECT c.oid, i.indisvalid AND i.indisready AND i.indislive AS usable
        FROM pg_class c
        JOIN pg_am a ON a.oid = c.relam
        LEFT JOIN pg_index i ON i.indexrelid = c.oid
        WHERE c.relkind = 'i' AND c.relpersistence = 'p'
          AND a.amname IN ('bm25', 'paradedb')
    LOOP
        IF idx.usable IS NOT TRUE THEN
            RAISE EXCEPTION 'unfinished or invalid index %', idx.oid;
        END IF;
        INSERT INTO pg_temp.protected_segments
            SELECT segno FROM pdb.index_info(idx.oid::regclass, true)
            ON CONFLICT DO NOTHING;
    END LOOP;
END
$$;

COPY (
    SELECT line FROM (
        SELECT 0 AS rank, concat_ws(' ', 'PDB1', s.system_identifier, d.oid,
            floor(extract(epoch FROM transaction_timestamp()))::bigint,
            (SELECT string_agg(oid::text, ',' ORDER BY oid) FROM pg_database WHERE datallowconn)
        ) AS line
        FROM pg_control_system() s, pg_database d WHERE d.datname = current_database()
        UNION ALL
        SELECT 1, prefix FROM pg_temp.protected_segments
        UNION ALL
        SELECT 2, 'END ' || count(*) FROM pg_temp.protected_segments
    ) output ORDER BY rank, line
) TO STDOUT;
COMMIT;
