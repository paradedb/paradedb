# Hybrid Search over Posts and Comments, Low Selectivity

- Join: `comments` -> `stackoverflow_posts`
- Description: The retrieval query of a RAG application over a normalized schema, with posts as documents and comments as their chunks. It fuses a lexical Top 100 on posts and a semantic Top 100 on comments. The semantic side takes the 400 nearest comments on posts that pass the filter, and groups them by post. Both sides search for the same question. More than `paradedb.rank_join_unscored_selectivity_threshold` (8%) of the posts pass the filter, so `RankJoinRule` can run the semantic side as a `RankJoinExec`.

## Query Info (statistics from the 20M dataset)

- `post_type_id = 2 AND score <= 0`: 4,958,701 / 20,020,129 posts (24.77%), 4,399,063 / 29,021,600 comments (15.16%). The posts that pass have fewer comments than the average post. Under the database convention, this broad filter has low selectivity.
- The [over-fetch factor](../../../../stackoverflow/README.md#measure-how-hard-a-query-is) of the semantic side is 5,031. A filter that is independent of the query vector has 2,639, so the comments that pass are farther from the query vector than other comments.
