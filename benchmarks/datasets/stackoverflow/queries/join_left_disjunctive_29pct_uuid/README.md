# Left Join Disjunctive Recency Search (~29% Survival, UUID Join Key)

- Join: `stackoverflow_posts LEFT JOIN users` over unpartitioned full-entropy `UUID` keys (`u.user_uuid = p.owner_user_uuid`, with a `UNIQUE` index on `users.user_uuid` mirroring `users.id`)
- Description: UUID join-key mirror of `join_left_disjunctive_29pct`, benchmarking `LeftMark` `RankJoinExec` UUID `RA` probes (plus `NULL` FK skipping) against building a ~215K-row UUID hash table in `lazy_topk.sql`.

## Query Info

- Same predicates and selectivities as `../join_left_disjunctive_29pct/README.md` (`~28.58%` joined recent survival on 1M; ~215K matching `users.about_me` on 20M, planner table-level `P_any` ~11.2%).
- Includes `default.sql` alongside forced `lazy_topk.sql` and `rank_join.sql` variants.

## Variant Omissions

- Native PostgreSQL (`postgres.sql`) is omitted for the same reason as `../join_left_disjunctive_00.8pct/README.md`.
