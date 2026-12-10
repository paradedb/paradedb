-- Run the SQL that each V1 migration hint recommends.
-- `error` mode rejects a statement that still uses deprecated syntax.
\i common/common_setup.sql
SET paradedb.planner_warnings = 'error';

CREATE TABLE v1_hints (
    id integer PRIMARY KEY,
    body text,
    category text,
    rating integer,
    span int4range,
    meta jsonb,
    created_at timestamptz
);
INSERT INTO v1_hints VALUES
    (1, 'running shoes', 'footwear', 5, int4range(1, 10), '{"color": "red"}', '2026-01-01'),
    (2, 'walking boots', 'footwear', 3, int4range(5, 20), '{"color": "blue"}', '2026-02-01'),
    (3, 'running socks', 'apparel', 4, int4range(30, 40), '{"color": "red"}', '2026-03-01');

-- USING bm25, key_field, numeric_fields, range_fields, datetime_fields, json_fields
CREATE INDEX v1_hints_idx ON v1_hints
USING paradedb (id, body, category, rating, span, meta, created_at);

-- paradedb.all()
SELECT id, pdb.score(id) FROM v1_hints WHERE v1_hints @@@ pdb.all() ORDER BY id;
SELECT id, pdb.score(id) FROM v1_hints WHERE v1_hints @@@ pdb.all()::pdb.const(0) ORDER BY id;

-- paradedb.empty()
SELECT id FROM v1_hints WHERE v1_hints @@@ pdb.empty() ORDER BY id;

-- paradedb.parse(), paradedb.parse_with_field()
SELECT id FROM v1_hints WHERE v1_hints @@@ pdb.parse('body:shoes', true, true) ORDER BY id;
SELECT id FROM v1_hints WHERE body @@@ 'running AND shoes' ORDER BY id;
SELECT id FROM v1_hints WHERE body @@@ pdb.parse_with_field('shoes', true, true) ORDER BY id;

-- paradedb.boolean(): must, should and must_not
SELECT id FROM v1_hints
WHERE body ||| 'running' AND (category ||| 'footwear' OR category ||| 'apparel') AND NOT body ||| 'socks'
ORDER BY id;
-- paradedb.boolean(): minimum_should_match => 2 of three clauses
SELECT id FROM v1_hints
WHERE (body ||| 'running' AND body ||| 'shoes')
   OR (body ||| 'running' AND category ||| 'footwear')
   OR (body ||| 'shoes' AND category ||| 'footwear')
ORDER BY id;
SELECT id FROM v1_hints
WHERE v1_hints @@@ pdb.boolean(
    should => ARRAY['body:running', 'body:shoes', 'category:footwear']::pdb.query[],
    minimum_should_match => 2
)
ORDER BY id;
-- paradedb.boolean(): a should clause that only adds to the score
SELECT id, pdb.score(id) FROM v1_hints
WHERE body @@@ pdb.boolean(must => ARRAY['running']::pdb.query[], should => ARRAY['shoes']::pdb.query[])
ORDER BY id;

-- paradedb.boost(), paradedb.const_score()
SELECT id, pdb.score(id) FROM v1_hints WHERE body ||| 'shoes'::pdb.boost(2) ORDER BY id;
SELECT id, pdb.score(id) FROM v1_hints WHERE body ||| 'shoes'::pdb.const(3) ORDER BY id;
SELECT id, pdb.score(id) FROM v1_hints
WHERE v1_hints @@@ pdb.boolean(should => ARRAY['body:shoes', 'category:apparel']::pdb.query[])::pdb.boost(2)
ORDER BY id;
SELECT id, pdb.score(id) FROM v1_hints
WHERE v1_hints @@@ pdb.boolean(should => ARRAY['body:shoes', 'category:apparel']::pdb.query[])::pdb.const(3)
ORDER BY id;

