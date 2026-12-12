# Stack Overflow Benchmark Suite

This directory contains schemas, indexes, and queries for benchmarking ParadeDB on the Stack Overflow dataset, against best practice Postgres indexes.

`stackoverflow_posts` and `comments` have an `embedding` column of pgvector's `vector(1024)` type, as in the Cohere suite. A job drops and creates `pg_search` on the restored heap, because `ALTER EXTENSION ... UPDATE` skips SQL that is not released yet. A `pdb.vector` column would make that `DROP` fail. The `bm25` queries select the columns that a results page shows, and not `*`, which would also return the embeddings. Each of them selects a column that is not in the `bm25` index, such as `accepted_answer_id`, so its rows come from the heap and not only from the columnar storage.

## Index Layouts

ParadeDB allows one index per table, so each layout is a separate `--index` over the same heap. Each layout has its own label, index cache entry and runner.

| `--index`              | `stackoverflow_posts` and `comments`             | `users` and `badges` | Queries       |
| ---------------------- | ------------------------------------------------ | -------------------- | ------------- |
| `bm25`                 | no `embedding`, partitioned by join key          | partitioned by key   | `default` set |
| `vector_by_join_key`   | text and `embedding`, partitioned by join key    | `users.about_me`     | `vector` set  |
| `vector_by_embedding`  | text and `embedding`, partitioned by `embedding` | `users.about_me`     | `vector` set  |
| `vector_unpartitioned` | text and `embedding`, no partition key           | `users.about_me`     | `vector` set  |

A vector layout indexes only the columns that the `vector` set reads. `vector_by_embedding` is what an index with a vector field gets when `partition_by` is not set. The vector layouts run the same queries, so a difference between them comes from the partition key or the segment count.

The vector layouts use the index options of the HN and Cohere suites, which are 8 segments and `vector_router_quantization = true`. `vector_by_join_key` has 32 segments, the top of the range that [the docs](../../../docs/operate/performance-tuning/reads.mdx) recommend for a partitioned join with 8 workers.

## Vector Queries

- `join_hybrid_comments_posts_low_selectivity`: the hybrid search query of a RAG application, with posts as documents and comments as chunks.
- `join_hybrid_comments_posts_high_selectivity`: that query with a narrow filter, for which `RankJoinRule` picks a different join strategy.
- `join_hybrid_comments_posts_low_selectivity_uuid` and `join_hybrid_comments_posts_high_selectivity_uuid`: those two queries with UUID keys.
- `top_k_vector`: the vector scan of those queries alone, with no join and no filter.
- `top_k_vector_chunked`: ranks the top 100 posts by their closest embedded comment.
- `join_top_k_vector_chunked_low_selectivity`: applies the post-to-author join and full-text filters from `join_top_k_score_desc_low_selectivity` before ranking the top 100 posts by their closest embedded comment.

A hybrid query has one variant per fusion method. `rrf.sql` is reciprocal rank fusion.

Each query has a `README.md` that says why it is in the set. It says which workload the query models, and which code path no other query measures. A new query needs the same.

The queries pin the four vector search settings of the HN suite at their defaults, so a new default of those does not change what they measure. `paradedb.vector_cluster_max_probe` is not pinned, so the queries run at its default. The benchmark log has the `EXPLAIN ANALYZE` of each query.

See [benchmarks/stackoverflow/README.md](../../stackoverflow/README.md) for the embeddings, the query vectors in `query_fixtures/vector.sql`, and how to measure how hard a query is.

## Generate Ground Truth

A `-- @recall <k>` line opts a query into exact ground-truth generation. Set `k` to
the outer result limit, put the result ID in the first output column, and use one
named `bench_query_vector(...)` per query. The job runs the tagged SQL with exact
vector scoring. The grouped queries compute the minimum cosine distance for each
eligible post, sort by distance and post ID, and take the top 100.

Run **Generate Stack Overflow Ground Truth** on `main` for one heap size:

```sh
gh workflow run generate-stackoverflow-ground-truth.yml \
  --repo paradedb/paradedb --ref main -f size=1m
```

The job writes a versioned bundle under the dataset's S3 prefix at
`ground-truth/<size>/<run-id>-<attempt>/`. Each workload directory contains
`queries/stackoverflow_queries.parquet` and `queries/ground_truth_<workload>_<size>.parquet`.
The job summary reports the S3 path, and `manifest.json` records the heap backup,
query hashes, and fixture checksums. The manifest is uploaded after the Parquets.

Vector benchmark jobs sweep `paradedb.vector_cluster_max_probe` with pdbench for
the selected `@recall` queries. The job summary shows the probe value and median
latency at R90, R95, and R99, and the recall artifact contains the plans and full
reports. Sweeps require a fixture that matches the restored heap and query
hash, and a plan that pushes vector search into the index.

## Comparison Strategy

Queries are split into three families with different comparison strategies:

- Top-K:
  - Single table - Measures Block-Max WAND optimizations, single-worker behavior, tiebreakers, and range filters across selectivity tiers without external baseline comparisons.
    - Note that we currently do not compare to GIN here.
  - Joins - PostgreSQL can be competitive when supported by appropriate indexes (often finding efficient nested loop join plans or early-termination paths). B-tree and GIN indexes are defined in `indexes/bm25.sql`. Highly uncompetitive PostgreSQL join baselines (such as `join_top_k_score_desc_low_selectivity/postgres.sql`, which took ~9.0 seconds per iteration and required a dedicated 410 MB GIN index on `stackoverflow_posts.body`) were omitted to keep benchmark runtimes fast; see that query directory's `README.md` for a query plan breakdown.
- Aggregates:
  - Not compared against PostgreSQL. Standard PostgreSQL aggregates over GIN full-text indexes require scanning full posting lists and heap tuples, taking tens of seconds to minutes on large datasets. ParadeDB executes these queries faster than PostgreSQL even when using its base scan (`paradedb.enable_aggregate_custom_scan = off`). To keep benchmark execution fast, `basescan.sql` variants are retained only for representative queries (`count_filter`, `aggregate_topk_count`, `join_aggregate_count`, and `cardinality/basescan_distinct.sql`), while the remaining aggregate queries benchmark DataFusion pushdown (`aggregate_scan.sql`).
