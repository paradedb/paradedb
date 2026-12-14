# Chunked Vector Top K with Low Selectivity

This query ranks the top 100 qualifying posts by their closest embedded comment, breaking ties by post ID. It uses the post-to-user join and the `code developer` full-text predicates on both post bodies and author profiles from `join_top_k_score_desc_low_selectivity`.
