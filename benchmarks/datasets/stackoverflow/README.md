# Stack Overflow Benchmark Suite

This directory contains schemas, indexes, and queries for benchmarking ParadeDB on the Stack Overflow dataset, against best practice Postgres indexes.

## Index Layouts

ParadeDB allows one index per table, so each layout is a separate `--index` over the same heap:

| `--index`              | `stackoverflow_posts` and `comments`           | `users` and `badges` | Queries       |
| ---------------------- | ---------------------------------------------- | -------------------- | ------------- |
| `bm25`                 | text only, partitioned by join key             | partitioned by key   | `default` set |
| `vector_by_join_key`   | text and `embedding`, partitioned by join key  | no index             | `vector` set  |
| `vector_by_embedding`  | text and `embedding`, partitioned by embedding | no index             | `vector` set  |
| `vector_unpartitioned` | text and `embedding`, no partition key         | no index             | `vector` set  |

`vector_by_embedding` is what an index with a vector field gets when `partition_by` is not set. The three vector layouts run the same queries, so a difference between them comes from the layout. A vector layout indexes only the columns that the `vector` set reads.

## Vector Queries

The `vector` set has two queries:

- `vector_join_comments_posts_hybrid_rrf`: the hybrid search query of a RAG application, with posts as documents and comments as chunks.
- `vector_top_k`: the vector scan of that query alone, with no join and no filter.

Each query has a `README.md` that says why it is in the set. A new query needs the same: a workload that it models, and a code path that the other queries do not measure.

The planner picks `RankJoinExec` or a `HashJoinExec` from its own estimates. The benchmark log has the `EXPLAIN ANALYZE` output of each query.

The selectivity of a filter does not say how hard a filtered vector query is. The over-fetch factor does, see [benchmarks/stackoverflow/README.md](../../stackoverflow/README.md).

The query vectors come from `query_fixtures/vector.sql`. See [benchmarks/stackoverflow/README.md](../../stackoverflow/README.md) for the embeddings and the query vectors.

A vector search is approximate, so a latency is only comparable at the same recall. `benchmark --recall` reports the recall of each vector query against an exact run of the same query. `vector_join_comments_posts_hybrid_rrf` has no exact run, because `pdb.score` needs a ParadeDB scan.

## Comparison Strategy

Queries are split into three families with different comparison strategies:

- Top-K:
  - Single table - Measures Block-Max WAND optimizations, single-worker behavior, tiebreakers, and range filters across selectivity tiers without external baseline comparisons.
    - Note that we currently do not compare to GIN here.
  - Joins - PostgreSQL can be competitive when supported by appropriate indexes (often finding efficient nested loop join plans or early-termination paths). B-tree and GIN indexes are defined in `indexes/bm25.sql`. Highly uncompetitive PostgreSQL join baselines (such as `join_top_k_score_desc_low_selectivity/postgres.sql`, which took ~9.0 seconds per iteration and required a dedicated 410 MB GIN index on `stackoverflow_posts.body`) were omitted to keep benchmark runtimes fast; see that query directory's `README.md` for a query plan breakdown.
- Aggregates:
  - Not compared against PostgreSQL. Standard PostgreSQL aggregates over GIN full-text indexes require scanning full posting lists and heap tuples, taking tens of seconds to minutes on large datasets. ParadeDB executes these queries faster than PostgreSQL even when using its base scan (`paradedb.enable_aggregate_custom_scan = off`). To keep benchmark execution fast, `basescan.sql` variants are retained only for representative queries (`count_filter`, `aggregate_topk_count`, `join_aggregate_count`, and `cardinality/basescan_distinct.sql`), while the remaining aggregate queries benchmark DataFusion pushdown (`aggregate_scan.sql`).
