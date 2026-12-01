# Comments Ordered by Vector Distance, Filtered by Posts, Medium Selectivity

- Join: `comments` -> `stackoverflow_posts`
- Description: The 20 nearest comments on posts with a score of 10 or more.

## Query Info (statistics from the 20M dataset)

- `stackoverflow_posts.score >= 10`: 663,171 / 20,020,129 posts (3.31%). The count is above `paradedb.hash_join_inlist_max_distinct_values` (5,000), the limit for an `InList` join filter, and its share is below `paradedb.rank_join_unscored_selectivity_threshold` (8%).
- 1,958,995 / 29,021,600 comments (6.75%) pass the join.

## Variants

- `inner.sql`: `JOIN` on the integer key.
- `semi.sql`: `IN (SELECT ...)` on the integer key.
- `inner_uuid.sql`: `JOIN` on the UUID key.
