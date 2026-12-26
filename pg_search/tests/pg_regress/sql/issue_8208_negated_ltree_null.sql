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

EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT id FROM issue_8208_ltree
WHERE id @@@ pdb.all() AND NOT (path <@ 'Top'::ltree);

SELECT id FROM issue_8208_ltree WHERE id @@@ pdb.all() AND NOT (path <@ 'Top'::ltree) ORDER BY id;
SELECT id FROM issue_8208_ltree WHERE id @@@ pdb.all() AND NOT (path <@ 'Top'::ltree AND path <@ 'Top.Science'::ltree) ORDER BY id;
-- Row 3 has to stay. `id < 3` is false for it, so its NULL path doesn't matter.
SELECT id FROM issue_8208_ltree WHERE id @@@ pdb.all() AND NOT (path <@ 'Top'::ltree AND id < 3) ORDER BY id;

SET paradedb.enable_custom_scan = off;
SELECT id FROM issue_8208_ltree WHERE id @@@ pdb.all() AND NOT (path <@ 'Top'::ltree) ORDER BY id;
SELECT id FROM issue_8208_ltree WHERE id @@@ pdb.all() AND NOT (path <@ 'Top'::ltree AND path <@ 'Top.Science'::ltree) ORDER BY id;
SELECT id FROM issue_8208_ltree WHERE id @@@ pdb.all() AND NOT (path <@ 'Top'::ltree AND id < 3) ORDER BY id;
RESET paradedb.enable_custom_scan;

RESET paradedb.enable_filter_pushdown;
DROP TABLE issue_8208_ltree;

\i common/common_cleanup.sql
