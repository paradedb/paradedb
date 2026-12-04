CREATE EXTENSION IF NOT EXISTS pg_search;
DROP TABLE IF EXISTS prox;
CREATE TABLE prox (
    id serial8,
    text text
);
INSERT INTO prox (text) VALUES ('a b c d e f g h i j k l m n o p q r s t u v w x y z');
INSERT INTO prox (text) VALUES ('bbq chicken is delicious');
INSERT INTO prox (text) VALUES ('bbq ribs are delicious');
INSERT INTO prox (text) VALUES ('chicken will be served at the bbq party');
INSERT INTO prox (text) VALUES ('ribs will be served at the party bbq');
CREATE INDEX idxprox ON prox USING paradedb (id, (text::pdb.simple('pnorms=true')));

-- no match
SELECT * FROM prox WHERE text @@@ pdb.proximity('a', 23, 'z');
-- match
SELECT * FROM prox WHERE text @@@ pdb.proximity('a', 24, 'z');

-- no match
SELECT * FROM prox WHERE text @@@ pdb.proximity_in_order('delicious', 2, pdb.prox_array('bbq', 'chicken'));
-- match
SELECT * FROM prox WHERE text @@@ pdb.proximity('delicious', 2, pdb.prox_array('bbq', 'chicken'));
SELECT * FROM prox WHERE text @@@ pdb.proximity_in_order(pdb.prox_array('bbq', 'chicken'), 2, 'delicious');

-- match
SELECT * FROM prox WHERE text @@@ pdb.proximity(pdb.prox_clause(pdb.prox_array('chicken', 'ribs'), 0, 'will'), 4, pdb.prox_clause('bbq', 0, 'party'));
SELECT * FROM prox WHERE text @@@ pdb.proximity_in_order(pdb.prox_clause(pdb.prox_array('chicken', 'ribs'), 0, 'will'), 4, pdb.prox_clause('bbq', 0, 'party'));

-- match
SELECT * FROM prox WHERE text @@@ pdb.proximity(pdb.prox_regex('del...ous'), 1, pdb.prox_array('chicken', pdb.prox_regex('r..s')));
-- no match
SELECT * FROM prox WHERE text @@@ pdb.proximity_in_order(pdb.prox_regex('del...ous'), 1, pdb.prox_array('chicken', pdb.prox_regex('r..s')));


SELECT id, pdb.score(id) > 0 AS scored FROM prox WHERE text @@@ pdb.proximity_in_order('bbq', 1, pdb.prox_array('chicken', 'ribs')) ORDER BY id;
SELECT id, pdb.score(id) > 0 AS scored FROM prox WHERE text @@@ pdb.proximity(pdb.prox_regex('del...ous'), 1, pdb.prox_array('chicken', pdb.prox_regex('r..s'))) ORDER BY id;
SELECT id, pdb.score(id) > 0 AS scored FROM prox WHERE text @@@ pdb.proximity(pdb.prox_clause(pdb.prox_array('chicken', 'ribs'), 0, 'will'), 4, pdb.prox_clause('bbq', 0, 'party')) ORDER BY id;

--
-- just to assert the json representation
--
select pdb.proximity('a', 42, 'b');
select pdb.proximity_in_order('a', 42, 'b');
select pdb.prox_term('the_term');
select pdb.prox_regex('the_pattern');
select pdb.prox_regex('the_pattern', 100);
select pdb.prox_array('a', 'b', 'c', pdb.prox_term('d'), pdb.prox_regex('e'));
select pdb.prox_clause('a', 42, 'b');

-- the json of earlier releases still reads
SELECT id FROM prox WHERE text @@@ '{"proximity":{"left":{"term":"bbq"},"distance":{"any_order":1},"right":{"term":"party"}}}'::pdb.query ORDER BY id;   -- 4, 5


--
-- use the ## operator
--

