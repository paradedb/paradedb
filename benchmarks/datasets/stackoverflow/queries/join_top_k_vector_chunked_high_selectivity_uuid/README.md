# Chunked Vector Top K with High Selectivity (UUID)

- Join: `comments` -> `stackoverflow_posts` (on `post_uuid`) -> `users` (on `id`)
- Description: UUID join-key variant of `join_top_k_vector_chunked_high_selectivity`, joining `comments` to `stackoverflow_posts` on `post_uuid` and tie-breaking on `comment_uuid`.

## Query Info

- `p.body ||| 'code developer' AND u.about_me ||| 'security'`: 5,231 / 1.03M joined posts (~0.51% on 1M; ~100K on 20M).
- Includes `default.sql` alongside forced `lazy_topk.sql`, `two_pass.sql`, and `rank_join.sql` variants.
- TODO: `rank_join.sql` exhausts `vector_clusters_probed` before finding 400 matching chunks at ~0.5% selectivity (returning fewer than 400 chunks / 100 posts); revisit once recall tracking is wired into the benchmark suite.
