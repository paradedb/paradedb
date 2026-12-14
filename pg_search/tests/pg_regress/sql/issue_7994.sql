-- A deferred fetch/decode node must keep a sort on a join key under every name the join
-- gives that key. ProjectionPushdown can re-pick `products.id` as the canonical name of the
-- `users.id = products.id` key and then drop it, so a Top K tie-broken on `users.id` failed
-- planning with a SanityCheckPlan error (#7994).

CREATE EXTENSION IF NOT EXISTS vector;
CREATE EXTENSION IF NOT EXISTS pg_search;

CREATE TABLE issue_7994_users (id BIGINT PRIMARY KEY, name TEXT, age INT, embedding vector(3));
CREATE TABLE issue_7994_products (id BIGINT PRIMARY KEY, age INT);
CREATE TABLE issue_7994_orders (id BIGINT PRIMARY KEY);

INSERT INTO issue_7994_users
SELECT i, 'bob', i, format('[1,1,%s]', i)::vector FROM generate_series(1, 10) i;
INSERT INTO issue_7994_products SELECT i, i + 1 FROM generate_series(1, 10) i;
INSERT INTO issue_7994_orders SELECT i FROM generate_series(1, 10) i;

-- Two segments on `issue_7994_users`: with one, the failure does not reproduce. The worker
-- count is pinned so the build warning reads the same everywhere.
SET max_parallel_maintenance_workers = 2;
CREATE INDEX ON issue_7994_users
    USING paradedb (id, (name::pdb.literal), age, embedding vector_cosine_ops)
    WITH (target_segment_count = 2);
CREATE INDEX ON issue_7994_products USING paradedb (id, age);
CREATE INDEX ON issue_7994_orders USING paradedb (id);
RESET max_parallel_maintenance_workers;

SET paradedb.mpp_min_rows TO 0;

SELECT u.id
FROM issue_7994_users u
JOIN issue_7994_products p ON u.id = p.id AND u.age < p.age
JOIN issue_7994_orders o ON p.id = o.id
WHERE u.name IS NOT NULL OR o.id @@@ pdb.all()
ORDER BY u.embedding <=> '[1,1,1]', u.id
LIMIT 1;

SELECT u.id
FROM issue_7994_users u
JOIN issue_7994_products p ON u.id = p.id AND u.age < p.age
JOIN issue_7994_orders o ON p.id = o.id
WHERE u.name IS NOT NULL OR o.id @@@ pdb.all()
ORDER BY u.embedding <=> '[1,1,1]', u.id
LIMIT 3;

-- The failure was in the baseline hash join path too, not only in rank join.
SET paradedb.enable_rank_join = off;

SELECT u.id
FROM issue_7994_users u
JOIN issue_7994_products p ON u.id = p.id AND u.age < p.age
JOIN issue_7994_orders o ON p.id = o.id
WHERE u.name IS NOT NULL OR o.id @@@ pdb.all()
ORDER BY u.embedding <=> '[1,1,1]', u.id
LIMIT 1;

RESET paradedb.enable_rank_join;
RESET paradedb.mpp_min_rows;

DROP TABLE issue_7994_users, issue_7994_products, issue_7994_orders;
