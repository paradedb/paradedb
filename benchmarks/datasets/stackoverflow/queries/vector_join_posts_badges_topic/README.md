# Posts Ordered by Vector Distance, Filtered by Badges, Topic Correlation

- Join: `stackoverflow_posts` -> `badges`
- Description: The 10 nearest posts whose owner holds the `python` tag badge, for two query vectors. The holders of the badge write mostly about Python.

## Query Info (statistics from the 20M dataset)

- `badges.name === 'python'`: 8,673 / 29,412,599 badges, on 6,299 users. The count is above `paradedb.hash_join_inlist_max_distinct_values` (5,000), the limit for an `InList` join filter, and its share is below `paradedb.rank_join_unscored_selectivity_threshold` (8%).
- 1,393,403 / 20,020,129 posts (6.96%) pass the join.
- The over-fetch factor of each variant is not measured yet. `benchmarks/stackoverflow/README.md` has the query that measures it.

## Variants

- `matched.sql`: a pandas question.
- `mismatched.sql`: a CSS question.
