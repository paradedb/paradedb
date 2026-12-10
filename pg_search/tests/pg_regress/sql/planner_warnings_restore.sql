-- pg_dump output turns off check_function_bodies. Error mode then reports warnings, so that a
-- restore can replay an existing V1 index, a materialized view and the rows of an --inserts dump.
\i common/common_setup.sql

CREATE TABLE restore_items (id integer PRIMARY KEY, body text);
INSERT INTO restore_items VALUES (1, 'running shoes'), (2, 'walking boots');
CREATE INDEX restore_items_idx ON restore_items USING paradedb (id, body);
CREATE TABLE restore_legacy (id integer PRIMARY KEY, body text);
CREATE TABLE restore_queries (id integer, query paradedb.searchqueryinput);

SET paradedb.planner_warnings = 'off';
CREATE MATERIALIZED VIEW restore_v1_mv AS
SELECT id FROM restore_items WHERE id @@@ paradedb.term('body', 'shoes') WITH NO DATA;
-- The planner reports the length() filter, which is not in the index.
CREATE MATERIALIZED VIEW restore_filter_mv AS
SELECT id FROM restore_items WHERE body ||| 'shoes' OR length(body) > 3 WITH NO DATA;

SET paradedb.planner_warnings = 'error';
SHOW check_function_bodies;
CREATE INDEX restore_legacy_idx ON restore_legacy USING bm25 (id, body) WITH (key_field = 'id');
REFRESH MATERIALIZED VIEW restore_v1_mv;
REFRESH MATERIALIZED VIEW restore_filter_mv;
INSERT INTO restore_queries VALUES (1, '{"term":{"field":"body","value":"shoes"}}');

SET check_function_bodies = off;
CREATE INDEX restore_legacy_idx ON restore_legacy USING bm25 (id, body) WITH (key_field = 'id');
REFRESH MATERIALIZED VIEW restore_v1_mv;
REFRESH MATERIALIZED VIEW restore_filter_mv;
INSERT INTO restore_queries VALUES (1, '{"term":{"field":"body","value":"shoes"}}');
RESET check_function_bodies;
CREATE INDEX restore_legacy_idx2 ON restore_legacy USING bm25 (id, body) WITH (key_field = 'id');

SELECT id FROM restore_v1_mv ORDER BY id;
SELECT id FROM restore_filter_mv ORDER BY id;
SELECT count(*) FROM restore_queries;

DROP TABLE restore_queries;
DROP TABLE restore_legacy;
DROP TABLE restore_items CASCADE;
RESET paradedb.planner_warnings;
