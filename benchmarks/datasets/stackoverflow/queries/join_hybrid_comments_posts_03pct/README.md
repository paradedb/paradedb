# Hybrid Search over Posts and Comments (~3% Selectivity)

- Join: `comments` -> `stackoverflow_posts`
- Description: The query of `join_hybrid_comments_posts_25pct` with a narrow filter. Less than `paradedb.vector_rank_join_unscored_selectivity_threshold` (40%) of the posts pass the filter, so `VectorDistinctRule` (via `RankJoinRule`'s heuristics) runs the semantic side as a `HashJoinExec` that sends the keys of the posts to the comments scan as a dynamic filter.

## Query Info (statistics from the 20M dataset)

- `score >= 10`: ~0.7M of 20M posts (~3%), ~2M of 29M comments (~7%). The posts that pass have more comments than the average post. Under the database convention, this narrow filter has high selectivity.
- The [over-fetch factor](../../../../stackoverflow/README.md#measure-how-hard-a-query-is) of the semantic side is ~5,800. A filter that is independent of the query vector has ~5,900.
