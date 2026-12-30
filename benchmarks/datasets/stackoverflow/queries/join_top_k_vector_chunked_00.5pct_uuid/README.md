# Chunked Vector Top K (~0.5% Selectivity, UUID)

- Join: `comments` -> `stackoverflow_posts` (on `post_uuid`) -> `users` (on `id`)
- Description: UUID join-key variant of `join_top_k_vector_chunked_00.5pct`, joining `comments` to `stackoverflow_posts` on `post_uuid` (`GROUP BY c.post_uuid ORDER BY distance, c.post_uuid LIMIT 100`).

## Query Info

- `p.body ||| 'code developer' AND u.about_me ||| 'security'`: 5,231 / 1.03M joined posts (~0.51% on 1M; ~100K on 20M).
- Includes `default.sql` alongside forced `lazy_topk.sql` and `rank_join.sql` variants.
- TODO: revisit low-selectivity (~0.5%) recall behavior once recall tracking is wired into this tier.
