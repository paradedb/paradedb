# Website benchmarks on k6

Run these from the ParadeDB checkout on the benchmark host. Set `K6_BIN` to
the path of the Benchmarker k6 build and link the benchmark datasets into
`benchmarks/datasets/`.

```bash
export K6_BIN="$HOME/benchmarker/k6"
benchmarks/website/run-website.sh website-home
benchmarks/website/run-website.sh website-vs
```

`website-home` runs the single-client homepage workloads. It measures
Text, Filters, and Facets on all three engines and Joins on ParadeDB and
Postgres. Every case gets a 30-second warmup and a 30-second measurement.

`website-vs` runs the full Hacker News comparison matrix on all three
engines using the original 40-query pools. It covers Top K, filter variants,
counts, facets, and highlighting. Each engine warms once per workload by
walking its input pool in order, with a five-minute cap and a 30-second
deadline per query. It then measures 1, 4, and 8 clients in that order for
two minutes each. The same schedule covers Stack Overflow Joins on
ParadeDB and Postgres and Cohere Vector on ParadeDB and Elasticsearch
Serverless. The 228 measurements total 7 hours 36 minutes, plus warmups,
scenario gaps, startup, and export. Build k6 with the benchmarker version
that provides `backends.warmupOnce`.

Both modes run Cohere 10M Vector on ParadeDB at probe 124 and Elasticsearch
Serverless at the blog operating point of `num_candidates=2562` (95% recall
target, 95.8% observed in calibration). The launcher loads
`ELASTICSEARCH_URL` and `ELASTICSEARCH_API_KEY` from `~/.env` for that
invocation. The HN workloads use the local Elasticsearch container.

Use `--plan` to list cases without starting engines. Select an engine by
appending `paradedb`, `elasticsearch`, or `postgres`. Override durations in
seconds with `WEBSITE_WARMUP_SECONDS` and `WEBSITE_MEASURE_SECONDS`. For the
one-pass protocol, `WEBSITE_WARMUP_SECONDS` caps the entire input pass. For example

```bash
WEBSITE_MEASURE_SECONDS=300 benchmarks/website/run-website.sh website-home postgres
```

Warmup and each measurement start at the beginning of the shared input pool.
The client counts run in the same order across engines and share the cache
warmed by previous phases.
The launcher runs the target container on CPUs `0–3` and k6 on CPUs `4–7`.
Comparison output includes one raw dashboard, k6 summary, and log per
workload, with distinct results and timeout counters for each client count.
The summary records warmup attempts, completions, timeouts, and skipped
inputs. Set `WEBSITE_RUN_DIR` to the printed results directory and repeat the
command with the same settings to skip completed workloads. Existing
checkpoints use their recorded timing. Use `--timed-warmup` for a fresh run
with the older per-case timed warmups.

## Website refresh in GitHub Actions

Apply `benchmark-website` to a ParadeDB PR to benchmark its merge revision.
CI removes the label so it can be reapplied and posts the homepage p95 table
and the full PostgreSQL and Elasticsearch comparison tables alongside the run
and patch links. Each comparison covers every workload at 1, 4, and 8 clients,
with latency, throughput, completions, and timeouts. One label queues five
parallel jobs. Each engine gets its own Hacker News job, Stack Overflow joins
run together on a fourth runner, and ParadeDB Cohere runs on a fifth runner.
Each job loads its own dataset and can be retried independently. The patch job
collects all five sets of captures from the same revision. Apply
`benchmark-nonspot` first to use on-demand runners. The
[**Refresh website benchmarks** workflow](https://github.com/paradedb/paradedb/actions/workflows/refresh-website-benchmarks.yml)
can also be dispatched with a commit or release tag. In **Publish GitHub
Release**, enable `website_benchmarks` to run it after publication and attach
the report, patch, and website base revision to the release.

CI provisions the same RunsOn ARM64 runner type as the other benchmark
workflows. It builds `pg_search` at the selected revision, builds the pinned
Benchmarker, and uses the benchmark bucket to load the published corpora into
fresh ParadeDB, PostgreSQL, and Elasticsearch containers. Query measurements
use four CPUs and 8 GiB per database. For Cohere, CI uses the standard Cohere
build tools and profile. `pdbench-load` loads and indexes the corpus,
`pdbench search` selects the filtered R95 probe, and the shared plan checker
verifies that the vector search and filter run inside the index. k6 uses the
same 100 query vectors at the selected probe. The website recall checker
verifies that operating point again after measurement.

CI pulls the setup files, k6 scripts, and corpus manifests anonymously from
`s3://paradedb-benchmark/benchmarker/`.

- `hn/website/` links the full 28,737,557-row Hacker News text CSV.
- `stackoverflow/website/` links the normalized 1M-post joins dataset.
- `cohere/website/` links Cohere 10M and includes held-out query vectors,
  exact neighbors, and the website recall checker.

The ParadeDB CI GitHub App needs read access to `paradedb/pdbench` and
`paradedb/website` to build the Cohere tools and generate the website patch.

The workflow uploads these artifacts.

- `website-cohere-pdbench` contains the Cohere load, sweep, and plan reports.
- Each `website-benchmark-captures-*` artifact contains one job's raw k6
  dashboards, summaries, logs, and source revisions. The vector artifact also
  contains the recall check.
- `website-benchmark-refresh` contains the result tables, the website base
  revision, and the patch for the homepage and both comparison pages. Apply it
  with `git apply website-benchmark-refresh.patch`.

The patch refreshes text, filters, facets, joins, and ParadeDB vector results.
Both comparison pages include the full local Hacker News matrix. The
Elasticsearch comparison carries forward its published Serverless DiskBBQ
measurements at 1, 4, and 8 clients. The homepage retains its published
Elasticsearch and pgvector vector baselines. The job needs no Elastic Cloud key.

To regenerate the patch from a completed local `website-vs` run, set
`WEBSITE_PARADEDB_VERSION` when running the launcher so it also captures the
ParadeDB recall check. Set `WEBSITE_SKIP_ES_VECTOR=1` to use the same scope as
the workflow. From the ParadeDB checkout, run the importer with the results
directory and the website checkout.

```bash
node benchmarks/website/import-results.mjs /path/to/run /path/to/website
```
