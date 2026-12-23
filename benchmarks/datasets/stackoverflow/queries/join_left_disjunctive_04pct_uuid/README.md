# Left Join Disjunctive Recency Search (~4% Survival, UUID Join Key)

- Join: `stackoverflow_posts LEFT JOIN users` over unpartitioned full-entropy `UUID` keys (`u.user_uuid = p.owner_user_uuid`, with a `UNIQUE` index on `users.user_uuid` mirroring `users.id`)
- Description: UUID join-key mirror of `join_left_disjunctive_04pct`, tracking the middle-selectivity (`> 5,000` right-side matches, `< 0.08` `P_any`) crossover between `RightMark` `HashJoinExec` (`lazy_sort` + `HashTableLookupExpr` / `TermPredicateQuery` disjunctive pushdown) and `LeftMark` `RankJoinExec` over UUID keys (also relevant to #8082).

## Query Info

- Same predicates and selectivities as `../join_left_disjunctive_04pct/README.md` (`~4.45%` joined recent survival on 1M; `~24K` matching `users.about_me` on 20M).
- Includes `default.sql` alongside forced `lazy_topk.sql` and `rank_join.sql` variants.

## Variant Omissions

- Native PostgreSQL (`postgres.sql`) is omitted for the same reason as `../join_left_disjunctive_00.8pct/README.md`.
