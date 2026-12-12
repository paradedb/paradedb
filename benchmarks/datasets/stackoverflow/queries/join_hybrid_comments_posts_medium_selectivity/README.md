# Hybrid Search over Posts and Comments, Medium Selectivity

- Join: `comments` -> `stackoverflow_posts`
- Description: The query of `join_hybrid_comments_posts_low_selectivity` with an intermediate filter (`p.score >= 4`, ~12% of posts) that sits below `paradedb.vector_rank_join_unscored_selectivity_threshold` (40%) on INT keys and above the large string-key cap (`paradedb.rank_join_unscored_selectivity_threshold`, 8%) on 20M UUID keys, filling the selectivity gap between `high_selectivity` (~3%) and `low_selectivity` (~25%).

## Query Info (statistics from the 20M dataset)

- `score >= 4`: ~2.44M of 20.02M posts (~12.4%).
- Tests the boundary where `RankJoinRule` transitions between `HashJoinExec` probe plans and `RankJoinExec` across co-partitioned (`vector_by_join_key`) and non-co-partitioned (`vector_by_embedding`, `vector_unpartitioned`) layouts.
