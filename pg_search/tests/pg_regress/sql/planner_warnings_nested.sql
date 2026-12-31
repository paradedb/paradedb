\i common/common_setup.sql

CREATE TABLE pwn_products (id int, description text);
CREATE TABLE pwn_reviews (id int, product_id int, score int);
CREATE TABLE pwn_ngram (id int, body text, rating int);
INSERT INTO pwn_products VALUES (1, 'laptop');
INSERT INTO pwn_reviews VALUES (1, 1, 90);
INSERT INTO pwn_ngram VALUES (1, 'running', 4);
CREATE INDEX pwn_products_idx ON pwn_products USING paradedb (id, description);
CREATE INDEX pwn_reviews_idx ON pwn_reviews USING paradedb (id, product_id, score);
CREATE INDEX pwn_ngram_idx ON pwn_ngram
    USING paradedb (id, (body::pdb.ngram(2, 4, 'stemmer=english')), rating);

-- A fresh backend plans a query to read the tokenizer options for `pwn_ngram_idx`.
-- That query must preserve the warning from the first branch of the `UNION ALL`.
\c
SET max_parallel_workers_per_gather = 0;
SET paradedb.planner_warnings = 'warning';
SELECT sum(r.score + 1) FROM pwn_products p JOIN pwn_reviews r ON p.id = r.product_id
WHERE p.description ||| 'laptop'
UNION ALL
SELECT sum(rating + 1) FROM pwn_ngram WHERE body ||| 'runn';

DROP TABLE pwn_ngram, pwn_reviews, pwn_products;
RESET paradedb.planner_warnings;
\i common/common_cleanup.sql
