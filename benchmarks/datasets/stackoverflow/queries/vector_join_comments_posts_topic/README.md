# Comments Ordered by Vector Distance, Filtered by Posts, Topic Correlation

- Join: `comments` -> `stackoverflow_posts`
- Description: The 20 nearest comments on posts with `python` or `pandas` in the title, for two query vectors. The selectivity is the same in each variant. Only the share of the nearest comments that pass the filter changes. `vector_join_comments_posts_medium_selectivity` is the reference with a filter that has no topic.

## Query Info (statistics from the 20M dataset)

- `stackoverflow_posts.title ||| 'python pandas'`: 181,737 / 20,020,129 posts (0.91%). The count is above `paradedb.hash_join_inlist_max_distinct_values` (5,000), the limit for an `InList` join filter, and its share is below `paradedb.rank_join_unscored_selectivity_threshold` (8%).
- 360,038 / 29,021,600 comments (1.24%) pass the join.
- The over-fetch factor of each variant is not measured yet. `benchmarks/stackoverflow/README.md` has the query that measures it.

## Variants

- `matched.sql`: a pandas question.
- `mismatched.sql`: a CSS question.
