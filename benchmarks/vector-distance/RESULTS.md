# Native SQL vector distance results

Measured on December 4, 2026. These results do **not** establish performance
parity with pgvector. The original native distance implementation was substantially
slower. The accompanying optimizations remove most of that gap, but native
no-index scans remain 3–15% slower by median in this run. Small-vector microbenchmarks
also retain a significant fixed overhead. x86-64 remains unmeasured.

## Environment and method

- Apple M5, 10 logical CPUs, 24 GiB RAM, macOS 26.5.1, ARM64. This was a local
  shared workstation, not an isolated production benchmark host; raw samples
  include timing variability and outliers.
- Both servers: the same Homebrew PostgreSQL 18.3 release installation, built
  without debug support; its version reports Apple Clang 17.0.0.
- Baseline: `main` at `7c1936d4eefa5bdd760a73f52c8e1aad5c050169`, with its
  release `pg_search` preloaded and pgvector 0.8.2 at
  `cab9da72c04353f143bb06b42ab70a403daac64a`.
- Candidate: `fd50f4dc1737f7d4d42992389ef6e0980e5d4508`, with release
  `pg_search` preloaded. pgvector is installed on both servers, but every candidate
  measurement explicitly uses `pdb.vector` and its own operator function.
- ParadeDB: Rust 1.100.0, Cargo release profile (`opt-level = 3`, thin LTO,
  one codegen unit), same PostgreSQL target for both revisions.
- pgvector: Apple Clang 21.0.0, its normal PGXS `-O2` build with
  `-ftree-vectorize -fassociative-math -fno-signed-zeros -fno-trapping-math`.
  Its Makefile disables `-march=native` on macOS ARM64.
- Both sessions: parallel query off, JIT off, `work_mem = 64MB`,
  `shared_buffers = 256MB`. Only one engine runs at a time; the order alternates
  between samples. These are warmed runs, not cold-storage measurements.
- Each dimension has 100,000 deterministic rows, uniform random float32 values
  in `[-1, 1]`, seed zero. Both engines load identical binary COPY bytes and
  retain their default external storage. Fixture SHA-256 hashes are in the JSON.
- Each micro sample calls the actual SQL operator entry point 1,000,000 times
  on real PostgreSQL datums, including native argument conversion and
  `PgVectorRef::from_datum`. Both engines use the same C timing loop.
- Each scan runs `SELECT id FROM docs ORDER BY embedding OP $1 LIMIT 10`.
  Every measured plan verifies a full sequential scan, sort, limit, and no
  index/custom scan. Larger table vectors exercise TOAST access.
- Three warmups and 15 retained samples per engine/case. Tables show medians;
  native/main ratios above 1 mean native is slower. Every case passed the
  distance tolerance check and returned the same top-ten IDs on both engines.

The [runner documentation](README.md) describes setup and measurement boundaries.
The [complete final output](results/2026-12-04-arm64-after.json) retains every
sample, final plans, settings, source references, fixture hashes, and returned IDs.

## Datum microbenchmarks

| Dimensions | Operator | main / pgvector (ns/call) | Native (ns/call) | Native / main |
| ---------- | -------- | ------------------------- | ---------------- | ------------- |
| 128        | `<->`    | 7.01                      | 15.63            | 2.232x        |
| 128        | `<=>`    | 10.36                     | 18.55            | 1.790x        |
| 128        | `<#>`    | 6.57                      | 15.61            | 2.376x        |
| 768        | `<->`    | 40.75                     | 44.41            | 1.090x        |
| 768        | `<=>`    | 52.00                     | 53.78            | 1.034x        |
| 768        | `<#>`    | 35.21                     | 45.02            | 1.278x        |
| 1536       | `<->`    | 79.02                     | 83.98            | 1.063x        |
| 1536       | `<=>`    | 103.10                    | 96.89            | 0.940x        |
| 1536       | `<#>`    | 71.24                     | 78.30            | 1.099x        |

## Unindexed table scans

Times are PostgreSQL execution milliseconds from
`EXPLAIN (ANALYZE, BUFFERS, TIMING OFF, FORMAT JSON)`, excluding planning,
client latency, and text parameter parsing.

| Dimensions | Operator | main / pgvector (ms) | Native (ms) | Native / main |
| ---------- | -------- | -------------------- | ----------- | ------------- |
| 128        | `<->`    | 6.34                 | 6.90        | 1.089x        |
| 128        | `<=>`    | 6.26                 | 7.19        | 1.148x        |
| 128        | `<#>`    | 6.29                 | 6.92        | 1.100x        |
| 768        | `<->`    | 154.68               | 162.47      | 1.050x        |
| 768        | `<=>`    | 151.08               | 157.26      | 1.041x        |
| 768        | `<#>`    | 149.25               | 160.66      | 1.076x        |
| 1536       | `<->`    | 248.59               | 274.22      | 1.103x        |
| 1536       | `<=>`    | 242.12               | 249.58      | 1.031x        |
| 1536       | `<#>`    | 246.21               | 260.48      | 1.058x        |

## Regression found and changes made

The first release-build comparison used the prior native implementation at
`d2a44dd07602ade4262a41b0cc3c4d3702f6ce15`, against the same `main` revision
and identical 100,000-row fixtures. It used 100,000 calls per micro sample,
two warmups, and five retained samples. The following before/after values come
from separate runs; only the final comparison's raw output is checked in.

| Dimensions | Operator | Prior native (ns/call) | Optimized native (ns/call) |
| ---------- | -------- | ---------------------- | -------------------------- |
| 128        | `<->`    | 70.29                  | 15.63                      |
| 128        | `<=>`    | 88.41                  | 18.55                      |
| 128        | `<#>`    | 30.56                  | 15.61                      |
| 768        | `<->`    | 404.68                 | 44.41                      |
| 768        | `<=>`    | 471.18                 | 53.78                      |
| 768        | `<#>`    | 86.32                  | 45.02                      |
| 1536       | `<->`    | 777.74                 | 83.98                      |
| 1536       | `<=>`    | 927.03                 | 96.89                      |
| 1536       | `<#>`    | 167.40                 | 78.30                      |

The original implementation already borrowed datum storage. Its serial distance
reductions still prevented effective SIMD execution. Native SQL operators now
use independent float32 accumulators and balanced reductions, with fused
multiply-add where the compilation target supports it. This lets LLVM vectorize
the ARM64 kernels without globally enabling fast-math. Cosine retains a float64
fallback for overflow, underflow, and zero norms. Flat datums also bypass an
unnecessary detoasting call. Existing index-routing distance code is unchanged.

At 1536 dimensions, native L2 fell from about 778 to 84 ns/call and cosine from
927 to 97 ns/call. Their original unindexed scan medians were 326 and 395 ms;
the final native medians are 274 and 250 ms. The final paired baseline values
above are the appropriate comparison with pgvector.

## Remaining performance gap

At 128 dimensions, native calls take about 8–9 ns more than pgvector; the measured
native/main ratios are 1.79–2.38x. At larger dimensions most microbenchmarks are
within roughly 10%, but 768-dimension inner product remains 28% slower; only
1536-dimension cosine is faster in this run. Scan medians are slower in all nine
cases, with overlapping timing ranges in some cases and larger outliers at
1536 dimensions. These measurements do not isolate the remaining wrapper,
detoasting, allocation, or kernel costs from one another.

The remaining gap and an x86-64 run on representative deployment hardware are
still needed before claiming this replacement is no slower. This suite measures
single-process, warmed, no-index execution; it does not establish indexed-search,
cold-I/O, concurrent, or cross-platform performance.
