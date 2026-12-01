# Posts Ordered by Vector Distance, Filtered by Users, Medium Selectivity

- Join: `stackoverflow_posts` -> `users`
- Description: The 10 nearest posts whose owner has a high reputation. Few users match, but they own a large share of the posts.

## Query Info (statistics from the 20M dataset)

- `users.reputation > 10000`: 24,664 / 2,261,291 users (1.09%). The count is above `paradedb.hash_join_inlist_max_distinct_values` (5,000), the limit for an `InList` join filter, and its share is below `paradedb.rank_join_unscored_selectivity_threshold` (8%).
- 6,290,450 / 20,020,129 posts (31.42%) pass the join. The share of posts is 29 times the share of users.

## Variants

- `inner.sql`: `JOIN` on the integer key.
- `semi.sql`: `IN (SELECT ...)` on the integer key.
- `inner_uuid.sql`: `JOIN` on the UUID key.
