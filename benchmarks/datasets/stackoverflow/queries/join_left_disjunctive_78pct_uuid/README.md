# Left Join Disjunctive Recency Search (~78% Users Selectivity, UUID Join Key)

- Join: `stackoverflow_posts LEFT JOIN users` over unpartitioned full-entropy `UUID` keys (`u.user_uuid = p.owner_user_uuid`, with a `UNIQUE` index on `users.user_uuid` mirroring `users.id`)
- Description: UUID join-key mirror of `join_left_disjunctive_78pct`, benchmarking `LeftMark` `RankJoinExec` single-probe UUID `RA` lookups against broadcasting and building a ~1.78M-row UUID hash table in `lazy_topk.sql` (above the 1M-row string/bytes build threshold from #7996).

## Query Info

- Same predicates and selectivities as `../join_left_disjunctive_78pct/README.md` (`240,522 / 258,048` / ~93.21% joined recent survival and ~92.58% of `users` on 1M; ~1.78M / ~78.7% of `users` on 20M).
- Includes `default.sql` alongside forced `lazy_topk.sql` and `rank_join.sql` variants.

## Variant Omissions

- Native PostgreSQL (`postgres.sql`) is omitted for the same reason as `../join_left_disjunctive_00.8pct/README.md`.
