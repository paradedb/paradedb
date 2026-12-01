# Comments Ordered by Vector Distance, Filtered by Posts, High Selectivity

- Join: `comments` -> `stackoverflow_posts`
- Description: The 20 nearest comments on posts with a very high score. A comment is a chunk and its post is the document.

## Query Info (statistics from the 20M dataset)

- `stackoverflow_posts.score >= 500`: 2,349 / 20,020,129 posts (0.012%). The count is below `paradedb.hash_join_inlist_max_distinct_values` (5,000), the limit for an `InList` join filter.
- 26,708 / 29,021,600 comments (0.092%) pass the join.

## Variants

- `inner.sql`: `JOIN` on the integer key.
- `semi.sql`: `IN (SELECT ...)` on the integer key.
- `inner_uuid.sql`: `JOIN` on the UUID key.
