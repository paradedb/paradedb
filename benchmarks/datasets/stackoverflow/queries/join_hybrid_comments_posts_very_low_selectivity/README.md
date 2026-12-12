# Hybrid Search over Posts and Comments, Very Low Selectivity

- Join: `comments` -> `stackoverflow_posts`
- Description: The query of `join_hybrid_comments_posts_low_selectivity` with a broad filter (`p.score >= 1`, ~55% of posts), modeling a high-survival filter (such as status, visibility, or language) where `RankJoinExec` avoids scanning and broadcasting a large build-side hash table.

## Query Info (statistics from the 20M dataset)

- `score >= 1`: ~10.95M of 20.02M posts (~54.9%).
- Runs with default planner heuristics (`rrf.sql`); see `join_top_k_vector_chunked_*` for forced `lazy_topk`, `two_pass`, and `rank_join` comparisons without the `lexical` CTE.
