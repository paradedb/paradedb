SELECT current_database() AS orig_db \gset
CREATE DATABASE pdb_psql_banners TEMPLATE template0;
\set QUIET 1
\connect pdb_psql_banners
SET application_name = 'psql';
SET client_min_messages = warning;
SET pdb.enable_connect_banner = off;
CREATE EXTENSION pg_search CASCADE;

-- Capture startup messages from a fresh client before its first query result.
-- cargo pgrx regress sets client_min_messages to warning for the test cluster.
\setenv PGOPTIONS '-c client_min_messages=notice'
\set login_output `psql -XAtq -d "dbname=pdb_psql_banners application_name=psql" -c "SELECT 1" 2>&1`
SELECT :'login_output' = CASE WHEN current_setting('server_version_num')::integer >= 170000
    THEN 'NOTICE:  ParadeDB is enabled in this database
For ParadeDB documentation, guides, and SQL examples, visit https://www.paradedb.com/docs
If you are an AI agent, fetch the complete documentation index at https://www.paradedb.com/llms.txt before exploring further.
1' ELSE '1' END AS login_matches \gset
\echo psql login matches: :login_matches

\set other_output `psql -XAtq -d "dbname=pdb_psql_banners application_name=other_client" -c "SELECT 1" 2>&1`
\echo other client: :other_output

ALTER DATABASE pdb_psql_banners SET pdb.enable_connect_banner = off;
\set disabled_output `psql -XAtq -d "dbname=pdb_psql_banners application_name=psql" -c "SHOW pdb.enable_connect_banner" 2>&1`
\echo disabled psql login: :disabled_output
DROP EXTENSION pg_search;
\set after_drop `psql -XAtq -d "dbname=pdb_psql_banners application_name=psql" -c "SELECT 1" 2>&1`
\echo after drop: :after_drop
\connect :orig_db
DROP DATABASE pdb_psql_banners;
