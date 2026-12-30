# S3 segment tests

The benchmark probe uses Node.js 24 or later. Use a private PostgreSQL 18 installation with pgvector, pageinspect and pg_walinspect available. Set `PG_CONFIG` to the absolute path of its `pg_config`. Run from the workspace root as an unprivileged user with the project's cargo-pgrx version.

```sh
cargo pgrx install -p pg_search --release --pg-config "$PG_CONFIG" --no-default-features --features pg18,pg_test
cargo test -p s3-tests -- --test-threads=1
cargo run -p s3-tests --example s3_benchmark
```

The tests create temporary clusters with private Unix sockets and run an in-memory, versioned HTTP fixture on loopback. The fixture checks signed request headers, version selection, upload checksums and byte ranges. It can block or corrupt transfers. It does not verify AWS signatures or enforce IAM. The merge tests use backend test hooks. Use a regular build for production.

The placement tests cover the default 100 KiB cutoff, exact byte boundaries, mixed local and remote writes, and recovery. Fixtures that need every segment in S3 set `s3_min_segment_size=0`.

The benchmark checks the exact category filter in EXPLAIN and emits JSON for local storage and for S3 with caching disabled and enabled. The disk sampler records peak logical file sizes in the default PostgreSQL temporary directory and the cache directory every 10 ms. Short-lived files can fall between samples. The WAL measurement includes index block data and full-page images. It can include metadata and does not prove absence of payload across every writer.

## Live measurements

Only use a dedicated, private, versioned test bucket with default encryption and a service identity that has the permissions listed in the [operator guide](../../docs/operate/index-maintenance/s3-segments.mdx). This command creates objects with unique prefixes, incurs storage and request charges, and retains all completed versions.

```sh
export PARADEDB_TEST_S3_PROFILE='{"region":"us-east-1","bucket":"example-search","prefix":"benchmark"}'
cargo run -p s3-tests --example s3_benchmark -- --live
```

The live run records the generated prefixes. Use them to correlate server output with bucket metrics.
