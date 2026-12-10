DROP TABLE IF EXISTS stopwords_lang;
CREATE TABLE stopwords_lang(
    id serial8 not null primary key,
    t text
);

CREATE INDEX idxstopwords_lang ON stopwords_lang USING paradedb (id, (t::pdb.simple('stopwords_language=english')));

INSERT INTO stopwords_lang (t) VALUES ('how many of these are in the stopwords list?');

SELECT * FROM stopwords_lang WHERE t @@@ pdb.parse_with_field('are in the');  -- runtime tantivy error
SELECT * FROM stopwords_lang WHERE t @@@ pdb.parse_with_field('are in the stopwords list?'); -- finds the row
SELECT * FROM stopwords_lang WHERE t &&& 'are in the';
SELECT * FROM stopwords_lang WHERE t ||| 'are in the';
SELECT * FROM stopwords_lang WHERE t ### 'are in the';
SELECT * FROM stopwords_lang WHERE t === 'are';

SELECT * FROM stopwords_lang WHERE t @@@ pdb.parse_with_field('stopwords list?');
SELECT * FROM stopwords_lang WHERE t &&& 'stopwords list?';
SELECT * FROM stopwords_lang WHERE t ||| 'stopwords list?';
SELECT * FROM stopwords_lang WHERE t ### 'stopwords list?';
SELECT * FROM stopwords_lang WHERE t === 'stopwords';

-- Adding an English stopword to a document preserves its BM25 score.
INSERT INTO stopwords_lang (t) VALUES ('red fox'), ('the red fox');
WITH hits AS MATERIALIZED (
    SELECT pdb.score(id) AS score FROM stopwords_lang WHERE t &&& 'red fox'
)
SELECT count(*) AS matches, min(score) = max(score) AND min(score) > 0 AS same_positive_score
FROM hits;
