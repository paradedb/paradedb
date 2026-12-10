-- Test JSON field aggregates without GROUP BY (using aggregate custom scan)

-- Create extension
CREATE EXTENSION IF NOT EXISTS pg_search;

-- Enable aggregate custom scan
SET paradedb.enable_aggregate_custom_scan TO on;

-- =========================================
-- Test 1: Simple COUNT on JSON filtered data
-- =========================================

-- Create test table
CREATE TABLE json_agg_test (
    id SERIAL PRIMARY KEY,
    metadata JSONB,
    data JSONB
);

-- Insert test data
INSERT INTO json_agg_test (metadata, data) VALUES
    ('{"category": "electronics", "brand": "Apple", "price": 999}', '{"color": "silver", "stock": 10}'),
    ('{"category": "electronics", "brand": "Samsung", "price": 799}', '{"color": "black", "stock": 15}'),
    ('{"category": "electronics", "brand": "Apple", "price": 1299}', '{"color": "gold", "stock": 5}'),
    ('{"category": "clothing", "brand": "Nike", "price": 89}', '{"size": "M", "stock": 20}'),
    ('{"category": "clothing", "brand": "Adidas", "price": 79}', '{"size": "L", "stock": 25}'),
    ('{"category": "clothing", "brand": "Nike", "price": 99}', '{"size": "S", "stock": 30}'),
    ('{"category": "home", "brand": "Ikea", "price": 199}', '{"material": "wood", "stock": 8}'),
    ('{"category": "home", "brand": "HomeDepot", "price": 299}', '{"material": "metal", "stock": 12}');

-- Create ParadeDB index
CREATE INDEX idx_json_agg ON json_agg_test
USING paradedb (id, (metadata::pdb.unicode_words('columnar=true')), (data::pdb.unicode_words('columnar=true')));

-- Test simple COUNT with JSON field filter
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF, VERBOSE)
SELECT COUNT(*) 
FROM json_agg_test 
WHERE (metadata -> 'category') @@@ pdb.exists();

-- Execute the query
SELECT COUNT(*) 
FROM json_agg_test 
WHERE (metadata -> 'category') @@@ pdb.exists();

-- =========================================
-- Test 2: COUNT with specific JSON value filter
-- =========================================

-- Test COUNT with specific category filter
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF, VERBOSE)
SELECT COUNT(*) 
FROM json_agg_test 
WHERE (metadata -> 'category') === 'electronics';

-- Execute the query
SELECT COUNT(*) 
FROM json_agg_test 
WHERE (metadata -> 'category') === 'electronics';

-- =========================================
-- Test 3: COUNT with multiple JSON field filters
-- =========================================

-- Test COUNT with multiple JSON field conditions
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF, VERBOSE)
SELECT COUNT(*) 
FROM json_agg_test 
WHERE (metadata -> 'category') @@@ pdb.exists()
  AND (metadata -> 'brand') @@@ pdb.exists();

-- Execute the query
SELECT COUNT(*) 
FROM json_agg_test 
WHERE (metadata -> 'category') @@@ pdb.exists()
  AND (metadata -> 'brand') @@@ pdb.exists();

-- =========================================
-- Test 4: SUM aggregate on JSON numeric fields
-- =========================================

-- Test SUM on JSON numeric field
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF, VERBOSE)
SELECT SUM((metadata->>'price')::numeric) as total_price
FROM json_agg_test 
WHERE (metadata -> 'price') @@@ pdb.exists();

-- Execute the query
SELECT SUM((metadata->>'price')::numeric) as total_price
FROM json_agg_test 
WHERE (metadata -> 'price') @@@ pdb.exists();

-- Test SUM with category filter
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF, VERBOSE)
SELECT SUM((metadata->>'price')::numeric) as electronics_total
FROM json_agg_test 
WHERE (metadata -> 'category') === 'electronics';

SELECT SUM((metadata->>'price')::numeric) as electronics_total
FROM json_agg_test 
WHERE (metadata -> 'category') === 'electronics';

-- Test SUM on data.stock field
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF, VERBOSE)
SELECT SUM((data->>'stock')::integer) as total_stock
FROM json_agg_test 
WHERE (data -> 'stock') @@@ pdb.exists();

SELECT SUM((data->>'stock')::integer) as total_stock
FROM json_agg_test 
WHERE (data -> 'stock') @@@ pdb.exists();

