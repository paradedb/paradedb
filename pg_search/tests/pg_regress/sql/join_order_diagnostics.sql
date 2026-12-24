-- When JoinScan cannot sort by an ORDER BY column, the warning shows the table, the index and
-- the cause.
\set VERBOSITY default
SET max_parallel_workers_per_gather = 0;
SET enable_indexscan = off;
SET paradedb.enable_join_custom_scan = on;

CREATE TABLE jod_products (id int PRIMARY KEY, name text, description text, supplier_id int,
                           metadata jsonb, details jsonb, sizes int4range);
CREATE TABLE jod_suppliers (id int PRIMARY KEY, name text, country text, tags text[],
                            rating numeric DEFAULT 1);
CREATE TABLE "Jod Plain" (id int PRIMARY KEY, name text);
INSERT INTO jod_suppliers VALUES
    (151, 'TechCorp', 'USA', '{a}'),
    (152, 'GlobalSupply', 'UK', '{b}'),
    (153, 'FastParts', 'Germany', '{c}');
INSERT INTO jod_products VALUES
    (201, 'Wireless Mouse', 'Ergonomic wireless mouse', 151, '{"color": "Red"}', '{}', '[1,2)'),
    (202, 'USB Cable', 'Fast cable', 152, '{"color": "Blue"}', '{}', '[2,3)'),
    (206, 'Headphones', 'Wireless headphones', 151, '{"color": "Black"}', '{}', '[3,4)'),
    (207, 'Mouse Pad', 'Pad with wireless charging', 152, '{"color": "Gray"}', '{}', '[4,5)');
INSERT INTO "Jod Plain" VALUES (151, 'x');
CREATE INDEX jod_products_idx ON jod_products
USING paradedb (id, name, description, supplier_id, (metadata::pdb.literal), sizes);
CREATE INDEX jod_suppliers_idx ON jod_suppliers USING paradedb (id, name, tags);

-- Both tables have a "name" column. Only the supplier column is in the ORDER BY.
EXPLAIN (COSTS OFF)
SELECT p.id, s.name FROM jod_products p
JOIN jod_suppliers s ON p.supplier_id >= s.id AND p.supplier_id <= s.id + 1
WHERE p.description ||| 'wireless'
ORDER BY p.id, s.name LIMIT 10;

-- A quoted alias.
EXPLAIN (COSTS OFF)
SELECT p.id FROM jod_products p
JOIN jod_suppliers AS "S X" ON p.supplier_id = "S X".id
WHERE p.description ||| 'wireless'
ORDER BY "S X".name LIMIT 10;

-- A column that the index does not have.
EXPLAIN (COSTS OFF)
SELECT p.id FROM jod_products p
JOIN jod_suppliers s ON p.supplier_id = s.id
WHERE p.description ||| 'wireless'
ORDER BY s.country LIMIT 10;
EXPLAIN (COSTS OFF)
SELECT p.id FROM jod_products p
JOIN jod_suppliers s ON p.supplier_id = s.id
WHERE p.description ||| 'wireless'
ORDER BY s.rating LIMIT 10;

-- With planner_warnings set to 'error', the error has the same HINT.
SET paradedb.planner_warnings = 'error';
SELECT p.id FROM jod_products p
JOIN jod_suppliers s ON p.supplier_id = s.id
WHERE p.description ||| 'wireless'
ORDER BY s.country LIMIT 10;
RESET paradedb.planner_warnings;

-- JoinScan cannot sort by a JSON value, an array or a range, in the index or not. These
-- columns get no HINT.
EXPLAIN (COSTS OFF)
SELECT p.id FROM jod_products p
JOIN jod_suppliers s ON p.supplier_id = s.id
WHERE p.id @@@ pdb.all()
ORDER BY p.metadata LIMIT 5;
EXPLAIN (COSTS OFF)
SELECT p.id FROM jod_products p
JOIN jod_suppliers s ON p.supplier_id = s.id
WHERE p.description ||| 'wireless'
ORDER BY p.details LIMIT 5;
EXPLAIN (COSTS OFF)
SELECT p.id FROM jod_products p
JOIN jod_suppliers s ON p.supplier_id = s.id
WHERE p.description ||| 'wireless'
ORDER BY s.tags LIMIT 5;
EXPLAIN (COSTS OFF)
SELECT p.id FROM jod_products p
JOIN jod_suppliers s ON p.supplier_id = s.id
WHERE p.description ||| 'wireless'
ORDER BY p.sizes LIMIT 5;

