# Chunked Vector Top K (~54% Selectivity, UUID)

- Join: `comments` -> `stackoverflow_posts` (on `post_uuid`) -> `users` (on `id`)
- Description: UUID join-key variant of `join_top_k_vector_chunked_54pct`, joining `comments` to `stackoverflow_posts` on `post_uuid` (`GROUP BY c.post_uuid ORDER BY distance, c.post_uuid LIMIT 100`).

## Query Info

- `p.score >= 1` joined to `users`: 556,295 / 1.03M posts (~53.9% on 1M; ~10.8M on 20M).
- Includes `default.sql` alongside forced `lazy_topk.sql` and `rank_join.sql` variants.
