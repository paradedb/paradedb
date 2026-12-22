-- Highlighting follows proximity matching: a snippet highlights the occurrences a proximity
-- clause matches, not every occurrence of its terms.

CREATE EXTENSION IF NOT EXISTS pg_search;
DROP TABLE IF EXISTS prox_highlight;
CREATE TABLE prox_highlight (
    id serial8,
    text text,
    tags text[]
);
INSERT INTO prox_highlight (text, tags) VALUES ('red running shoes and then red boots', '{"red", "shoes"}');                  -- 1
INSERT INTO prox_highlight (text, tags) VALUES ('no red shoes here, but red shoes there', '{"x red", "shoes y"}');             -- 2
INSERT INTO prox_highlight (text, tags) VALUES ('no more timeout then timeout on node 2', '{}');                              -- 3
INSERT INTO prox_highlight (text, tags) VALUES ('shoe shop sells shoes, red ones', '{}');                                     -- 4
INSERT INTO prox_highlight (text, tags) VALUES ('filler', '{"red", "shoes", "red shoes"}');                                    -- 5
INSERT INTO prox_highlight (text, tags) VALUES ('a c x b c', '{}');                                                           -- 6
INSERT INTO prox_highlight (text, tags) VALUES ('a b c d e', '{}');                                                           -- 7
-- one segment, so that a capped regex expands to the same terms in every row
CREATE INDEX idxprox_highlight ON prox_highlight USING paradedb (id, text, tags)
WITH (target_segment_count = 1);

