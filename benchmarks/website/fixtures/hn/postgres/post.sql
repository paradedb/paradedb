-- GIN for the search predicates, btree for the filter workloads.
CREATE INDEX hn_items_title_tsv_idx ON hn_items USING GIN (title_tsv);

CREATE INDEX hn_items_text_tsv_idx ON hn_items USING GIN (text_tsv);

CREATE INDEX hn_items_score_idx ON hn_items USING btree (score);

CREATE INDEX hn_items_type_idx ON hn_items USING btree (type);

VACUUM ANALYZE hn_items;
