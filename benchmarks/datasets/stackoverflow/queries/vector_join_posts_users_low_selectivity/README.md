# Posts Ordered by Vector Distance, Filtered by Users, Low Selectivity

- Join: `stackoverflow_posts` -> `users`
- Description: The 10 nearest posts whose owner has a middle reputation. The share of users and the share of posts are close.

## Query Info (statistics from the 20M dataset)

- `users.reputation BETWEEN 101 AND 1000`: 571,636 / 2,261,291 users (25.28%). The share is above `paradedb.rank_join_unscored_selectivity_threshold` (8%).
- 4,042,106 / 20,020,129 posts (20.19%) pass the join.

## Variants

- `inner.sql`: `JOIN` on the integer key.
- `semi.sql`: `IN (SELECT ...)` on the integer key.
- `inner_uuid.sql`: `JOIN` on the UUID key.