-- =========================================
-- Test 5: AVG aggregate on JSON numeric fields
-- =========================================

-- Test AVG on JSON numeric field
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF, VERBOSE)
SELECT AVG((metadata->>'price')::numeric) as avg_price
FROM json_agg_test 
WHERE (metadata -> 'price') @@@ pdb.exists();

-- Execute the query
SELECT AVG((metadata->>'price')::numeric) as avg_price
FROM json_agg_test 
WHERE (metadata -> 'price') @@@ pdb.exists();

-- Test AVG with brand filter
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF, VERBOSE)
SELECT AVG((metadata->>'price')::numeric) as apple_avg_price
FROM json_agg_test 
WHERE (metadata -> 'brand') === 'Apple';

SELECT AVG((metadata->>'price')::numeric) as apple_avg_price
FROM json_agg_test 
WHERE (metadata -> 'brand') === 'Apple';

-- Test AVG on stock levels
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF, VERBOSE)
SELECT AVG((data->>'stock')::integer) as avg_stock
FROM json_agg_test 
WHERE (metadata -> 'category') === 'clothing';

SELECT AVG((data->>'stock')::integer) as avg_stock
FROM json_agg_test 
WHERE (metadata -> 'category') === 'clothing';

-- =========================================
-- Test 6: MIN/MAX aggregates on JSON fields
-- =========================================

-- Test MIN/MAX on price
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF, VERBOSE)
SELECT 
    MIN((metadata->>'price')::numeric) as min_price,
    MAX((metadata->>'price')::numeric) as max_price
FROM json_agg_test 
WHERE (metadata -> 'price') @@@ pdb.exists();

-- Execute the query
SELECT 
    MIN((metadata->>'price')::numeric) as min_price,
    MAX((metadata->>'price')::numeric) as max_price
FROM json_agg_test 
WHERE (metadata -> 'price') @@@ pdb.exists();

-- Test MIN/MAX on specific category
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF, VERBOSE)
SELECT 
    MIN((metadata->>'price')::numeric) as min_electronics_price,
    MAX((metadata->>'price')::numeric) as max_electronics_price
FROM json_agg_test 
WHERE (metadata -> 'category') === 'electronics';

SELECT 
    MIN((metadata->>'price')::numeric) as min_electronics_price,
    MAX((metadata->>'price')::numeric) as max_electronics_price
FROM json_agg_test 
WHERE (metadata -> 'category') === 'electronics';

-- Test MIN/MAX on text fields falls back to Postgres
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF, VERBOSE)
SELECT 
    MIN(metadata->>'brand') as first_brand,
    MAX(metadata->>'brand') as last_brand
FROM json_agg_test 
WHERE (metadata -> 'brand') @@@ pdb.exists();

SELECT 
    MIN(metadata->>'brand') as first_brand,
    MAX(metadata->>'brand') as last_brand
FROM json_agg_test 
WHERE (metadata -> 'brand') @@@ pdb.exists();

-- =========================================
-- Test 7: Mixed numeric and text aggregate functions falls back to Postgres
-- =========================================

-- Test multiple aggregates in one query
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF, VERBOSE)
SELECT 
    COUNT(*) as item_count,
    SUM((metadata->>'price')::numeric) as total_value,
    AVG((metadata->>'price')::numeric) as avg_price,
    MIN((metadata->>'price')::numeric) as min_price,
    MAX((metadata->>'price')::numeric) as max_price,
    MIN(metadata->>'brand') as first_brand,
    MAX(metadata->>'brand') as last_brand
FROM json_agg_test 
WHERE (metadata -> 'price') @@@ pdb.exists();

-- Execute the query
SELECT 
    COUNT(*) as item_count,
    SUM((metadata->>'price')::numeric) as total_value,
    AVG((metadata->>'price')::numeric) as avg_price,
    MIN((metadata->>'price')::numeric) as min_price,
    MAX((metadata->>'price')::numeric) as max_price,
    MIN(metadata->>'brand') as first_brand,
    MAX(metadata->>'brand') as last_brand
FROM json_agg_test 
WHERE (metadata -> 'price') @@@ pdb.exists();

-- =========================================
-- Test 8: COUNT with boolean queries on JSON
-- =========================================

