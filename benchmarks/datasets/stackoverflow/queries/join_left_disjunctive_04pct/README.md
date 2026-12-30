# Left Join Disjunctive Recency Search (~4% Survival)

- Join: `stackoverflow_posts LEFT JOIN users` on `u.id = p.owner_user_id`
- Description: Unified search box over a normalized parent-child schema with a nullable foreign key (`owner_user_id`), recent date filter (`p.creation_date >= '2015-01-01'`), and recency sort (`ORDER BY p.creation_date DESC LIMIT 20`), projecting only left-table columns. Models the middle-selectivity crossover tier of issue #8085 where right-side matches exceed `paradedb.hash_join_inlist_max_distinct_values` (`5,000`) and `paradedb.rank_join_min_rows` (`10,000`) while combined survival stays below `paradedb.rank_join_unscored_selectivity_threshold` (`0.08`), tracking the crossover between `RightMark` `HashJoinExec` (`lazy_sort` + `HashTableLookupExpr` / `TermPredicateQuery` disjunctive pushdown) and `LeftMark` `RankJoinExec`.

## Query Info

- `p.creation_date >= '2015-01-01'`: 258,048 / 1,032,192 posts on 1M (~25.0%); ~5.40M / 20.02M (~27.0%) on 20M.
- `p.title ||| 'python'`: ~1.12% of recent posts on 1M (~170K / 0.85% overall on 20M).
- `u.about_me ||| 'python' OR u.display_name ||| 'python'`: 8,426 `about_me` + 31 `display_name` users on 1M (~2.08%); ~24K `about_me` users on 20M (~1.07%, `> 5,000` `InList` cap and `> 10,000` `rank_join_min_rows`).
- Combined recent survival `P_any`: 11,479 / 258,048 (~4.45% on 1M; planner table-level `P_any` ~2.2% on 20M, `< 0.08`).
- Includes `default.sql` alongside forced `lazy_topk.sql` and `rank_join.sql` variants.

## Variant Omissions

- Native PostgreSQL (`postgres.sql`) is omitted for the same reason as `../join_left_disjunctive_00.8pct/README.md`.
