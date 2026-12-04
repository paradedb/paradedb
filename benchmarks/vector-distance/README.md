# SQL vector distance benchmarks

This suite compares `main` using pgvector's `public.vector` with this branch using
`pdb.vector`. It covers `<->`, `<=>`, and `<#>` at 128, 768, and 1536 dimensions.
It creates no search indexes.

## Run

Build and start two PostgreSQL instances, one with `pg_search` from `main` and one
with the candidate revision. Use the same PostgreSQL build and release builds of
both extensions. Install pgvector on the baseline instance. The candidate can
also have pgvector installed; its measurements explicitly use `pdb.vector`.
Both databases must already have `pg_search` installed.

Build the timing helper against that PostgreSQL installation:

```sh
make -C benchmarks/vector-distance PG_CONFIG=/path/to/pg_config
python3 -m venv /tmp/vector-distance-venv
/tmp/vector-distance-venv/bin/pip install -r benchmarks/vector-distance/requirements.txt
```

The shared library must be accessible to both servers at the same absolute path.
It is named `distance_bench.so` on Linux and `distance_bench.dylib` on macOS. The
connections need permission to create a C function; use disposable databases.
The script creates a temporary function and a uniquely named schema on each
connection, then drops its tables after the run.

```sh
/tmp/vector-distance-venv/bin/python benchmarks/vector-distance/benchmark.py \
  --baseline-url postgresql://localhost:5432/vector_bench \
  --candidate-url postgresql://localhost:5433/vector_bench \
  --baseline-ref MAIN_COMMIT \
  --candidate-ref CANDIDATE_COMMIT \
  --library /absolute/path/to/distance_bench.so \
  --data-dir /tmp/vector-distance-fixtures \
  --output /tmp/vector-distance-results.json
```

Defaults: 100,000 rows per dimension, 100,000 distance calls per micro sample,
three warmups, and 15 retained samples. Override `--rows`, `--iterations`,
`--warmups`, or `--samples` for a shorter smoke run or longer measurement.
The data directory caches the deterministic binary COPY fixtures and their
SHA-256 checksums. Both servers load the exact same bytes.

## What is timed

**Microbench:** `distance_bench.c` resolves the actual SQL operator function and
calls its PostgreSQL entry point repeatedly with two real vector datums.
Text parsing and fixture construction happen before the timer. Native calls
include the generated wrapper, argument conversion (`FromDatum` and
`PgVectorRef::from_datum`), and the distance kernel on every iteration. Nothing
is preconverted into a Rust `Vec<f32>` outside the timed loop. The result is
consumed by a checksum so the calls cannot be eliminated. Both engines use the
same call loop, interrupt checks, and checksum accumulation.

**Table scan:** each sample executes the parameterized query below through the
extended query protocol, substituting each of the three operators:

```sql
SELECT id FROM docs ORDER BY embedding <=> $1 LIMIT 10;
```

Server execution time comes from `EXPLAIN (ANALYZE, BUFFERS, TIMING OFF, FORMAT
JSON)`. Every sample must contain a sequential scan visiting all loaded rows,
a sort, and a limit. Index scans and custom scans are rejected. Both schemas are
also checked to contain no indexes. The returned top-ten IDs must agree.
The scan includes actual tuple access, TOAST fetching, distance evaluation, and
sorting. Unlike the microbench's flat parameter datums, larger table vectors
exercise out-of-line storage.

Both sessions disable parallel query and JIT and use the same work memory.
Samples alternate which server runs first, and all post-warmup timings are
preserved alongside their median and range. JSON also records source references,
PostgreSQL and extension versions, execution settings, fixture checksums, returned
IDs, and execution plans. Distance values are checked within single-precision
rounding tolerances.

See [RESULTS.md](RESULTS.md) for the measured release-build comparison and its
hardware and build details.
