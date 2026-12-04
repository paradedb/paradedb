# Comments Ordered by Vector Distance, Filtered by Posts, Chunk Deduplication

- Join: `comments` -> `stackoverflow_posts`
- Description: The 400 nearest comments on posts with a score of 10 or more, grouped into the 100 nearest posts. The join runs with `LIMIT 400` and not with the limit of the result.

## Query Info (statistics from the 20M dataset)

- `stackoverflow_posts.score >= 10`: 663,171 / 20,020,129 posts (3.31%), 1,958,995 / 29,021,600 comments (6.75%).

## Variants

- `inner.sql`: `JOIN` on the integer key.
- `semi.sql`: `IN (SELECT ...)` on the integer key.
- `inner_uuid.sql`: `JOIN` on the UUID key.
