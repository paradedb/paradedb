# Permissioned Search, Medium-Low Selectivity (Score Sort)

- Join: Single Feature (BM25 Score)
- Description: A Full Text Search (BM25) drives the ranking, restricted by a medium-low selectivity foreign filter on `users` (`u.reputation > 1000`). Fills the selectivity gap between `medium_selectivity` (`u.about_me ||| 'software'`, ~3.01% on 20M) and `low_selectivity` (`u.reputation > 100`, ~35.0% on 20M), sitting just above `paradedb.rank_join_unscored_selectivity_threshold` (`0.08`) to measure the crossover between `RankJoinExec` and `HashJoinExec` with a `lazy_sort` probe.

## Query Info

- `stackoverflow_posts.title ||| 'how using get create'`: ~10.1% of posts (~2.03M on 20M; 104K on 1M)
- `users.reputation > 1000`: 139,613 / 405,966 users on 1M (~34.4%, yielding 46,016 joined post matches); expected ~15-17% on 20M due to active-user sampling skew at smaller dataset sizes (see `../join_permissioned_search_low_selectivity/README.md`)
- Includes `default.sql` alongside forced `lazy_topk.sql` and `rank_join.sql` variants.

## Native PostgreSQL Baseline Omission

See `../join_permissioned_search_low_selectivity/README.md` for why `postgres.sql` is omitted across the `join_permissioned_search_*` tiers.
