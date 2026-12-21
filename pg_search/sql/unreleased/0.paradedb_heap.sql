CREATE FUNCTION paradedb.paradedb_heap_handler(internal) RETURNS table_am_handler
LANGUAGE c STRICT AS 'MODULE_PATHNAME', 'paradedb_heap_handler_wrapper';
CREATE ACCESS METHOD paradedb_heap TYPE TABLE HANDLER paradedb.paradedb_heap_handler;
