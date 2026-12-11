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

The [**Refresh website benchmarks** workflow](https://github.com/paradedb/paradedb/actions/workflows/refresh-website-benchmarks.yml)
runs from `paradedb/paradedb` on a dedicated Linux ARM64 runner with the
`website-benchmarks` label. Use a runner reserved for trusted benchmark jobs.
The full comparison can take longer than the six-hour GitHub-hosted job
limit.

Install Docker, Python 3, and the Linux `taskset` and `flock` utilities on
the runner. Prepare the three benchmark containers with the published workload
data and indexes. The launcher uses the existing containers and stops them between
engines. Keep the database containers at four CPUs and 8 GiB. They need the
Hacker News dataset in `benchmark`, Stack Overflow posts and comments in
`benchmark_joins` on ParadeDB and Postgres, and the Cohere 10M vector index in
the ParadeDB `benchmark` database. The launcher uses the ports and container
names in the k6 scripts.

In `paradedb/paradedb`, set `WEBSITE_BENCHMARK_DATASETS` to the absolute path
of the runner's dataset directory. Include `hn`, `stackoverflow-homepage-1m`,
and `cohere-10m`, including the Cohere held-out vectors and filtered exact
neighbors in `cohere-10m/k6`. The runner needs write access to this directory
for the shared lock file. The ParadeDB CI GitHub App needs read access to
`paradedb/website` so the workflow can generate the data patch against
website `main`.

Dispatch the workflow with the installed `pg_search` version. It pins a
Benchmarker revision with `warmupOnce`. To override it, supply the full commit
SHA of another revision with that support. The workflow builds k6, checks
the installed version, and verifies that the selected ParadeDB vector probe
reaches at least 95% recall. It writes two artifacts.

- `website-benchmark-captures` contains the raw k6 dashboards, summaries,
  logs, recall check, and source revisions.
- `website-benchmark-refresh` contains a patch for the homepage and PostgreSQL
  comparison data. Review it and apply it to the website checkout with
  `git apply website-benchmark-refresh.patch`.

The patch refreshes text, filters, facets, joins, and ParadeDB vector results.
It retains the published Elasticsearch and pgvector vector baselines. The job
runs only the three single-client Elasticsearch text cases the homepage uses
and needs no Elastic Cloud key.

To regenerate the patch from a completed local `website-vs` run, set
`WEBSITE_PARADEDB_VERSION` when running the launcher so it also captures the
ParadeDB recall check. Set `WEBSITE_ES_HOMEPAGE_ONLY=1` to use the same scope as
the workflow. From the ParadeDB checkout, run the importer with the results
directory and the website checkout.

```bash
node benchmarks/website/import-results.mjs /path/to/run /path/to/website
```
