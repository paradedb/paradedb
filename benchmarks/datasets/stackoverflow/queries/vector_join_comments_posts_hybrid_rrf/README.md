# Hybrid Search with Reciprocal Rank Fusion over Posts and Comments

- Join: `comments` -> `stackoverflow_posts`
- Description: The retrieval query of a RAG application over a normalized schema. Posts are the documents and comments are their chunks. A lexical Top 100 on posts and a semantic Top 100 on comments are fused with reciprocal rank fusion. The semantic side takes the 400 nearest comments on posts that pass the filter, and groups them by post. Both sides search for the same question, and the lexical side matches it on `title` or `body`.

## Query Info (statistics from the 20M dataset)

- Broad filter, `post_type_id = 2 AND score <= 0`: 4,958,701 / 20,020,129 posts (24.77%), 4,399,063 / 29,021,600 comments (15.16%).
- Narrow filter, `score >= 10`: 663,171 posts (3.31%), 1,958,995 comments (6.75%).

The posts that pass the broad filter have fewer comments than the average post, and the posts that pass the narrow filter have more.

## Variants

The variants cross two key types with two filters. Two variants that differ in one of them show what it costs.

- `default.sql`: integer keys, broad filter. The filter keeps more than `paradedb.rank_join_unscored_selectivity_threshold` (8%) of the posts, so `RankJoinRule` can run the semantic side as a `RankJoinExec`.
- `narrow.sql`: integer keys, narrow filter. The filter keeps less than 8% of the posts, so `RankJoinRule` runs the semantic side as a `HashJoinExec` that sends the keys of the posts to the comments scan as a dynamic filter.
- `uuid.sql`: UUID keys, broad filter. This is the query of a schema with UUID primary keys. The join is on `post_uuid`, a distance tie on the comments is broken by `comment_uuid`, and both sides return `post_uuid`. The index keeps a UUID as a string in a term dictionary, so a `RankJoinExec` looks up the post keys in that dictionary, and the vector scan reads the tie-breaker from one.
- `uuid_narrow.sql`: UUID keys, narrow filter. To build its hash table, the `HashJoinExec` reads the `post_uuid` string of each post that passes the filter.

A production profile of this query shape with UUID keys spent most of its time in these string key paths, under both join strategies.
