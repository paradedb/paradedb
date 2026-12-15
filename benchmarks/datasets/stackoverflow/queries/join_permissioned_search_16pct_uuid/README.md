# Permissioned Search (~16% Selectivity, Score Sort, UUID Join Key)

- Join: Single Feature (BM25 Score)
- Description: UUID join-key variant (`p.owner_user_uuid = u.user_uuid`) of `join_permissioned_search_16pct`, filling the ~15-17% selectivity gap between `join_permissioned_search_03pct_uuid` (~3.01%) and `join_permissioned_search_35pct_uuid` (~35.0%) to track string-encoded UUID join crossover behavior.

## Query Info

- `stackoverflow_posts.title ||| 'how using get create'`: ~10.1% of posts (~2.03M on 20M; 104K on 1M)
- `users.reputation > 1000`: 139,613 / 405,966 users on 1M (~34.4%); expected ~15-17% on 20M
- Includes `default.sql` alongside forced `lazy_topk.sql` and `rank_join.sql` variants.

## Native PostgreSQL Baseline Omission

See `../join_permissioned_search_35pct/README.md` for why `postgres.sql` is omitted across the `join_permissioned_search_*` tiers.