-- paradedb.disjunction_max()
SELECT id FROM v1_hints WHERE body ||| 'shoes' OR category ||| 'apparel' ORDER BY id;

-- paradedb.exists()
SELECT id FROM v1_hints WHERE body ||| 'running' AND rating IS NOT NULL ORDER BY id;

-- paradedb.fuzzy_term()
SELECT id FROM v1_hints WHERE body === 'hsoes'::pdb.fuzzy(1, f, t) ORDER BY id;

-- paradedb.match(), paradedb.match_conjunction(), paradedb.match_disjunction()
SELECT id FROM v1_hints WHERE body ||| 'hsoes boots'::pdb.fuzzy(1, f, t) ORDER BY id;
SELECT id FROM v1_hints WHERE body ||| 'Running'::pdb.whitespace ORDER BY id;
SELECT id FROM v1_hints WHERE body &&& 'running shoes' ORDER BY id;
SELECT id FROM v1_hints WHERE body ||| 'shoes boots' ORDER BY id;

-- paradedb.phrase(), paradedb.phrase_array(), paradedb.phrase_prefix()
SELECT id FROM v1_hints WHERE body ### 'running shoes' ORDER BY id;
SELECT id FROM v1_hints WHERE body ### 'shoes running'::pdb.slop(2) ORDER BY id;
SELECT id FROM v1_hints WHERE body ### ARRAY['running', 'shoes'] ORDER BY id;
SELECT id FROM v1_hints WHERE body @@@ pdb.phrase_prefix(ARRAY['running', 'sh'], 10) ORDER BY id;

