# Preparing a Dataset

This document covers how to onboard a new non-synthetic dataset (or re-sample an existing one) for CI benchmarks.

## User vs CI Responsibilities

- **User (one-time per dataset or sample refresh)**: upload source Parquet files to S3, add the dataset config and SQL files under `benchmarks/datasets/{dataset-name}/`, run `sample` (and `convert` if the dataset loads from CSV), and register the dataset/sizes in `.github/workflows/generate-benchmark-snapshots.yml`.
- **CI (`.github/workflows/generate-benchmark-snapshots.yml`)**: loads each sampled dataset into a `c8gd.metal-24xl` cluster (`load-heap`) and publishes a reusable pgBackRest heap snapshot (`snapshot-heap`) under `snapshots/pg19/` for Stack Overflow (PG19) or `snapshots/pg18/` for Cohere and MS MARCO (PG18). The path under it is `{dataset}/{version}/{size}/pg_backrest/`, where `{version}` is the last segment of the dataset's `s3_base_path`.
- **CI (benchmark workflows)**: automatically build, cache, and restore indexed snapshots under `s3://paradedb-benchmark/index-cache/v1/...` on top of those heap snapshots whenever index-affecting inputs change. You never need to build or upload index snapshots manually.

Unless otherwise noted, run local commands from the `benchmarks/` directory.

## Step 1: Load Source Data into S3

Upload your source data as partitioned Parquet files to S3. Each table should be in its own subdirectory under a `source/parquet/` path (filename does not matter):

```text
s3://<dataset-bucket>/datasets/{dataset-name}/v1/source/parquet/
├── {table_a}/
│   ├── part-0001.parquet
│   ├── part-0002.parquet
│   └── ...
├── {table_b}/
│   └── ...
└── {table_c}/
    └── ...
```

For example, for Stack Overflow:

```text
s3://<dataset-bucket>/datasets/stackoverflow/v1/source/parquet/
├── stackoverflow_posts/
├── comments/
└── users/
```

## Step 2: Create the Dataset Config and Schema

Create `datasets/{dataset-name}/config.toml` and `datasets/{dataset-name}/create_tables.sql` (plus `indexes/`, `queries/`, and an optional `after_create_index.sql`). The config specifies the root table (sampled directly) and how child tables join to it:

```toml
sampling_seed = 723
s3_base_path = "s3://<dataset-bucket>/datasets/root_dataset/v1"

[root_table]
name = "root_table_name"
primary_key = "id"

[[tables]]
name = "child_table"
parent = "root_table_name"
parent_join_col = "id"
join_col = "parent_id"
```

Fields:

- `sampling_seed`: Seed for deterministic, reproducible sampling.
- `s3_base_path`: Default S3 prefix read by `load-heap` in CI (and locally). Its last segment, such as `v2`, is the data version, and the heap snapshot path includes it.
- `load_format`: `csv` (default) or `parquet`. Datasets that set `load_format = "parquet"` can skip Step 4. A Parquet file must have every column of its table, except the `GENERATED` ones.
- `[root_table]`: Primary table; `--rows` controls how many rows are sampled from it.
- `primary_key`: Unique, non-null key used for deterministic root-table sampling.
- `[[tables]]`: One entry per non-root table, specifying `parent`, `parent_join_col`, and `join_col`.

Child tables are filtered via an inner join with their parent in topological order so referential integrity is preserved across the sample. See `datasets/stackoverflow/config.toml` for a full example.

## Step 3: Sample the Source Data

Run `sample` once for each dataset size you need. Output goes to `sampled/{size}/parquet/`:

```bash
# Sample to 100k rows
cargo run --release -- sample \
  --input s3://<dataset-bucket>/datasets/stackoverflow/v1/source/parquet/ \
  --output s3://<dataset-bucket>/datasets/stackoverflow/v1/sampled/100k/parquet/ \
  --config ./datasets/stackoverflow/config.toml \
  --rows 100000

# Sample to 1m rows
cargo run --release -- sample \
  --input s3://<dataset-bucket>/datasets/stackoverflow/v1/source/parquet/ \
  --output s3://<dataset-bucket>/datasets/stackoverflow/v1/sampled/1m/parquet/ \
  --config ./datasets/stackoverflow/config.toml \
  --rows 1000000
```

