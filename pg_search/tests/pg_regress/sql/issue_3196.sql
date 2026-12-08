\i common/common_setup.sql

SET paradedb.enable_aggregate_custom_scan TO on;

CALL paradedb.create_paradedb_test_table(
  schema_name => 'public',
  table_name => 'mock_items'
);

CREATE INDEX on mock_items USING paradedb (id, description, rating, category, (metadata::pdb.literal));

INSERT INTO mock_items (rating, metadata) VALUES (null, null), (null, null);

EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT COUNT(*) FROM mock_items WHERE id @@@ pdb.all();

SELECT COUNT(*) FROM mock_items WHERE id @@@ pdb.all();

EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT COUNT(rating) FROM mock_items WHERE id @@@ pdb.all();

SELECT COUNT(rating) FROM mock_items WHERE id @@@ pdb.all();

EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT COUNT(metadata->>'color') FROM mock_items WHERE id @@@ pdb.all();

SELECT COUNT(metadata->>'color') FROM mock_items WHERE id @@@ pdb.all();

EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT COUNT(COALESCE(rating, 0)) FROM mock_items WHERE id @@@ pdb.all();

SELECT COUNT(COALESCE(rating, 0)) FROM mock_items WHERE id @@@ pdb.all();

EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT COUNT(COALESCE(metadata->>'color', 'red')) FROM mock_items WHERE id @@@ pdb.all();

SELECT COUNT(COALESCE(metadata->>'color', 'red')) FROM mock_items WHERE id @@@ pdb.all();

-- PG19 simplifies COUNT(COALESCE(...)) to COUNT(*). MIN still checks the text default.
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT MIN(COALESCE(metadata->>'color', 'red')) FROM mock_items WHERE id @@@ pdb.all();

SELECT MIN(COALESCE(metadata->>'color', 'red')) FROM mock_items WHERE id @@@ pdb.all();

DROP TABLE mock_items;
