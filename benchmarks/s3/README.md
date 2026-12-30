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

The storage probe runs after a restart. It checks the intended indexes against the catalog, executes a small lookup on each searchable index and repeats it to check for cache hits. It compares returned IDs with the table. The synonym index has its own S3 prefix so its active bytes can be checked separately. Probe latency is separate from workload latency. The subsequent Stack Overflow cache-clearing steps affect OS and PostgreSQL caches. They leave the S3 cache intact. The k6 measurements follow warmup.

Stack Overflow replays each successful SQL variant outside the timed loop, before moving to the next heap visibility state. It hashes complete rows, preserving duplicates and sorting the hashes for unordered queries. A missing or different digest suppresses the query's percentage change. This can also happen when tied scores produce different top results. Recall sweeps keep their existing ground truth checks. HN text replays the pinned top-k SQL for every term in the matching k6 term file after timing. The report requires identical terms and ordered IDs. Each dashboard query ID has separate latency and throughput metrics.

Stressgres saves an executed scan on each physical S3 index before teardown, including partition leaves. The report requires a remote read or a cache hit per index. Its CSV sample counts measure polling frequency. The separate `operations.json` counts successful job iterations per server during the measured interval. The report divides those counts by elapsed wall time, including refresh sleeps, for ops/s. The original TPS metric excludes refresh sleeps. A job with no completed work invalidates the comparison.

The remote configuration uses an 8 GiB cache per server and a shared 512 GiB scratch limit. HN alone has roughly 138 GiB of raw vectors. Scratch is a limit on concurrent staged writes. It does not reserve free disk. Verify available disk before large runs.
