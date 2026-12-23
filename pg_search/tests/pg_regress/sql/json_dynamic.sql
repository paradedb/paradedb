--
-- `pdb.json_dynamic`: a JSON field whose leaves are typed by rules matching their name
-- (`match_key`) or their path (`match_path`), so wildcard key names are indexed as one specific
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
    (4, '{"count_int": 12.0, "large_int": 9210000000000000000, "start_date": "2024-07-04", "code_str": "007"}');

CREATE INDEX jd_idx ON jd USING paradedb (id, (attrs::pdb.json_dynamic(
    'match_key(*_int)=i64', 'match_key(*_date)=date', 'match_key(*_str)=literal',
    'match_key(*_txt)=simple(stemmer=english)')));

--
-- *_int: i64, whatever the JSON type; values that aren't integers are not indexed.
--
SELECT id FROM jd WHERE (attrs -> 'count_int') === '5' ORDER BY id;
SELECT id FROM jd WHERE (attrs -> 'count_int') === '30' ORDER BY id;
SELECT id FROM jd WHERE (attrs -> 'count_int') @@@ pdb.range('[10,40]'::int4range) ORDER BY id;
SELECT id FROM jd WHERE (attrs -> 'count_int') === 'abc' ORDER BY id;
SELECT id FROM jd WHERE (attrs -> 'large_int') @@@ pdb.term(9.21e18::float8) ORDER BY id;
SELECT id FROM jd WHERE (attrs -> 'count_int') @@@ pdb.term_set(ARRAY['abc', '30']) ORDER BY id;
SELECT id FROM jd WHERE (attrs -> 'count_int') @@@ pdb.term_set(ARRAY['abc']) ORDER BY id;
SELECT id FROM jd WHERE (attrs -> 'count_int') @@@ pdb.range('[10,12.5]'::numrange) ORDER BY id;
SELECT id FROM jd WHERE (attrs -> 'count_int') @@@ pdb.range('(5,12)'::numrange) ORDER BY id;
SELECT id FROM jd WHERE (attrs -> 'count_int') @@@ pdb.range('[5.5,30)'::numrange) ORDER BY id;
SELECT id FROM jd WHERE (attrs -> 'count_int') @@@ pdb.range('(,)'::numrange) ORDER BY id;
SELECT id FROM jd WHERE (attrs -> 'nested' -> 'deep_int') === '7' ORDER BY id;
SELECT id FROM jd WHERE (attrs -> 'tags' -> 'n_int') === '2' ORDER BY id;
SELECT id FROM jd WHERE id @@@ pdb.parse('attrs.count_int:[10 TO 40]') ORDER BY id;
-- an unqualified name searches the JSON field as a default field
SELECT id FROM jd WHERE id @@@ pdb.parse('count_int:30') ORDER BY id;

--
-- *_date: timestamps in any format Postgres accepts; other values are not indexed.
--
SELECT id FROM jd WHERE (attrs -> 'start_date') @@@ pdb.range('[2024-01-01,2025-01-01)'::tstzrange) ORDER BY id;
SELECT id FROM jd WHERE (attrs -> 'start_date') @@@ pdb.range('[2024-12-31,2025-02-01)'::tstzrange) ORDER BY id;
SELECT id FROM jd WHERE (attrs -> 'start_date') === '2024-05-01T10:00:00Z' ORDER BY id;
SELECT id FROM jd WHERE id @@@ pdb.parse('attrs.start_date:[2024-01-01T00:00:00Z TO 2024-12-31T00:00:00Z]') ORDER BY id;
SELECT id FROM jd WHERE id @@@ pdb.parse('attrs.start_date:"2024-05-01T10:00:00Z"') ORDER BY id;

--
-- *_str: literal, so exact and case-sensitive; numbers are indexed as their text.
--
SELECT id FROM jd WHERE (attrs -> 'code_str') === 'AB-12 x' ORDER BY id;
SELECT id FROM jd WHERE (attrs -> 'code_str') === 'ab' ORDER BY id;
SELECT id FROM jd WHERE (attrs -> 'code_str') === '2024' ORDER BY id;
SELECT id FROM jd WHERE (attrs -> 'code_str') === '007' ORDER BY id;
SELECT id FROM jd WHERE id @@@ pdb.parse('attrs.code_str:"AB-12 x"') ORDER BY id;

