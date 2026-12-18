# ParadeDB Benchmarks

## How CI Benchmarks Work

Benchmark CI runs in three stages:

1. **Heap snapshots** (`.github/workflows/generate-benchmark-snapshots.yml`, triggered manually on `main`): loads sampled datasets from S3 and publishes reusable heaps. Heap paths include the PostgreSQL major at `snapshots/pg{major}/{dataset}/{version}/{size}/`, where `{version}` is the last segment of the dataset's `s3_base_path`. Native jobs publish pgBackRest backups. Stack Exchange and Wikipedia publish `zst/heap.tar.zst`.
2. **Benchmark runs** (nightly on `main`, PR labels, or manual `workflow_dispatch`):
   - Query suite: `.github/workflows/benchmark-pg_search-queries.yml` (Stack Overflow `100k`, `1m`, `20m`).
   - Vector suites (pdbench for recall calibration, k6 for latency and throughput):
     - [Cohere](cohere/README.md)
     - [Hacker News](hn/README.md)
     - [MS MARCO](msmarco/README.md)
   - Each pgBackRest-backed run computes an index fingerprint from `index_write`'s transitive Cargo dependency closure, index DDL/load configs, the heap backup label, and build settings.
   - On a cache hit, CI restores the cached indexed cluster from `s3://paradedb-benchmark/index-cache/v1/...`, verifies the freshly built `pg_search` extension in place without dropping indexes, and runs queries immediately.
   - On a cache miss (or when `rebuild_index` is requested), CI restores the heap snapshot, builds the index, publishes the indexed snapshot to S3 under a scoped write session (on `main`), and then runs queries.
3. **Result publication** (`.github/workflows/publish-benchmark-results.yml`): serializes writes to `gh-pages`, updates rolling `main` baselines, and posts PR comparison comments.

SQL assets for vector suites live under `assets/<dataset>/`, with engine-specific queries in `assets/<dataset>/<engine>/`. Shared CI actions build pdbench, start the cluster, install comparison extensions, report index builds, and run k6 with profiling. Dataset workflows own fixture checks, recall profiles, and result context.

RunsOn benchmarks default to Spot. For on-demand, add `benchmark-nonspot` before the PR benchmark trigger label, or select `runner_type=on-demand` in **Run workflow** (CLI: `-f runner_type=on-demand`). Scheduled runs remain on Spot.

## Benchmarking a PR

Apply `benchmark-stackoverflow` to run the Stack Overflow query suite on the `bm25` index. `benchmark-stackoverflow-vector-by-join-key`, `benchmark-stackoverflow-vector-by-embedding` and `benchmark-stackoverflow-vector-unpartitioned` run its vector queries on one layout each. Apply `benchmark-stressgres` to run Stressgres. Apply `benchmark-benchmarker-all` to run all Benchmarker text datasets. See the [Cohere](cohere/README.md), [Hacker News](hn/README.md), and [MS MARCO](msmarco/README.md) labels for vector runs.

To run a subset of Stack Overflow queries on a PR, manually run **Benchmark pg_search (Stack Overflow)** from `main` and set `commit` to the reviewed PR commit SHA. Set `query_filter` to a regex such as `^count_filter` and select a dataset `size` (`100k` or `1m` gives a faster turnaround than `20m`). Turn off `publish_baseline` for PR comparisons.

Manual `workflow_dispatch` runs on both the query and vector workflows also accept `rebuild_index=true` to bypass the S3 index snapshot cache and force rebuilding from the heap snapshot.

## Stack Overflow Timing and Reports

The Stack Overflow suite uses the same Docker resources and k6 action as the vector suites, with PostgreSQL 19 to match the existing heap snapshots. PostgreSQL uses 8 CPUs and 32 GiB RAM. k6 uses one virtual user, with 2 seconds of warmup and 8 seconds of measurement per SQL query. The separate host `perf` pass captures 5 seconds per query.

The Benchmarker reports publish p50, p95, p99, QPS, and per-query dashboards. Each size and index layout starts its own baseline in Benchmarker. These timings use a warmup, so the legacy cold-cache series end at the migration. Queries marked `-- @mvcc_sensitive` also run after dirtying the heap. k6 measures and profiles the clean heap before the dirtying script runs.

The `benchmarks` Rust binary prepares data and snapshots, builds indexes, and renders query manifests. From `benchmarks/`, point these commands at a local instance that already has the Stack Overflow heap:

```bash
cargo run --release -- build-index --url "$PARADEDB_URL" --index bm25 --size 100k \
  --metrics-out /tmp/stackoverflow-index.json

cargo run --release -- prepare-queries --url "$PARADEDB_URL" --index bm25 --size 100k \
  --query-filter '^count_filter' --output /tmp/stackoverflow-queries.json

WARMUP_SECONDS=2 DURATION_SECONDS=8 \
  OPERATING_POINTS=/tmp/stackoverflow-queries.json OPERATING_POINT='count_filter - basescan' \
  /path/to/benchmarker/k6 run --out dashboard=json,html stackoverflow/k6/search.js
```

Use the Benchmarker binary built with the database extension, and export `PARADEDB_URL` so the workload can connect.

## Datasets

Each query benchmark dataset lives under `datasets/{name}/`:

- `config.toml`
- `create_tables.sql`
- `indexes/{index}.sql` (one file per index variant, e.g. `bm25`; chosen with `--index`)
- `queries/{query}/*.sql` or `queries/{query}.sql` (or under `queries/{index}/` when index variants need different SQL)
- `after_create_index.sql` (optional)
- `query_fixtures/{query_set}.sql` (optional): what the queries of a set read, such as query vectors. The benchmark loads it before the clean-heap run. Fixture changes reuse the cached index.

Queries can be defined either as a nested directory (e.g. `queries/{query}/` containing a `README.md` and one or more `.sql` variant files such as `postgres.sql`, `hash_partitioned.sql`, `range_partitioned.sql`) or as a standalone `queries/{query}.sql` file. When multiple variants are present in a query directory, they are benchmarked and charted together under `{query} - {variant}`.

A query file joins a query set with a `-- @query_set {name}` line. A file without the line is in the `default` set. An index runs the `default` set, unless `config.toml` gives it other sets:

```toml
[indexes.vector_by_embedding]
query_sets = ["vector"]
statement_timeout_ms = 60000
```

With these settings, `--index vector_by_embedding` selects the `vector` queries and applies a 60-second PostgreSQL statement timeout. Queries that cannot complete within the k6 measurement window may produce a profile without latency samples.

`[indexes.{index}.build_settings]` lists settings for the session that creates the index:

```toml
[indexes.vector_by_join_key.build_settings]
"paradedb.vector_allow_scalar_partition" = "on"
```

To onboard a new dataset or refresh heap snapshots in CI, see [DATASET_PREPARATION.md](DATASET_PREPARATION.md).
