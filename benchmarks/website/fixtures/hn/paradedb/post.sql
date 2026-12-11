-- ParadeDB post-load: Create BM25 index
CREATE INDEX hn_items_idx ON hn_items
USING bm25 (id, (title::pdb.unicode_words('pnorms=true')), (text::pdb.unicode_words('pnorms=true')), (by::pdb.literal), (type::pdb.literal), (url::pdb.literal), score, time)
WITH (partition_by = ctid);

VACUUM ANALYZE hn_items;
