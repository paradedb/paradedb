-- Regression coverage for issue #7994.
--
-- A three-way join ordered by a vector distance with a primary-key tie-breaker failed at planning
-- time with "SanityCheckPlan: order and distribution requirements stopped holding after physical
-- optimizer rule 'ProjectionPushdown'". The deferred fetch and decode between the two joins
-- reported their input's ordering normalized to `products.id` and dropped the equivalence with
-- `users.id`, so the outer join's projection cut the `users.id` tie-breaker.
--
-- The failure needs all of: `mpp_min_rows = 0`, more than one segment on `issue_7994_users`, a
-- LIMIT, a deferred `users` column used above the inner join, the outer join keyed on
-- `products.id`, and the non-equi `age` condition on the inner join. It also needs parallel
-- workers, so the plan has more than one partition: this test does not use `common_setup.sql`,
-- which turns them off.

CREATE EXTENSION IF NOT EXISTS vector;
CREATE EXTENSION IF NOT EXISTS pg_search;

DROP TABLE IF EXISTS issue_7994_users, issue_7994_products, issue_7994_orders;

CREATE TABLE issue_7994_users    (id BIGINT PRIMARY KEY, name TEXT, age INT, embedding vector(3));
CREATE TABLE issue_7994_products (id BIGINT PRIMARY KEY, age INT);
CREATE TABLE issue_7994_orders   (id BIGINT PRIMARY KEY);

INSERT INTO issue_7994_users
SELECT i, 'bob', i, format('[1,1,%s]', i)::vector FROM generate_series(1, 10) i;
INSERT INTO issue_7994_products SELECT i, i + 1 FROM generate_series(1, 10) i;
INSERT INTO issue_7994_orders   SELECT i FROM generate_series(1, 10) i;

CREATE INDEX issue_7994_users_idx ON issue_7994_users
USING paradedb (id, (name::pdb.literal), age, embedding vector_cosine_ops)
WITH (target_segment_count = 2);
CREATE INDEX issue_7994_products_idx ON issue_7994_products USING paradedb (id, age);
CREATE INDEX issue_7994_orders_idx   ON issue_7994_orders   USING paradedb (id);

-- The repro needs more than one segment on the users index.
SELECT count(*) > 1 AS multiple_segments FROM paradedb.index_info('issue_7994_users_idx');

SET paradedb.mpp_min_rows TO 0;

-- The failing query, with RankJoin on (the default) and off: the bug is in the baseline HashJoin
-- path, so both must plan and run.
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT u.id
FROM issue_7994_users u
JOIN issue_7994_products p ON u.id = p.id AND u.age < p.age
JOIN issue_7994_orders   o ON p.id = o.id
WHERE u.name IS NOT NULL OR o.id @@@ pdb.all()
ORDER BY u.embedding <=> '[1,1,1]', u.id
LIMIT 1;

SELECT u.id
FROM issue_7994_users u
JOIN issue_7994_products p ON u.id = p.id AND u.age < p.age
JOIN issue_7994_orders   o ON p.id = o.id
WHERE u.name IS NOT NULL OR o.id @@@ pdb.all()
ORDER BY u.embedding <=> '[1,1,1]', u.id
LIMIT 1;

SET paradedb.enable_rank_join = off;

SELECT u.id
FROM issue_7994_users u
JOIN issue_7994_products p ON u.id = p.id AND u.age < p.age
JOIN issue_7994_orders   o ON p.id = o.id
WHERE u.name IS NOT NULL OR o.id @@@ pdb.all()
ORDER BY u.embedding <=> '[1,1,1]', u.id
LIMIT 1;

RESET paradedb.enable_rank_join;

-- A larger LIMIT, so the tie-breaker order is visible, checked against PostgreSQL's own plan.
SELECT u.id, round((u.embedding <=> '[1,1,1]')::numeric, 5) AS distance
FROM issue_7994_users u
JOIN issue_7994_products p ON u.id = p.id AND u.age < p.age
JOIN issue_7994_orders   o ON p.id = o.id
WHERE u.name IS NOT NULL OR o.id @@@ pdb.all()
ORDER BY u.embedding <=> '[1,1,1]', u.id
LIMIT 5;

SET paradedb.enable_custom_scan = off;

