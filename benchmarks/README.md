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

Evaluate performance changes and regressions via CI benchmark runs rather than local runs. As a rule of thumb, regressions above 15-20% on existing CI benchmark queries are unacceptable without strong justification (for example, a small regression accompanied by a significant simplification).

Apply `benchmark-stackoverflow` to run the Stack Overflow query suite on the `bm25` index. `benchmark-stackoverflow-vector-by-join-key`, `benchmark-stackoverflow-vector-by-embedding` and `benchmark-stackoverflow-vector-unpartitioned` run its vector queries on one layout each. Apply `benchmark-stressgres` to run Stressgres. Apply `benchmark-benchmarker-all` to run all Benchmarker text datasets. See the [Cohere](cohere/README.md), [Hacker News](hn/README.md), and [MS MARCO](msmarco/README.md) labels for vector runs.

To run a subset of Stack Overflow queries on a PR, manually run **Benchmark pg_search (Queries)** from `main` and set `commit` to the reviewed PR commit SHA. Set `query_filter` to a regex such as `^count_filter` and select a dataset `size` (`100k` or `1m` gives a faster turnaround than `20m`). Turn off `publish_baseline` for PR comparisons.

Manual `workflow_dispatch` runs on both the query and vector workflows also accept `rebuild_index=true` to bypass the S3 index snapshot cache and force rebuilding from the heap snapshot.

## Running Query Benchmarks Locally

We do not rely on local benchmark runs for PR latency comparisons: use CI benchmark runs for regression evaluation. Local instances are useful for iterating on query plans, checking selectivities and `Buffers: shared hit` (on debug builds, never comparing absolute latencies), and capturing local CPU profiles.

The `benchmarks` binary also runs single-query latency benchmarks locally against a Postgres instance. After setup, each query runs until a 3-run window shows <0.1% variance/mean (or 10 runs pass), then `--runs` samples are taken for hot measurements. The cold measurement is always recorded from the first run.

### Prerequisites

- A local Postgres instance with [`pg_search`](/pg_search) installed (built in `--release` mode if using `cargo pgrx`).
- AWS credentials with read access to the CI account's `paradedb-benchmark` bucket (needed for `load-heap`).
- `pg_stat_statements` enabled and configured (used for query timing):
  - Add `pg_stat_statements` to `shared_preload_libraries`:
    - `ALTER SYSTEM SET shared_preload_libraries = 'pg_search,pg_stat_statements';`
  - After restarting Postgres:

    ```sql
    CREATE EXTENSION pg_stat_statements;
    ALTER SYSTEM SET pg_stat_statements.track_planning = on;
    ALTER SYSTEM SET pg_stat_statements.track = top;
    SELECT pg_reload_conf();
    ```

### Loading a Small Dataset and Iterating

The Stack Overflow pgBackRest snapshots in S3 are Linux/arm64 PostgreSQL cluster images produced in CI, so on a macOS laptop you typically load a small sample (such as `100k`) with `load-heap` and iterate locally with `benchmark`:

```bash
POSTGRES_URL="postgresql://localhost:28819/postgres"

# Load a small sample once
cargo run --release -- load-heap \
  --url "${POSTGRES_URL}" \
  --dataset stackoverflow \
  --size 100k

# Build the index and run queries (set --clear-caches false on macOS)
cargo run --release -- benchmark \
  --url "${POSTGRES_URL}" \
  --dataset stackoverflow \
  --index bm25 \
  --clear-caches false

# Iterate quickly on specific queries without rebuilding the index
cargo run --release -- benchmark \
  --url "${POSTGRES_URL}" \
  --dataset stackoverflow \
  --index bm25 \
  --skip-index \
  --clear-caches false \
  --query-filter '^count_filter'
```

