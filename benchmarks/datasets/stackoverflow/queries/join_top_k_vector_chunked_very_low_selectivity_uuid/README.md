# Chunked Vector Top K with Very Low Selectivity (UUID)

- Join: `comments` -> `stackoverflow_posts` (on `post_uuid`) -> `users` (on `id`)
- Description: UUID join-key variant of `join_top_k_vector_chunked_very_low_selectivity`, joining `comments` to `stackoverflow_posts` on `post_uuid` and tie-breaking on `comment_uuid`.

## Query Info

- `u.about_me ||| 'code developer software engineer web programming work years'` joined to `stackoverflow_posts`: 306,707 / 1.03M posts (~29.7% on 1M; ~6M on 20M).
- Includes `default.sql` alongside forced `lazy_topk.sql`, `two_pass.sql`, and `rank_join.sql` variants.
