# Posts Ordered by Vector Distance, Filtered by Badges, Medium Selectivity

- Join: `stackoverflow_posts` -> `badges`
- Description: The 10 nearest posts whose owner holds a common badge. A user can hold the badge more than once, so the build side has duplicate join keys.

## Query Info (statistics from the 20M dataset)

- `badges.name === 'Guru'`: 166,495 / 29,412,599 badges (0.57%), on 59,854 users. The count is above `paradedb.hash_join_inlist_max_distinct_values` (5,000), the limit for an `InList` join filter, and its share is below `paradedb.rank_join_unscored_selectivity_threshold` (8%).
- 6,957,324 / 20,020,129 posts (34.75%) pass the join.

## Variants

- `semi.sql`: `IN (SELECT ...)` on the integer key.
- `semi_uuid.sql`: `IN (SELECT ...)` on the UUID key.
