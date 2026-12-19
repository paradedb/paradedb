# Scalar COUNT(\*) on Left Join Disjunctive Search (~4% Survival, UUID Join Key)

- Join: `stackoverflow_posts LEFT JOIN users` over unpartitioned full-entropy `UUID` keys (`u.user_uuid = p.owner_user_uuid`, with a `UNIQUE` index on `users.user_uuid` mirroring `users.id`)
- Description: UUID join-key mirror of `join_aggregate_left_disjunctive_count`, benchmarking scalar `COUNT(*)` over `LEFT JOIN` + cross-table `OR` (and `LeftMark` / `RightMark` partial visibility barriers via `-- @mvcc_sensitive`) on unpartitioned UUID join keys.

## Query Info

- Same predicates and selectivities as `../join_aggregate_left_disjunctive_count/README.md` (`~4.45%` joined recent survival on 1M; ~24K matching `users.about_me` on 20M).

## Variant Omissions

- `range_partitioned.sql` is omitted because the BM25 indexes are not range-partitioned on the UUID columns.
- Native PostgreSQL and `basescan.sql` are omitted for the same reasons as `../join_aggregate_disjunctive_count/README.md`.
