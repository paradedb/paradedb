# Posts Ordered by Vector Distance, Filtered by Comments, Medium Selectivity

- Join: `stackoverflow_posts` -> `comments`
- Description: The 10 nearest posts that have a comment with a score of 5 or more. A post can have several such comments, so the build side has duplicate join keys.

## Query Info (statistics from the 20M dataset)

- `comments.score >= 5`: 344,885 / 29,021,600 comments (1.19%), on 267,228 posts (1.33%). The count is above `paradedb.hash_join_inlist_max_distinct_values` (5,000), the limit for an `InList` join filter, and its share is below `paradedb.rank_join_unscored_selectivity_threshold` (8%).

## Variants

- `semi.sql`: `IN (SELECT ...)` on the integer key.
