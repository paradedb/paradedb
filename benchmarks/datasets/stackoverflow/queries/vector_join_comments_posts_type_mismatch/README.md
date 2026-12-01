# Comments Ordered by Vector Distance, Filtered by Posts, Type Mismatch

- Join: `comments` -> `stackoverflow_posts`
- Description: The 20 nearest comments on answers with no positive score. These posts get fewer comments than the average post, so the share of comments is lower than the share of posts.

## Query Info (statistics from the 20M dataset)

- `post_type_id = 2 AND score <= 0`: 4,958,701 / 20,020,129 posts (24.77%). The share is above `paradedb.rank_join_unscored_selectivity_threshold` (8%).
- 4,399,063 / 29,021,600 comments (15.16%) pass the join.

## Variants

- `inner.sql`: `JOIN` on the integer key.
