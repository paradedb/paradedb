# Posts Ordered by Vector Distance, Filtered by Users, Fanout Shortfall

- Join: `stackoverflow_posts` -> `users`
- Description: The 10 nearest posts whose owner has a low reputation. Many users match, but they own few posts. An estimate from the share of users is 6.7 times too high for the posts.

## Query Info (statistics from the 20M dataset)

- `users.reputation <= 10`: 485,556 / 2,261,291 users (21.47%). The share is above `paradedb.rank_join_unscored_selectivity_threshold` (8%).
- 639,541 / 20,020,129 posts (3.19%) pass the join.

## Variants

- `inner.sql`: `JOIN` on the integer key.
- `semi.sql`: `IN (SELECT ...)` on the integer key.
