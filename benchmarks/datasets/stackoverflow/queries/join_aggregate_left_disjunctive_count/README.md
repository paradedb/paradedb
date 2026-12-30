# Scalar COUNT(\*) on Left Join Disjunctive Search (~4% Survival)

- Join: `stackoverflow_posts LEFT JOIN users` on `u.id = p.owner_user_id`
- Description: Companion scalar `COUNT(*)` for the paginated recency search in `join_left_disjunctive_04pct` (modeling total-count queries emitted alongside paginated views, e.g. by PostGraphile). Isolates issue #8085's visibility-barrier (`LeftMark => Partial(1)`, `RightMark => Partial(0)`) and logical `LeftMark` lowering (eliminating the full 2.26M-row `ScanMode::Tagged` scan on `users` in favor of ~24K `ScanMode::Standard` matches, on both hash-partitioned/broadcast and range co-partitioned plans) without `LIMIT K` / `RankJoin` / `lazy_sort`.

## Query Info

- `p.creation_date >= '2015-01-01'`: 258,048 / 1,032,192 posts on 1M (~25.0%); ~5.40M / 20.02M (~27.0%) on 20M.
- `p.title ||| 'python'`: ~1.12% of recent posts on 1M (~170K / 0.85% overall on 20M).
- `u.about_me ||| 'python' OR u.display_name ||| 'python'`: 8,426 `about_me` + 31 `display_name` users on 1M (~2.08%); ~24K `about_me` users on 20M (~1.07%).
- Combined recent survival `P_any`: 11,479 / 258,048 (~4.45% on 1M).
- Both variants carry `-- @mvcc_sensitive` so dirty-heap runs also measure `LeftMark` / `RightMark` partial visibility barriers.

## Comparison Strategy

Native PostgreSQL aggregation atop GIN indexes and `basescan.sql` are omitted for the same reasons as `../join_aggregate_disjunctive_count/README.md`.