-- A table without a ParadeDB index.
EXPLAIN (COSTS OFF)
SELECT p.id FROM jod_products p
JOIN "Jod Plain" t ON p.supplier_id = t.id
WHERE p.description ||| 'wireless'
ORDER BY t.name LIMIT 5;

-- Recreate the index as the HINT shows. JoinScan then sorts by s.name and returns the same rows.
SET paradedb.enable_join_custom_scan = off;
SELECT p.id, s.name FROM jod_products p
JOIN jod_suppliers s ON p.supplier_id >= s.id AND p.supplier_id <= s.id + 1
WHERE p.description ||| 'wireless'
ORDER BY p.id, s.name LIMIT 10;
SET paradedb.enable_join_custom_scan = on;
DROP INDEX jod_suppliers_idx;
CREATE INDEX jod_suppliers_idx ON jod_suppliers
USING paradedb (id, (name::pdb.unicode_words('columnar=true')), tags, (country::pdb.literal),
                rating);
EXPLAIN (COSTS OFF)
SELECT p.id, s.name FROM jod_products p
JOIN jod_suppliers s ON p.supplier_id >= s.id AND p.supplier_id <= s.id + 1
WHERE p.description ||| 'wireless'
ORDER BY p.id, s.name LIMIT 10;
SELECT p.id, s.name FROM jod_products p
JOIN jod_suppliers s ON p.supplier_id >= s.id AND p.supplier_id <= s.id + 1
WHERE p.description ||| 'wireless'
ORDER BY p.id, s.name LIMIT 10;

-- s.country and s.rating are now in the index as the HINTs show, so JoinScan can sort by them.
EXPLAIN (COSTS OFF)
SELECT p.id FROM jod_products p
JOIN jod_suppliers s ON p.supplier_id = s.id
WHERE p.description ||| 'wireless'
ORDER BY s.country LIMIT 10;
EXPLAIN (COSTS OFF)
SELECT p.id FROM jod_products p
JOIN jod_suppliers s ON p.supplier_id = s.id
WHERE p.description ||| 'wireless'
ORDER BY s.rating LIMIT 10;

-- A partition of a partitioned table. The warning and the HINT show the partitioned index.
CREATE TABLE jod_part (id int, name text, supplier_id int) PARTITION BY RANGE (id);
CREATE TABLE jod_part_1 PARTITION OF jod_part FOR VALUES FROM (0) TO (1000);
INSERT INTO jod_part VALUES (201, 'Wireless Mouse', 151), (202, 'Wireless Pad', 152);
CREATE INDEX jod_part_idx ON jod_part USING paradedb (id, name, supplier_id);
EXPLAIN (COSTS OFF)
SELECT p.id, s.name FROM jod_part_1 p
JOIN jod_suppliers s ON p.supplier_id = s.id
WHERE p.name ||| 'wireless'
ORDER BY p.name LIMIT 10;
DROP TABLE jod_part;

-- The unaliased expression is the field "country", so the index can't take the column too. The
-- warning has no HINT.
DROP INDEX jod_suppliers_idx;
CREATE INDEX jod_suppliers_idx ON jod_suppliers USING paradedb (id, (lower(country)::pdb.simple));
EXPLAIN (COSTS OFF)
SELECT p.id FROM jod_products p
JOIN jod_suppliers s ON p.supplier_id = s.id
WHERE p.description ||| 'wireless'
ORDER BY s.country LIMIT 10;

DROP TABLE jod_products, jod_suppliers, "Jod Plain";
RESET paradedb.enable_join_custom_scan;
RESET enable_indexscan;
RESET max_parallel_workers_per_gather;
