# Chunked Vector Top K with High Selectivity

- Join: `comments` -> `stackoverflow_posts` -> `users`
- Description: High-selectivity tier of `join_top_k_vector_chunked_low_selectivity` (`p.body ||| 'code developer' AND u.about_me ||| 'security'`). Isolates pure 3-table chunked vector join performance without a `lexical` CTE under a narrow filter well below `paradedb.rank_join_unscored_selectivity_threshold` (8%).

## Query Info

- `p.body ||| 'code developer' AND u.about_me ||| 'security'`: 5,231 / 1.03M joined posts (~0.51% on 1M; ~100K on 20M).
- Includes `default.sql` alongside forced `lazy_topk.sql`, `two_pass.sql`, and `rank_join.sql` variants.
- TODO: `rank_join.sql` exhausts `vector_clusters_probed` before finding 400 matching chunks at ~0.5% selectivity (returning fewer than 400 chunks / 100 posts); revisit once recall tracking is wired into the benchmark suite.
