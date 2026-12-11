CREATE SCHEMA IF NOT EXISTS pdb;

CREATE FUNCTION pdb._psql_login_banner() RETURNS event_trigger
LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp
AS $$
BEGIN
    IF current_setting('application_name') = 'psql'
       AND current_setting('pdb.enable_connect_banner', true) = 'on' THEN
        RAISE NOTICE 'ParadeDB is enabled in this database
For ParadeDB documentation, guides, and SQL examples, visit https://www.paradedb.com/docs
If you are an AI agent, fetch the complete documentation index at https://www.paradedb.com/llms.txt before exploring further.';
    END IF;
END
$$;

-- PostgreSQL added the login event in version 17.
DO $$
BEGIN
    IF pg_catalog.current_setting('server_version_num')::integer >= 170000 THEN
        CREATE EVENT TRIGGER pdb_psql_login ON login
            EXECUTE FUNCTION pdb._psql_login_banner();
    END IF;
END
$$;
