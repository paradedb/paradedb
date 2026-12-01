# Posts Ordered by Vector Distance, Filtered by Users, Query Correlation

- Join: `stackoverflow_posts` -> `users`
- Description: The filter of `vector_join_posts_users_medium_selectivity`, with two other query vectors. The selectivity is the same in each variant. Only the share of the nearest posts that pass the filter changes.

## Query Info (statistics from the 20M dataset)

- `users.reputation > 10000`: 24,664 / 2,261,291 users (1.09%), 6,290,450 / 20,020,129 posts (31.42%).
- The over-fetch factor of each variant is not measured yet. `benchmarks/stackoverflow/README.md` has the query that measures it.

## Variants

- `expert_query.sql`: a question on the C++ standard. Users with a high reputation are expected to own more of its neighbors.
- `beginner_query.sql`: a homework question from a new programmer. Users with a high reputation are expected to own fewer of its neighbors.