Notes:

- The output path must be empty (no pre-existing data).
- For small targets (`<= 100k` rows), sampling is exact using reservoir sampling. For larger targets, it uses system sampling and is approximate (within ~3-5%).
- Use `--dry-run` to validate inputs and check planned row counts without writing.

## Step 4: Convert Sampled Data to CSV (CSV Datasets Only)

Skip this step if `config.toml` sets `load_format = "parquet"`. Stack Overflow is one of them. [stackoverflow/README.md](stackoverflow/README.md) shows how to add the embeddings to its sampled data. Otherwise, run `convert` for each sampled size to produce `sampled/{size}/csv/`:

```bash
cargo run --release -- convert \
  --input s3://<dataset-bucket>/datasets/stackoverflow/v1/sampled/100k/parquet/ \
  --output s3://<dataset-bucket>/datasets/stackoverflow/v1/sampled/100k/csv/ \
  --tables stackoverflow_posts,comments,users
```

Notes:

- The output path must be empty; row counts are verified after conversion.
- Use `--dry-run` to validate without writing.
- AWS credentials must be accessible via the standard credential chain (env vars, `~/.aws/credentials`, or instance metadata).

## Step 5: Generate Heap Snapshots in CI

Before merging, you can smoke-test a small sample locally on your laptop with `load-heap` and `benchmark` (see [README.md](README.md)).

To generate the real CI heap snapshots:

1. Register the dataset and its sizes in `.github/workflows/generate-benchmark-snapshots.yml` and merge to `main`.
2. Trigger the snapshot workflow on `main`:

```bash
gh workflow run generate-benchmark-snapshots.yml \
  --repo paradedb/paradedb --ref main \
  -f dataset=stackoverflow -f size=100k
```

Leave `-f size` blank to snapshot all registered sizes for that dataset. The workflow provisions a `c8gd.metal-24xl` cluster, runs `load-heap` (which loads the data, compacts with `VACUUM FULL` to eliminate bulk-extended `PageIsNew` pages, runs `VACUUM (FREEZE, ANALYZE)` + `CHECKPOINT`, and verifies 100% visibility-map coverage via `pg_visibility_map_summary`), clears any prior heap snapshot at that prefix, stops Postgres, and uploads a cold pgBackRest backup via `snapshot-heap`.

## Step 6: How Benchmark CI Uses the Snapshots

Once heap snapshots exist in S3, benchmark workflows handle everything downstream:

1. Each benchmark run computes an index fingerprint from `index_write`'s Cargo closure, index DDL/load configs, the active heap backup label, and build settings.
2. `restore-snapshot --index <name>` checks `s3://paradedb-benchmark/index-cache/v1/{dataset}/{size}/{index}/pg{major}-{arch}/{fingerprint}/ready.json`:
   - On a hit, it restores the cached indexed cluster, verifies the freshly built `pg_search` binary in place (`refresh-extension --mode index`), and verifies 100% visibility-map coverage directly via `pg_visibility_map_summary` without rebuilding the index or re-running `VACUUM ANALYZE`.
   - On a miss (including after a heap snapshot refresh, since the heap backup label enters the fingerprint), it restores the heap snapshot, builds the index, freezes, checkpoints, and verifies the visibility map before (on `main`) publishing the indexed snapshot to `index-cache/` via `.github/actions/publish-index-snapshot`.

## Final S3 Layout

```text
s3://paradedb-benchmark/
├── datasets/{dataset-name}/v1/
│   ├── source/parquet/{table}/
│   └── sampled/{size}/{parquet|csv}/{table}/
├── snapshots/pg{major}/{dataset-name}/v1/
│   └── {size}/pg_backrest/
└── index-cache/v1/
    └── {dataset-name}/{size}/{index}/pg{major}-{arch}/{fingerprint}/
        ├── ready.json
        └── runs/{upload_id}/pg_backrest/
```
