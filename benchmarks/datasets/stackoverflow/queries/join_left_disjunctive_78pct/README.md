# Left Join Disjunctive Recency Search (~78% Users Selectivity)

- Join: `stackoverflow_posts LEFT JOIN users` on `u.id = p.owner_user_id`
- Description: Broad-selectivity tier above `join_left_disjunctive_29pct` where the right-table disjunctive arm (`u.reputation @@@ pdb.range(int4range(10, NULL, '()'))`, matching `join_permissioned_search_60pct`'s `u.reputation > 10`) matches ~1.78M `users` rows on 20M (~78.7% of `users`, well above the 1M-row build-side regime where `HashJoinExec` + `lazy_sort` pays heavy hash-table build/broadcast costs while `LeftMark` `RankJoinExec` resolves `LIMIT 20` in a single `RA` probe).

## Query Info

- `p.creation_date >= '2015-01-01'`: 258,048 / 1,032,192 posts on 1M (~25.0%, 937 with `owner_user_id IS NULL`); ~5.40M / 20.02M (~27.0%) on 20M.
- `p.title ||| 'python'`: 2,879 / 258,048 recent posts on 1M (~1.12%; ~170K / 0.85% overall on 20M), keeping the left arm narrow so `LeftMark` `RankJoinExec` primarily exercises `RA` probes (plus `NULL` FK skipping) rather than short-circuiting every row on the left arm.
- `u.reputation @@@ pdb.range(int4range(10, NULL, '()'))`: 375,859 / 405,966 users on 1M (~92.58%); ~1.78M / 2.26M users on 20M (~78.7%, well above `paradedb.rank_join_unscored_selectivity_threshold = 0.08`).
- Combined recent survival `P_any`: 240,522 / 258,048 (~93.21% on 1M; ~79% planner table-level `P_any` on 20M).
- Includes `default.sql` alongside forced `lazy_topk.sql` and `rank_join.sql` variants.

## Variant Omissions

- Native PostgreSQL (`postgres.sql`) is omitted for the same reason as `../join_left_disjunctive_00.8pct/README.md`.
