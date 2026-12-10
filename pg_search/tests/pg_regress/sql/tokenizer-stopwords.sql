-- A custom stopword list on a tokenizer cast removes the same tokens as paradedb.tokenizer(stopwords => ...).
\i common/common_setup.sql

SELECT 'something, stopword, else'::pdb.simple('stopwords=stopword')::text[];
SET paradedb.planner_warnings = 'off';
SELECT array_agg(token ORDER BY position) FROM paradedb.tokenize(
    paradedb.tokenizer('default', stopwords => ARRAY['stopword']),
    'something, stopword, else'
);
RESET paradedb.planner_warnings;

-- Several words, with spaces after the commas.
SELECT 'The quick brown fox and the lazy dog'::pdb.simple('stopwords=the, and,fox')::text[];

-- The words are matched after lowercasing.
SELECT 'The Quick Fox'::pdb.simple('stopwords=the,Quick')::text[];
SELECT 'The Quick Fox'::pdb.simple('lowercase=false', 'stopwords=the,Quick')::text[];

-- With a stopword language, a stemmer, and other tokenizers.
SELECT 'stopword and else'::pdb.simple('stopwords_language=english', 'stopwords=stopword')::text[];
SELECT 'running shoes and boots'::pdb.simple('stemmer=english', 'stopwords=shoes')::text[];
SELECT 'running-shoes for trail'::pdb.whitespace('stopwords=for')::text[];
SELECT 'running shoes for trail'::pdb.unicode_words('stopwords=for,trail')::text[];

-- An empty list removes nothing.
SELECT 'the fox'::pdb.simple('stopwords=')::text[];

-- A word that looks like a number, a boolean or a regex is still a word.
SELECT 'a 0 b'::pdb.simple('stopwords=0')::text[];
SELECT 'a true b'::pdb.simple('stopwords=true')::text[];
SELECT 'a nan b'::pdb.simple('stopwords=nan')::text[];
SELECT 'a /x/ b'::pdb.whitespace('stopwords=/x/')::text[];

-- A second stopwords option raises a warning, and the first list is used. Older versions stored
-- such options, so a dump restore must not fail on them.
SELECT 'the a b'::pdb.simple('stopwords=the', 'stopwords=a')::text[];

-- Options too long to store. The hint names the stopword list only when there is one.
CREATE FUNCTION pg_temp.too_long(tokenizer text, option text) RETURNS text
LANGUAGE plpgsql AS $$
DECLARE
    message text;
    hint text;
BEGIN
    EXECUTE format('SELECT %L::%s(%L)::text[]', 'keep', tokenizer, option);
    RETURN 'no error';
EXCEPTION WHEN program_limit_exceeded THEN
    GET STACKED DIAGNOSTICS message = MESSAGE_TEXT, hint = PG_EXCEPTION_HINT;
    RETURN message || ', hint: ' || coalesce(nullif(hint, ''), 'none');
END $$;
SELECT pg_temp.too_long(
    'pdb.simple',
    'stopwords=' || (SELECT string_agg(md5(g::text), ',') FROM generate_series(1, 200) g)
);
SELECT pg_temp.too_long(
    'pdb.regex_pattern',
    (SELECT string_agg(md5(g::text), '|') FROM generate_series(1, 200) g)
);

-- An index with a stopword list: the words are not indexed, and a query for them finds nothing.
CREATE TABLE stopwords_items (id serial PRIMARY KEY, description text);
INSERT INTO stopwords_items (description) VALUES
    ('the quick brown fox'),
    ('a lazy dog'),
    ('quick shoes for the trail');
CREATE INDEX stopwords_items_idx ON stopwords_items
USING paradedb (id, (description::pdb.simple('stopwords=the,a,for')));

EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT id FROM stopwords_items WHERE description ||| 'the' ORDER BY id;
SELECT id FROM stopwords_items WHERE description ||| 'the' ORDER BY id;
SELECT id FROM stopwords_items WHERE description ||| 'the quick' ORDER BY id;
SELECT id FROM stopwords_items WHERE description &&& 'the quick' ORDER BY id;
-- A removed word leaves a gap in the positions, so a phrase across it needs slop.
SELECT id FROM stopwords_items WHERE description ### 'shoes trail' ORDER BY id;
SELECT id FROM stopwords_items WHERE description ### 'shoes trail'::pdb.slop(2) ORDER BY id;

DROP TABLE stopwords_items;

-- In the search_tokenizer option, commas separate the parameters, so only the first word is a stopword.
CREATE TABLE stopwords_search (id serial PRIMARY KEY, description text);
INSERT INTO stopwords_search (description) VALUES ('the cat'), ('a cat'), ('the dog');
CREATE INDEX stopwords_search_idx ON stopwords_search
USING paradedb (id, (description::pdb.simple))
WITH (search_tokenizer = 'simple(stopwords=the,a)');
SELECT id FROM stopwords_search WHERE description ||| 'the' ORDER BY id;
SELECT id FROM stopwords_search WHERE description ||| 'a' ORDER BY id;
DROP TABLE stopwords_search;
