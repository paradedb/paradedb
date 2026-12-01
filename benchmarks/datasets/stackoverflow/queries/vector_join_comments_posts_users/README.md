# Comments Ordered by Vector Distance, Filtered by Posts and Users

- Join: `comments` -> `stackoverflow_posts` -> `users`
- Description: The 20 nearest comments on questions whose owner has a high reputation. The vector is two joins away from the last filter.

## Query Info (statistics from the 20M dataset)

- `stackoverflow_posts.post_type_id = 1`: 7,657,116 / 20,020,129 posts (38.25%).
- `users.reputation > 10000`: 24,664 / 2,261,291 users (1.09%).
- 943,638 posts (4.71%) and 1,551,685 comments (5.35%) pass both joins.

## Variants

- `inner.sql`: two `JOIN`s.
- `semi.sql`: `IN (SELECT ...)` over the join of `stackoverflow_posts` and `users`.
