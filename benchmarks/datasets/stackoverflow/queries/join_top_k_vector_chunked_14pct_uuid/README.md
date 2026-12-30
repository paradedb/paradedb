# Chunked Vector Top K (~14% Selectivity, UUID)

- Join: `comments` -> `stackoverflow_posts` (on `post_uuid`) -> `users` (on `id`)
- Description: UUID join-key variant of `join_top_k_vector_chunked_14pct`, joining `comments` to `stackoverflow_posts` on `post_uuid` (`GROUP BY c.post_uuid ORDER BY distance, c.post_uuid LIMIT 100`).

## Query Info

- `p.body ||| 'code developer' AND u.about_me ||| 'code developer'`: ~13.5% of posts (~2.71M joined posts on 20M; 139.9K on 1M).
- Isolates the ~13.5% string-encoded UUID join crossover without a `lexical` CTE, with `default.sql`, `lazy_topk.sql`, and `rank_join.sql` variants.