-- Test COUNT with boolean must query
EXPLAIN (ANALYZE, COSTS OFF, BUFFERS OFF, TIMING OFF, SUMMARY OFF, FORMAT JSON)
SELECT COUNT(*) 
FROM json_agg_test 
WHERE (metadata -> 'category') @@@ pdb.exists()
  AND (metadata -> 'category') === 'electronics';

-- Execute the query
SELECT COUNT(*) 
FROM json_agg_test 
WHERE (metadata -> 'category') @@@ pdb.exists()
  AND (metadata -> 'category') === 'electronics';

-- =========================================
-- Test 9: Edge cases with JSON aggregates
-- =========================================

-- Test COUNT on empty result set
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF, VERBOSE)
SELECT COUNT(*) 
FROM json_agg_test 
WHERE (metadata -> 'nonexistent') === 'value';

SELECT COUNT(*) 
FROM json_agg_test 
WHERE (metadata -> 'nonexistent') === 'value';

-- Test COUNT with all() query
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF, VERBOSE)
SELECT COUNT(*) 
FROM json_agg_test 
WHERE id @@@ pdb.all();

SELECT COUNT(*) 
FROM json_agg_test 
WHERE id @@@ pdb.all();

-- =========================================
-- Test 10: Deep nested JSON aggregates
-- =========================================

-- Create table with deeply nested structures
CREATE TABLE json_deep_agg (
    id SERIAL PRIMARY KEY,
    nested_data JSONB
);

-- Insert deeply nested test data
INSERT INTO json_deep_agg (nested_data) VALUES
    ('{"level1": {"level2": {"level3": {"level4": {"value": "target1", "score": 100}}}}}'),
    ('{"level1": {"level2": {"level3": {"level4": {"value": "target2", "score": 85}}}}}'),
    ('{"level1": {"level2": {"level3": {"level4": {"value": "target1", "score": 95}}}}}'),
    ('{"level1": {"level2": {"alt_level3": {"level4": {"value": "target3", "score": 70}}}}}'),
    ('{"level1": {"different": {"level3": {"level4": {"value": "target1", "score": 80}}}}}');

-- Create ParadeDB index
CREATE INDEX idx_json_deep_agg ON json_deep_agg
USING paradedb (id, (nested_data::pdb.unicode_words('columnar=true')));

-- Test COUNT on deeply nested path (4 levels deep)
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF, VERBOSE)
SELECT COUNT(*) 
FROM json_deep_agg 
WHERE (nested_data -> 'level1' -> 'level2' -> 'level3' -> 'level4' -> 'value') @@@ pdb.exists();


SELECT COUNT(*) 
FROM json_deep_agg 
WHERE (nested_data -> 'level1' -> 'level2' -> 'level3' -> 'level4' -> 'value') @@@ pdb.exists();

-- Test COUNT with deep filtering
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF, VERBOSE)
SELECT COUNT(*) 
FROM json_deep_agg 
WHERE (nested_data -> 'level1' -> 'level2' -> 'level3' -> 'level4' -> 'value') === 'target1';


SELECT COUNT(*) 
FROM json_deep_agg 
WHERE (nested_data -> 'level1' -> 'level2' -> 'level3' -> 'level4' -> 'value') === 'target1';

-- =========================================
-- Test 11: Heterogeneous structures aggregates
-- =========================================

-- Create table with mixed document types
CREATE TABLE json_mixed_agg (
    id SERIAL PRIMARY KEY,
    doc JSONB
);

-- Insert various document structures
INSERT INTO json_mixed_agg (doc) VALUES
    -- IoT sensor data
    ('{"type": "sensor", "device": {"id": "temp001", "location": "warehouse", "readings": {"temperature": 22.5, "humidity": 65}}}'),
    ('{"type": "sensor", "device": {"id": "temp002", "location": "office", "readings": {"temperature": 21.0, "humidity": 55}}}'),
    
    -- User activity logs  
    ('{"type": "activity", "user": {"id": "user123", "session": {"duration": 1800, "pages": ["home", "products", "cart"]}}}'),
    ('{"type": "activity", "user": {"id": "user456", "session": {"duration": 3600, "pages": ["home", "about"]}}}'),
    
    -- Financial transactions
    ('{"type": "transaction", "payment": {"method": "credit", "amount": 99.99, "merchant": {"category": "retail", "name": "Store A"}}}'),
    ('{"type": "transaction", "payment": {"method": "debit", "amount": 25.50, "merchant": {"category": "food", "name": "Restaurant B"}}}');

