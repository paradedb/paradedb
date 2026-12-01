# Vector Top K (Single Table)

- Join: None
- Description: The 10 nearest posts to the query vector, with no filter. This is the reference for every filtered and joined query on `stackoverflow_posts`.

## Query Info (statistics from the 20M dataset)

- `stackoverflow_posts`: 20,020,129 rows. A post with no text has no embedding and is never returned.
