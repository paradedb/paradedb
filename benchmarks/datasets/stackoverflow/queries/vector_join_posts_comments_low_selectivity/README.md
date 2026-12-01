# Posts Ordered by Vector Distance, Filtered by Comments, Low Selectivity

- Join: `stackoverflow_posts` -> `comments`
- Description: The 10 nearest posts that have a comment with a positive score.

## Query Info (statistics from the 20M dataset)

- `comments.score >= 1`: 4,985,758 / 29,021,600 comments (17.18%), on 3,341,326 posts (16.69%). The share is above `paradedb.rank_join_unscored_selectivity_threshold` (8%).

## Variants

- `semi.sql`: `IN (SELECT ...)` on the integer key.
