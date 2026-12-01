# Comments Ordered by Vector Distance, Filtered by Posts, Era Correlation

- Join: `comments` -> `stackoverflow_posts`
- Description: The 20 nearest comments to a Swift question, on posts of one period. Swift came out in June 2014, so the neighbors of the query are expected to be on recent posts.

## Query Info (statistics from the 20M dataset)

- `creation_date >= '2015-01-01'`: 5,401,489 / 20,020,129 posts (26.98%), 8,390,036 / 29,021,600 comments (28.91%).
- `creation_date < '2011-01-01'`: 2,401,265 / 20,020,129 posts (11.99%), 2,666,681 / 29,021,600 comments (9.19%).
- Both shares are above `paradedb.rank_join_unscored_selectivity_threshold` (8%).
- The over-fetch factor of each variant is not measured yet. `benchmarks/stackoverflow/README.md` has the query that measures it.

## Variants

- `matched.sql`: posts from 2015 on.
- `mismatched.sql`: posts before 2011. Almost no neighbor of the query is expected to pass.
