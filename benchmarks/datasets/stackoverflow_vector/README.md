# Stack Overflow Vector Benchmark Suite

This directory contains the schema, index layouts, and queries for benchmarking ParadeDB vector search on the Stack Overflow dataset. The heap has the `stackoverflow_posts` and `comments` rows of the `stackoverflow` dataset, each with an `embedding`. The vector layouts have a dataset of their own, so the `stackoverflow` heap has no embeddings.

## Index Layouts

ParadeDB allows one index per table, so each layout is a separate `--index` over the same heap:

| `--index`              | `stackoverflow_posts` and `comments` |
| ---------------------- | ------------------------------------ |
| `vector_by_join_key`   | partitioned by join key              |
| `vector_by_embedding`  | partitioned by `embedding`           |
| `vector_unpartitioned` | no partition key                     |

Each layout has its own index cache entry and its own runner. So a cache hit skips the index build, and the three layouts run at the same time.

A layout indexes only the columns that the queries read. `vector_by_embedding` is what an index with a vector field gets when `partition_by` is not set. The three layouts run the same queries, so a difference between them comes from the layout.

The layouts use the index options of the HN and Cohere vector suites: eight segments and `vector_router_quantization = true`. `vector_by_join_key` has 32 segments, the count that [the docs](../../../docs/operate/performance-tuning/reads.mdx) recommend for a partitioned join with eight workers.

## Queries

- `vector_join_comments_posts_hybrid_rrf`: the hybrid search query of a RAG application, with posts as documents and comments as chunks.
- `vector_top_k`: the vector scan of that query alone, with no join and no filter.

Each query has a `README.md` that says why it is in the suite. A new query needs the same: a workload that it models, and a code path that the other queries do not measure.

The queries set the vector search settings of the HN suite, so the two suites search the same way.

The planner picks `RankJoinExec` or a `HashJoinExec` from its own estimates. The benchmark log has the `EXPLAIN ANALYZE` output of each query.

The selectivity of a filter does not say how hard a filtered vector query is. The over-fetch factor does, see [benchmarks/stackoverflow/README.md](../../stackoverflow/README.md).

The query vectors come from `query_fixtures.sql`. See [benchmarks/stackoverflow/README.md](../../stackoverflow/README.md) for the embeddings and the query vectors.

A vector search is approximate, so a latency is only comparable at the same recall. The queries are `-- @recall_tuned`: each one reports its recall, and runs again at the probe budgets that reach a recall of 0.90, 0.95 and 0.99. The ground truth is the same query with every list probed. At `1m`, that run returned the exact top 400 of `vector_top_k`.
