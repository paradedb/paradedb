# Chunked Vector Top K

Each comment serves as a chunk of its parent post. This query asks the vector index for 400 comments, then ranks up to 100 distinct posts by their closest comment among those candidates. It uses the same query vector as the hybrid benchmarks.

`grouped.sql` runs the grouped form, `GROUP BY post_id ORDER BY MIN(distance) LIMIT 100`, with `paradedb.enable_vector_distinct_pushdown` on: the vector index returns the 100 nearest posts, one comment each, with no candidate cap.
