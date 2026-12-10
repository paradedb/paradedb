-- Runs on the prior release, where tokenizer casts accepted `stopwords` but ignored it.
-- These indexes store the tokenizer name without the list and hold every word.
CREATE TABLE stopword_one (id INTEGER PRIMARY KEY, body TEXT);
INSERT INTO stopword_one VALUES (1, 'the cat'), (2, 'a cat');
CREATE INDEX stopword_one_idx ON stopword_one
USING paradedb (id, (body::pdb.simple('stopwords=the')))
WITH (key_field = 'id');

-- Two fields store the same name. Each column order covers one registration order.
CREATE TABLE stopword_two (id INTEGER PRIMARY KEY, a TEXT, b TEXT);
INSERT INTO stopword_two VALUES (1, 'the cat', 'the dog'), (2, 'a cat', 'a dog');
CREATE INDEX stopword_two_idx ON stopword_two
USING paradedb (id, (a::pdb.simple('stopwords=the')), (b::pdb.simple))
WITH (key_field = 'id');

CREATE TABLE stopword_two_swapped (id INTEGER PRIMARY KEY, a TEXT, b TEXT);
INSERT INTO stopword_two_swapped VALUES (1, 'the cat', 'the dog'), (2, 'a cat', 'a dog');
CREATE INDEX stopword_two_swapped_idx ON stopword_two_swapped
USING paradedb (id, (a::pdb.simple), (b::pdb.simple('stopwords=the')))
WITH (key_field = 'id');
