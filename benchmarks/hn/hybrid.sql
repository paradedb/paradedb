CREATE INDEX hn_hybrid_idx ON hn_items USING paradedb (
    id,
    (text::pdb.unicode_words('stemmer=english', 'stopwords_language=english')),
    time,
    emb vector_cosine_ops
) WITH (target_segment_count = 8, vector_router_quantization = true);

CREATE INDEX hn_hybrid_fts ON hn_items USING gin (to_tsvector('english', text));
CREATE INDEX hn_hybrid_time ON hn_items (time);
CREATE INDEX hn_hybrid_hnsw ON hn_items USING hnsw (emb vector_cosine_ops);
