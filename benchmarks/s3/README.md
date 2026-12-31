# Local and S3 index comparison

Use the same revision for both arms. The five manual workflows have a `segment_storage` input. The default `standard` mode keeps existing behavior. The `local` and `s3` modes build fresh indexes, bypass indexed snapshots and suppress publishing. They use the dispatched revision of both the extension and benchmark code. They leave versioned S3 objects in place.

## Requirements

The `benchmark-segments` action assumes `paradedb-benchmark-write` through GitHub OIDC for up to 12 hours. Its session policy allows bucket checks on `paradedb-benchmark-segments` in us-east-1 and limits uploads, version listing, reads and multipart aborts to the run’s prefix under `s3-segments/`. Ordinary snapshot credentials stay separate. Never put credentials into SQL, Compose, fixtures or artifacts.

Run the read-only preflight with the intended identity. The extension also validates the bucket before enabling uploads. Keep all completed versions. A failed prerequisite blocks S3 measurement.

```sh
bash benchmarks/s3/preflight.sh
node --test benchmarks/s3/experiment.test.mjs
cargo test -p s3-tests --test benchmark_probe -- --test-threads=1
```

The integration probe requires the [S3 test installation](../../tests/s3/README.md). It checks a private local cluster, the HTTP fixture and the partitioned Stressgres setup and teardown.

To exercise the benchmark executables as well, install PostgreSQL's `pg_stat_statements` and `auto_explain` modules in the private installation. From the repository root, run

```sh
cargo build --locked -p benchmarks
cargo build --locked -p stressgres
BENCHMARKS_BIN="$PWD/target/debug/benchmarks" STRESSGRES_BIN="$PWD/target/debug/stressgres" \
  cargo test --locked -p s3-tests --test benchmark_probe -- --ignored --nocapture --test-threads=1
```

The `background_merge_cutoffs` test runs the background-merge suite for ten seconds each with forced uploads and the default 100 KiB cutoff. It uses a 64 MiB cache and a private loopback endpoint. The two JSON records include completed work, samples of active backends and their wait events, new versions, range reads and execution counters from `auto_explain` for instrumented scans. HTTP counts cover all clients, including maintenance. Upload and HEAD times measure server work in the fixture after receiving the request body. AWS network time, client-side checksums and publication waits need separate measurement. Logging and polling add overhead. The CI suite continues to use forced uploads.

## Full matrix

The following launches ten workflows on the existing benchmark runners. These jobs consume compute, storage and S3 requests. Run from the checked-out branch after pushing it.

```sh
bash benchmarks/s3/run.sh "$(git branch --show-current)"
```

Pass `local` or `s3` as the second argument for one arm. To limit the cost of a smoke test, use the Queries workflow with size `100k` and layout `bm25`. Compare only matching run artifacts.

| Workload       | Coverage                                                                                                                          |
| -------------- | --------------------------------------------------------------------------------------------------------------------------------- |
| Stack Overflow | 100k, 1m and 20m, BM25 and all three vector layouts, including the synonym index. B-tree and GIN controls stay local.             |
| Hacker News    | Benchmarker text and the 28m vector workload with the existing recall targets and filters.                                        |
| Cohere         | 1m and 10m with quantized IVF and existing recall and plan checks.                                                                |
| Stressgres     | All eight suites at their existing duration. Independent servers get separate prefixes and save storage evidence before teardown. |

## Read the results

Download the matching `segments-*-local` and `segments-*-s3` artifacts into separate directories, then run the comparison.

```sh
node benchmarks/s3/report.mjs path/to/local path/to/s3 > comparison.json
```

The JSON records the two values and the percentage change from local. Positive latency changes mean slower queries. Positive QPS or TPS changes mean higher throughput. Missing or invalid samples, timeouts, missed recall targets and a zero denominator have no percentage. Inspect actual recall, probes and sample counts before drawing conclusions.

Stressgres and the one-row Stack Overflow synonym index set `s3_min_segment_size=0` so even small segments exercise S3. Other indexes use the default cutoff.

The storage probe runs after a restart. It checks the intended indexes against the catalog, executes a small lookup on each searchable index and repeats it to check for cache hits. It compares returned IDs with the table. The synonym index has its own S3 prefix so its active bytes can be checked separately.

For first and repeat access, `client_ms` measures the entire probe command, including launching psql, connecting, applying session settings, receiving EXPLAIN output and any Docker overhead. The server's `ms` sums PostgreSQL planning and execution time. For each phase the probe uses the top-level S3 counters when present. Otherwise it sums all nested counters for that phase. Probe latency is separate from workload latency. The subsequent Stack Overflow cache-clearing steps affect OS and PostgreSQL caches. They leave the S3 cache intact. The k6 measurements follow warmup.

Stack Overflow records client elapsed time on an established connection and any S3 counters for the initial query-ID EXPLAIN in `query_id_explain`. This step can warm S3 before the first timed SQL run. A statement timeout here marks the query as timed out and lets the next query run.

Each successful SQL variant is replayed outside the timed loop, before moving to the next heap visibility state. Only an outer ORDER BY imposes a result order. The `answer` digest includes all fields and duplicates. `replay` includes ordered, unordered and distinct row digests and up to 100 example rows. Fields over 128 bytes are shown as lengths and hashes. Column positions preserve duplicate names.

The report distinguishes order, duplicate counts, IDs, scores and remaining values. It hashes each group of columns separately. When the IDs match, it also compares scores and values paired with their IDs across all rows. This detects swaps outside the sample. If those pairs match but the full rows differ even when ignoring order, `associations_changed` flags a change such as scores swapping between two values for the same ID. The tied query families from the earlier comparison also have supplemental replays with a unique final sort key. A missing or different original digest always suppresses the percentage change, even if the supplemental digests match.

If the row count changes during warmup, sampling or replay, the runner emits a warning and saves all corresponding counts in `unstable_rows` alongside the replay evidence. It continues collecting the remaining queries. Every metric for that query has an error and no percentage, even if the final answers match. SQL failures still follow the benchmark's error and timeout settings.

Recall sweeps keep their existing ground truth checks. HN text replays the pinned top-k SQL for every term in the matching k6 term file after timing. The report requires identical terms and ordered IDs. Each dashboard query ID has separate latency and throughput metrics.

Stressgres saves an executed scan on each physical S3 index before teardown, including partition leaves. The report requires a remote read or a cache hit per index. Its CSV sample counts measure polling frequency. The separate `operations.json` counts successful job iterations per server during the measured interval. The report divides those counts by elapsed wall time, including refresh sleeps, for ops/s. The original TPS metric excludes refresh sleeps. A job with no completed work invalidates the comparison.

The remote configuration uses an 8 GiB cache per server and a shared 512 GiB scratch limit. HN alone has roughly 138 GiB of raw vectors. Scratch is a limit on concurrent staged writes. It does not reserve free disk. Verify available disk before large runs.
