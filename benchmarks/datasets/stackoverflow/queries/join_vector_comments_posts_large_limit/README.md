# Chunked Vector Join with Large Over-Fetch Limit

- Join: `comments` -> `stackoverflow_posts`
- Description: Chunked RAG retrieval that over-fetches 2,000 comment chunks matching `p.score >= 10` before grouping by `post_id` to return the top 200 distinct posts. Because `LIMIT 2000` exceeds `MAX_RANK_JOIN_K` (1,000), `RankJoinRule` declines `RankJoinExec` and runs `HashJoinExec` with a `lazy_sort` probe scan.

## Query Info

- Uses the same `p.score >= 10` (~3.4% of posts, ~663K on 20M) filter as `join_hybrid_comments_posts_high_selectivity`, with `K = 2000`.
