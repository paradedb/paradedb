# Vector Top K with a Filter, High Selectivity (Single Table)

- Join: None
- Description: The 10 nearest posts among the most viewed posts. This is the single-table reference for the joins that keep a very small share of the posts.

## Query Info (statistics from the 20M dataset)

- `view_count >= 100000`: 9,600 / 20,020,129 posts (0.048%).
