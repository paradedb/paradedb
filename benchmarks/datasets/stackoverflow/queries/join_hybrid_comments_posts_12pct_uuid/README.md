# Hybrid Search over Posts and Comments (~12% Selectivity, UUID Join Key)

- Join: `comments` -> `stackoverflow_posts` on `post_uuid`
- Description: The query of `join_hybrid_comments_posts_12pct` with UUID keys (`post_uuid` join key, group key, and tie-breaker).

## Query Info (statistics from the 20M dataset)

- `score >= 4`: ~2.44M of 20.02M posts (~12.4%).
- Because `vector_by_join_key` partitions by integer keys, this query is non-co-partitioned on all three vector layouts and measures the ~12% selectivity crossover between `RankJoinExec` and broadcast `HashJoinExec` with UUID keys.
