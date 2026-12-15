# Chunked Vector Top K (~0.5% Selectivity)

- Join: `comments` -> `stackoverflow_posts` -> `users`
- Description: ~0.5% selectivity tier of `join_top_k_vector_chunked_14pct` (`p.body ||| 'code developer' AND u.about_me ||| 'security'`). Isolates pure 3-table chunked vector join performance without a `lexical` CTE under a narrow filter well below `paradedb.vector_rank_join_unscored_selectivity_threshold` (40%).

## Query Info

- `p.body ||| 'code developer' AND u.about_me ||| 'security'`: 5,231 / 1.03M joined posts (~0.51% on 1M; ~100K on 20M).
- Includes `default.sql` alongside forced `lazy_topk.sql` and `rank_join.sql` variants.
- TODO: revisit low-selectivity (~0.5%) recall behavior once recall tracking is wired into this tier.
