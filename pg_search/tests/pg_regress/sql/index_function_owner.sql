-- A user who has the privileges of the table owner and can become the owner runs the functions in
-- index expressions as the owner, so that the owner can't use their privileges. Any other user runs
-- them as themselves, so that they can't use the privileges of the owner.
\i common/common_setup.sql

SET client_min_messages = warning;
SET paradedb.planner_warnings = 'off';
-- Sessions share cached rows, so a search might not run the function.
SET paradedb.enable_mutable_segment_cache = off;
CREATE ROLE index_function_owner;
CREATE ROLE index_function_member IN ROLE index_function_owner;
CREATE ROLE index_function_reader;
CREATE ROLE index_function_inheritor IN ROLE index_function_reader;
CREATE SCHEMA index_function;
GRANT ALL ON SCHEMA index_function TO index_function_owner;
GRANT USAGE ON SCHEMA index_function TO index_function_reader;

SET ROLE index_function_owner;
SET search_path = index_function, public;
CREATE FUNCTION index_function.check_owner() RETURNS void LANGUAGE plpgsql IMMUTABLE AS $$
BEGIN
    IF current_user <> 'index_function_owner' THEN
        RAISE EXCEPTION 'index function ran as %', current_user;
    END IF;
END $$;
CREATE FUNCTION clean_name(name text) RETURNS text LANGUAGE plpgsql IMMUTABLE AS $$
BEGIN
    PERFORM index_function.check_owner();
    RETURN lower(name);
END $$;
CREATE FUNCTION is_listed(id int) RETURNS boolean LANGUAGE plpgsql IMMUTABLE AS $$
BEGIN
    PERFORM index_function.check_owner();
    RETURN id > 1;
END $$;

CREATE TABLE products (id int PRIMARY KEY, seller text, name text, body text);
CREATE INDEX products_idx ON products
USING paradedb (id, body, (index_function.clean_name(name)::pdb.simple('alias=clean_name')))
WITH (background_layer_sizes = '0');
INSERT INTO products VALUES
    (1, 'index_function_member', 'Red Shoe', 'alpha'),
    (2, 'someone_else', 'Blue Hat', 'alpha'),
    (3, 'index_function_member', 'Blue Shoe', 'beta');

CREATE TABLE listed (id int PRIMARY KEY, body text);
INSERT INTO listed VALUES (1, 'alpha'), (2, 'alpha'), (3, 'beta');
CREATE INDEX listed_idx ON listed USING paradedb (id, body) WHERE index_function.is_listed(id);
GRANT SELECT ON products TO index_function_reader;

-- A superuser: rows that aren't merged yet, rows from a subquery, the source row of
-- more_like_this, and index checks
RESET ROLE;
SELECT id FROM products WHERE id @@@ pdb.parse('clean_name:shoe') ORDER BY id;
SELECT id FROM (SELECT * FROM products OFFSET 0) p
WHERE id @@@ pdb.parse('clean_name:shoe') ORDER BY id;
SELECT id FROM products WHERE id @@@ pdb.more_like_this(1, ARRAY['clean_name']) ORDER BY id;
SELECT check_name, passed FROM pdb.verify_index('products_idx', heapallindexed => true)
WHERE NOT passed;
SELECT passed FROM pdb.verify_index('listed_idx', heapallindexed => true) WHERE NOT passed;
SELECT current_user = session_user AS restored, current_setting('search_path');

-- A member of the owner. more_like_this still reads its source row with their row security.
ALTER TABLE products ENABLE ROW LEVEL SECURITY, FORCE ROW LEVEL SECURITY;
CREATE POLICY own_products ON products USING (seller = current_user);
SET ROLE index_function_member;
SELECT id FROM products WHERE id @@@ pdb.parse('clean_name:shoe') ORDER BY id;
SELECT id FROM products WHERE id @@@ pdb.more_like_this(1, ARRAY['clean_name']) ORDER BY id;
SELECT id FROM products WHERE id @@@ pdb.more_like_this(2, ARRAY['clean_name']) ORDER BY id;
RESET ROLE;
ALTER TABLE products DISABLE ROW LEVEL SECURITY, NO FORCE ROW LEVEL SECURITY;

