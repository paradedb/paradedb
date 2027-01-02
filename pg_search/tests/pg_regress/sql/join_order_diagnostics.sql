-- The JoinScan warnings for ORDER BY columns that it cannot sort by.
\set VERBOSITY default
SET max_parallel_workers_per_gather = 0;
SET enable_indexscan = off;
SET paradedb.enable_join_custom_scan = on;

CREATE TABLE jod_products (id int PRIMARY KEY, name text, description text, supplier_id int,
                           metadata jsonb, details jsonb, sizes int4range, weights int4range);
CREATE DOMAIN jod_email AS text;
CREATE TABLE jod_suppliers (id int PRIMARY KEY, name text, country text, tags text[],
                            rating numeric DEFAULT 1, contact jod_email DEFAULT 'a@b.c',
                            code char(4));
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

-- A column that is not in the index.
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

-- For a domain, JoinScan and Top K show the HINT of its base type.
EXPLAIN (COSTS OFF)
SELECT p.id FROM jod_products p
JOIN jod_suppliers s ON p.supplier_id = s.id
WHERE p.description ||| 'wireless'
ORDER BY s.contact LIMIT 10;
EXPLAIN (COSTS OFF)
SELECT id FROM jod_suppliers WHERE id @@@ pdb.all() ORDER BY contact LIMIT 10;

-- With planner_warnings set to 'error', the error has the same HINT.
SET paradedb.planner_warnings = 'error';
SELECT p.id FROM jod_products p
JOIN jod_suppliers s ON p.supplier_id = s.id
WHERE p.description ||| 'wireless'
ORDER BY s.country LIMIT 10;
RESET paradedb.planner_warnings;

-- JoinScan cannot sort by JSON, arrays or ranges, even if they are indexed. The HINT asks for a
-- feature request.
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

-- A char(n) column and a whole row can't be indexed.
EXPLAIN (COSTS OFF)
SELECT p.id FROM jod_products p
JOIN jod_suppliers s ON p.supplier_id = s.id
WHERE p.description ||| 'wireless'
ORDER BY s.code LIMIT 5;
EXPLAIN (COSTS OFF)
SELECT p.id FROM jod_products p
JOIN jod_suppliers s ON p.supplier_id = s.id
WHERE p.description ||| 'wireless'
ORDER BY s LIMIT 5;

-- The same types with Top K. It can sort by a range once the column is indexed.
EXPLAIN (COSTS OFF)
SELECT id FROM jod_products WHERE id @@@ pdb.all() ORDER BY details LIMIT 5;
EXPLAIN (COSTS OFF)
SELECT id FROM jod_suppliers WHERE id @@@ pdb.all() ORDER BY code LIMIT 5;
EXPLAIN (COSTS OFF)
SELECT id FROM jod_products WHERE id @@@ pdb.all() ORDER BY weights LIMIT 5;

-- The tie-breaker of a vector distance can't be a null test or a column of another table.
-- Indexing the column doesn't help, so the HINT asks for a feature request.
CREATE TABLE jod_vectors (id int PRIMARY KEY, v vector(2), n int);
CREATE INDEX jod_vectors_idx ON jod_vectors USING paradedb (id, v vector_l2_ops);
SELECT s.id FROM jod_suppliers s
JOIN jod_vectors v ON s.id = v.id
WHERE s.name ||| 'techcorp'
ORDER BY v.v <-> '[1,1]', s.rating LIMIT 5;
SELECT s.id FROM jod_suppliers s
JOIN jod_vectors v ON s.id = v.id
WHERE s.name ||| 'techcorp'
ORDER BY v.v <-> '[1,1]', v.n IS NULL LIMIT 5;
DROP TABLE jod_vectors;

-- A table without a ParadeDB index.
EXPLAIN (COSTS OFF)
SELECT p.id FROM jod_products p
JOIN "Jod Plain" t ON p.supplier_id = t.id
WHERE p.description ||| 'wireless'
ORDER BY t.name LIMIT 5;

-- Without a search operator, a table without a ParadeDB index is not a reason to warn (#8270).
SET paradedb.planner_warnings = 'error';
SELECT p.id, t.name FROM jod_products p JOIN "Jod Plain" t ON t.id = p.supplier_id WHERE p.id = 1;
RESET paradedb.planner_warnings;

-- A search inside a view is only in the planner's quals, and it still warns.
CREATE VIEW jod_wireless AS SELECT * FROM jod_products WHERE description ||| 'wireless';
SELECT p.id, t.name FROM jod_wireless p JOIN "Jod Plain" t ON t.id = p.supplier_id ORDER BY p.id;
DROP VIEW jod_wireless;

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
                rating, (contact::pdb.literal));
EXPLAIN (COSTS OFF)
SELECT p.id, s.name FROM jod_products p
JOIN jod_suppliers s ON p.supplier_id >= s.id AND p.supplier_id <= s.id + 1
WHERE p.description ||| 'wireless'
ORDER BY p.id, s.name LIMIT 10;
SELECT p.id, s.name FROM jod_products p
JOIN jod_suppliers s ON p.supplier_id >= s.id AND p.supplier_id <= s.id + 1
WHERE p.description ||| 'wireless'
ORDER BY p.id, s.name LIMIT 10;

-- The new index has these columns too, so JoinScan can sort by them.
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
EXPLAIN (COSTS OFF)
SELECT p.id FROM jod_products p
JOIN jod_suppliers s ON p.supplier_id = s.id
WHERE p.description ||| 'wireless'
ORDER BY s.contact LIMIT 10;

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

-- The field of the unaliased expression is already called "country". An index can't have two
-- fields with the same name, so the HINT does not add the column.
DROP INDEX jod_suppliers_idx;
CREATE INDEX jod_suppliers_idx ON jod_suppliers USING paradedb (id, (lower(country)::pdb.simple));
EXPLAIN (COSTS OFF)
SELECT p.id FROM jod_products p
JOIN jod_suppliers s ON p.supplier_id = s.id
WHERE p.description ||| 'wireless'
ORDER BY s.country LIMIT 10;
EXPLAIN (COSTS OFF)
SELECT id FROM jod_suppliers WHERE id @@@ pdb.all() ORDER BY country LIMIT 10;

DROP TABLE jod_products, jod_suppliers, "Jod Plain";
DROP DOMAIN jod_email;
RESET paradedb.enable_join_custom_scan;
RESET enable_indexscan;
RESET max_parallel_workers_per_gather;
