# Vector Top K on Comments

- Join: None
- Description: The 400 nearest comments to the question of `vector_join_comments_posts_hybrid_rrf`, with no filter. This is the vector scan of the semantic side of that query, without the join and the filter. When a variant of that query gets slower, this query shows whether the vector scan alone got slower too.

## Query Info (statistics from the 20M dataset)

- `comments`: 29,021,600 rows.