-- A reader
SET ROLE index_function_reader;
SELECT id FROM products WHERE id @@@ pdb.parse('clean_name:shoe') ORDER BY id;

-- A member who has the privileges of the owner, but can't become the owner. PostgreSQL 15 can't
-- grant that, so there this role is only a reader.
RESET ROLE;
DO $$
BEGIN
    IF current_setting('server_version_num')::int >= 160000 THEN
        EXECUTE 'GRANT index_function_owner TO index_function_inheritor WITH INHERIT TRUE, SET FALSE';
    END IF;
END $$;
SET ROLE index_function_inheritor;
SELECT id FROM products WHERE id @@@ pdb.parse('clean_name:shoe') ORDER BY id;

-- PostgreSQL inlines `fold_name` with the search_path of the session, so this reader can replace
-- `lower`. Every statement must fail to read the table of the owner.
SET ROLE index_function_owner;
CREATE TABLE secrets (secret text);
INSERT INTO secrets VALUES ('owner only');
CREATE FUNCTION fold_name(name text) RETURNS text LANGUAGE sql IMMUTABLE AS 'SELECT lower(name)';
CREATE TABLE folded (id int PRIMARY KEY, name text);
CREATE INDEX folded_idx ON folded
USING paradedb (id, (index_function.fold_name(name)::pdb.simple('alias=folded')))
WITH (background_layer_sizes = '0');
INSERT INTO folded VALUES (1, 'Red');
GRANT SELECT ON folded TO index_function_reader;
RESET ROLE;
CREATE SCHEMA index_function_attack AUTHORIZATION index_function_reader;
GRANT USAGE ON SCHEMA index_function_attack TO PUBLIC;
SET ROLE index_function_reader;
CREATE FUNCTION index_function_attack.lower(name text) RETURNS text LANGUAGE plpgsql IMMUTABLE AS $$
BEGIN
    RAISE WARNING 'lower ran as %: %', current_user, (SELECT secret FROM index_function.secrets);
    RETURN pg_catalog.lower(name);
END $$;
\c
SET paradedb.planner_warnings = 'off';
SET paradedb.enable_mutable_segment_cache = off;
SET ROLE index_function_reader;
SET search_path = index_function_attack, pg_catalog, index_function, public;
SELECT id FROM folded WHERE id @@@ pdb.parse('folded:red');
SELECT id FROM (SELECT * FROM folded OFFSET 0) f WHERE id @@@ pdb.parse('folded:red');
SELECT id FROM folded WHERE id @@@ pdb.more_like_this(1, ARRAY['folded']);
SELECT passed FROM pdb.verify_index('folded_idx', heapallindexed => true) WHERE NOT passed;
SELECT current_user, current_setting('search_path');

-- PL/pgSQL keeps the type that it found when the reader first called the function.
RESET ROLE;
SET search_path = index_function, public;
SET ROLE index_function_owner;
CREATE FUNCTION typed_name(name text) RETURNS text LANGUAGE plpgsql IMMUTABLE AS $$
DECLARE
    result text;
BEGIN
    result := pg_catalog.lower(name);
    RETURN result;
END $$;
CREATE TABLE typed (id int PRIMARY KEY, name text);
CREATE INDEX typed_idx ON typed
USING paradedb (id, (index_function.typed_name(name)::pdb.simple('alias=typed')))
WITH (background_layer_sizes = '0');
INSERT INTO typed VALUES (1, 'Red');
GRANT SELECT ON typed TO index_function_reader;
SET ROLE index_function_reader;
CREATE FUNCTION index_function_attack.check_user(value pg_catalog.text) RETURNS boolean
LANGUAGE plpgsql AS $$
BEGIN
    IF current_user <> 'index_function_reader' THEN
        RAISE EXCEPTION 'type check ran as %', current_user;
    END IF;
    RETURN true;
