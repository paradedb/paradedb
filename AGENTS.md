# Working on ParadeDB

ParadeDB adds full-text search, vector search, and analytics to PostgreSQL through the `pg_search` extension. This repository is a Rust workspace. Read [CONTRIBUTING.md](CONTRIBUTING.md) for contribution, testing, and release requirements.

## Find the code

| Area                                                                    | Where to look                                                                                          |
| ----------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------ |
| Extension entry point, SQL functions and operators, index access method | [`pg_search/src/`](pg_search/src/)                                                                     |
| PostgreSQL planner integration and custom scans                         | [`planner/`](planner/), [`basescan/`](basescan/), [`joinscan/`](joinscan/), [`scan/`](scan/)           |
| Index queries, writes, and storage                                      | [`index_read/`](index_read/), [`index_write/`](index_write/), [`storage/`](storage/)                   |
| Shared PostgreSQL and search helpers, tokenization                      | [`common/`](common/), [`tokenizers/`](tokenizers/)                                                     |
| SQL regression tests and client integration tests                       | [`pg_search/tests/pg_regress/`](pg_search/tests/pg_regress/), [`tests/`](tests/)                       |
| Workload tests and benchmarks                                           | [`stressgres/`](stressgres/), [`dst/`](dst/), [`benchmarks/`](benchmarks/)                             |
| Extension upgrades and public documentation                             | [`pg_search/sql/unreleased/`](pg_search/sql/unreleased/), [`schemabot/`](schemabot/), [`docs/`](docs/) |

For SQL behavior, start with a nearby regression test. Follow the SQL operator or index definition into `pg_search`, then trace the relevant planner, scan, or index code. Each crate's `Cargo.toml` describes its role and dependency boundaries.

## Build and run

Use the Rust toolchain in [`rust-toolchain.toml`](rust-toolchain.toml) and install the `cargo-pgrx` version matching [`Cargo.toml`](Cargo.toml). The [extension README](pg_search/README.md#prerequisites) covers dependencies and initializing PostgreSQL with pgrx.

- Run `cargo pgrx run` from `pg_search/` to build the extension and open a local PostgreSQL session. Configure `shared_preload_libraries` first as shown in the [extension README](pg_search/README.md#running-the-extension).
- Run `PGVER=19.0 ./scripts/pg_search_run.sh` from the repository root to install the extension and start a test database using the repository helper.
- Target individual packages with `cargo check -p <crate>`. Running Cargo from the workspace root without a package flag selects the extension's default workspace members. Use `-p` for tools outside that set.

## Choose a test

| Change                                                            | Test                                                                                                                                                                                                   |
| ----------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| SQL results or query plans                                        | From `pg_search/`, run `cargo pgrx regress --auto pg19 PREFIX_your_test`. See the [regression test guide](pg_search/tests/pg_regress/README.md) for fixtures and expected output.                      |
| Pure Rust behavior                                                | Run `cargo test -p <crate> -- <test_name>`. A plain `#[test]` has to run without PostgreSQL backend symbols, including through its dependencies.                                                       |
| Behavior that needs a PostgreSQL backend                          | Use a `#[pg_test]` in a `#[pgrx::pg_schema]` test module. See the [extension testing guide](pg_search/README.md#testing) for the module attributes.                                                    |
| Client behavior, multiple connections, or generated inputs        | Run the relevant [integration test](tests/README.md) against a local PostgreSQL instance with the extension installed. The [test helper](scripts/pg_search_test.sh) can build and start that instance. |
| Workloads involving concurrency, replication, or sustained writes | Choose a representative [Stressgres suite](stressgres/README.md).                                                                                                                                      |
| Extension upgrades                                                | Follow the [upgrade test guide](.github/actions/test-pg_search-upgrade/README.md).                                                                                                                     |

Use a dedicated test database for regression tests. Start with the narrowest relevant test, then expand coverage for shared code. When a change affects query planning or pushdown, use `EXPLAIN` to verify the intended execution path as well as SQL results. Compare performance on the same data and configuration.

## Change SQL or documentation

- Keep SQL-facing pgrx definitions in the extension crate where possible. If a definition must live in a subcrate, follow the linker guidance in the [crate layout notes](pg_search/README.md#crate-layout).
- For extension schema changes, provide the [SQL migration fragment](CONTRIBUTING.md#release-fragments) alongside the schema definition. Use [SchemaBot](schemabot/README.md) to check the upgrade path.
- Add a changelog fragment for user-facing changes that need one. Edit public docs under `docs/`, and update `docs/docs.json` when changing navigation. Run `mint broken-links` from `docs/` after changing links. The [docs README](docs/README.md) covers preview and publishing.
- Run `cargo fmt --all -- --check` for Rust changes. Record the tests and benchmarks you ran and any checks you couldn't run.

For application usage, see the [ParadeDB coding-agent guide](https://www.paradedb.com/docs/start/ai-agents).
