# Posts Ordered by Vector Distance, Filtered by Users, High Selectivity

- Join: `stackoverflow_posts` -> `users`
- Description: The 10 nearest posts whose owner matches a narrow text filter.

## Query Info (statistics from the 20M dataset)

- `users.about_me ||| 'security'`: 4,577 / 2,261,291 users (0.20%). The count is below `paradedb.hash_join_inlist_max_distinct_values` (5,000), the limit for an `InList` join filter.
- 6,506 / 20,020,129 posts (0.03%) pass the join.

## Variants

- `inner.sql`: `JOIN` on the integer key.
- `semi.sql`: `IN (SELECT ...)` on the integer key.
- `inner_uuid.sql`: `JOIN` on the UUID key.