-- paradedb.proximity(), paradedb.proximity_in_order()
SELECT id FROM v1_hints WHERE body @@@ ('shoes' ## 1 ## 'running') ORDER BY id;
SELECT id FROM v1_hints WHERE body @@@ ('running' ##> 1 ##> 'shoes') ORDER BY id;

-- paradedb.range(), paradedb.range_term()
SELECT id FROM v1_hints WHERE body ||| 'running walking' AND rating >= 4 AND rating < 6 ORDER BY id;
SELECT id FROM v1_hints WHERE span @@@ pdb.range_term(7) ORDER BY id;
SELECT id FROM v1_hints WHERE span @@@ pdb.range_term(int4range(1, 6), 'Intersects') ORDER BY id;

-- paradedb.regex(), paradedb.regex_phrase()
SELECT id FROM v1_hints WHERE body @@@ pdb.regex('sho.*') ORDER BY id;
SELECT id FROM v1_hints WHERE body @@@ pdb.regex_phrase(ARRAY['run.*', 'so.*'], 0, 100) ORDER BY id;

-- paradedb.term(), paradedb.term_set()
SELECT id FROM v1_hints WHERE body === 'shoes' ORDER BY id;
SELECT id FROM v1_hints WHERE body ||| 'running' AND rating = 5 ORDER BY id;
SELECT id FROM v1_hints WHERE body === ARRAY['shoes', 'boots'] ORDER BY id;
SELECT id FROM v1_hints WHERE body ||| 'running walking' AND rating IN (3, 4) ORDER BY id;
SELECT id FROM v1_hints WHERE body === 'socks' OR category === 'footwear' ORDER BY id;

-- paradedb.term_with_operator(), paradedb.terms_with_operator()
SELECT id FROM v1_hints WHERE body ||| 'running' AND rating >= 5 ORDER BY id;
SELECT id FROM v1_hints WHERE body ||| 'running' AND rating <> 5 ORDER BY id;
SELECT id FROM v1_hints WHERE body ||| 'running' AND rating = ANY(ARRAY[3, 4]) ORDER BY id;

-- paradedb.to_search_query_input(), paradedb.with_index()
DO $$
DECLARE
    query pdb.query := pdb.term('boots');
    ids integer[];
BEGIN
    ids := ARRAY(SELECT id FROM v1_hints WHERE body @@@ query ORDER BY id);
    ASSERT ids = ARRAY[2], 'a pdb.query variable must match without V1 syntax';
END;
$$;

-- paradedb.score(), paradedb.snippet(), paradedb.snippets(), paradedb.snippet_positions()
SELECT id, pdb.score(id), pdb.snippet(body), pdb.snippets(body), pdb.snippet_positions(body)
FROM v1_hints WHERE body ||| 'shoes' ORDER BY id;

-- paradedb.tokenizer(), paradedb.tokenize()
SELECT 'Running Shoes'::pdb.simple::text[];
SELECT 'Running Shoes'::pdb.simple('stemmer=english')::text[];
SELECT id FROM v1_hints WHERE body ||| 'RUNNING'::pdb.simple ORDER BY id;
SELECT id FROM v1_hints
WHERE body @@@ pdb.match('running shoes', tokenizer => '{"type": "default", "stopwords": ["running"]}'::jsonb)
ORDER BY id;

-- paradedb.field(), text_fields, json_fields, boolean_fields
CREATE TABLE v1_hints_fields (title text, meta jsonb, in_stock boolean);
INSERT INTO v1_hints_fields VALUES ('Running Shoes', '{"color": "red"}', true);
CREATE INDEX v1_hints_fields_idx ON v1_hints_fields
USING paradedb (
    (title::pdb.simple('alias=title_simple', 'columnar=true')),
    (title::pdb.literal),
    (meta::pdb.unicode_words),
    in_stock
);
SELECT title FROM v1_hints_fields WHERE title::pdb.alias('title_simple') ||| 'shoes';
SELECT title FROM v1_hints_fields WHERE title === 'Running Shoes';
SELECT title FROM v1_hints_fields WHERE meta->>'color' ||| 'red' AND in_stock;

-- The functions that keep a paradedb name, such as paradedb.index_info(): each one has a pdb
-- function with the same name and definition. A procedure has no result type, which is NULL here.
SELECT v.proname,
       (pg_get_function_arguments(p.oid), pg_get_function_result(p.oid),
        p.provolatile, p.proisstrict, p.proparallel)
     IS NOT DISTINCT FROM (pg_get_function_arguments(v.oid), pg_get_function_result(v.oid),
        v.provolatile, v.proisstrict, v.proparallel) AS same_definition
FROM pg_proc v
JOIN pg_proc p ON p.proname = v.proname AND p.prosrc = v.prosrc
WHERE v.pronamespace = 'paradedb'::regnamespace AND p.pronamespace = 'pdb'::regnamespace
ORDER BY 1;

-- Operator classes and types in pdb
SELECT opcname, opcnamespace::regnamespace FROM pg_opclass WHERE opcname LIKE 'anyelement_%' ORDER BY 1;
SELECT 'Contains'::pdb.rangerelation, 'Orders'::pdb.testtable;
-- paradedb.rangerelation is a domain for older dumps. A domain over an enum can't use the enum
-- operators, so a comparison needs pdb.rangerelation.
SELECT typtype, typbasetype::regtype FROM pg_type WHERE oid = 'paradedb.rangerelation'::regtype;
SELECT id FROM v1_hints
WHERE span @@@ pdb.range_term('[6,8)'::int4range, 'Intersects'::paradedb.rangerelation)
ORDER BY id;
SELECT 'Within'::paradedb.rangerelation::pdb.rangerelation = 'Within'::pdb.rangerelation AS same;

-- paradedb.is_merging(), paradedb.validate_checksum(), paradedb.force_merge()
SELECT EXISTS (SELECT 1 FROM pdb.merge_info('v1_hints_idx')) IS NOT NULL AS ran;
SELECT bool_and(passed) AS passed FROM pdb.verify_index('v1_hints_idx');
VACUUM v1_hints;

DROP TABLE v1_hints_fields;
DROP TABLE v1_hints;
RESET paradedb.planner_warnings;
