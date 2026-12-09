# Hybrid Search over Posts and Comments, High Selectivity (UUID Join Key)

- Join: `comments` -> `stackoverflow_posts` on `post_uuid`
- Description: The query of `join_hybrid_comments_posts_high_selectivity` with UUID keys, as in a schema with UUID primary keys. `comment_uuid` breaks a distance tie. To build its hash table, the `HashJoinExec` reads the `post_uuid` string of each post that passes the filter. A production profile of this query shape spent most of its time in this string key path.

## Query Info (statistics from the 20M dataset)

- The filter and its over-fetch factor are the same as in `join_hybrid_comments_posts_high_selectivity`.
- `vector_by_join_key` partitions by the integer keys. So on that layout, this query joins on a key that is not the partition key.