--
-- *_txt: its own tokenizer (simple + English stemming).
--
SELECT id FROM jd WHERE (attrs -> 'body_txt') ||| 'run' ORDER BY id;
SELECT id FROM jd WHERE id @@@ pdb.parse('attrs.body_txt:running') ORDER BY id;
SELECT id FROM jd WHERE (attrs -> 'body_txt') ### 'running shoes' ORDER BY id;
SELECT id FROM jd WHERE id @@@ pdb.parse('attrs.body_txt:"running shoes"') ORDER BY id;

--
-- Leaves matching no rule are typed from their value, as for any JSON field.
--
SELECT id FROM jd WHERE id @@@ pdb.parse('attrs.other:free') ORDER BY id;
SELECT id FROM jd WHERE (attrs -> 'other') @@@ pdb.term(42) ORDER BY id;

--
-- Fast fields: aggregates and exists see the typed values only.
--
SELECT pdb.agg('{"avg": {"field": "attrs.count_int"}}') AS avg_count,
       pdb.agg('{"value_count": {"field": "attrs.count_int"}}') AS n_count
FROM jd WHERE id @@@ pdb.all();
SELECT id FROM jd WHERE (attrs -> 'count_int') @@@ pdb.exists() ORDER BY id;

--
-- Rows written after the index is built go through the same rules.
--
INSERT INTO jd VALUES (5, '{"count_int": "99", "start_date": "2026-01-01T00:00:00Z", "code_str": "NEW"}');
SELECT id FROM jd WHERE (attrs -> 'count_int') === '99' ORDER BY id;
SELECT id FROM jd WHERE (attrs -> 'start_date') @@@ pdb.range('[2026-01-01,)'::tstzrange) ORDER BY id;
SELECT id FROM jd WHERE (attrs -> 'code_str') === 'NEW' ORDER BY id;

--
-- `match_key` checks the leaf name at any depth, `match_path` the whole dotted path from the root;
-- both take a simple `*` pattern or an anchored `/regex/`. The first matching rule wins.
--
DROP TABLE IF EXISTS jd2 CASCADE;
CREATE TABLE jd2 (id int, attrs jsonb);
INSERT INTO jd2 VALUES
    (1, '{"id": 1, "user": {"id": "10", "name": "Ann", "api_key": "K-1"},
          "metrics": {"cpu": "0.5", "mem_id": "3"}, "deep": {"x": {"id": "20"}}}'),
    (2, '{"id": "2", "user": {"id": 11, "name": "Bob", "api_key": "k-2"}, "metrics": {"cpu": 1.5}}');
CREATE INDEX jd2_idx ON jd2 USING paradedb (id, (attrs::pdb.json_dynamic(
    'match_path(user.id)=u64', 'match_path(/metrics\..*/)=f64',
    'match_key(/.*_(id|key)/)=literal', 'match_key(id)=i64')));
-- match_path(user.id): only that path
SELECT id FROM jd2 WHERE (attrs -> 'user' -> 'id') === '10' ORDER BY id;
SELECT id FROM jd2 WHERE (attrs -> 'user' -> 'id') @@@ pdb.range('[10,11]'::int4range) ORDER BY id;
SELECT id FROM jd2 WHERE (attrs -> 'user' -> 'id') @@@ pdb.range('[-1,11]'::int4range) ORDER BY id;
SELECT id FROM jd2 WHERE (attrs -> 'user' -> 'id') @@@ pdb.range('(10.5,18446744073709551616)'::numrange) ORDER BY id;
SELECT id FROM jd2 WHERE (attrs -> 'user' -> 'id') @@@ pdb.range('(,-1]'::numrange) ORDER BY id;
-- match_key(id): an `id` leaf at any depth that no earlier rule took
SELECT id FROM jd2 WHERE (attrs -> 'id') === '2' ORDER BY id;
SELECT id FROM jd2 WHERE (attrs -> 'deep' -> 'x' -> 'id') === '20' ORDER BY id;
-- match_key(/.*_(id|key)/): leaf regex, literal tokenizer
SELECT id FROM jd2 WHERE (attrs -> 'user' -> 'api_key') === 'K-1' ORDER BY id;
SELECT id FROM jd2 WHERE (attrs -> 'user' -> 'api_key') === 'k' ORDER BY id;
-- match_path(/metrics\..*/): path regex; it also takes metrics.mem_id, as it comes first
SELECT id FROM jd2 WHERE (attrs -> 'metrics' -> 'cpu') @@@ pdb.range('[0,1]'::numrange) ORDER BY id;
SELECT id FROM jd2 WHERE (attrs -> 'metrics' -> 'mem_id') @@@ pdb.range('[3,3]'::numrange) ORDER BY id;
SELECT id FROM jd2 WHERE (attrs -> 'metrics' -> 'mem_id') === '3' ORDER BY id;
-- no rule: inferred
SELECT id FROM jd2 WHERE id @@@ pdb.parse('attrs.user.name:ann') ORDER BY id;
DROP TABLE jd2;

