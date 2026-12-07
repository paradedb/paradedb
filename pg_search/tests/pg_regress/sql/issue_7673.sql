-- Regression coverage for issue #7673.
--
-- PostgreSQL parses a row-value `IN` list into one nested `OR` for each row, so the planner
-- hook sees a tree as deep as the list is long.

\i common/common_setup.sql

CREATE TABLE issue_7673_items (
    id int PRIMARY KEY,
    doc text NOT NULL,
    edition text NOT NULL,
    seq int NOT NULL
);

INSERT INTO issue_7673_items
SELECT i, 'doc' || (i % 10), 'ed' || (i % 10), i FROM generate_series(1, 5000) i;

SELECT string_agg(format('(%L, %L, %s)', 'doc' || (i % 10), 'ed' || (i % 10), i), ', ')
    AS issue_7673_rows
FROM generate_series(1, 1000) i \gset

-- 1) No ParadeDB index. The connection must stay usable after the long list.
SELECT count(*) FROM issue_7673_items WHERE (doc, edition, seq) IN (:issue_7673_rows);
SELECT 1;

SET paradedb.enable_custom_scan = off;
SELECT count(*) FROM issue_7673_items WHERE (doc, edition, seq) IN (:issue_7673_rows);
SELECT 1;
RESET paradedb.enable_custom_scan;

-- 2) A ParadeDB index and a window function. The scan cannot run the list without filter pushdown,
--    so PostgreSQL keeps its own `WindowAgg`.
CREATE INDEX issue_7673_items_idx ON issue_7673_items USING paradedb (id, doc);

SET paradedb.enable_filter_pushdown = off;

-- The text plan prints every row of the list and the OID of the index.
CREATE FUNCTION pg_temp.issue_7673_plan_nodes(query text) RETURNS SETOF text
LANGUAGE plpgsql AS $$
DECLARE
    plan jsonb;
BEGIN
    EXECUTE 'EXPLAIN (COSTS OFF, FORMAT JSON) ' || query INTO plan;
    RETURN QUERY
    SELECT jsonb_path_query(plan, 'strict $.**."Node Type"', silent => true) #>> '{}';
END;
$$;

SELECT pg_temp.issue_7673_plan_nodes(format(
    'SELECT id, count(*) OVER () FROM issue_7673_items
     WHERE doc ||| ''doc1'' AND (doc, edition, seq) IN (%s)
     ORDER BY id LIMIT 3',
    :'issue_7673_rows'));

SELECT id, count(*) OVER () FROM issue_7673_items
WHERE doc ||| 'doc1' AND (doc, edition, seq) IN (:issue_7673_rows)
ORDER BY id LIMIT 3;

RESET paradedb.enable_filter_pushdown;

DROP TABLE issue_7673_items;
