# Hybrid Search over Posts and Comments (~12% Selectivity)

- Join: `comments` -> `stackoverflow_posts`
- Description: The query of `join_hybrid_comments_posts_25pct` with an intermediate filter (`p.score >= 4`, ~12% of posts) that sits below `paradedb.vector_rank_join_unscored_selectivity_threshold` (40%) on INT keys and above the large string-key cap (`paradedb.rank_join_unscored_selectivity_threshold`, 8%) on 20M UUID keys, filling the selectivity gap between `join_hybrid_comments_posts_03pct` (~3%) and `join_hybrid_comments_posts_25pct` (~25%).

## Query Info (statistics from the 20M dataset)

- `score >= 4`: ~2.44M of 20.02M posts (~12.4%).
- Tests the boundary where `VectorDistinctRule` (via `RankJoinRule`'s heuristics) transitions between `HashJoinExec` probe plans and `RankJoinExec` across co-partitioned (`vector_by_join_key`) and non-co-partitioned (`vector_by_embedding`, `vector_unpartitioned`) layouts.