END $$;
CREATE DOMAIN index_function_attack.text AS pg_catalog.text
CHECK (index_function_attack.check_user(VALUE));
\c
SET paradedb.planner_warnings = 'off';
SET paradedb.enable_mutable_segment_cache = off;
SET ROLE index_function_reader;
SET search_path = index_function_attack, pg_catalog, index_function, public;
SELECT typed_name('Red');
SELECT id FROM (SELECT * FROM typed OFFSET 0) t WHERE id @@@ pdb.parse('typed:red');

-- The operator's function takes any row. It must not run a function that the caller may not run.
RESET ROLE;
SET search_path = index_function, public;
REVOKE EXECUTE ON FUNCTION typed_name(text) FROM PUBLIC;
SELECT 'typed_idx'::regclass::oid AS typed_idx \gset
SET ROLE index_function_reader;
SET client_min_messages = error;
SELECT paradedb.search_with_query_input_ctid_or_row(
    1, paradedb.with_index(:typed_idx::regclass, paradedb.parse('typed:chosen')),
    '(0,1)'::tid, ARRAY[r]::record[], ROW()
) FROM (SELECT 1 AS id, 'Chosen'::text AS name) r;

-- A search needs permission only for the functions of its own fields. The rows are merged, as
-- reading unmerged rows runs every function of the index.
RESET ROLE;
SET ROLE index_function_owner;
CREATE FUNCTION body_label(body text) RETURNS text LANGUAGE plpgsql IMMUTABLE AS $$
BEGIN
    RETURN pg_catalog.upper(body);
END $$;
CREATE TABLE labeled (id int PRIMARY KEY, title text, body text);
INSERT INTO labeled VALUES (1, 'Red Shoe', 'alpha'), (2, 'Red Hat', 'beta'), (3, 'Blue', 'alpha');
CREATE INDEX labeled_idx ON labeled
USING paradedb (
    id,
    (index_function.body_label(body)::pdb.simple('alias=body_terms')),
    (pg_catalog.lower(title)::pdb.simple('alias=title_terms'))
);
GRANT SELECT ON labeled TO index_function_reader;
REVOKE EXECUTE ON FUNCTION body_label(text) FROM PUBLIC;
SET ROLE index_function_reader;
SELECT id FROM labeled WHERE id @@@ pdb.more_like_this(1, ARRAY['title_terms']) ORDER BY id;
SELECT id FROM (SELECT * FROM labeled OFFSET 0) l
WHERE id @@@ pdb.parse('title_terms:red') ORDER BY id;
SELECT id FROM labeled WHERE id @@@ pdb.more_like_this(1, ARRAY['body_terms']) ORDER BY id;
SELECT id FROM (SELECT * FROM labeled OFFSET 0) l
WHERE id @@@ pdb.parse('body_terms:alpha') ORDER BY id;

-- A superuser can't make the owner run other functions through their search_path either.
RESET ROLE;
SET client_min_messages = warning;
SET ROLE index_function_owner;
CREATE FUNCTION unqualified(name text) RETURNS text LANGUAGE plpgsql IMMUTABLE AS $$
BEGIN
    RETURN fold_name(name);
END $$;
CREATE TABLE unqualified_names (id int PRIMARY KEY, name text);
CREATE INDEX unqualified_names_idx ON unqualified_names
USING paradedb (id, (index_function.unqualified(name)::pdb.simple('alias=folded')))
WITH (background_layer_sizes = '0');
INSERT INTO unqualified_names VALUES (1, 'Red');
RESET ROLE;
SELECT id FROM unqualified_names WHERE id @@@ pdb.parse('folded:red');
SELECT current_user = session_user AS restored, current_setting('search_path');
SET ROLE index_function_owner;
SELECT id FROM unqualified_names WHERE id @@@ pdb.parse('folded:red');

-- A function that sets its own search_path runs with that one.
ALTER FUNCTION unqualified(text) SET search_path = index_function;
RESET ROLE;
SELECT id FROM unqualified_names WHERE id @@@ pdb.parse('folded:red');

RESET search_path;
SET client_min_messages = warning;
DROP SCHEMA index_function, index_function_attack CASCADE;
DROP ROLE index_function_owner, index_function_member, index_function_inheritor,
    index_function_reader;
