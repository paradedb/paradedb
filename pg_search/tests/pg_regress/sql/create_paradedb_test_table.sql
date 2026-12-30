BEGIN;
SET LOCAL paradedb.planner_warnings = off;
\pset format unaligned
\pset tuples_only on
CALL pdb.create_paradedb_test_table();
SELECT count(*) > 0 FROM paradedb.paradedb_test_table;
DROP TABLE paradedb.paradedb_test_table;

CALL paradedb.create_paradedb_test_table();
SELECT count(*) > 0 FROM paradedb.paradedb_test_table;
ROLLBACK;
