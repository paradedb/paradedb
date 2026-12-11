-- Runs on the prior release, where tokenizer casts accepted `stopwords` but ignored it.
-- The index stores the rule tokenizer name without the list.
CREATE TABLE stopword_synonyms (rule pdb.synonym_rule NOT NULL);
INSERT INTO stopword_synonyms VALUES ('sofa, couch');
CREATE INDEX stopword_synonyms_idx ON stopword_synonyms
USING paradedb ((rule::pdb.simple('stopwords=the')));
