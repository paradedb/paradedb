# Chunked Vector Top K with Ultra Low Selectivity (UUID)

- Join: `comments` -> `stackoverflow_posts` (on `post_uuid`) -> `users` (on `id`)
- Description: UUID join-key variant of `join_top_k_vector_chunked_ultra_low_selectivity`, joining `comments` to `stackoverflow_posts` on `post_uuid` and tie-breaking on `comment_uuid`.

## Query Info

- `p.score >= 1` joined to `users`: 556,295 / 1.03M posts (~53.9% on 1M; ~10.8M on 20M).
- Includes `default.sql` alongside forced `lazy_topk.sql`, `two_pass.sql`, and `rank_join.sql` variants.
