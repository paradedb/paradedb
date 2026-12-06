\i common/common_setup.sql

CREATE TABLE keyword_defaults (id integer, raw_text text, normalized_text text, keyword_json jsonb);

-- Only the legacy text_fields option selects the raw tokenizer by name.
SET paradedb.planner_warnings = 'off';
CREATE INDEX keyword_defaults_idx ON keyword_defaults USING paradedb (
    id, raw_text, (normalized_text::pdb.literal_normalized), (keyword_json::pdb.literal)
) WITH (text_fields = '{"raw_text": {"tokenizer": {"type": "raw"}}}');
RESET paradedb.planner_warnings;

SELECT * FROM paradedb.schema('keyword_defaults_idx')
WHERE name IN ('raw_text', 'normalized_text', 'keyword_json')
ORDER BY name;

DROP TABLE keyword_defaults;
