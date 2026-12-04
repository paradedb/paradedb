--
-- `pdb.json_dynamic`: a JSON field whose leaves are typed by rules matching their name
-- (`match`) or their path (`match_path`), so wildcard key names are indexed as one specific
-- type (or with one specific tokenizer).
--
\i common/common_setup.sql

SET TimeZone = 'UTC';

DROP TABLE IF EXISTS jd CASCADE;
CREATE TABLE jd (id int, attrs jsonb);
INSERT INTO jd VALUES
    (1, '{"count_int": 5, "start_date": "2024-05-01T10:00:00Z", "code_str": "AB-12 x",
          "body_txt": "Red running shoes", "other": "free text", "nested": {"deep_int": 7}}'),
    (2, '{"count_int": "30", "start_date": "2025-01-01 00:00:00+00", "code_str": "ab-12",
          "body_txt": "blue sky", "other": 42, "tags": [{"n_int": 1}, {"n_int": "2"}]}'),
    (3, '{"count_int": "abc", "start_date": "not a date", "code_str": 2024,
          "body_txt": "running late", "other": "2024-05-01T10:00:00Z"}'),
    (4, '{"count_int": 12.0, "start_date": "2024-07-04", "code_str": "007"}');

CREATE INDEX jd_idx ON jd USING bm25 (id, (attrs::pdb.json_dynamic(
    'match(*_int)=i64', 'match(*_date)=date', 'match(*_str)=literal',
    'match(*_txt)=simple(stemmer=english)')));

--
-- *_int: i64, whatever the JSON type; values that aren't integers are not indexed.
--
SELECT id FROM jd WHERE id @@@ paradedb.term('attrs.count_int', 5) ORDER BY id;
SELECT id FROM jd WHERE id @@@ paradedb.term('attrs.count_int', '30') ORDER BY id;
SELECT id FROM jd WHERE id @@@ paradedb.range('attrs.count_int', '[10,40]'::int4range) ORDER BY id;
SELECT id FROM jd WHERE id @@@ paradedb.term('attrs.count_int', 'abc') ORDER BY id;
SELECT id FROM jd WHERE id @@@ paradedb.term('attrs.nested.deep_int', 7) ORDER BY id;
SELECT id FROM jd WHERE id @@@ paradedb.term('attrs.tags.n_int', 2) ORDER BY id;
SELECT id FROM jd WHERE id @@@ pdb.parse('attrs.count_int:[10 TO 40]') ORDER BY id;
-- an unqualified name searches the JSON field as a default field
SELECT id FROM jd WHERE id @@@ pdb.parse('count_int:30') ORDER BY id;

--
-- *_date: timestamps in any format Postgres accepts; other values are not indexed.
--
SELECT id FROM jd WHERE id @@@ paradedb.range('attrs.start_date', '[2024-01-01,2025-01-01)'::tstzrange) ORDER BY id;
SELECT id FROM jd WHERE id @@@ paradedb.range('attrs.start_date', '[2024-12-31,2025-02-01)'::tstzrange) ORDER BY id;
SELECT id FROM jd WHERE id @@@ paradedb.term('attrs.start_date', '2024-05-01T10:00:00Z'::timestamptz) ORDER BY id;
SELECT id FROM jd WHERE id @@@ pdb.parse('attrs.start_date:[2024-01-01T00:00:00Z TO 2024-12-31T00:00:00Z]') ORDER BY id;
SELECT id FROM jd WHERE id @@@ pdb.parse('attrs.start_date:"2024-05-01T10:00:00Z"') ORDER BY id;

--
-- *_str: literal, so exact and case-sensitive; numbers are indexed as their text.
--
SELECT id FROM jd WHERE id @@@ paradedb.term('attrs.code_str', 'AB-12 x') ORDER BY id;
SELECT id FROM jd WHERE id @@@ paradedb.term('attrs.code_str', 'ab') ORDER BY id;
SELECT id FROM jd WHERE id @@@ paradedb.term('attrs.code_str', '2024') ORDER BY id;
SELECT id FROM jd WHERE id @@@ paradedb.term('attrs.code_str', '007') ORDER BY id;
SELECT id FROM jd WHERE id @@@ pdb.parse('attrs.code_str:"AB-12 x"') ORDER BY id;

--
-- *_txt: its own tokenizer (simple + English stemming).
--
SELECT id FROM jd WHERE id @@@ paradedb.match('attrs.body_txt', 'run') ORDER BY id;
SELECT id FROM jd WHERE id @@@ pdb.parse('attrs.body_txt:running') ORDER BY id;
SELECT id FROM jd WHERE id @@@ pdb.parse('attrs.body_txt:"running shoes"') ORDER BY id;

--
-- Leaves matching no rule are typed from their value, as for any JSON field.
--
SELECT id FROM jd WHERE id @@@ pdb.parse('attrs.other:free') ORDER BY id;
SELECT id FROM jd WHERE id @@@ paradedb.term('attrs.other', 42) ORDER BY id;

--
-- Fast fields: aggregates and exists see the typed values only.
--
SELECT pdb.agg('{"avg": {"field": "attrs.count_int"}}') AS avg_count,
       pdb.agg('{"value_count": {"field": "attrs.count_int"}}') AS n_count
FROM jd WHERE id @@@ pdb.all();
SELECT id FROM jd WHERE id @@@ paradedb.exists('attrs.count_int') ORDER BY id;

