\i common/common_setup.sql

DROP TABLE IF EXISTS data_docstore;
CREATE TABLE data_docstore (
    id SERIAL PRIMARY KEY,
    doc_text VARCHAR
);
-- Without compression, a 9 kB value is enough to go to the TOAST table.
ALTER TABLE data_docstore ALTER COLUMN doc_text SET STORAGE EXTERNAL;

CREATE INDEX data_docstore_text_search_idx ON data_docstore
USING paradedb (id, doc_text)
WITH (mutable_segment_rows=2, background_layer_sizes='0', layer_sizes='1kb, 100kb, 1mb, 10mb', target_segment_count = 4);

INSERT INTO data_docstore (doc_text)
VALUES (repeat('BigData_ ', 1000));
SELECT pg_relation_size(reltoastrelid) > 0 AS toasted FROM pg_class WHERE relname = 'data_docstore';

SELECT id
FROM data_docstore
WHERE doc_text ||| 'BigData_';

UPDATE data_docstore SET doc_text = repeat('BigData_ ', 1000) WHERE id = 1;
SELECT mutable, num_docs FROM paradedb.index_info('data_docstore_text_search_idx');

-- Reading a deleted toasted tuple in a mutable segment works
SELECT id
FROM data_docstore
WHERE doc_text ||| 'BigData_';

-- Now make sure merging mutable segments works
DO $$
BEGIN
  FOR i IN 1..20 LOOP
    UPDATE data_docstore SET doc_text = repeat('BigData_ ', 1000) WHERE id = 1;
  END LOOP;
END$$;

DROP TABLE data_docstore;
