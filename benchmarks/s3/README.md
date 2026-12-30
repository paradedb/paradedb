# Local and S3 index comparison

Use the same revision for both arms. The five manual workflows have a `segment_storage` input. The default `standard` mode keeps existing behavior. The `local` and `s3` modes build fresh indexes, bypass indexed snapshots and suppress publishing. They use the dispatched revision of both the extension and benchmark code. They leave versioned S3 objects in place.

## Requirements

The `benchmark-segments` action assumes the `paradedb-benchmark-segments` role in the CI account through GitHub OIDC. Restrict its trust to trusted manual runs of the benchmark workflows. The role needs a 12-hour session for HN and permission to check versioning, public access and encryption on `paradedb-benchmark-segments` in us-east-1. Grant version listing, object uploads, versioned reads and multipart aborts only under `s3-segments/`. The action further restricts sessions to a unique run prefix. Ordinary snapshot credentials stay separate. Never put credentials into SQL, Compose, fixtures or artifacts.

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

The Stressgres S3 arm sets `s3_min_segment_size=0` so even small fixtures exercise remote storage. The other workflows use the index default.

The storage probe runs after a restart. It checks the catalog and active remote bytes, executes a small key lookup on each searchable index and repeats it to check for cache hits. It compares returned IDs with the table. The synonym index is inspected through the catalog. Probe latency is separate from workload latency. The subsequent Stack Overflow cache-clearing steps affect OS and PostgreSQL caches. They leave the S3 cache intact. The k6 measurements follow warmup. Stressgres records per-job and per-server medians under concurrent writes. Its TPS excludes refresh sleeps.

The remote configuration uses an 8 GiB cache per server and a shared 512 GiB scratch limit. HN alone has roughly 138 GiB of raw vectors. Scratch is a limit on concurrent staged writes. It does not reserve free disk. Verify available disk before large runs.
