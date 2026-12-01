# Stack Overflow Benchmark Suite

This directory contains schemas, indexes, and queries for benchmarking ParadeDB on the Stack Overflow dataset, against best practice Postgres indexes.

## Index Layouts

ParadeDB allows one index per table, so each layout is a separate `--index` over the same heap:

| `--index`              | `stackoverflow_posts` and `comments`  | `users` and `badges` | Queries       |
| ---------------------- | ------------------------------------- | -------------------- | ------------- |
| `bm25`                 | text only, partitioned by join key    | partitioned by key   | `default` set |
| `vector_by_join_key`   | `embedding`, partitioned by join key  | partitioned by key   | `vector` set  |
| `vector_by_embedding`  | `embedding`, partitioned by embedding | partitioned by key   | `vector` set  |
| `vector_unpartitioned` | `embedding`, no partition key         | no partition key     | `vector` set  |

`vector_by_embedding` is what an index with a vector field gets when `partition_by` is not set. The three vector layouts run the same queries, so a difference between them comes from the layout.

## Vector Queries

The queries in the `vector` set order by vector distance. Their directories start with `vector_`:

- `vector_top_k*`: one table. These are the reference for the joins, as a denormalized schema would run them.
- `vector_join_{ordered table}_{filter table}_*`: the vector is on the first table and the filter is on the second.

A name ends with the selectivity of its filter on the 20M dataset. The tiers sit on the two thresholds that the planner uses for a join with `LIMIT`:

- High selectivity: at most 5,000 join keys pass the filter. That is the limit for an `InList` join filter (`paradedb.hash_join_inlist_max_distinct_values`).
- Medium selectivity: more keys pass, but under 8% of the filter table (`paradedb.rank_join_unscored_selectivity_threshold`).
- Low selectivity: 8% or more of the filter table passes.

The planner picks `RankJoinExec` or a `HashJoinExec` with a join filter on the ordered scan from its own estimates, so a tier does not fix the plan. The benchmark log has the `EXPLAIN ANALYZE` output of each query.

A tier is also not a measure of difficulty. Two filters with the same selectivity can need very different work, because the rows that pass can be near the query vector or far from it. The over-fetch factor of a query measures that, see [benchmarks/stackoverflow/README.md](../../stackoverflow/README.md).

Other names describe what the query adds: a share of matching rows that differs between the two tables (`fanout_shortfall`, `type_mismatch`), a filter that correlates with the query vector (`correlation`, `era`, `topic`), or a larger `LIMIT` with a `GROUP BY` on the document (`chunk_dedup`, `hybrid_rrf`).

The query vectors come from `query_fixtures/vector.sql`. See [benchmarks/stackoverflow/README.md](../../stackoverflow/README.md) for the embeddings and the query vectors.

## Comparison Strategy

Queries are split into three families with different comparison strategies:

- Top-K:
  - Single table - Measures Block-Max WAND optimizations, single-worker behavior, tiebreakers, and range filters across selectivity tiers without external baseline comparisons.
    - Note that we currently do not compare to GIN here.
  - Joins - PostgreSQL can be competitive when supported by appropriate indexes (often finding efficient nested loop join plans or early-termination paths). B-tree and GIN indexes are defined in `indexes/bm25.sql`. Highly uncompetitive PostgreSQL join baselines (such as `join_top_k_score_desc_low_selectivity/postgres.sql`, which took ~9.0 seconds per iteration and required a dedicated 410 MB GIN index on `stackoverflow_posts.body`) were omitted to keep benchmark runtimes fast; see that query directory's `README.md` for a query plan breakdown.
- Aggregates:
  - Not compared against PostgreSQL. Standard PostgreSQL aggregates over GIN full-text indexes require scanning full posting lists and heap tuples, taking tens of seconds to minutes on large datasets. ParadeDB executes these queries faster than PostgreSQL even when using its base scan (`paradedb.enable_aggregate_custom_scan = off`). To keep benchmark execution fast, `basescan.sql` variants are retained only for representative queries (`count_filter`, `aggregate_topk_count`, `join_aggregate_count`, and `cardinality/basescan_distinct.sql`), while the remaining aggregate queries benchmark DataFusion pushdown (`aggregate_scan.sql`).
