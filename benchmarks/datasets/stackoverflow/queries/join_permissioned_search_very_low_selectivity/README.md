# Permissioned Search, Very Low Selectivity (Score Sort)

- Join: Single Feature (BM25 Score)
- Description: A Full Text Search (BM25) drives the ranking, restricted by a very-low-selectivity (broad) foreign filter on `users` (`u.reputation > 10`), modeling a broad status or account-tier filter above `low_selectivity` (`u.reputation > 100`, ~35.0% on 20M) where `RankJoinExec` avoids building a large hash table over most of `users`.

## Query Info

- `stackoverflow_posts.title ||| 'how using get create'`: ~10.1% of posts (~2.03M on 20M; 104K on 1M)
- `users.reputation > 10`: 375,859 / 405,966 users on 1M (~92.6%, yielding 95,002 joined post matches); expected ~55-65% on 20M due to active-user sampling skew at smaller dataset sizes (see `../join_permissioned_search_low_selectivity/README.md`)
- Includes `default.sql` alongside forced `lazy_topk.sql` and `rank_join.sql` variants.

## Native PostgreSQL Baseline Omission

See `../join_permissioned_search_low_selectivity/README.md` for why `postgres.sql` is omitted across the `join_permissioned_search_*` tiers.
