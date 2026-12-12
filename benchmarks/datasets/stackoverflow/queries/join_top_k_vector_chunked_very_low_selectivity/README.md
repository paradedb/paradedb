# Chunked Vector Top K with Very Low Selectivity

- Join: `comments` -> `stackoverflow_posts` -> `users`
- Description: Very-low-selectivity tier of `join_top_k_vector_chunked_low_selectivity` (`p.id @@@ pdb.all() AND u.about_me ||| 'code developer software engineer web programming work years'`), sitting in the ~30% crossover region between `low_selectivity` (~13.5%) and `ultra_low_selectivity` (~54%).

## Query Info

- `u.about_me ||| 'code developer software engineer web programming work years'` joined to `stackoverflow_posts`: 306,707 / 1.03M posts (~29.7% on 1M; ~6M on 20M).
- Includes `default.sql` alongside forced `lazy_topk.sql`, `two_pass.sql`, and `rank_join.sql` variants.
