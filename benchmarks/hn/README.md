# Hacker News vector benchmarks

The HN workflow benchmarks filtered top-10 vector search on 28.7 million rows,
including 24.1 million 1,536-dimensional `text-embedding-3-small` embeddings.
ParadeDB and VectorChord default to PostgreSQL 19. pg_vectorsearch uses PostgreSQL 18.
Each run uses the first 100 held-out query vectors
with published ground truth. Fixtures, row counts, and holdout exclusion are
checked before each run.

## Run

Apply one of these PR labels, or select its engine in a manual workflow run:

| Engine                  | PR label                             |
| ----------------------- | ------------------------------------ |
| `pg_search`             | `benchmark-hn-pg-search`             |
| `pg_vectorsearch`       | `benchmark-hn-pg-vectorsearch`       |
| `vectorchord`           | `benchmark-hn-vectorchord`           |
| `vectorchord-prefilter` | `benchmark-hn-vectorchord-prefilter` |

```sh
gh workflow run benchmark-pg_search-benchmarker-hn.yml \
  --repo paradedb/paradedb --ref main -f engine=pg_search
```

Labels are removed when runs start. Daily runs use `pg_search`. Scheduled and
manual runs on main using the engine's default PostgreSQL version update its
baseline unless `commit` is set to
benchmark another revision. Runs restore a cached indexed snapshot from
`s3://paradedb-benchmark/index-cache/` when the index fingerprint matches, or
restore the heap, build the index, and publish the snapshot on a miss (pass
`-f rebuild_index=true` to force a rebuild; index build metrics are only published
on misses).

## Hybrid search

Run the paired comparison manually on the branch containing the workflow.

```sh
gh workflow run benchmark-pg_search-benchmarker-hn.yml \
  --repo paradedb/paradedb --ref "$(git branch --show-current)" -f engine=hybrid
```

The hybrid run restores the same heap and builds fresh indexes in one database.
It leaves vector snapshots and scheduled baselines untouched. ParadeDB uses one
index on text, time and embeddings. Postgres uses GIN, B-tree and pgvector HNSW
with ParadeDB custom scans disabled.

The first 100 held-out embeddings are paired by ID with the first three distinct
English words that survive stop-word removal from their decoded inputs. Both
branches apply the published `range_10pct` timestamp cutoff. Each retrieves ten
candidates. Equal-weight reciprocal rank fusion with k = 60 returns ten results.
The published neighbors validate only the vector branch. Each engine must return
ten neighbors for every query and average at least 95% recall@10.

The diagnostics artifact contains the selected settings, SQL, keywords, recall
sweeps, executed plans and k6 dashboards for both engines. The run uses the
[website comparison helper](https://github.com/paradedb/paradedb/pull/7964)
with the HN vector CPU and memory limits. It warms each engine once across the
input pool (five-minute cap), then measures 1, 4 and 8 clients for 120 seconds
each with a 30-second query timeout. Each engine writes `hybrid/dashboard.json`
and `hybrid/summary.json` under its own results directory. These are standalone
artifacts. The website refresh does not yet import this workload.

## Workloads and results

Six workloads cover timestamp ranges at 10%, 1%, and 0.1% selectivity, and exact
authors at 0.1%, 0.01%, and 0.001%. All engines use the same heap, predicates,
query vectors, ground truth, and Docker resources: 8 CPUs on cores 0–7,
32 GiB memory, 16 GiB shared memory, 8 GiB shared buffers, 8 GiB
`maintenance_work_mem`, 24 GiB `effective_cache_size`, and 256 MiB `work_mem`.
k6 runs on cores 64–67.

CI overrides the pinned pdbench Compose configuration for every engine to use
8 CPUs, eight global parallel workers, and four workers per parallel query.
The maintenance-worker limit is seven; VectorChord retains eight internal build threads. The
worker-process pool remains 32. Query-session settings also use four workers
for recall calibration and k6. Memory settings remain unchanged.

Result dataset names include `-8cpu-32gb`, keeping these baselines separate from
previous 64-CPU runs. The resolved Compose configuration is included in the
run diagnostics as `runtime-compose.yml`. The RunsOn host remains unchanged;
these limits apply to the database container.

Each workload tunes probes for R90/R95/R99. Settings that meet the target on all
100 vectors run in k6 with one VU, 10 seconds of warmup, and 50 seconds of
measurement. Ties at the top-10 boundary can leave strict ID recall targets
unreached. Targets that miss recall or exhaust their tuning budget have no QPS
or latency result.

`pg_search` uses eight segments and quantized routing. PRISM uses PostgreSQL
post-filtering; VectorChord runs with prefiltering either on or off. Comparison
plans must use the expected ANN index. Short result counts are reported for
comparison engines; query errors fail the run.

The TOML profiles and workflow contain index settings, tuning limits, and pinned
revisions. Results include QPS, latency, buffer counts, and build metrics.
Diagnostics include fixtures, plans, raw reports, k6 dashboards, and database logs.

## Fixtures

- PG19 heap (latest backup): `s3://paradedb-benchmark/snapshots/pg19/hackernews/vector/v1/28m/39152428323-1/pg_backrest/`
- PG18 heap: `s3://paradedb-benchmark/snapshots/pg18/hackernews/vector/v1/28m/39152428323-1/pg_backrest/`
  (stanza `bench`, backup `20261018-214625F`).
- Queries and ground truth: `s3://paradedb-benchmark/datasets/hackernews/vector/v1/`.

`prepare.py` compares the SHA-256 of each file in `benchmarks/assets/hn/queries/`
with the published ground-truth query, so those files must stay byte-identical
to the published ones. The manifest and query SQL live under `ground_truth/v2/`
within the dataset prefix. The manifest also references the existing Parquet
fixtures. Publish future query changes under a new prefix so older revisions
can keep using their pinned manifests.

To check fixtures locally, use Python 3.11+ with `duckdb==2.0.0`:

```sh
python3 benchmarks/hn/prepare.py --output /tmp/hn-fixtures
```

## VectorChord comparison profiles

The VectorChord profiles use 30,000 lists for HN,
hierarchical k-means in 100 dimensions, sampling factor 64, eight build threads,
`build.pin=2`, residual quantization, and spherical centroids. Probe sweeps are
capped at the list count. Both build and search use the shared 32 GiB container
configuration, with 8 GiB shared buffers and 8 GiB `maintenance_work_mem`.