--
-- Rows written after the index is built go through the same rules.
--
INSERT INTO jd VALUES (5, '{"count_int": "99", "start_date": "2026-01-01T00:00:00Z", "code_str": "NEW"}');
SELECT id FROM jd WHERE id @@@ paradedb.term('attrs.count_int', 99) ORDER BY id;
SELECT id FROM jd WHERE id @@@ paradedb.range('attrs.start_date', '[2026-01-01,)'::tstzrange) ORDER BY id;
SELECT id FROM jd WHERE id @@@ paradedb.term('attrs.code_str', 'NEW') ORDER BY id;

--
-- `match` checks the leaf name at any depth, `match_path` the whole dotted path from the root;
-- both take a simple `*` pattern or an anchored `/regex/`. The first matching rule wins.
--
DROP TABLE IF EXISTS jd2 CASCADE;
CREATE TABLE jd2 (id int, attrs jsonb);
INSERT INTO jd2 VALUES
    (1, '{"id": 1, "user": {"id": "10", "name": "Ann", "api_key": "K-1"},
          "metrics": {"cpu": "0.5", "mem_id": "3"}, "deep": {"x": {"id": "20"}}}'),
    (2, '{"id": "2", "user": {"id": 11, "name": "Bob", "api_key": "k-2"}, "metrics": {"cpu": 1.5}}');
CREATE INDEX jd2_idx ON jd2 USING bm25 (id, (attrs::pdb.json_dynamic(
    'match_path(user.id)=u64', 'match_path(/metrics\..*/)=f64',
    'match(/.*_(id|key)/)=literal', 'match(id)=i64')));
-- match_path(user.id): only that path
SELECT id FROM jd2 WHERE id @@@ paradedb.term('attrs.user.id', '10') ORDER BY id;
SELECT id FROM jd2 WHERE id @@@ paradedb.range('attrs.user.id', '[10,11]'::int4range) ORDER BY id;
-- match(id): an `id` leaf at any depth that no earlier rule took
SELECT id FROM jd2 WHERE id @@@ paradedb.term('attrs.id', 2) ORDER BY id;
SELECT id FROM jd2 WHERE id @@@ paradedb.term('attrs.deep.x.id', 20) ORDER BY id;
-- match(/.*_(id|key)/): leaf regex, literal tokenizer
SELECT id FROM jd2 WHERE id @@@ paradedb.term('attrs.user.api_key', 'K-1') ORDER BY id;
SELECT id FROM jd2 WHERE id @@@ paradedb.term('attrs.user.api_key', 'k') ORDER BY id;
-- match_path(/metrics\..*/): path regex; it also takes metrics.mem_id, as it comes first
SELECT id FROM jd2 WHERE id @@@ paradedb.range('attrs.metrics.cpu', '[0,1]'::numrange) ORDER BY id;
SELECT id FROM jd2 WHERE id @@@ paradedb.range('attrs.metrics.mem_id', '[3,3]'::numrange) ORDER BY id;
SELECT id FROM jd2 WHERE id @@@ paradedb.term('attrs.metrics.mem_id', '3') ORDER BY id;
-- no rule: inferred
SELECT id FROM jd2 WHERE id @@@ pdb.parse('attrs.user.name:ann') ORDER BY id;
DROP TABLE jd2;

-- match_path is anchored at the root, so `match_path(id)` doesn't reach `user.id`.
CREATE TABLE jd3 (id int, attrs jsonb);
INSERT INTO jd3 VALUES (1, '{"id": "5", "user": {"id": "6"}}');
CREATE INDEX jd3_idx ON jd3 USING bm25 (id, (attrs::pdb.json_dynamic('match_path(id)=i64')));
SELECT id FROM jd3 WHERE id @@@ paradedb.range('attrs.id', '[5,5]'::int4range) ORDER BY id;
SELECT id FROM jd3 WHERE id @@@ paradedb.range('attrs.user.id', '[6,6]'::int4range) ORDER BY id;
SELECT id FROM jd3 WHERE id @@@ paradedb.term('attrs.user.id', '6') ORDER BY id;
DROP TABLE jd3;

--
-- Option validation.
--
CREATE INDEX jd_bad ON jd USING bm25 (id, (attrs::pdb.json_dynamic('match(*_x)=decimal')));
CREATE INDEX jd_bad ON jd USING bm25 (id, (attrs::pdb.json_dynamic('match(*_x)=auto')));
CREATE INDEX jd_bad ON jd USING bm25 (id, (attrs::pdb.json_dynamic('columnar=maybe')));
CREATE INDEX jd_bad ON jd USING bm25 (id, (attrs::pdb.json_dynamic('i64')));
CREATE INDEX jd_bad ON jd USING bm25 (id, (attrs::pdb.json_dynamic('*_x=i64')));
CREATE INDEX jd_bad ON jd USING bm25 (id, (attrs::pdb.json_dynamic('fallback=literal')));
CREATE INDEX jd_bad ON jd USING bm25 (id, (attrs::pdb.json_dynamic('match()=i64')));
CREATE INDEX jd_bad ON jd USING bm25 (id, (attrs::pdb.json_dynamic('match(*_x=i64')));
CREATE INDEX jd_bad ON jd USING bm25 (id, (attrs::pdb.json_dynamic('match_path(/a(/)=i64')));
CREATE TABLE jd_text (id int, t text);
CREATE INDEX jd_bad ON jd_text USING bm25 (id, (t::pdb.json_dynamic('match(*_x)=i64')));
DROP TABLE jd_text;

RESET TimeZone;
DROP TABLE jd CASCADE;

\i common/common_cleanup.sql