-- Create ParadeDB index
CREATE INDEX idx_json_mixed_agg ON json_mixed_agg
USING paradedb (id, (doc::pdb.unicode_words('columnar=true')));

-- Test COUNT by document type
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF, VERBOSE)
SELECT COUNT(*) 
FROM json_mixed_agg 
WHERE (doc -> 'type') === 'sensor';


SELECT COUNT(*) 
FROM json_mixed_agg 
WHERE (doc -> 'type') === 'sensor';

-- Test COUNT on sensor data in specific location
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF, VERBOSE)
SELECT COUNT(*) 
FROM json_mixed_agg 
WHERE (doc -> 'type') === 'sensor'
  AND (doc -> 'device' -> 'location') === 'warehouse';

SELECT COUNT(*) 
FROM json_mixed_agg 
WHERE (doc -> 'type') === 'sensor'
  AND (doc -> 'device' -> 'location') === 'warehouse';

-- Test COUNT on credit transactions
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF, VERBOSE)
SELECT COUNT(*) 
FROM json_mixed_agg 
WHERE (doc -> 'type') === 'transaction'
  AND (doc -> 'payment' -> 'method') === 'credit';

SELECT COUNT(*) 
FROM json_mixed_agg 
WHERE (doc -> 'type') === 'transaction'
  AND (doc -> 'payment' -> 'method') === 'credit';

-- =========================================
-- Test 12: Simple boolean queries on JSON
-- =========================================

-- Test COUNT with simple boolean must logic
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF, VERBOSE)
SELECT COUNT(*) 
FROM json_mixed_agg 
WHERE (doc -> 'type') === 'sensor'
  AND (doc -> 'device' -> 'location') === 'office';

SELECT COUNT(*) 
FROM json_mixed_agg 
WHERE (doc -> 'type') === 'sensor'
  AND (doc -> 'device' -> 'location') === 'office';

-- =========================================
-- Test 13: Array field aggregates
-- =========================================

-- Create table with array fields
CREATE TABLE json_array_agg (
    id SERIAL PRIMARY KEY,
    data JSONB
);

-- Insert data with arrays
INSERT INTO json_array_agg (data) VALUES
    ('{"tags": ["urgent", "customer", "billing"], "metadata": {"source": "email", "priority": "high"}}'),
    ('{"tags": ["feature", "enhancement"], "metadata": {"source": "github", "priority": "medium"}}'),
    ('{"tags": ["bug", "urgent", "frontend"], "metadata": {"source": "jira", "priority": "high"}}'),
    ('{"tags": ["documentation"], "metadata": {"source": "confluence", "priority": "low"}}');

-- Create ParadeDB index
CREATE INDEX idx_json_array_agg ON json_array_agg
USING paradedb (id, (data::pdb.unicode_words('columnar=true')));

-- Test COUNT on documents with specific tags
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF, VERBOSE)
SELECT COUNT(*) 
FROM json_array_agg 
WHERE (data -> 'tags') === 'urgent';

SELECT COUNT(*) 
FROM json_array_agg 
WHERE (data -> 'tags') === 'urgent';

-- Test COUNT with high priority items
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF, VERBOSE)
SELECT COUNT(*) 
FROM json_array_agg 
WHERE (data -> 'metadata' -> 'priority') === 'high';


SELECT COUNT(*) 
FROM json_array_agg 
WHERE (data -> 'metadata' -> 'priority') === 'high';

-- Test 14: A quoted term matches a JSON number on a directly indexed column.
CREATE TABLE json_response_agg (id integer PRIMARY KEY, payload jsonb);
INSERT INTO json_response_agg VALUES
    (1, '{"api-response": {"status_code": 200}}'),
    (2, '{"api-response": {"status_code": 404}}');
CREATE INDEX idx_json_response_agg ON json_response_agg USING paradedb (id, payload);

EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF, VERBOSE)
SELECT COUNT(*) FROM json_response_agg
WHERE (payload -> 'api-response' -> 'status_code') @@@ pdb.term('200');

SELECT COUNT(*) FROM json_response_agg
WHERE (payload -> 'api-response' -> 'status_code') @@@ pdb.term('200');

-- Clean up
DROP TABLE json_agg_test;
DROP TABLE json_deep_agg;
DROP TABLE json_mixed_agg;
DROP TABLE json_array_agg;
DROP TABLE json_response_agg;
