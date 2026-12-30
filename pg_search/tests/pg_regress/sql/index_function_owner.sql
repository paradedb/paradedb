-- Index functions belong to the owner of the index, so they must run as the owner no matter which
-- user reads, checks or merges the index. Each function here fails for any other user.
\i common/common_setup.sql

SET client_min_messages = warning;
SET paradedb.planner_warnings = 'off';
CREATE ROLE index_function_owner;
CREATE ROLE index_function_reader;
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
-- The reader never needs permission to run the function.
REVOKE EXECUTE ON FUNCTION clean_name(text) FROM PUBLIC;

CREATE TABLE products (id int PRIMARY KEY, seller text, name text, body text);
CREATE INDEX products_idx ON products
USING paradedb (id, body, (index_function.clean_name(name)::pdb.simple('alias=clean_name')))
WITH (background_layer_sizes = '0');
INSERT INTO products VALUES
    (1, 'index_function_reader', 'Red Shoe', 'alpha'),
    (2, 'someone_else', 'Blue Hat', 'alpha'),
    (3, 'index_function_reader', 'Blue Shoe', 'beta');

CREATE TABLE listed (id int PRIMARY KEY, body text);
INSERT INTO listed VALUES (1, 'alpha'), (2, 'alpha'), (3, 'beta');
CREATE INDEX listed_idx ON listed USING paradedb (id, body) WHERE index_function.is_listed(id);
GRANT SELECT ON products TO index_function_reader;

SET ROLE index_function_reader;
-- Rows that aren't merged yet
SELECT id FROM products WHERE id @@@ pdb.parse('clean_name:shoe') ORDER BY id;
-- Rows from a subquery
SELECT id FROM (SELECT * FROM products OFFSET 0) p
WHERE id @@@ pdb.parse('clean_name:shoe') ORDER BY id;
-- The source row of more_like_this
SELECT id FROM products WHERE id @@@ pdb.more_like_this(1, ARRAY['clean_name']) ORDER BY id;

-- more_like_this still reads its source row with the row security of the reader.
RESET ROLE;
ALTER TABLE products ENABLE ROW LEVEL SECURITY;
CREATE POLICY own_products ON products USING (seller = current_user);
SET ROLE index_function_reader;
SELECT id FROM products WHERE id @@@ pdb.more_like_this(1, ARRAY['clean_name']) ORDER BY id;
SELECT id FROM products WHERE id @@@ pdb.more_like_this(2, ARRAY['clean_name']) ORDER BY id;
SELECT current_user, current_setting('search_path');

-- A superuser checking the index
RESET ROLE;
SELECT check_name, passed FROM pdb.verify_index('products_idx', heapallindexed => true)
WHERE NOT passed;
SELECT passed FROM pdb.verify_index('listed_idx', heapallindexed => true) WHERE NOT passed;

-- A reader can't make the owner run other functions through their search_path.
SET ROLE index_function_owner;
CREATE FUNCTION fold_name(name text) RETURNS text LANGUAGE sql IMMUTABLE AS 'SELECT lower(name)';
CREATE FUNCTION unqualified(name text) RETURNS text LANGUAGE plpgsql IMMUTABLE AS $$
BEGIN
    RETURN fold_name(name);
END $$;
CREATE TABLE unqualified_names (id int PRIMARY KEY, name text);
CREATE INDEX unqualified_names_idx ON unqualified_names
USING paradedb (id, (index_function.unqualified(name)::pdb.simple('alias=folded')))
WITH (background_layer_sizes = '0');
INSERT INTO unqualified_names VALUES (1, 'Red');
GRANT SELECT ON unqualified_names TO index_function_reader;
SET ROLE index_function_reader;
SELECT id FROM unqualified_names WHERE id @@@ pdb.parse('folded:red');
SET ROLE index_function_owner;
SELECT id FROM unqualified_names WHERE id @@@ pdb.parse('folded:red');
SET ROLE index_function_reader;
SELECT current_user, current_setting('search_path');

-- A function that sets its own search_path runs with that one.
SET ROLE index_function_owner;
INSERT INTO unqualified_names VALUES (2, 'Blue');
ALTER FUNCTION unqualified(text) SET search_path = index_function;
SET ROLE index_function_reader;
SELECT id FROM unqualified_names WHERE id @@@ pdb.parse('folded:blue');

RESET ROLE;
RESET search_path;
DROP SCHEMA index_function CASCADE;
DROP ROLE index_function_owner, index_function_reader;
