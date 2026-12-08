# Hybrid Search with Reciprocal Rank Fusion over Posts and Comments

- Join: `comments` -> `stackoverflow_posts`
- Description: The retrieval query of a RAG application over a normalized schema, with posts as documents and comments as their chunks. It fuses a lexical Top 100 on posts and a semantic Top 100 on comments with reciprocal rank fusion. The semantic side takes the 400 nearest comments on posts that pass the filter, and groups them by post. Both sides search for the same question.

## Query Info (statistics from the 20M dataset)

- Broad filter, `post_type_id = 2 AND score <= 0`: 4,958,701 / 20,020,129 posts (24.77%), 4,399,063 / 29,021,600 comments (15.16%).
- Narrow filter, `score >= 10`: 663,171 posts (3.31%), 1,958,995 comments (6.75%).

The posts that pass the broad filter have fewer comments than the average post, and the posts that pass the narrow filter have more.

The [over-fetch factors](../../../../stackoverflow/README.md#measure-how-hard-a-query-is) of the semantic side:

- Broad filter: 5,031. A filter that is independent of the query vector has 2,639, so the comments that pass are farther from the query vector than other comments.
- Narrow filter: 5,837. A filter that is independent of the query vector has 5,926.

The UUID variants use the same filters, so they have the same factors.

## Variants

The variants cross two key types with two filters. Two variants that differ in one of them show what it costs.

- `default.sql`: integer keys, broad filter. The filter keeps more than `paradedb.rank_join_unscored_selectivity_threshold` (8%) of the posts, so `RankJoinRule` can run the semantic side as a `RankJoinExec`.
- `narrow.sql`: integer keys, narrow filter. The filter keeps less than 8% of the posts, so `RankJoinRule` runs the semantic side as a `HashJoinExec` that sends the keys of the posts to the comments scan as a dynamic filter.
- `uuid.sql`: UUID keys, broad filter, as in a schema with UUID primary keys. The join is on `post_uuid`, and `comment_uuid` breaks a distance tie. The index keeps a UUID as a string in a term dictionary, so a `RankJoinExec` looks up the post keys in that dictionary, and the vector scan reads the tie-breaker from one.
- `uuid_narrow.sql`: UUID keys, narrow filter. To build its hash table, the `HashJoinExec` reads the `post_uuid` string of each post that passes the filter.

A production profile of this query shape with UUID keys spent most of its time in these string key paths, under both join strategies.

`vector_by_join_key` partitions by the integer keys. So on that layout, the UUID variants join on a key that is not the partition key.