SELECT u.id, round((u.embedding <=> '[1,1,1]')::numeric, 5) AS distance
FROM issue_7994_users u
JOIN issue_7994_products p ON u.id = p.id AND u.age < p.age
JOIN issue_7994_orders   o ON p.id = o.id
WHERE u.name IS NOT NULL OR o.id @@@ pdb.all()
ORDER BY u.embedding <=> '[1,1,1]', u.id
LIMIT 5;

RESET paradedb.enable_custom_scan;

-- The same shape with the inner join on two keys, and both `users` keys as tie-breakers. After
-- ProjectionPushdown both keys can normalize to their `products` side, so the ordering needs
-- both swapped back to `users` to survive the outer join's projection, not just one.
CREATE TABLE issue_7994_mk_users (
    id BIGINT PRIMARY KEY, tenant INT, name TEXT, age INT, embedding vector(3)
);
CREATE TABLE issue_7994_mk_products (id BIGINT PRIMARY KEY, tenant INT, age INT);
CREATE TABLE issue_7994_mk_orders   (id BIGINT PRIMARY KEY, tenant INT);

-- Embeddings repeat every 5 rows, so rows tie on distance and the tie-breakers decide the order.
INSERT INTO issue_7994_mk_users
SELECT i, i % 3, 'bob', i, format('[1,1,%s]', i % 5 + 1)::vector FROM generate_series(1, 20) i;
INSERT INTO issue_7994_mk_products SELECT i, i % 3, i + 1 FROM generate_series(1, 20) i;
INSERT INTO issue_7994_mk_orders   SELECT i, i % 3 FROM generate_series(1, 20) i;

CREATE INDEX issue_7994_mk_users_idx ON issue_7994_mk_users
USING paradedb (id, tenant, (name::pdb.literal), age, embedding vector_cosine_ops)
WITH (target_segment_count = 2);
CREATE INDEX issue_7994_mk_products_idx ON issue_7994_mk_products USING paradedb (id, tenant, age);
CREATE INDEX issue_7994_mk_orders_idx   ON issue_7994_mk_orders   USING paradedb (id, tenant);

SELECT count(*) > 1 AS multiple_segments FROM paradedb.index_info('issue_7994_mk_users_idx');

EXPLAIN (COSTS OFF, TIMING OFF)
SELECT u.id, u.tenant
FROM issue_7994_mk_users u
JOIN issue_7994_mk_products p ON u.id = p.id AND u.tenant = p.tenant AND u.age < p.age
JOIN issue_7994_mk_orders   o ON p.id = o.id AND p.tenant = o.tenant
WHERE u.name IS NOT NULL OR o.id @@@ pdb.all()
ORDER BY u.embedding <=> '[1,1,1]', u.tenant, u.id
LIMIT 5;

SELECT u.id, u.tenant, round((u.embedding <=> '[1,1,1]')::numeric, 5) AS distance
FROM issue_7994_mk_users u
JOIN issue_7994_mk_products p ON u.id = p.id AND u.tenant = p.tenant AND u.age < p.age
JOIN issue_7994_mk_orders   o ON p.id = o.id AND p.tenant = o.tenant
WHERE u.name IS NOT NULL OR o.id @@@ pdb.all()
ORDER BY u.embedding <=> '[1,1,1]', u.tenant, u.id
LIMIT 5;

SET paradedb.enable_custom_scan = off;

SELECT u.id, u.tenant, round((u.embedding <=> '[1,1,1]')::numeric, 5) AS distance
FROM issue_7994_mk_users u
JOIN issue_7994_mk_products p ON u.id = p.id AND u.tenant = p.tenant AND u.age < p.age
JOIN issue_7994_mk_orders   o ON p.id = o.id AND p.tenant = o.tenant
WHERE u.name IS NOT NULL OR o.id @@@ pdb.all()
ORDER BY u.embedding <=> '[1,1,1]', u.tenant, u.id
LIMIT 5;

RESET paradedb.enable_custom_scan;
RESET paradedb.mpp_min_rows;

DROP TABLE issue_7994_users, issue_7994_products, issue_7994_orders;
DROP TABLE issue_7994_mk_users, issue_7994_mk_products, issue_7994_mk_orders;
