# Chunked Vector Top K with Low Selectivity

This query asks the vector index for 400 comments from qualifying posts, then ranks up to 100 distinct posts by their closest comment among those candidates. It uses the post-to-user join and the `code developer` full-text predicates on both post bodies and author profiles from `join_top_k_score_desc_low_selectivity`.

`grouped.sql` runs the grouped form, `GROUP BY c.post_id ORDER BY MIN(distance) LIMIT 100`, with `paradedb.enable_vector_distinct_pushdown` on: the vector index returns the nearest qualifying posts, one comment each, with no candidate cap.
