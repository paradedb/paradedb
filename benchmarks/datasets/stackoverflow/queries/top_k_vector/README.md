# Vector Top K on Comments

- Join: None
- Description: The 400 nearest comments to the question of the `join_hybrid_comments_posts_*` queries, with no filter. This is the vector scan of their semantic side, without the join and the filter. When one of those queries gets slower, this query shows whether the vector scan alone got slower too.

## Query Info (statistics from the 20M dataset)

- `comments`: 29,021,600 rows.
