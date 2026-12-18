# Left Join Disjunctive Recency Search (~29% Survival)

- Join: `stackoverflow_posts LEFT JOIN users` on `u.id = p.owner_user_id`
- Description: Unified search box over a normalized parent-child schema where a broad profile search matches many right-table rows (`users`) and relatively few left-table rows (`stackoverflow_posts`), bringing `P_any` above `paradedb.rank_join_unscored_selectivity_threshold` (`0.08`). Because `p_tag` is false for ~98% of recent posts, `LeftMark` `RankJoinExec` exercises `RA` probes into `users` and skipping `RA` when `p.owner_user_id IS NULL`, while avoiding building a ~215K-row hash table over `users` upfront (which `lazy_topk.sql` pays).

## Query Info

- `p.creation_date >= '2015-01-01'`: 258,048 / 1,032,192 posts on 1M (~25.0%); ~5.40M / 20.02M (~27.0%) on 20M.
- `p.title ||| 'code developer software engineer web programming work years'`: ~1.86% of recent posts on 1M.
- `u.about_me ||| '...' OR u.display_name ||| '...'`: 77,315 `about_me` + 652 `display_name` users on 1M (~19.0%); ~215K `about_me` users on 20M (~9.50%, `> 0.08` despite `users.about_me` being 81.5% `NULL` on 20M).
- Combined recent survival `P_any`: 73,747 / 258,048 (~28.58% on 1M, ~94% driven by `users`; planner table-level `P_any` ~11.2% on 20M, `> 0.08`).
- Includes `default.sql` alongside forced `lazy_topk.sql` and `rank_join.sql` variants.

## Variant Omissions

- Native PostgreSQL (`postgres.sql`) is omitted for the same reason as `../join_left_disjunctive_00.8pct/README.md`.
