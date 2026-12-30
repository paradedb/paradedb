# Chunked Vector Top K (~30% Selectivity, UUID)

- Join: `comments` -> `stackoverflow_posts` (on `post_uuid`) -> `users` (on `id`)
- Description: UUID join-key variant of `join_top_k_vector_chunked_30pct`, joining `comments` to `stackoverflow_posts` on `post_uuid` (`GROUP BY c.post_uuid ORDER BY distance, c.post_uuid LIMIT 100`).

## Query Info

- `u.about_me ||| 'code developer software engineer web programming work years'` joined to `stackoverflow_posts`: 306,707 / 1.03M posts (~29.7% on 1M; ~6M on 20M).
- Includes `default.sql` alongside forced `lazy_topk.sql` and `rank_join.sql` variants.