SELECT pdb.snippet(text) FROM prox WHERE text @@@ ('a' ##24## 'z');   -- match
SELECT pdb.snippet(text) FROM prox WHERE text @@@ ('a' ##3## 'c' ##2## 'g');   -- no match
SELECT pdb.snippet(text) FROM prox WHERE text @@@ ('a' ##3## 'c' ##3## 'g');   -- match
SELECT pdb.snippet(text) FROM prox WHERE text @@@ (ARRAY['a', 'b', 'c'] ##1## 'd');   -- match
SELECT pdb.snippet(text) FROM prox WHERE text @@@ ('a' ##1## ARRAY['b', 'c', 'd']);   -- match

--
-- use the ##> operator
--

SELECT pdb.snippet(text) FROM prox WHERE text @@@ ('z' ##24## 'a');   -- match, any order
SELECT pdb.snippet(text) FROM prox WHERE text @@@ ('z' ##>24##> 'a');   -- no match, in order

--
-- mismatched proximity operators should error
--

SELECT * FROM prox WHERE text @@@ ('a' ##>1## 'b');   -- error: left is ##>, right is ##
SELECT * FROM prox WHERE text @@@ ('a' ##1##> 'b');   -- error: left is ##, right is ##>

--
-- a nested proximity is measured from its first and last tokens
--

DROP TABLE IF EXISTS prox_nested;
CREATE TABLE prox_nested (id serial8, text text);
INSERT INTO prox_nested (text) VALUES
    ('a c b'),       -- 1
    ('a b c d'),     -- 2
    ('a b x c d'),   -- 3
    ('a x x c b'),   -- 4
    ('a b'),         -- 5
    ('a'),           -- 6
    ('c a a x b'),   -- 7
    ('b c'),         -- 8
    ('a b c');       -- 9
CREATE INDEX idxprox_nested ON prox_nested USING paradedb (id, (text::pdb.simple('pnorms=true')));

-- in any order, a clause overlapping or inside the other one is near it
SELECT id FROM prox_nested WHERE text @@@ (('a' ##>3##> 'b') ##100## 'c') ORDER BY id;               -- 1, 2, 3, 4, 7, 9
SELECT id FROM prox_nested WHERE text @@@ (('a' ##>1##> 'c') ##100## ('b' ##>1##> 'd')) ORDER BY id;  -- 2
SELECT id FROM prox_nested WHERE text @@@ (('a' ##>3##> 'b') ##0## 'c') ORDER BY id;                 -- 1, 2, 4, 7, 9
SELECT id FROM prox_nested WHERE text @@@ ('c' ##0## ('a' ##>5##> 'b')) ORDER BY id;                 -- 1, 2, 4, 7, 9
SELECT id FROM prox_nested WHERE text @@@ ('a' ##0## 'a') ORDER BY id;                               -- 1, 2, 3, 4, 5, 6, 7, 9

-- in order, the next clause starts after the last token, except a single token after itself
SELECT id FROM prox_nested WHERE text @@@ (('a' ##>1##> 'b') ##>0##> 'c') ORDER BY id;               -- 2, 9
SELECT id FROM prox_nested WHERE text @@@ (('a' ##>0##> 'b') ##>0##> 'b') ORDER BY id;               -- none
SELECT id FROM prox_nested WHERE text @@@ ('a' ##>0##> 'a') ORDER BY id;                             -- 1, 2, 3, 4, 5, 6, 7, 9

-- a proximity inside an array is matched as a whole
SELECT id FROM prox_nested WHERE text @@@ (pdb.prox_array(('a' ##0## 'b'), 'z') ##0## 'c') ORDER BY id;   -- 2, 9

-- matches are scored
SELECT id, pdb.score(id) > 0 AS scored FROM prox_nested WHERE text @@@ (('a' ##>3##> 'b') ##0## 'c') ORDER BY pdb.score(id) DESC, id;
DROP TABLE prox_nested;

--
-- a regex expands to the first `max_expansions` terms of each segment's dictionary
--

DROP TABLE IF EXISTS prox_expansions;
CREATE TABLE prox_expansions (id serial8, text text);
INSERT INTO prox_expansions (text) VALUES ('timeout fixed'), ('timeout fixes'), ('timeout fixing');
CREATE INDEX idxprox_expansions ON prox_expansions USING paradedb (id, (text::pdb.simple))
WITH (target_segment_count = 1);

SELECT id FROM prox_expansions WHERE text @@@ (pdb.prox_regex('fix.*', 1) ##0## 'timeout') ORDER BY id;   -- 1
SELECT id FROM prox_expansions WHERE text @@@ (pdb.prox_regex('fix.*', 2) ##0## 'timeout') ORDER BY id;   -- 1, 2
SELECT id FROM prox_expansions WHERE text @@@ (pdb.prox_regex('fix.*') ##0## 'timeout') ORDER BY id;      -- 1, 2, 3
SELECT pdb.prox_regex('fix.*', 0);   -- error
DROP TABLE prox_expansions;