-- an exclusion: the excluded occurrence is not highlighted
SELECT id, pdb.snippet(text) FROM prox_highlight
WHERE text @@@ pdb.prox_not('timeout', ('no' ##>0##> 'more'), pre_distance => 0) ORDER BY id;
SELECT id, pdb.snippet_positions(text) FROM prox_highlight
WHERE text @@@ pdb.prox_not('timeout', ('no' ##>0##> 'more'), pre_distance => 0) ORDER BY id;
SELECT id, pdb.snippets(text) FROM prox_highlight
WHERE text @@@ pdb.prox_not('timeout', ('no' ##>0##> 'more'), pre_distance => 0) ORDER BY id;

-- the fragment holds a highlight: with a short snippet, the excluded occurrence's fragment loses
SELECT id, pdb.snippet(text, max_num_chars => 15) FROM prox_highlight
WHERE text @@@ pdb.prox_not('timeout', ('no' ##>0##> 'more'), pre_distance => 0) ORDER BY id;

-- an exclusion around a proximity: `red shoes` after `no` is excluded in 2
SELECT id, pdb.snippet(text) FROM prox_highlight
WHERE text @@@ pdb.prox_not(('red' ##>0##> 'shoes'), 'no', pre_distance => 0) ORDER BY id;

-- in any order: a term that pairs with nothing is not highlighted (`red boots` in 1)
SELECT id, pdb.snippet(text) FROM prox_highlight WHERE text @@@ ('red' ##1## 'shoes') ORDER BY id;
-- in order
SELECT id, pdb.snippet(text) FROM prox_highlight WHERE text @@@ ('red' ##>1##> 'shoes') ORDER BY id;

-- a nested clause holds inside the outer match: the excluded `timeout` of 3 is inside the span
-- of `more` and the second `timeout`, the second `red` of 1 inside the span of `red shoes` and `boots`
SELECT id, pdb.snippet(text) FROM prox_highlight
WHERE text @@@ (pdb.prox_not('timeout', ('no' ##>0##> 'more'), pre_distance => 0) ##5## 'more') ORDER BY id;
SELECT id, pdb.snippet(text) FROM prox_highlight
WHERE text @@@ (('red' ##1## 'shoes') ##10## 'boots') ORDER BY id;

-- a nested operand inside the outer match must take part in a pairing: the first `c` of 6
-- follows nothing, and `b c` of 7 is not followed by `e`
SELECT id, pdb.snippet(text) FROM prox_highlight
WHERE text @@@ (('a' ##>3##> 'b') ##>0##> 'c') ORDER BY id;
SELECT id, pdb.snippet(text) FROM prox_highlight
WHERE text @@@ (pdb.prox_array(('a' ##>2##> 'd'), ('b' ##>0##> 'c')) ##>0##> 'e') ORDER BY id;

-- a term of the rest of the query is highlighted everywhere: the last `red` of 1
SELECT id, pdb.snippet(text) FROM prox_highlight
WHERE text @@@ ('red' ##1## 'shoes') AND text @@@ pdb.term('red') ORDER BY id;

-- a proximity under NOT matches nothing in the rows returned: `boots` stays plain in 1
SELECT id, pdb.snippet(text) FROM prox_highlight
WHERE text @@@ pdb.term('shoes') AND NOT text @@@ ('no' ##0## 'boots') ORDER BY id;
-- nothing under NOT is highlighted, even in a row it does not exclude: `red boots` stays plain
-- in 1, `red` in 1 and `no` in 2
SELECT id, pdb.snippet(text) FROM prox_highlight
WHERE text @@@ pdb.term('shoes') OR NOT text @@@ ('red' ##0## 'boots') ORDER BY id;
SELECT id, pdb.snippet(text) FROM prox_highlight
WHERE text @@@ pdb.term('shoes') AND NOT (text @@@ ('red' ##0## 'boots') AND text @@@ pdb.term('no')) ORDER BY id;
SELECT id, pdb.snippet(text) FROM prox_highlight
WHERE text @@@ pdb.term('shoes') OR NOT text @@@ pdb.term('red') ORDER BY id;

-- a regex: only the expansions the index kept, here `shoe`, the first term of the dictionary
SELECT id, pdb.snippet(text) FROM prox_highlight
WHERE text @@@ (pdb.prox_regex('sho.*', 1) ##3## 'red') ORDER BY id;
SELECT id, pdb.snippet(text) FROM prox_highlight
WHERE text @@@ (pdb.prox_regex('sho.*') ##3## 'red') ORDER BY id;

-- an array: the index leaves a position between values, the snippet joins them with a space;
-- the clauses are replayed at the index positions, so a match across two values needs room for the gap
SELECT id, pdb.snippet(tags) FROM prox_highlight WHERE tags @@@ ('red' ##1## 'shoes') ORDER BY id;
-- at distance 0, only row 5's third value matches: its first two values are not highlighted
SELECT id, pdb.snippet(tags) FROM prox_highlight WHERE tags @@@ ('red' ##0## 'shoes') ORDER BY id;

-- boost and const keep the restriction
SELECT id, pdb.snippet(text) FROM prox_highlight
WHERE text @@@ pdb.prox_not('timeout', ('no' ##>0##> 'more'), pre_distance => 0)::pdb.boost(2) ORDER BY id;
SELECT id, pdb.snippet(text) FROM prox_highlight
WHERE text @@@ pdb.prox_not('timeout', ('no' ##>0##> 'more'), pre_distance => 0)::pdb.const(1) ORDER BY id;

-- top-k
SELECT id, pdb.snippet(text) FROM prox_highlight
WHERE text @@@ ('red' ##1## 'shoes') ORDER BY pdb.score(id) DESC, id LIMIT 2;

-- a generic plan resolves the query at execution
PREPARE prox_highlight_prepared(int) AS
SELECT id, pdb.snippet(text) FROM prox_highlight
WHERE text @@@ pdb.prox_not('timeout', ('no' ##>0##> 'more'), pre_distance => 0) AND id > $1 ORDER BY id;
SET plan_cache_mode = force_generic_plan;
EXECUTE prox_highlight_prepared(0);
RESET plan_cache_mode;
DEALLOCATE prox_highlight_prepared;

DROP TABLE prox_highlight;

-- n-grams share a position: `rus` is a leaf of the clause that does not match, and is not
-- highlighted where `ru` of the clause that matches is
CREATE TABLE prox_highlight_ngram (id serial8, text text);
INSERT INTO prox_highlight_ngram (text) VALUES ('rust foo');
CREATE INDEX idxprox_highlight_ngram ON prox_highlight_ngram
USING paradedb (id, (text::pdb.edge_ngram(2, 4)));
SELECT id, pdb.snippet(text) FROM prox_highlight_ngram
WHERE text @@@ ('ru' ##>0##> 'foo') OR text @@@ ('rus' ##>0##> 'bar') ORDER BY id;
DROP TABLE prox_highlight_ngram;
