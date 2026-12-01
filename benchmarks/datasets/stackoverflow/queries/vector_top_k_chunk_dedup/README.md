# Vector Top K with Chunk Deduplication (Single Table)

- Join: None
- Description: The 400 nearest comments, grouped into the 100 nearest posts. A document search over chunks takes more chunks than it returns documents, because several chunks of one document can rank high. This is the single-table reference for `vector_join_comments_posts_chunk_dedup`.

## Query Info (statistics from the 20M dataset)

- `comments`: 29,021,600 rows on 9,916,515 posts.
