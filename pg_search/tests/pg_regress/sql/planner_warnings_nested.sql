\i common/common_setup.sql
-- The first plan in a backend that opens an index with tokenizer options reads the options with
-- a query, which the planner plans while it plans the outer statement. That query must not drop
-- the warnings that the outer statement recorded before it.
CREATE TABLE pwn_products (id int, description text);
CREATE TABLE pwn_reviews (id int, product_id int, score int);
CREATE TABLE pwn_ngram (id int, body text, rating int);
INSERT INTO pwn_products SELECT g, 'laptop ' || g FROM generate_series(1, 20) g;
INSERT INTO pwn_reviews SELECT g, g % 20 + 1, g % 100 FROM generate_series(1, 40) g;
INSERT INTO pwn_ngram SELECT g, 'running laptops ' || g, g % 5 FROM generate_series(1, 20) g;
CREATE INDEX pwn_products_idx ON pwn_products USING paradedb (id, description);
CREATE INDEX pwn_reviews_idx ON pwn_reviews USING paradedb (id, product_id, score);
CREATE INDEX pwn_ngram_idx ON pwn_ngram
    USING paradedb (id, (body::pdb.ngram(2, 4, 'stemmer=english')), rating);

-- A new backend has not read the tokenizer options of pwn_ngram_idx yet.
\c
SET max_parallel_workers_per_gather = 0;
SET paradedb.planner_warnings = 'warning';
SELECT sum(r.score + 1) FROM pwn_products p JOIN pwn_reviews r ON p.id = r.product_id
WHERE p.description ||| 'laptop'
UNION ALL
SELECT sum(rating + 1) FROM pwn_ngram WHERE body ||| 'runn';

DROP TABLE pwn_ngram;
DROP TABLE pwn_reviews;
DROP TABLE pwn_products;
RESET paradedb.planner_warnings;
\i common/common_cleanup.sql
