-- Regression coverage for issue #7906.
--
-- `pg_get_viewdef` and `pg_dump` print the casts to `pdb.boost`, `pdb.const`, `pdb.fuzzy` and
-- `pdb.slop`. A view created again from that text must return the same rows and scores, or a
-- restore loses the view or changes its query.

\i common/common_setup.sql

CREATE TABLE issue_7906_items (id int PRIMARY KEY, body text);
INSERT INTO issue_7906_items VALUES
    (1, 'running shoes'),
    (2, 'running fast in red shoes'),
    (3, 'shoebox'),
    (4, 'blue socks');
CREATE INDEX issue_7906_idx ON issue_7906_items USING paradedb (id, body);

CREATE VIEW issue_7906_boost AS
SELECT id, pdb.score(id) FROM issue_7906_items WHERE body ||| 'shoes'::pdb.boost(2);
CREATE VIEW issue_7906_boost_negative AS
SELECT id, pdb.score(id) FROM issue_7906_items WHERE body ||| 'shoes'::pdb.boost(-1.5);
CREATE VIEW issue_7906_const AS
SELECT id, pdb.score(id) FROM issue_7906_items WHERE body ||| 'shoes'::pdb.const(0.25);
CREATE VIEW issue_7906_const_negative AS
SELECT id, pdb.score(id) FROM issue_7906_items WHERE body ||| 'shoes'::pdb.const(-100);
CREATE VIEW issue_7906_fuzzy AS
SELECT id, pdb.score(id) FROM issue_7906_items WHERE body ||| 'shoez'::pdb.fuzzy(1);
CREATE VIEW issue_7906_fuzzy_options AS
SELECT id, pdb.score(id) FROM issue_7906_items WHERE body ||| 'shoeb'::pdb.fuzzy(1, t, t);
CREATE VIEW issue_7906_fuzzy_boost AS
SELECT id, pdb.score(id) FROM issue_7906_items WHERE body ||| 'shoez'::pdb.fuzzy(1, f, t)::pdb.boost(0.5);
CREATE VIEW issue_7906_slop AS
SELECT id, pdb.score(id) FROM issue_7906_items WHERE body ### 'running shoes'::pdb.slop(3);
CREATE VIEW issue_7906_phrase_slop AS
SELECT id, pdb.score(id) FROM issue_7906_items WHERE body @@@ pdb.phrase('running shoes')::pdb.slop(3);

SELECT c.relname, pg_get_viewdef(c.oid)
FROM pg_class c
WHERE c.relname LIKE 'issue\_7906\_%' AND c.relkind = 'v'
ORDER BY c.relname;

-- Creates `<view>_copy` from the printed definition of `view`, as a restore of `pg_dump` output
-- does.
CREATE FUNCTION issue_7906_copy(view text) RETURNS void LANGUAGE plpgsql AS $$
BEGIN
    EXECUTE format('CREATE VIEW %I AS %s', view || '_copy', pg_get_viewdef(view::regclass));
END;
$$;

-- The rows of `view` as one text value.
CREATE FUNCTION issue_7906_rows(view text) RETURNS text LANGUAGE plpgsql AS $$
DECLARE
    r record;
    result text := '';
BEGIN
    FOR r IN EXECUTE format('SELECT id, score FROM %I ORDER BY id', view) LOOP
        result := result || format('(%s,%s) ', r.id, r.score);
    END LOOP;
    RETURN rtrim(result);
END;
$$;

CREATE TABLE issue_7906_views (view text PRIMARY KEY);
INSERT INTO issue_7906_views VALUES
    ('issue_7906_boost'),
    ('issue_7906_boost_negative'),
    ('issue_7906_const'),
    ('issue_7906_const_negative'),
    ('issue_7906_fuzzy'),
    ('issue_7906_fuzzy_options'),
    ('issue_7906_fuzzy_boost'),
    ('issue_7906_slop'),
    ('issue_7906_phrase_slop');

SELECT issue_7906_copy(view) FROM issue_7906_views ORDER BY view;

SELECT view,
       pg_get_viewdef((view || '_copy')::regclass) = pg_get_viewdef(view::regclass) AS same_definition,
       issue_7906_rows(view) AS rows,
       issue_7906_rows(view || '_copy') AS copy_rows
FROM issue_7906_views
ORDER BY view;

DO $$
DECLARE
    v text;
BEGIN
    FOR v IN SELECT view FROM issue_7906_views LOOP
        EXECUTE format('DROP VIEW %I, %I', v || '_copy', v);
    END LOOP;
END;
$$;
DROP FUNCTION issue_7906_copy, issue_7906_rows;
DROP TABLE issue_7906_views, issue_7906_items;