-- match_path is anchored at the root, so `match_path(id)` doesn't reach `user.id`.
CREATE TABLE jd3 (id int, attrs jsonb);
INSERT INTO jd3 VALUES (1, '{"id": "5", "user": {"id": "6"}}');
CREATE INDEX jd3_idx ON jd3 USING paradedb (id, (attrs::pdb.json_dynamic('match_path(id)=i64')));
SELECT id FROM jd3 WHERE (attrs -> 'id') @@@ pdb.range('[5,5]'::int4range) ORDER BY id;
SELECT id FROM jd3 WHERE (attrs -> 'user' -> 'id') @@@ pdb.range('[6,6]'::int4range) ORDER BY id;
SELECT id FROM jd3 WHERE (attrs -> 'user' -> 'id') === '6' ORDER BY id;
DROP TABLE jd3;

CREATE TABLE jd_options (id int, attrs jsonb);
INSERT INTO jd_options VALUES
    (1, '{"body": "search search search", "plain": "search search search"}'),
    (2, '{"body": "search engine", "plain": "search engine"}'),
    (3, '{"body": "database query", "plain": "database query"}');
CREATE INDEX jd_options_idx ON jd_options USING paradedb (id, (attrs::pdb.json_dynamic(
    'match_key(body)=simple(k1=0,bitmap_postings=false)')));
SELECT name, fast FROM pdb.schema('jd_options_idx') WHERE name = 'attrs';
SELECT id, round(pdb.score(id)::numeric, 4) AS score FROM jd_options
WHERE (attrs -> 'body') ||| 'search' ORDER BY pdb.score(id) DESC, id;
SELECT id, round(pdb.score(id)::numeric, 4) AS score FROM jd_options
WHERE (attrs -> 'plain') ||| 'search' ORDER BY pdb.score(id) DESC, id;
DROP TABLE jd_options;

-- The final string rule applies after type inference and leaves path rules first.
CREATE TABLE jd_inferred (id int, attrs jsonb);
INSERT INTO jd_inferred VALUES
    (1, '{"code": "AB-12 x", "body": "running shoes", "other": 42, "label": "Apple", "created": "2024-05-01T10:00:00Z"}'),
    (2, '{"code": "running shoes", "body": "blue sky", "other": "42", "created": "plain text"}');
CREATE INDEX jd_inferred_idx ON jd_inferred USING paradedb (id, (attrs::pdb.json_dynamic(
    'match_key(code)=literal', 'fallback_tokenizer=simple(stemmer=english)')));
SELECT id FROM jd_inferred WHERE (attrs -> 'body') ||| 'run' ORDER BY id;
SELECT id FROM jd_inferred WHERE (attrs -> 'code') === 'AB-12 x' ORDER BY id;
SELECT id FROM jd_inferred WHERE (attrs -> 'code') ||| 'run' ORDER BY id;
SELECT id FROM jd_inferred WHERE (attrs -> 'other') @@@ pdb.term(42) ORDER BY id;
SELECT id FROM jd_inferred WHERE (attrs -> 'created') === '2024-05-01T10:00:00Z' ORDER BY id;
SELECT id FROM jd_inferred WHERE (attrs -> 'code') @@@ pdb.exists() ORDER BY id;
SELECT id FROM jd_inferred WHERE (attrs -> 'body') @@@ pdb.exists() ORDER BY id;
SELECT id FROM jd_inferred WHERE attrs @@@ pdb.exists() ORDER BY id;

