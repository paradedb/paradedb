\i common/common_setup.sql
CREATE EXTENSION IF NOT EXISTS ltree;

-- Negated ltree `<@` pushdown must exclude SQL NULL rows (#8208).
CREATE TABLE issue_8208_ltree (id int PRIMARY KEY, path ltree);
INSERT INTO issue_8208_ltree VALUES
    (1, 'Top.Science'::ltree),
    (2, 'Other'::ltree),
    (3, NULL);
CREATE INDEX issue_8208_ltree_idx ON issue_8208_ltree USING paradedb (id, path);

SET paradedb.enable_filter_pushdown = on;

SELECT line LIKE '%"exists":{"field":"path"}%'
   AND line LIKE '%"must_not":%'
   AND line LIKE '%"query_string":"Top"%'
   AND line NOT LIKE '%heap_filter%' AS negated_ltree_has_null_guard
FROM explain_redact_oid($q$
    SELECT id FROM issue_8208_ltree
    WHERE id @@@ pdb.all() AND NOT (path <@ 'Top'::ltree)
$q$) AS plan(line)
WHERE line LIKE '%Tantivy Query:%';

SELECT id FROM issue_8208_ltree WHERE id @@@ pdb.all() AND NOT (path <@ 'Top'::ltree) ORDER BY id;
SELECT id FROM issue_8208_ltree WHERE id @@@ pdb.all() AND NOT (path <@ 'Top'::ltree AND path <@ 'Top.Science'::ltree) ORDER BY id;

SET paradedb.enable_custom_scan = off;
SELECT id FROM issue_8208_ltree WHERE id @@@ pdb.all() AND NOT (path <@ 'Top'::ltree) ORDER BY id;
SELECT id FROM issue_8208_ltree WHERE id @@@ pdb.all() AND NOT (path <@ 'Top'::ltree AND path <@ 'Top.Science'::ltree) ORDER BY id;
RESET paradedb.enable_custom_scan;

RESET paradedb.enable_filter_pushdown;
DROP TABLE issue_8208_ltree;

\i common/common_cleanup.sql