To check locally whether a branch changes the CI index cache key (and see which workspace crates are included in `index_write`'s write closure):

```bash
cargo run -- index-fingerprint \
  --dataset stackoverflow \
  --size 20m \
  --index bm25
```

CI-only snapshot and cache subcommands (`snapshot-heap`, `restore-snapshot`, `snapshot-index`, `refresh-extension`, `check-visibility-map`) are documented in `cargo run -- --help`.

### Local Profiling

When diagnosing a CI regression locally, build with `--profile release-with-debug` and capture a profile with `samply` / Firefox Profiler using `max_parallel_workers_per_gather` set to 1 or 2 so samples land in the leader process. Watch for stale visibility maps (`VACUUM`) skewing timings.

### Notable `benchmark` Options

- `--dataset`: Dataset directory under `datasets/` (defaults to `stackoverflow`).
- `--index` (required): Index variant to build/benchmark, `datasets/{dataset}/indexes/{index}.sql` (e.g. `bm25`). It also selects the queries by their `-- @query_set` tag. An index runs the sets that `[indexes.{index}]` in `config.toml` lists. A query file without the tag is in the `default` set.
- `--size`: Optional dataset size label (e.g. `100k`, `1m`, `20m`), used to scale size-dependent index parameters.
- `--clear-caches`: Must be set to `false` on non-Linux systems (defaults to `true`). The runner clears the OS page cache and the Postgres buffer cache before the first run of each query. A query file with a `-- @cache_sensitive` line also gets a `{query} (cold)` result, which clears both caches before every run. A query file that is also `-- @mvcc_sensitive` gets the same for its dirty variant.
- `--skip-index`: Skips index creation and `after_create_index.sql`. Inspects actual visibility-map pages (`pg_visibility_map_summary`) across dataset and ParadeDB-indexed tables, skips `VACUUM ANALYZE` when all tables are already clean, and still records index size and segment count in JSON output.
- `--require-clean-vm`: Fails instead of repairing with `VACUUM` if `--skip-index` sees any stale visibility-map pages or missing catalog stats (used in CI against restored index snapshots).
- `--runs`: Number of warm samples to capture per query (defaults to `3`).
- `--query-filter`: Runs only queries whose name (`{query}` or `{query} - {variant}`) matches this regex (including dirty `% visible` variants for matching queries).
- `--list-queries`: Prints the names of the queries that `--index` and `--query-filter` select, and exits. A filter that matches no query of the dataset is an error.
- `--vacuum`: Controls whether vacuum/freeze steps run (`VACUUM FULL` + `VACUUM (FREEZE, ANALYZE)` before index creation only when a restored heap has a stale VM, `PageIsNew` holes, or missing stats; `VACUUM (FREEZE, ANALYZE)` after index creation; and `VACUUM ANALYZE` under `--skip-index` only when the VM is stale). Defaults to `true`.

## Datasets

Each query benchmark dataset lives under `datasets/{name}/`:

- `config.toml`
- `create_tables.sql`
- `indexes/{index}.sql` (one file per index variant, e.g. `bm25`; chosen with `benchmark --index`)
- `queries/{query}/*.sql` or `queries/{query}.sql` (or under `queries/{index}/` when index variants need different SQL)
- `after_create_index.sql` (optional)
- `query_fixtures/{query_set}.sql` (optional): what the queries of a set read, such as query vectors. It runs before the queries of that set, with and without `--skip-index`, and it is not an input of the index cache key.

Queries can be defined either as a nested directory (e.g. `queries/{query}/` containing a `README.md` and one or more `.sql` variant files such as `postgres.sql`, `hash_partitioned.sql`, `range_partitioned.sql`) or as a standalone `queries/{query}.sql` file. When multiple variants are present in a query directory, they are benchmarked and charted together under `{query} - {variant}`.

When adding or editing benchmark queries:

- Keep queries realistic and grounded in general end-user patterns; never overfit to a single customer or include customer names.
- Use numerical selectivity labels rather than ambiguous t-shirt sizes (such as `high`/`medium`/`low`).
- Verify via `EXPLAIN` that each variant actually produces the execution plan its name claims, and keep unoptimized Postgres baselines realistic without blowing CI runtime budgets.

A query file joins a query set with a `-- @query_set {name}` line. A file without the line is in the `default` set. An index runs the `default` set, unless `config.toml` gives it other sets:

```toml
[indexes.vector_by_embedding]
query_sets = ["vector"]
statement_timeout_ms = 60000
```

With these settings, `--index vector_by_embedding` runs the `vector` queries only. A query that reaches the 60-second timeout does not run again, even with `--fail-on-error true`. Its result is the timeout, marked `timed_out=true`, and the next query runs.

`[indexes.{index}.build_settings]` lists settings for the session that creates the index:

```toml
[indexes.vector_by_join_key.build_settings]
"paradedb.vector_allow_scalar_partition" = "on"
```

To onboard a new dataset or refresh heap snapshots in CI, see [DATASET_PREPARATION.md](DATASET_PREPARATION.md).
