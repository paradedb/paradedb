# Hybrid Search with Reciprocal Rank Fusion over Posts and Comments

- Join: `comments` -> `stackoverflow_posts`
- Description: A lexical Top 100 on post titles and a semantic Top 100 on comments, fused with reciprocal rank fusion. The semantic side takes the 400 nearest comments on posts that pass the same filter, and groups them by post.

## Query Info (statistics from the 20M dataset)

- `stackoverflow_posts.creation_date >= '2013-01-01'`: 12,448,586 / 20,020,129 posts (62.18%), 19,321,634 / 29,021,600 comments (66.58%).
- `stackoverflow_posts.title ||| 'merge pandas dataframes'` with the date filter: 22,178 posts.
