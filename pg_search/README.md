# pg_search

This README covers development of the `pg_search` extension. For installation, deployment, and usage, see the [ParadeDB documentation](https://www.paradedb.com/docs/start/introduction).

`pg_search` is supported on official PostgreSQL Global Development Group Postgres versions, starting at PostgreSQL 15.

## Crate Layout

`pg_search` is split into multiple internal workspace crates (plus the top-level `pg_search` `cdylib` crate) to enable parallel compilation across subsystems. Each crate's `Cargo.toml` has comments on its `[dependencies]` section explaining the crate's role and which dependencies are discouraged (and why).

SQL-generating `pgrx` items (`#[pg_extern]`, `#[pg_operator]`, `#[pg_aggregate]`, `#[pg_cast]`, `#[derive(PostgresEnum)]`, `extension_sql!`) normally live in `pg_search` so the `cdylib` exports their C symbols and `.pgrxsc` / `__DATA,__pgrxsc` linker section entries. When a `#[derive(PostgresType)]` or `#[pg_extern]` must live in a sub-crate (for example due to Rust's orphan rules), its generated symbols must be referenced in `_SUBCRATE_PGRX_ANCHORS` in `pg_search/src/lib.rs` so the linker retains the object file from the `rlib` archive.

## Prerequisites

### Rust

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
rustup install stable
```

### pgrx

The `cargo-pgrx` version must match the `pgrx` dependency declared in the [workspace `Cargo.toml`](../Cargo.toml). On Linux, `pgrx` also requires `libclang`, and [`.cargo/config.toml`](../.cargo/config.toml) links Linux builds with `lld`:

```bash
# Ubuntu
sudo apt install libclang-dev lld

# Arch Linux
sudo pacman -S extra/clang extra/lld
```

Then install `cargo-pgrx` and let it bootstrap a managed PostgreSQL installation under `~/.pgrx/`:

```bash
cargo install --locked cargo-pgrx --version 0.20.1

# On macOS, if `cargo pgrx init` fails with ICU-related errors, run
# `brew install pkgconf icu4c`
# and then run
# `export PKG_CONFIG_PATH="/opt/homebrew/opt/icu4c@79/lib/pkgconfig"`
# (the icu4c version may differ depending on what Homebrew has installed)

cargo pgrx init
```

`cargo pgrx init` builds every supported Postgres version this project targets (currently 15–19) into `~/.pgrx/<version>/pgrx-install/` and points future `cargo pgrx` commands at it — no system Postgres required. To target only a single version, pass e.g. `cargo pgrx init --pg19 download`.

## Running the Extension

`pg_search` must be loaded via `shared_preload_libraries`. Before running for the first time, add it to the pgrx-managed `postgresql.conf` (replace `19` with your target version):

```bash
echo "shared_preload_libraries = 'pg_search'" >> ~/.pgrx/data-19/postgresql.conf
```

Then start an interactive Postgres session with the extension built and loaded:

```bash
cargo pgrx run
```

Inside Postgres, create the extension:

```sql
CREATE EXTENSION pg_search;
```

## Modifying the Extension

After making changes to the extension code:

1. Recompile and start Postgres:

   ```bash
   cargo pgrx run
   ```

2. Recreate the extension to load the latest changes:

   ```sql
   DROP EXTENSION pg_search;
   CREATE EXTENSION pg_search;
   ```

3. **Schema Migrations:** If your changes introduce or modify extension SQL objects (functions, types, opclasses, etc.), you must provide an unreleased migration fragment in `pg_search/sql/unreleased/<PR_NUMBER>.<desc>.sql`. See [`CONTRIBUTING.md`](../CONTRIBUTING.md#pull-request-workflow) for details.

## Execution Model and Runtime Invariants

`pg_search` integrates DataFusion and Tantivy with PostgreSQL using a hybrid threading and resource-lifetime model:

- **Multi-threaded Tokio runtime with main-thread PostgreSQL FFI:** [`PgTokioRuntime`](../common/src/postgres/customscan/mpp/interrupt.rs) runs a multi-threaded Tokio worker pool (`worker_threads(2)`) whose background worker threads mask asynchronous PostgreSQL signals (`ScopedSignalMask` and `on_thread_start`) so signals are delivered only to the backend main thread. All PostgreSQL FFI, Tantivy segment/reader operations, and non-`Send` destructors must run on the backend main thread via `MainThreadExecutor` (`run_on_main_thread`, `try_run_on_main_thread`, `drop_on_main_thread`, and `MainThread<T>` guarded by a `!Send + !Sync` `MainThreadToken`).
- **Error propagation on MPP parallel workers:** On parallel workers, `datafusion-distributed` executes plan decoding and streams inside detached `tokio::spawn` tasks. Fallible worker paths must use `try_run_on_main_thread` (or `catch_worker_panic`) so PostgreSQL `ereport(ERROR)` panics are caught on the main thread and returned as `Err(DataFusionError::Execution(...))` over gRPC, while panics on the leader still unwind natively with their original SQLSTATE.
- **Interrupts and lifecycle hooks:** `HeldInterrupts` brackets `PgTokioRuntime::block_on` with `HOLD_INTERRUPTS()` / `RESUME_INTERRUPTS()` so `ProcessInterrupts()` cannot `siglongjmp` across live Tokio frames. Per-PID PostgreSQL hooks (`before_shmem_exit`, `RegisterXactCallback`, `RegisterSubXactCallback`, and `RegisterResourceReleaseCallback`) join live worker pools before `PGSharedMemoryDetach` or `ResourceOwnerRelease`.
- **Drop safety:** In `pgrx`-linking crates, `Drop` implementations that touch PostgreSQL APIs must use `impl_safe_drop!` ([`common/src/postgres/utils.rs`](../common/src/postgres/utils.rs)) and gate C cleanup with `ResourceOwnerStamp` ([`common/src/postgres/resowner.rs`](../common/src/postgres/resowner.rs)) rather than calling `IsTransactionState()` directly (enforced by [`.github/scripts/check_impl_drop.py`](../.github/scripts/check_impl_drop.py)). Types that may drop on Tokio worker threads (such as `HeapBufferPin`, `FFHelper`, and `VisibilityChecker`) forward cleanup to `drop_on_main_thread`. Never panic inside `Drop`.
- **Batched late materialization and storage:** ParadeDB maps Tantivy onto PostgreSQL `shared_buffers` through `MvccDirectory` (so fast-field reads show up in `Buffers: shared hit`) and defers expensive materialization until after filtering, joins, and Top-K. Heap checks run in batches via `VisibilityChecker` (checking the visibility map and segment proof ranges before fetching heap tuples), and Tantivy columnar reads stay batched with fast-field fetches (`TantivyFetchExec`) and compressed dictionary decoding (`TantivyDecodeExec`, `TermOrdinal -> String/Bytes`) pushed as late in the plan as possible. Never materialize mutable segments or open `.term`/`.idx` across all segments during planning.

## Testing

Unit tests live across `pg_search` and its internal workspace crates and run with:

```bash
cargo test -p <crate> -- a_specific_method_to_run
```

There are two kinds of unit tests in `pg_search`:

- **Pure Rust unit tests (`#[test]`):** Defined inside `#[cfg(test)] mod tests`. They run directly in the standalone test binary without starting Postgres, so they must not call code that transitively references Postgres (`pgrx` / `pg_sys`) symbols (such as GUC accessors, full session builders, or plan codecs). If a `#[test]` pulls in Postgres backend symbols (like `_BufferBlocks` or `_CurrentMemoryContext`), the test binary will fail to link on Linux or abort on startup on macOS with `dyld: symbol not found in flat namespace`. Do not work around this with `cshim`; instead, either simplify the test to avoid the transitive `pg_sys` dependency or convert it to a `#[pg_test]`.
- **In-Postgres unit tests (`#[pg_test]`):** Run inside a Postgres backend as SQL functions and can use the full `pgrx` API. The annotation automatically reinstalls the extension — no manual install needed. Enclosing modules for `#[pg_test]` must be annotated with both `#[cfg(any(test, feature = "pg_test"))]` and `#[pgrx::pg_schema]` so `pgrx` exports the SQL wrapper when building the extension for tests. Place new `#[pg_test]` functions in existing modules where possible, and panic/unwrap on failures rather than returning `Result`.

When debugging inside PostgreSQL (including `#[pg_test]` and `pg_regress`), use `pgrx::warning!` for temporary debug output: it renders inline in `pg_regress` `.out` files and client logs, whereas `(e)println!` does not. Remove temporary warnings before committing.

For the other test categories (pg regress, integration tests, client property tests, stress tests, upgrade tests), see:

- [`pg_search/tests/pg_regress/README.md`](tests/pg_regress/README.md) — pg_regress tests
- [`tests/README.md`](../tests/README.md) — integration tests and client property tests
- [`stressgres/README.md`](../stressgres/README.md) — Stressgres, the stress-testing tool used locally and in CI
- [`CONTRIBUTING.md#testing`](../CONTRIBUTING.md#testing) — overview of all test categories and when to use which
- [`test-pg_search-upgrade/README.md`](../.github/actions/test-pg_search-upgrade/README.md) — compatibility tests for extension version upgrades

## Benchmarks

See [`benchmarks/README.md`](../benchmarks/README.md).
