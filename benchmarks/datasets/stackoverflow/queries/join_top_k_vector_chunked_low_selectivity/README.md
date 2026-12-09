# Chunked Vector Top K with Low Selectivity

This query measures the exact top 100 posts by their closest comment. It uses the post-to-user join and the `code developer` full-text predicates on both post bodies and author profiles from `join_top_k_score_desc_low_selectivity`.
