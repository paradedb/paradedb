# Posts Ordered by Vector Distance, Filtered by Comments, High Selectivity

- Join: `stackoverflow_posts` -> `comments`
- Description: The 10 nearest posts that have a comment with a very high score. The vector is on the parent and the filter is on the child.

## Query Info (statistics from the 20M dataset)

- `comments.score >= 100`: 2,815 / 29,021,600 comments, on 2,518 posts (0.013%). The count is below `paradedb.hash_join_inlist_max_distinct_values` (5,000), the limit for an `InList` join filter.

## Variants

- `semi.sql`: `IN (SELECT ...)` on the integer key.
