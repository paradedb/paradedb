# Permissioned Search, Very Low Selectivity (Score Sort, UUID)

- Join: Single Feature (BM25 Score)
- Description: UUID join-key variant (`p.owner_user_uuid = u.user_uuid`) of `join_permissioned_search_very_low_selectivity`, benchmarking the high-survival regime (>50% of `users` on 20M) with string-encoded UUID join keys.

## Query Info

- `stackoverflow_posts.title ||| 'how using get create'`: ~10.1% of posts (~2.03M on 20M; 104K on 1M)
- `users.reputation > 10`: 375,859 / 405,966 users on 1M (~92.6%); expected ~55-65% on 20M
- Includes `default.sql` alongside forced `lazy_topk.sql` and `rank_join.sql` variants.

## Native PostgreSQL Baseline Omission

See `../join_permissioned_search_low_selectivity/README.md` for why `postgres.sql` is omitted across the `join_permissioned_search_*` tiers.
