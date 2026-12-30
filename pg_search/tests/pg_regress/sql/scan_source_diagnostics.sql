-- The warnings for a partial index and for a table that the aggregate scan over a join cannot read.
SET max_parallel_workers_per_gather = 0;
SET paradedb.enable_aggregate_custom_scan = on;
SET paradedb.enable_join_custom_scan = on;

CREATE TABLE ssd_left (id int PRIMARY KEY, category text, active boolean);
INSERT INTO ssd_left SELECT g, (ARRAY['a', 'b', 'c'])[1 + (g % 3)], (g % 2 = 0)
FROM generate_series(1, 900) g;
CREATE TABLE ssd_right (id int PRIMARY KEY, left_id int);
INSERT INTO ssd_right SELECT g, g FROM generate_series(1, 900) g;
CREATE INDEX ssd_left_idx ON ssd_left USING paradedb (id, category) WHERE active;
CREATE INDEX ssd_right_idx ON ssd_right USING paradedb (id, left_id);
ANALYZE ssd_left;
ANALYZE ssd_right;

-- The query can match rows that the partial index does not have.
\set VERBOSITY default
SELECT explain_redact_oid($$
SELECT count(*) FROM ssd_left WHERE category ||| 'a'
$$, 'COSTS OFF');
SELECT count(*) FROM ssd_left WHERE category ||| 'a';
SELECT explain_redact_oid($$
SELECT count(*) FROM ssd_left l JOIN ssd_right r ON r.left_id = l.id
WHERE l.category ||| 'a'
$$, 'COSTS OFF');
SELECT explain_redact_oid($$
SELECT l.id FROM ssd_left l JOIN ssd_right r ON r.left_id = l.id
WHERE l.category ||| 'a' ORDER BY l.id LIMIT 5
$$, 'COSTS OFF');
SELECT pdb.agg('{"value_count": {"field": "id"}}'::jsonb)
FROM ssd_left l JOIN ssd_right r ON r.left_id = l.id
WHERE l.category ||| 'a';
\set VERBOSITY terse

-- Recreate the index as the HINT shows. It then has every row and gives the same count.
DROP INDEX ssd_left_idx;
CREATE INDEX ssd_left_idx ON ssd_left USING paradedb (id, category);
EXPLAIN (COSTS OFF)
SELECT count(*) FROM ssd_left WHERE category ||| 'a';
SELECT count(*) FROM ssd_left WHERE category ||| 'a';

-- A Join Scan plan for the same aliases in a CTE does not clear the warning of the outer
-- aggregate.
SELECT explain_redact_oid($$
SELECT count(*) FILTER (WHERE l.id::text LIKE '%1')
FROM ssd_left l JOIN ssd_right r ON r.left_id = l.id WHERE l.category ||| 'a'
$$, 'COSTS OFF');
SELECT explain_redact_oid($$
WITH c AS MATERIALIZED (
    SELECT l.id FROM ssd_left l JOIN ssd_right r ON r.left_id = l.id
    WHERE l.category ||| 'a' ORDER BY l.id LIMIT 5
)
SELECT count(*) FILTER (WHERE l.id::text LIKE '%1'), (SELECT count(*) FROM c)
FROM ssd_left l JOIN ssd_right r ON r.left_id = l.id WHERE l.category ||| 'a'
$$, 'COSTS OFF');

-- A DISTINCT above a GROUP BY reads a grouped relation. The warning shows its table.
SELECT DISTINCT count(*) FROM ssd_left WHERE category ||| 'a'
GROUP BY GROUPING SETS ((active), ()) ORDER BY 1;

-- The warning shows this alias as one table.
SELECT count(*) FILTER (WHERE "a, b".id::text LIKE '%1')
FROM ssd_left AS "a, b" JOIN ssd_right r ON r.left_id = "a, b".id
WHERE "a, b".category ||| 'a';

