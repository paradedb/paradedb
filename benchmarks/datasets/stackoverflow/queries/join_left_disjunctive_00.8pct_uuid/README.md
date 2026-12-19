# Left Join Disjunctive Recency Search (~0.8% Survival, UUID Join Key)

- Join: `stackoverflow_posts LEFT JOIN users` over unpartitioned full-entropy `UUID` keys (`u.user_uuid = p.owner_user_uuid`, with a `UNIQUE` index on `users.user_uuid` mirroring `users.id`)
- Description: UUID join-key mirror of `join_left_disjunctive_00.8pct`, benchmarking `RightMark` `HashJoinExec` + `lazy_sort` + `InList` (`BitsetFromPostings`) disjunctive dynamic filter pushdown over UUID keys when both sides are selective (`< 5,000` right-side matches on 20M).

## Query Info

- Same predicates and selectivities as `../join_left_disjunctive_00.8pct/README.md` (`~0.78%` joined recent survival on 1M; `4,577` matching `users.about_me` on 20M, `< 5,000` `InList` cap).
- Includes `default.sql` and forced `lazy_topk.sql`.

## Variant Omissions

- Forced `rank_join.sql` is omitted because `RankJoinRule` intentionally declines `RankJoinExec` at ~0.3-0.8% survival (matching `join_permissioned_search_00.2pct_uuid`).
- Native PostgreSQL (`postgres.sql`) is omitted for the same reason as `../join_left_disjunctive_00.8pct/README.md`.
