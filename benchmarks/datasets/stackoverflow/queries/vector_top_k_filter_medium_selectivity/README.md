# Vector Top K with a Filter, Medium Selectivity (Single Table)

- Join: None
- Description: The 10 nearest posts among the posts with a score of 10 or more. This is the single-table reference for the joins that keep a few percent of the posts.

## Query Info (statistics from the 20M dataset)

- `score >= 10`: 663,171 / 20,020,129 posts (3.31%).
