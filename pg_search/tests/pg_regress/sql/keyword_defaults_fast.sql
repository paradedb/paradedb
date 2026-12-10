\i common/common_setup.sql

CREATE TABLE keyword_defaults (id integer, normalized_text text, keyword_json jsonb);

CREATE INDEX keyword_defaults_idx ON keyword_defaults USING paradedb (
    id, (normalized_text::pdb.literal_normalized), (keyword_json::pdb.literal)
);

SELECT * FROM paradedb.schema('keyword_defaults_idx')
WHERE name IN ('normalized_text', 'keyword_json')
ORDER BY name;

DROP TABLE keyword_defaults;
