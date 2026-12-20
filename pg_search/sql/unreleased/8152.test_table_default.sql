CREATE OR REPLACE PROCEDURE pdb.create_paradedb_test_table(table_name VARCHAR DEFAULT 'paradedb_test_table', schema_name VARCHAR DEFAULT 'paradedb', table_type pdb.TestTable DEFAULT 'Items')
LANGUAGE c AS 'MODULE_PATHNAME', 'create_paradedb_test_table_wrapper';
CREATE OR REPLACE PROCEDURE paradedb.create_paradedb_test_table(table_name VARCHAR DEFAULT 'paradedb_test_table', schema_name VARCHAR DEFAULT 'paradedb', table_type pdb.TestTable DEFAULT 'Items')
LANGUAGE c AS 'MODULE_PATHNAME', 'create_paradedb_test_table_wrapper';
