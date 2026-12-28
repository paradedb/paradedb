# Stack Overflow Benchmark Suite

This directory contains schemas, indexes, and queries for benchmarking ParadeDB on the Stack Overflow dataset, against best practice Postgres indexes.

`stackoverflow_posts` and `comments` have an `embedding` column of pgvector's `vector(1024)` type, as in the Cohere suite. A job drops and creates `pg_search` on the restored heap, because `ALTER EXTENSION ... UPDATE` skips SQL that is not released yet. A `pdb.vector` column would make that `DROP` fail. The `bm25` queries select the columns that a results page shows, and not `*`, which would also return the embeddings. Each of them selects a column that is not in the `bm25` index, such as `accepted_answer_id`, so its rows come from the heap and not only from the columnar storage.

## Index Layouts

ParadeDB allows one index per table, so each layout is a separate `--index` over the same heap. Each layout has its own label, index cache entry and runner.

| `--index`              | `stackoverflow_posts` and `comments`                                                           | `users` and `badges` | Queries       |
| ---------------------- | ---------------------------------------------------------------------------------------------- | -------------------- | ------------- |
| `bm25`                 | no `embedding`, partitioned by join key                                                        | partitioned by key   | `default` set |
| `vector_by_join_key`   | text and `embedding`, partitioned by join key with `paradedb.vector_allow_scalar_partition` on | `users.about_me`     | `vector` set  |
| `vector_by_embedding`  | text and `embedding`, partitioned by `embedding`                                               | `users.about_me`     | `vector` set  |
| `vector_unpartitioned` | text and `embedding`, no partition key                                                         | `users.about_me`     | `vector` set  |

A vector layout indexes only the columns that the `vector` set reads. `vector_by_embedding` is what an index with a vector field gets when `partition_by` is not set. The vector layouts run the same queries, so a difference between them comes from the partition key or the segment count.

The vector layouts use the index options of the HN and Cohere suites, which are 8 segments and `vector_router_quantization = true`. `vector_by_join_key` has 32 segments, the top of the range that [the docs](../../../docs/operate/performance-tuning/reads.mdx) recommend for a partitioned join with 8 workers.

## Vector Queries

- `join_hybrid_comments_posts_03pct`: the hybrid search query of a RAG application with a narrow filter (`p.score >= 10`, ~3% of posts), for which `VectorDistinctRule` (via `RankJoinRule`'s heuristics) picks a hash-join probe strategy.
- `join_hybrid_comments_posts_12pct`: that query with an intermediate filter (`p.score >= 4`, ~12% of posts) below `paradedb.vector_rank_join_unscored_selectivity_threshold` (40%) on INT keys and above the large string-key cap (`paradedb.rank_join_unscored_selectivity_threshold`, 8%) on 20M UUID keys.
- `join_hybrid_comments_posts_25pct`: that query with a ~25% filter (`p.post_type_id = 2 AND p.score <= 0`), with posts as documents and comments as chunks.
- `join_hybrid_comments_posts_55pct`: that query with a broad filter (`p.score >= 1`, ~55% of posts) where `RankJoinExec` outperforms scanning and broadcasting the build-side hash table.
- `join_hybrid_comments_posts_{03pct,12pct,25pct,55pct}_uuid`: those four queries with UUID keys.
- `top_k_vector`: the vector scan of those queries alone, with no join and no filter.
- `top_k_vector_chunked`: ranks the top 100 posts by their closest embedded comment.
- `join_top_k_vector_chunked_{00.5pct,14pct,30pct,54pct}{,_uuid}`: 3-table chunked vector joins (`comments -> posts -> users`) without a `lexical` CTE across ~0.5%, ~13.5%, ~30%, and ~54% selectivities (both INT and UUID `post_uuid` join keys), each with `default.sql`, forced `lazy_topk.sql` (`paradedb.enable_rank_join = off`), and forced `rank_join.sql` (`paradedb.vector_rank_join_unscored_selectivity_threshold = 0.0`) variants to track heuristic crossover behavior cleanly.

A hybrid query has one variant per fusion method (`rrf.sql` is reciprocal rank fusion, running with default planner heuristics).

Each query has a `README.md` that says why it is in the set. It says which workload the query models, and which code path no other query measures. A new query needs the same.

The queries pin the four vector search settings of the HN suite at their defaults, so a new default of those does not change what they measure. Untagged queries use the default `paradedb.vector_cluster_max_probe`. The benchmark log has the `EXPLAIN ANALYZE` of each query.

See [benchmarks/stackoverflow/README.md](../../stackoverflow/README.md) for the embeddings, the query vectors in `query_fixtures/vector.sql`, and how to measure how hard a query is.

## Recall Sweeps

Vector benchmark jobs use pdbench to sweep `paradedb.vector_cluster_max_probe`
for selected recall queries. `-- @recall <k>` selects a query with its own
fixture. `-- @recall_against <fixture_stem>` uses a tagged query's exact results
and cutoff for a variant with the same query vector. The job takes fresh latency
samples at the selected probe for R90, R95, and R99 and publishes mean latency
as `query@r90`, `query@r95`, and `query@r99`. Each row includes the achieved
recall and probe. The job summary also lists any targets that could not be
reached. The recall artifact contains the query plans and full reports.

Each sweep uses a published fixture under `ground-truth/<size>/` in the dataset's
S3 prefix. The fixture manifest must match the restored heap backup and the query
file's checksum and recall cutoff. The job skips workloads without a matching
fixture or a plan that pushes vector search into the index.

## Comparison Strategy

Queries are split into three families with different comparison strategies:

- Top-K:
  - Single table - Measures Block-Max WAND optimizations, single-worker behavior, tiebreakers, and range filters across selectivity tiers without external baseline comparisons.
    - Note that we currently do not compare to GIN here.
  - Joins - PostgreSQL can be competitive when supported by appropriate indexes (often finding efficient nested loop join plans or early-termination paths). B-tree and GIN indexes are defined in `indexes/bm25.sql`. Highly uncompetitive PostgreSQL join baselines (such as `join_top_k_score_desc_low_selectivity/postgres.sql`, which took ~9.0 seconds per iteration and required a dedicated 410 MB GIN index on `stackoverflow_posts.body`) were omitted to keep benchmark runtimes fast; see that query directory's `README.md` for a query plan breakdown.
- Aggregates:
  - Not compared against PostgreSQL. Standard PostgreSQL aggregates over GIN full-text indexes require scanning full posting lists and heap tuples, taking tens of seconds to minutes on large datasets. ParadeDB executes these queries faster than PostgreSQL even when using its base scan (`paradedb.enable_aggregate_custom_scan = off`). To keep benchmark execution fast, `basescan.sql` variants are retained only for representative queries (`count_filter`, `aggregate_topk_count`, `join_aggregate_count`, and `cardinality/basescan_distinct.sql`), while the remaining aggregate queries benchmark DataFusion pushdown (`aggregate_scan.sql`).
