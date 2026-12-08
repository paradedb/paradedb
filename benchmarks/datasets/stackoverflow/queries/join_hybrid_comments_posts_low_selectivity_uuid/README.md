# Hybrid Search over Posts and Comments, Low Selectivity (UUID Join Key)

- Join: `comments` -> `stackoverflow_posts` on `post_uuid`
- Description: The query of `join_hybrid_comments_posts_low_selectivity` with UUID keys, as in a schema with UUID primary keys. `comment_uuid` breaks a distance tie. The index stores a UUID as a string in a term dictionary, so a `RankJoinExec` looks up the post keys in that dictionary, and the vector scan reads the tie-breaker from one. A production profile of this query shape spent most of its time in these string key paths.

## Query Info (statistics from the 20M dataset)

- The filter and its over-fetch factor are the same as in `join_hybrid_comments_posts_low_selectivity`.
- `vector_by_join_key` partitions by the integer keys. So on that layout, this query joins on a key that is not the partition key.
