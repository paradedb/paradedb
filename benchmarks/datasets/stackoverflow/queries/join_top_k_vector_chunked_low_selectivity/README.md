# Chunked Vector Top K with Low Selectivity

This query measures MaxSim pushdown for the 100 qualifying posts with the closest eligible comment embeddings. It uses the post-to-user join and the `code developer` full-text predicates on both post bodies and author profiles from `join_top_k_score_desc_low_selectivity`.
