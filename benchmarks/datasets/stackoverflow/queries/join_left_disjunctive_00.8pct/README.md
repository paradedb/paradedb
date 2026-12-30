# Left Join Disjunctive Recency Search (~0.8% Survival)

- Join: `stackoverflow_posts LEFT JOIN users` on `u.id = p.owner_user_id`
- Description: Unified search box over a normalized parent-child schema with a nullable foreign key (`owner_user_id`), filtered by a recent date window (`p.creation_date >= '2015-01-01'`) and sorted by recency (`ORDER BY p.creation_date DESC LIMIT 20`), projecting only preserved left-table columns. Models the narrow/selective tier of issue #8085 where both sides have low selectivity and the right build side stays below `paradedb.hash_join_inlist_max_distinct_values` (`5,000`), exercising `RightMark` `HashJoinExec` + `lazy_sort` + `InList` (`BitsetFromPostings`) disjunctive dynamic filter pushdown once `LeftMark` / `RightMark` support lands.

## Query Info

- `p.creation_date >= '2015-01-01'`: 258,048 / 1,032,192 posts on 1M (~25.0%, 937 with `owner_user_id IS NULL`); ~5.40M / 20.02M (~27.0%) on 20M.
- `p.title ||| 'security'`: ~0.10% of recent posts on 1M (~16K overall on 20M).
- `u.about_me ||| 'security' OR u.display_name ||| 'security'`: 1,628 `about_me` + 4 `display_name` users on 1M (~0.40%); 4,577 `about_me` users on 20M (~0.20%, `< 5,000` `InList` cap).
- Combined recent survival `P_any`: 2,008 / 258,048 (~0.78% on 1M; planner table-level `P_any` ~0.30% on 20M, well below `paradedb.rank_join_unscored_selectivity_threshold = 0.08`).
- Includes `default.sql` and forced `lazy_topk.sql`.

## Variant Omissions

- Forced `rank_join.sql` is omitted because `RankJoinRule` intentionally declines `RankJoinExec` at ~0.3-0.8% survival (matching `join_permissioned_search_00.2pct`).
- Native PostgreSQL (`postgres.sql`) is omitted because a cross-table `OR` over `LEFT JOIN` cannot drive both sides from GIN indexes without a multi-branch `UNION` rewrite.
