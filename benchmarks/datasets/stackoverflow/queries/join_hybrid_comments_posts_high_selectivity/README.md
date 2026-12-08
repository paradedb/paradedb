# Hybrid Search over Posts and Comments, High Selectivity

- Join: `comments` -> `stackoverflow_posts`
- Description: The query of `join_hybrid_comments_posts_low_selectivity` with a narrow filter. Less than `paradedb.rank_join_unscored_selectivity_threshold` (8%) of the posts pass the filter, so `RankJoinRule` runs the semantic side as a `HashJoinExec` that sends the keys of the posts to the comments scan as a dynamic filter.

## Query Info (statistics from the 20M dataset)

- `score >= 10`: 663,171 / 20,020,129 posts (3.31%), 1,958,995 / 29,021,600 comments (6.75%). The posts that pass have more comments than the average post. Under the database convention, this narrow filter has high selectivity.
- The [over-fetch factor](../../../../stackoverflow/README.md#measure-how-hard-a-query-is) of the semantic side is 5,837. A filter that is independent of the query vector has 5,926.