-- Sources that the aggregate scan over a join cannot read.
CREATE VIEW ssd_totals AS SELECT left_id, count(*) AS n FROM ssd_right GROUP BY left_id;
SELECT count(*) FROM ssd_left l JOIN ssd_totals t ON t.left_id = l.id WHERE l.category ||| 'a';
SELECT count(*) FROM ssd_left l
JOIN (SELECT left_id, count(*) FROM ssd_right GROUP BY left_id) s ON s.left_id = l.id
WHERE l.category ||| 'a';
DROP VIEW ssd_totals;
CREATE TABLE ssd_inh (id int PRIMARY KEY, body text);
CREATE TABLE ssd_inh_child () INHERITS (ssd_inh);
INSERT INTO ssd_inh VALUES (1, 'hello');
CREATE INDEX ssd_inh_idx ON ssd_inh USING paradedb (id, body);
CREATE INDEX ssd_inh_child_idx ON ssd_inh_child USING paradedb (id, body);
ANALYZE ssd_inh;
SELECT explain_redact_oid($$
SELECT count(*) FROM ssd_inh i JOIN ssd_right r ON r.left_id = i.id WHERE i.body ||| 'hello'
$$, 'COSTS OFF');
SELECT explain_redact_oid($$
SELECT count(*) FROM ssd_right r JOIN generate_series(1, 10) g ON r.left_id = g
WHERE r.id @@@ pdb.all()
$$, 'COSTS OFF');
SELECT explain_redact_oid($$
SELECT count(*) FROM ssd_right r JOIN (VALUES (1), (2)) v(x) ON r.left_id = v.x
WHERE r.id @@@ pdb.all()
$$, 'COSTS OFF');
SELECT explain_redact_oid($$
WITH c AS MATERIALIZED (SELECT id FROM ssd_inh)
SELECT count(*) FROM ssd_right r JOIN c ON r.left_id = c.id WHERE r.id @@@ pdb.all()
$$, 'COSTS OFF');

-- A partitioned table, also with quoted names.
CREATE TABLE ssd_orders (order_id int, customer_name text, part_key int) PARTITION BY LIST (part_key);
CREATE TABLE ssd_orders_0 PARTITION OF ssd_orders FOR VALUES IN (0);
CREATE TABLE ssd_orders_1 PARTITION OF ssd_orders FOR VALUES IN (1);
INSERT INTO ssd_orders
SELECT i, CASE WHEN i % 2 = 0 THEN 'John Smith' ELSE 'Jane Doe' END, i % 2
FROM generate_series(1, 64) i;
CREATE INDEX ssd_orders_idx ON ssd_orders USING paradedb (order_id, customer_name);
CREATE TABLE ssd_products (product_id int, description text);
INSERT INTO ssd_products
SELECT i, CASE WHEN i % 3 = 0 THEN 'blue widget' ELSE 'plain widget' END
FROM generate_series(1, 64) i;
CREATE INDEX ssd_products_idx ON ssd_products USING paradedb (product_id, description);
CREATE TABLE "SSD Orders" (order_id int, name text, k int) PARTITION BY LIST (k);
CREATE TABLE "SSD Orders 0" PARTITION OF "SSD Orders" FOR VALUES IN (0);
INSERT INTO "SSD Orders" SELECT i, 'john', 0 FROM generate_series(1, 10) i;
CREATE INDEX ssd_quoted_idx ON "SSD Orders" USING paradedb (order_id, name);
ANALYZE ssd_orders;
ANALYZE ssd_products;
ANALYZE "SSD Orders";
SELECT explain_redact_oid($$
SELECT count(*) FROM ssd_orders o JOIN ssd_products p ON o.order_id = p.product_id
WHERE o.customer_name ||| 'John' OR p.description ||| 'blue'
$$, 'COSTS OFF');
SELECT count(*) FROM ssd_orders o JOIN ssd_products p ON o.order_id = p.product_id
WHERE o.customer_name ||| 'John' OR p.description ||| 'blue';
SELECT explain_redact_oid($$
SELECT count(*) FROM "SSD Orders" AS "O" JOIN ssd_right r ON "O".order_id = r.left_id
WHERE "O".name ||| 'john'
$$, 'COSTS OFF');

DROP TABLE ssd_inh_child;
DROP TABLE ssd_left, ssd_right, ssd_inh, ssd_orders, ssd_products, "SSD Orders";
RESET paradedb.enable_join_custom_scan;
RESET paradedb.enable_aggregate_custom_scan;
RESET max_parallel_workers_per_gather;
