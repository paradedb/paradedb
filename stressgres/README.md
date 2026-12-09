# Stressgres

Stressgres is a stress-testing tool for ParadeDB and standard PostgreSQL, featuring both a text UI and an automated headless mode. We use it for local development and in CI to replicate and test against representative customer workloads, called suites.

## Quickstart

- Run the interactive UI against a suite:

```bash
cargo run -p stressgres -- ui stressgres/suites/single-node-planner-paths.toml
```

- Run headless mode with logging:

```bash
cargo run -p stressgres -- headless stressgres/suites/single-node-planner-paths.toml --runtime=300000 --log-file=logs/test.log
```

- Run headless mode tolerating transient database faults (e.g. during DST runs)

```bash
cargo run -p stressgres -- headless stressgres/suites/single-node-planner-paths.toml --runtime=300000 --reconnect-grace=30000
```

- Run a suite against a throwaway Postgres cluster built from a given `pg_config`:

```bash
cargo run -p stressgres -- auto /path/to/pg_config stressgres/suites/single-node-planner-paths.toml /tmp/stressgres-data --runtime 300000
```

Suites are TOML files in `stressgres/suites/`. Each suite describes a planner workload or PostgreSQL topology exercised by Stressgres.

A job can verify its query plan once whenever Stressgres opens a connection. Use a
string for one required fragment or an array when several nodes must be present;
the checks are case-insensitive and run after `on_connect` settings:

```toml
[[jobs]]
on_connect = "SET max_parallel_workers_per_gather = 0"
sql = "SELECT id FROM test WHERE message ||| 'beer' LIMIT 10"
sql_plan_contains = ["TopKScanExecState", "Custom Scan"]
```

## Docker

To run Stressgres from within Docker, use:

```bash
docker run --rm paradedb/stressgres:latest /symbols/stressgres headless stressgres/suites/single-node-planner-paths.toml
```

The image includes the suites and a prebuilt Stressgres binary at `/symbols/stressgres`, and can run in air-gapped DST environments. It disables the `graph` feature to omit native font dependencies.

For an interactive shell:

```bash
docker run -d --name stressgres paradedb/stressgres:latest
docker exec -it stressgres bash
```

### Docker Hub

To publish the Stressgres image to Docker Hub, trigger a workflow dispatch of `Publish Stressgres (Docker)` from the Actions tab. This is useful to get updated Stressgres binaries to our BYOC end-to-end testing framework.

## Deterministic Simulation Testing

Stressgres runs in a Docker image for deterministic simulation testing (DST). Antithesis is the current DST provider. Each suite has a `first_<suite>.sh` setup script under `stressgres/suites/antithesis/`; the shared `singleton_driver_stressgres.sh` then runs the selected workload under fault injection. For more information on Antithesis test commands, see [the Antithesis documentation](https://antithesis.com/docs/test_templates/first_test/).

To add a new suite:

- Create the corresponding `first_<suite>.sh` setup script.

- Trigger a release of the Docker image to the Antithesis registry via the `Test pg_search (Antithesis)` workflow. This workflow builds and publishes the latest commit ParadeDB and Stressgres Docker images to Antithesis, and triggers a test run.

If it behaves as desired, merge your new singleton driver to `main`. The new suite will then be added to the nightly DST runs.

### Connection Strings

For DST, we deploy the ParadeDB CloudNativePG cluster with a manifest that hardcodes a dummy password. This ensures we can modify the Stressgres suite `connection_string` without needing to extract passwords dynamically.

The manifests can be found at `docker/manifests/antithesis-paradedb.yaml` in `paradedb/paradedb`/`paradedb/paradedb-enterprise` and the password used in the singleton driver files must match.

## Vector maintenance

Run the workload against a development database with pgvector and this checkout’s build of
`pg_search`. Connect as a superuser so Stressgres can register its session-local index
diagnostic. Each run creates a scratch schema and drops it on exit.

```sh
PGDATABASE=vector_lab cargo run -p stressgres --no-default-features -- vectors --tui
```

The update workload bulk builds 10,000 two-dimensional vectors into four partitions, then
moves random rows between regions and rotates two of the ten nearest neighbors at one query
location per batch. The cohort schedule supplies exact neighbors for ten queries at the
default size. Stressgres periodically checks them against an exact scan. Use
`--workload growth` to append batches, `--probe-budget` to vary ANN probing, and
`--mutable-rows` to set the mutable segment row limit (default zero).

The segment pane groups segments with partition centroids by size and gives unpartitioned
segments their own lane. The scatter samples live vectors by position and marks recent
moves with larger dots. The charts share a time axis for mean recall@10, client-side p50/p90
ANN query latency, and committed write batches per second of unpaused time. Each ANN probe
uses a custom plan so PostgreSQL can plan for the supplied vector and limit.

Press **Space** to pause, **n** to step, **←/→** to inspect checkpoints, **↑/↓** to select a
segment, **a** to clear selection, **c** to cycle colors, **o** to show older versions,
**m** to toggle movement, **t** to expand the charts, and **q** to quit.

For a repeatable headless run, stream each checkpoint to a new JSONL file. Each record
contains segment metadata and points, sampled older versions and counts, probe results,
the query plan, and any index check failures.

```sh
PGDATABASE=vector_lab cargo run -p stressgres --no-default-features -- vectors \
  --seed 42 --batches 20 --reindex --output checkpoints.jsonl
```