-- An inferred string normalizer applies to text range bounds. Numeric operations and general
-- existence cannot use a column containing only the string values of a mixed path.
DROP INDEX jd_inferred_idx;
CREATE INDEX jd_inferred_idx ON jd_inferred USING paradedb (id, (attrs::pdb.json_dynamic(
    'fallback_tokenizer=literal_normalized(normalizer=lowercase)')));
SELECT id FROM jd_inferred WHERE id @@@ pdb.parse('attrs.label:[Apple TO Apple]') ORDER BY id;
SELECT id FROM jd_inferred WHERE (attrs -> 'other') @@@ pdb.range('[40,50]'::int4range) ORDER BY id;
SELECT pdb.agg('{"avg":{"field":"attrs.other"}}') FROM jd_inferred WHERE id @@@ pdb.all();
SELECT id FROM jd_inferred WHERE (attrs -> 'other') @@@ pdb.exists() ORDER BY id;
SET paradedb.planner_warnings = off;
SELECT count(attrs ->> 'other') FROM jd_inferred WHERE id @@@ pdb.all();
DROP TABLE jd_inferred;

-- SQL predicates and aggregates use the original JSON, including values skipped by a rule.
CREATE TABLE jd_sql (id int, attrs jsonb);
INSERT INTO jd_sql VALUES
    (1, '{"body":"running shoes", "n":"01", "v":"abc"}'),
    (2, '{"body":"running", "n":1, "v":42}'),
    (3, '{"n":"oops", "v":true}'),
    (4, '{"n":null, "v":"42"}'),
    (5, '{"n":2, "v":42.5}');
CREATE INDEX jd_sql_idx ON jd_sql USING paradedb (id, (attrs::pdb.json_dynamic(
    'match_key(body)=simple(stemmer=english)', 'match_key(n)=i64', 'fallback_tokenizer=literal')));
SELECT id FROM jd_sql WHERE id @@@ pdb.all() AND attrs ->> 'body' = 'run' ORDER BY id;
SELECT id FROM jd_sql WHERE id @@@ pdb.all() AND attrs ->> 'body' IN ('running', 'shoes') ORDER BY id;
SELECT id FROM jd_sql WHERE id @@@ pdb.all() AND attrs ->> 'n' = '1' ORDER BY id;
SELECT id FROM jd_sql WHERE id @@@ pdb.all() AND attrs ->> 'n' <> '1' ORDER BY id;
SELECT id FROM jd_sql WHERE id @@@ pdb.all() AND (attrs ->> 'n') COLLATE "C" < '1' ORDER BY id;
SELECT id FROM jd_sql WHERE id @@@ pdb.all() AND attrs ->> 'n' IS NULL ORDER BY id;
SELECT count(attrs ->> 'v') FROM jd_sql WHERE id @@@ pdb.all();
SELECT count(attrs ->> 'n') FROM jd_sql WHERE id @@@ pdb.all();
SELECT attrs ->> 'n' AS n, count(*) FROM jd_sql WHERE id @@@ pdb.all() GROUP BY 1 ORDER BY 1;
SELECT id, pdb.score(id) > 0 AS scored FROM jd_sql
WHERE (attrs -> 'body') ||| 'run' AND attrs ->> 'n' IS NOT NULL ORDER BY id;
RESET paradedb.planner_warnings;
SELECT id FROM jd_sql WHERE (attrs -> 'n') === '1' ORDER BY id;
DROP TABLE jd_sql;

--
-- `alias=<name>` names the field, so the column can also be indexed without the rules. Like other
-- aliased JSON fields, queries name the alias in the path.
--
CREATE TABLE jd_alias AS SELECT * FROM jd;
CREATE INDEX jd_alias_idx ON jd_alias USING paradedb (id, attrs,
    (attrs::pdb.json_dynamic('match_key(*_int)=i64', 'alias=attrs_typed')));
