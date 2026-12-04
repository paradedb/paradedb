-- Tests pdb.prox_not, the proximity exclusion (Lucene's span_not)

CREATE EXTENSION IF NOT EXISTS pg_search;
DROP TABLE IF EXISTS prox_not;
CREATE TABLE prox_not (
    id serial8,
    text text
);
INSERT INTO prox_not (text) VALUES ('no more timeout');                                  -- 1
INSERT INTO prox_not (text) VALUES ('no more timeout then timeout on node 2');           -- 2
INSERT INTO prox_not (text) VALUES ('no more retry on timeout');                         -- 3
INSERT INTO prox_not (text) VALUES ('timeout fixed');                                    -- 4
INSERT INTO prox_not (text) VALUES ('timeout not fixed');                                -- 5
INSERT INTO prox_not (text) VALUES ('timeout error and timeout on node 2');              -- 6
INSERT INTO prox_not (text) VALUES ('timeout error');                                    -- 7
INSERT INTO prox_not (text) VALUES ('no more timeout reported');                         -- 8
INSERT INTO prox_not (text) VALUES ('disk read latency fixed');                          -- 9
INSERT INTO prox_not (text) VALUES ('disk read latency');                                -- 10
INSERT INTO prox_not (text) VALUES ('flaky test timeout');                               -- 11
CREATE INDEX idxprox_not ON prox_not USING paradedb (id, (text::pdb.simple('pnorms=true')))
WITH (target_segment_count = 1);

--
-- `pre_distance`: tokens allowed between the end of the exclusion and the match
--

-- 1, 2, 3, 4, 5, 6, 7, 8, 11: without a distance, `no more` must overlap `timeout`
SELECT id FROM prox_not WHERE text @@@ pdb.prox_not('timeout', ('no' ##>0##> 'more')) ORDER BY id;
-- 2, 3, 4, 5, 6, 7, 11: an adjacent exclusion
SELECT id FROM prox_not WHERE text @@@ pdb.prox_not('timeout', ('no' ##>0##> 'more'), pre_distance => 0) ORDER BY id;
SELECT id FROM prox_not WHERE text @@@ pdb.prox_not('timeout', ('no' ##>0##> 'more'), 1) ORDER BY id;
-- 3 leaves: two tokens sit between `no more` and `timeout`; so does the second `timeout` of 2
SELECT id FROM prox_not WHERE text @@@ pdb.prox_not('timeout', ('no' ##>0##> 'more'), 2) ORDER BY id;

--
-- `post_distance`: tokens allowed between the match and the start of the exclusion
--

-- 1, 2, 3, 5, 6, 7, 8, 11: only 4 has `fixed` right after `timeout`
SELECT id FROM prox_not WHERE text @@@ pdb.prox_not('timeout', 'fixed', post_distance => 0) ORDER BY id;
-- 5 leaves too
SELECT id FROM prox_not WHERE text @@@ pdb.prox_not('timeout', 'fixed', NULL, 1) ORDER BY id;

--
-- overlap only, the defaults: an exclusion that contains the match
--

-- 6 keeps its second `timeout`, 7 has none left
SELECT id FROM prox_not WHERE text @@@ pdb.prox_not('timeout', ('timeout' ##>0##> 'error')) ORDER BY id;
-- an exclusion with a gap covers what lies inside it: 8 leaves, 1 does not
SELECT id FROM prox_not WHERE text @@@ pdb.prox_not('timeout', ('no' ##>3##> 'reported')) ORDER BY id;

--
-- a multi-token include is excluded end to end
--

-- 10 only
SELECT id FROM prox_not WHERE text @@@ pdb.prox_not(('disk' ##>0##> 'read' ##>0##> 'latency'), 'fixed', post_distance => 0) ORDER BY id;

--
-- several exclusions
--

-- each element of an array is its own exclusion: 2, 3, 5, 6, 7, 11
SELECT id FROM prox_not WHERE text @@@ pdb.prox_not('timeout', pdb.prox_array(('no' ##>0##> 'more'), 'fixed'), 0, 0) ORDER BY id;
-- a chain applies every exclusion with its own window: 5, 6, 7
SELECT id FROM prox_not WHERE text @@@ pdb.prox_not(
    pdb.prox_not(pdb.prox_not('timeout', ('no' ##>0##> 'more'), 2), 'fixed', NULL, 0),
    ('flaky' ##>0##> 'test'), 0) ORDER BY id;
-- an empty array excludes nothing: 1, 2, 3, 4, 5, 6, 7, 8, 11
SELECT id FROM prox_not WHERE text @@@ pdb.prox_not('timeout', pdb.prox_array(VARIADIC ARRAY[]::pdb.ProximityClause[])) ORDER BY id;
-- nor does it empty a proximity around it: 2, 6
SELECT id FROM prox_not WHERE text @@@ (pdb.prox_not('timeout', pdb.prox_array(VARIADIC ARRAY[]::pdb.ProximityClause[])) ##>1##> 'node') ORDER BY id;
-- an empty include matches nothing
SELECT id FROM prox_not WHERE text @@@ pdb.prox_not(pdb.prox_array(VARIADIC ARRAY[]::pdb.ProximityClause[]), 'fixed') ORDER BY id;

--
-- regex exclusions
--

-- 1, 2, 3, 6, 7, 8, 11
SELECT id FROM prox_not WHERE text @@@ pdb.prox_not('timeout', pdb.prox_regex('fix.*'), NULL, 1) ORDER BY id;
-- an exclusion expands to the first `max_expansions` terms of the segment, `fixed` before `not`
-- 1, 2, 3, 5, 6, 7, 8, 11
SELECT id FROM prox_not WHERE text @@@ pdb.prox_not('timeout', pdb.prox_regex('fix.*|not', 1), NULL, 0) ORDER BY id;
-- 1, 2, 3, 6, 7, 8, 11
SELECT id FROM prox_not WHERE text @@@ pdb.prox_not('timeout', pdb.prox_regex('fix.*|not', 2), NULL, 0) ORDER BY id;

--
-- nested in a proximity: only surviving matches pair with `node`, 2 and 6
--

SELECT id FROM prox_not WHERE text @@@ (pdb.prox_not('timeout', ('no' ##>0##> 'more'), 0) ##>1##> 'node') ORDER BY id;
SELECT id FROM prox_not WHERE text @@@ pdb.proximity_in_order(pdb.prox_not('timeout', 'error', NULL, 0), 1, 'node') ORDER BY id;

--
-- scoring, boosting, highlighting and planning
--

SELECT id, pdb.score(id) > 0 AS scored FROM prox_not WHERE text @@@ pdb.prox_not('timeout', ('no' ##>0##> 'more'), 0) ORDER BY id;
SELECT id, pdb.score(id) > 0 AS scored FROM prox_not WHERE text @@@ pdb.prox_not('timeout', 'fixed', post_distance => 0)::pdb.boost(2) ORDER BY id;
SELECT id, pdb.score(id) = 1 AS constant FROM prox_not WHERE text @@@ pdb.prox_not('timeout', 'fixed', post_distance => 0)::pdb.const(1) ORDER BY id;
-- the score explains with the terms of the include only
SELECT id, jsonb_pretty(pdb.explain_score(id)) FROM prox_not WHERE text @@@ pdb.prox_not('timeout', 'fixed', post_distance => 0) AND id = 5;
-- excluded terms are not highlighted
SELECT id, pdb.snippet(text) FROM prox_not WHERE text @@@ pdb.prox_not('timeout', ('no' ##>0##> 'more'), 0) AND id = 2;
SELECT id FROM prox_not WHERE text @@@ pdb.proximity(pdb.prox_not('timeout', 'fixed', post_distance => 0)) ORDER BY id;
EXPLAIN (COSTS OFF) SELECT id FROM prox_not WHERE text @@@ pdb.prox_not('timeout', 'fixed', post_distance => 0);

--
-- json representation and argument checks
--

SELECT pdb.prox_not('a', 'b');
SELECT pdb.prox_not('a', ('b' ##1## 'c'), 2, 3);
SELECT pdb.prox_not('a', 'b', NULL, 0);
SELECT pdb.prox_not(NULL, 'b') IS NULL AS null_include, pdb.prox_not('a', NULL) IS NULL AS null_exclude;
SELECT pdb.prox_not('a', 'b', -1, 0);   -- error
SELECT pdb.prox_not('a', 'b', 0, -1);   -- error
SELECT pdb.prox_not('a' ##3, 'b');      -- error: incomplete include
SELECT pdb.prox_not('a', 'b' ##3);      -- error: incomplete exclude

--
-- the score counts surviving matches: same document, two survivors beat one
--

SELECT (SELECT pdb.score(id) FROM prox_not WHERE text @@@ pdb.prox_not('timeout', 'nothing') AND id = 2)
     > (SELECT pdb.score(id) FROM prox_not WHERE text @@@ pdb.prox_not('timeout', ('no' ##>0##> 'more'), 0) AND id = 2)
    AS fewer_survivors_score_lower;

--
-- other entry points: a regex include, and the legacy `paradedb.proximity` builder
--

-- 1, 2, 3, 4, 5, 6, 8, 11
SELECT id FROM prox_not WHERE text @@@ pdb.prox_not(pdb.prox_regex('time.*'), ('timeout' ##>0##> 'error')) ORDER BY id;
-- 1, 2, 3, 5, 6, 7, 8, 11
SELECT id FROM prox_not WHERE id @@@ paradedb.proximity('text', pdb.prox_not('timeout', 'fixed', post_distance => 0)) ORDER BY id;

--
-- rows inserted after the index land in another segment
--

INSERT INTO prox_not (text) VALUES ('no more timeout on node 3');                        -- 12
INSERT INTO prox_not (text) VALUES ('timeout on node 4');                                -- 13
-- 2, 3, 4, 5, 6, 7, 11, 13
SELECT id FROM prox_not WHERE text @@@ pdb.prox_not('timeout', ('no' ##>0##> 'more'), 0) ORDER BY id;
-- 2, 6, 13
SELECT id FROM prox_not WHERE text @@@ (pdb.prox_not('timeout', ('no' ##>0##> 'more'), 0) ##>1##> 'node') ORDER BY id;
DROP TABLE prox_not;

--
-- the exclusion and the include skip different documents
--

DROP TABLE IF EXISTS prox_not_skips;
CREATE TABLE prox_not_skips (
    id serial8,
    text text
);
INSERT INTO prox_not_skips (text) VALUES ('red shoes');                                    -- 1
INSERT INTO prox_not_skips (text) VALUES ('not red');                                      -- 2
INSERT INTO prox_not_skips (text) VALUES ('not red');                                      -- 3
INSERT INTO prox_not_skips (text) VALUES ('not shoes');                                    -- 4
INSERT INTO prox_not_skips (text) VALUES ('shoes');                                        -- 5
INSERT INTO prox_not_skips (text) VALUES ('blue');                                         -- 6
INSERT INTO prox_not_skips (text) VALUES ('not shoes');                                    -- 7
INSERT INTO prox_not_skips (text) VALUES ('not');                                          -- 8
INSERT INTO prox_not_skips (text) VALUES ('shoes');                                        -- 9
CREATE INDEX idxprox_not_skips ON prox_not_skips USING paradedb (id, (text::pdb.simple('pnorms=true')))
WITH (target_segment_count = 1);

-- 1, 5, 9
SELECT id FROM prox_not_skips WHERE text @@@ pdb.prox_not('shoes', 'not', 0) ORDER BY id;
-- a nested exclusion is positioned on the first document of the include: 1, 5, 9
SELECT id FROM prox_not_skips WHERE text @@@ pdb.prox_not('shoes', ('not' ##0## 'shoes')) ORDER BY id;
-- 1
SELECT id FROM prox_not_skips WHERE text @@@ pdb.prox_not(('red' ##0## 'shoes'), ('not' ##0## 'red')) ORDER BY id;
DROP TABLE prox_not_skips;

--
-- pairings
--

DROP TABLE IF EXISTS prox_not_pairs;
CREATE TABLE prox_not_pairs (
    id serial8,
    text text
);
INSERT INTO prox_not_pairs (text) VALUES ('shoes not red shoes');                         -- 1
INSERT INTO prox_not_pairs (text) VALUES ('a x c x b');                                   -- 2
INSERT INTO prox_not_pairs (text) VALUES ('a x x x b c');                                 -- 3
INSERT INTO prox_not_pairs (text) VALUES ('red shop');                                    -- 4
INSERT INTO prox_not_pairs (text) VALUES ('red shoes not');                               -- 5
INSERT INTO prox_not_pairs (text) VALUES ('red shoes');                                   -- 6
INSERT INTO prox_not_pairs (text) VALUES ('not red boots');                               -- 7
INSERT INTO prox_not_pairs (text) VALUES ('red boots');                                   -- 8
CREATE INDEX idxprox_not_pairs ON prox_not_pairs USING paradedb (id, (text::pdb.simple('pnorms=true')))
WITH (target_segment_count = 1);

-- an exclusion rejects one pairing, not the others: 1 keeps `red shoes`, 1, 5, 6
SELECT id FROM prox_not_pairs WHERE text @@@ pdb.prox_not(('red' ##1## 'shoes'), 'not') ORDER BY id;

-- an exclusion that matches nothing changes nothing
-- 1, 5, 6
SELECT id FROM prox_not_pairs WHERE text @@@ ('red' ##1## 'shoes') ORDER BY id;
SELECT id FROM prox_not_pairs WHERE text @@@ pdb.prox_not(('red' ##1## 'shoes'), 'zzz') ORDER BY id;
-- 3: `c` inside `a … b` does not follow it
SELECT id FROM prox_not_pairs WHERE text @@@ (('a' ##>5##> 'b') ##>0##> 'c') ORDER BY id;
SELECT id FROM prox_not_pairs WHERE text @@@ pdb.prox_not((('a' ##>5##> 'b') ##>0##> 'c'), 'zzz') ORDER BY id;
-- 1, 5, 6: a regex include expands to the first term of the segment, `shoes` before `shop`
SELECT id FROM prox_not_pairs WHERE text @@@ (pdb.prox_regex('sho.*', 1) ##1## 'red') ORDER BY id;
SELECT id FROM prox_not_pairs WHERE text @@@ pdb.prox_not((pdb.prox_regex('sho.*', 1) ##1## 'red'), 'zzz') ORDER BY id;

-- on the right of a proximity: 1, 6
SELECT id FROM prox_not_pairs WHERE text @@@ ('red' ##>0##> pdb.prox_not('shoes', 'not', NULL, 0)) ORDER BY id;
-- in an array next to a term: 1, 6, 7, 8
SELECT id FROM prox_not_pairs WHERE text @@@ ('red' ##>0##> pdb.prox_array(pdb.prox_not('shoes', 'not', NULL, 0), 'boots')) ORDER BY id;
-- in an exclusion: a `red` right after `not` no longer excludes the `shoes` that follows it, 1
SELECT id FROM prox_not_pairs WHERE text @@@ pdb.prox_not('shoes', pdb.prox_not('red', 'not', 0), 0) ORDER BY id;
-- error: incomplete include inside an array
SELECT pdb.prox_not(pdb.prox_array('x', 'a' ##3), 'b');
DROP TABLE prox_not_pairs;

--
-- around `prox_not`, a nested match pairs by its ends, not by its inner positions
--

DROP TABLE IF EXISTS prox_not_spans;
CREATE TABLE prox_not_spans (
    id serial8,
    text text
);
INSERT INTO prox_not_spans (text) VALUES ('a c x x b');                                   -- 1
INSERT INTO prox_not_spans (text) VALUES ('a x x x b c');                                 -- 2
INSERT INTO prox_not_spans (text) VALUES ('c a x x b');                                   -- 3
CREATE INDEX idxprox_not_spans ON prox_not_spans USING paradedb (id, (text::pdb.simple('pnorms=true')));

-- 2: `c` inside `a … b` does not follow it, however deep the `prox_not`
SELECT id FROM prox_not_spans WHERE text @@@ (pdb.prox_not(('a' ##>5##> 'b'), 'zzz') ##>0##> 'c') ORDER BY id;
SELECT id FROM prox_not_spans WHERE text @@@ pdb.prox_not((pdb.prox_not(('a' ##>5##> 'b'), 'zzz') ##>0##> 'c'), 'zzz') ORDER BY id;
-- 3: nor does it precede it
SELECT id FROM prox_not_spans WHERE text @@@ ('c' ##>2##> pdb.prox_not(('a' ##>5##> 'b'), 'zzz')) ORDER BY id;
-- 1, 2, 3: in any order, `c` near `a … b` pairs whether inside, after or before it
SELECT id FROM prox_not_spans WHERE text @@@ (pdb.prox_not(('a' ##>5##> 'b'), 'zzz') ##0## 'c') ORDER BY id;
DROP TABLE prox_not_spans;

--
-- an exclusion covers its shortest match from each position, like Lucene's span_not
--

DROP TABLE IF EXISTS prox_not_shortest;
CREATE TABLE prox_not_shortest (
    id serial8,
    text text
);
INSERT INTO prox_not_shortest (text) VALUES ('a b x b');                                  -- 1
INSERT INTO prox_not_shortest (text) VALUES ('a x b');                                    -- 2
CREATE INDEX idxprox_not_shortest ON prox_not_shortest USING paradedb (id, (text::pdb.simple('pnorms=true')));

-- 1: `a b` is the match from `a`, so `x` after it survives; in 2, `a x b` covers it
SELECT id FROM prox_not_shortest WHERE text @@@ pdb.prox_not('x', ('a' ##>5##> 'b')) ORDER BY id;
DROP TABLE prox_not_shortest;
