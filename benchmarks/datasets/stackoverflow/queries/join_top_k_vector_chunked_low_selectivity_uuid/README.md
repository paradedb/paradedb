# Chunked Vector Top K with Low Selectivity (UUID)

- Join: `comments` -> `stackoverflow_posts` (on `post_uuid`) -> `users` (on `id`)
- Description: UUID join-key variant of `join_top_k_vector_chunked_low_selectivity`, joining `comments` to `stackoverflow_posts` on `post_uuid` and tie-breaking on `comment_uuid`.

## Query Info

- `p.body ||| 'code developer' AND u.about_me ||| 'code developer'`: ~13.5% of posts (~2.71M joined posts on 20M; 139.9K on 1M).
- Isolates the ~13.5% string-encoded UUID join crossover without a `lexical` CTE, with `default.sql`, `lazy_topk.sql`, `two_pass.sql`, and `rank_join.sql` variants.
