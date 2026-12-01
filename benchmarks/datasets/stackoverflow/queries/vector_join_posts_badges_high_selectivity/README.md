# Posts Ordered by Vector Distance, Filtered by Badges, High Selectivity

- Join: `stackoverflow_posts` -> `badges`
- Description: The 10 nearest posts whose owner holds a rare badge. A badge row grants access to every post of its user, like a row of an access control list.

## Query Info (statistics from the 20M dataset)

- `badges.name === 'Legendary'`: 287 / 29,412,599 badges, on 287 users. The count is below `paradedb.hash_join_inlist_max_distinct_values` (5,000), the limit for an `InList` join filter.
- 810,485 / 20,020,129 posts (4.05%) pass the join.

## Variants

- `semi.sql`: `IN (SELECT ...)` on the integer key.
- `semi_uuid.sql`: `IN (SELECT ...)` on the UUID key.
