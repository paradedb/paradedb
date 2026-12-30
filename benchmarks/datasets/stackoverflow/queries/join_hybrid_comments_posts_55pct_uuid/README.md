# Hybrid Search over Posts and Comments (~55% Selectivity, UUID Join Key)

- Join: `comments` -> `stackoverflow_posts`
- Description: The query of `join_hybrid_comments_posts_55pct` with UUID keys (`post_uuid` join key, group key, and tie-breaker).

## Query Info (statistics from the 20M dataset)

- `score >= 1`: ~10.95M of 20.02M posts (~54.9%).
- Exercises the high-survival regime with string-encoded UUID join keys under default planner heuristics (`rrf.sql`).
