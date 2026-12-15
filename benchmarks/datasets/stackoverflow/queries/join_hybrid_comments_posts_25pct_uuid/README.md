# Hybrid Search over Posts and Comments (~25% Selectivity, UUID Join Key)

- Join: `comments` -> `stackoverflow_posts` on `post_uuid`
- Description: The query of `join_hybrid_comments_posts_25pct` with UUID keys, as in a schema with UUID primary keys. `post_uuid` is the join key, distinct group key (`distinct_by=post_uuid`), and tie-breaker. The index stores a UUID as a string in a term dictionary, so the distinct vector scan and join operate on string keys. A production profile of this query shape spent most of its time in these string key paths.

## Query Info (statistics from the 20M dataset)

- The filter and its over-fetch factor are the same as in `join_hybrid_comments_posts_25pct`.
- `vector_by_join_key` partitions by the integer keys. So on that layout, this query joins on a key that is not the partition key.
