# Chunked Vector Top K (~30% Selectivity)

- Join: `comments` -> `stackoverflow_posts` -> `users`
- Description: ~30% selectivity tier of `join_top_k_vector_chunked_14pct` (`p.id @@@ pdb.all() AND u.about_me ||| 'code developer software engineer web programming work years'`), sitting in the ~30% crossover region between `join_top_k_vector_chunked_14pct` (~13.5%) and `join_top_k_vector_chunked_54pct` (~54%).

## Query Info

- `u.about_me ||| 'code developer software engineer web programming work years'` joined to `stackoverflow_posts`: 306,707 / 1.03M posts (~29.7% on 1M; ~6M on 20M).
- Includes `default.sql` alongside forced `lazy_topk.sql` and `rank_join.sql` variants.