SELECT name, field_type FROM pdb.schema('jd_alias_idx') WHERE name LIKE 'attrs%' ORDER BY name;
-- only the aliased field types "30" as an integer
SELECT id FROM jd_alias WHERE id @@@ pdb.parse('attrs_typed.count_int:[10 TO 40]') ORDER BY id;
SELECT id FROM jd_alias WHERE ((attrs -> 'count_int')::pdb.alias('attrs_typed.count_int')) @@@ pdb.range('[10,40]'::int4range) ORDER BY id;
SELECT id FROM jd_alias WHERE (attrs -> 'count_int') @@@ pdb.range('[10,40]'::int4range) ORDER BY id;
DROP TABLE jd_alias;

--
-- Option validation.
--
CREATE INDEX jd_bad ON jd USING paradedb (id, (attrs::pdb.json_dynamic('match_key(*_x)=decimal')));
CREATE INDEX jd_bad ON jd USING paradedb (id, (attrs::pdb.json_dynamic('match_key(*_x)=auto')));
CREATE INDEX jd_bad ON jd USING paradedb (id, (attrs::pdb.json_dynamic('columnar=true')));
CREATE INDEX jd_bad ON jd USING paradedb (id, (attrs::pdb.json_dynamic('i64')));
CREATE INDEX jd_bad ON jd USING paradedb (id, (attrs::pdb.json_dynamic('*_x=i64')));
CREATE INDEX jd_bad ON jd USING paradedb (id, (attrs::pdb.json_dynamic('fallback=literal')));
CREATE INDEX jd_bad ON jd USING paradedb (id, (attrs::pdb.json_dynamic('match_key()=i64')));
CREATE INDEX jd_bad ON jd USING paradedb (id, (attrs::pdb.json_dynamic('match_key(*_x=i64')));
CREATE INDEX jd_bad ON jd USING paradedb (id, (attrs::pdb.json_dynamic('match_path(/a(/)=i64')));
CREATE INDEX jd_bad ON jd USING paradedb (id, (attrs::pdb.json_dynamic('match_key(x)=simple(b=0)')));
CREATE INDEX jd_bad ON jd USING paradedb (id, (attrs::pdb.json_dynamic('fallback_tokenizer=simple(b=1)')));
CREATE INDEX jd_bad ON jd USING paradedb (id, (attrs::pdb.json_dynamic('match_key(x)=simple(bitmap_postings=maybe)')));
CREATE INDEX jd_bad ON jd USING paradedb (id, (attrs::pdb.json_dynamic('match_key(x)=simple(unknown=true)')));
CREATE INDEX jd_bad ON jd USING paradedb (id, (attrs::pdb.json_dynamic('match_key(x)=simple(columnar=true)')));
CREATE INDEX jd_bad ON jd USING paradedb (id, (attrs::pdb.json_dynamic('alias=1')));
CREATE INDEX jd_bad ON jd USING paradedb (id, (attrs::pdb.json_dynamic('alias=a', 'alias=b')));
CREATE INDEX jd_bad ON jd USING paradedb (id, (attrs::pdb.json_dynamic('match_key(x)=simple(alias=x)')));
CREATE INDEX jd_bad ON jd USING paradedb (id, (attrs::pdb.json_dynamic('tokenizer=simple')));
CREATE INDEX jd_bad ON jd USING paradedb (id, (attrs::pdb.json_dynamic('match(x)=literal')));
CREATE INDEX jd_bad ON jd USING paradedb (id, (attrs::pdb.json_dynamic('match_type(string)=literal')));
CREATE INDEX jd_bad ON jd USING paradedb (id, (attrs::pdb.json_dynamic('fallback_tokenizer=i64')));
CREATE INDEX jd_bad ON jd USING paradedb (id, (attrs::pdb.json_dynamic('fallback_tokenizer=simple', 'match_key(x)=literal')));
CREATE TABLE jd_text (id int, t text);
CREATE INDEX jd_bad ON jd_text USING paradedb (id, (t::pdb.json_dynamic('match_key(*_x)=i64')));
DROP TABLE jd_text;

RESET TimeZone;
DROP TABLE jd CASCADE;

\i common/common_cleanup.sql
