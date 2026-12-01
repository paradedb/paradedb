# Comments Ordered by Vector Distance, Filtered by Posts, Low Selectivity

- Join: `comments` -> `stackoverflow_posts`
- Description: The 20 nearest comments on questions.

## Query Info (statistics from the 20M dataset)

- `stackoverflow_posts.post_type_id = 1`: 7,657,116 / 20,020,129 posts (38.25%). The share is above `paradedb.rank_join_unscored_selectivity_threshold` (8%).
- 13,464,997 / 29,021,600 comments (46.40%) pass the join.

## Variants

- `inner.sql`: `JOIN` on the integer key.
- `semi.sql`: `IN (SELECT ...)` on the integer key.
- `inner_uuid.sql`: `JOIN` on the UUID key.
