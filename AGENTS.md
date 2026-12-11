# Working on ParadeDB

ParadeDB is a PostgreSQL search extension. The Rust workspace lives at the repository root, and `pg_search/` contains the extension. See [CONTRIBUTING.md](CONTRIBUTING.md) for setup and test conventions.

## Build and test

- Use the Rust toolchain pinned in `rust-toolchain.toml` and the pgrx version specified in the workspace. Follow the setup in the contribution guide before building the extension.
- Run `cargo fmt --all -- --check` for Rust formatting.
- Run SQL regression tests from `pg_search/` with `cargo pgrx regress --auto`. To target one test, pass the PostgreSQL version and test name, for example `cargo pgrx regress --auto pg19 PREFIX_your_test`.
- Use the test suite that matches the behavior under change. The contribution guide explains when to use SQL regression tests, Rust tests, integration tests, and Stressgres.

## Documentation

- Edit Mintlify pages under `docs/`. Update `docs/docs.json` for navigation changes.
- Run `python3 .github/scripts/generate_docs_llms.py` after changing navigation or page metadata.
- Run `mint broken-links` from `docs/` to check links. See [docs/README.md](docs/README.md) for preview and publishing.
- For guidance on using ParadeDB in an application, see the [coding-agent guide](https://www.paradedb.com/docs/start/ai-agents).
