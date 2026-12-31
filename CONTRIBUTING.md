# Contributing to ParadeDB

Welcome! We're excited that you're interested in contributing to ParadeDB and want to make the process as smooth as possible.

If you have questions, reach out in the [ParadeDB Community Slack](https://www.paradedb.com/slack) or email [support@paradedb.com](mailto:support@paradedb.com).

## Code of Conduct

Please follow our [Code of Conduct](CODE_OF_CONDUCT.md). You can report unacceptable behavior to [community@paradedb.com](mailto:community@paradedb.com).

## Reporting a Bug

Search [GitHub Issues](https://github.com/paradedb/paradedb/issues) for an existing report. If you open a new issue, include the ParadeDB and PostgreSQL versions, the expected and actual results, and the smallest SQL script or test that reproduces the problem. For a query planning or performance issue, include the relevant `EXPLAIN` output and enough detail about the data and configuration to reproduce it. For security reports, follow [SECURITY.md](SECURITY.md).

## Selecting GitHub Issues

All external contributions should be associated with a GitHub issue. If there is no open issue for the bug or feature that you'd like to work on, please open one first. When selecting an issue to work on, we recommend focusing on issues labelled `good first issue`.

Ideal issues for external contributors include well-scoped, individual features (e.g. adding support for a new tokenizer), as those are less likely to conflict with our general development process. We welcome small documentation contributions that accompany a feature, correct wrong information or fix typos, but will not accept "general improvement" documentation PRs.

## Claiming GitHub Issues

Before claiming an issue, check that it is not already assigned and that nobody else is working on it. Comment `/take` on an unassigned issue to have the workflow automatically assign it to you. If you can no longer work on an assigned issue, let us know in the issue comments and release the assignment.

If you are an external contributor, please work on one pull request at a time. Wait until it is merged or closed before opening another.

## Development Workflow

ParadeDB's `pg_search` Postgres extension is written in Rust and distributed as
prebuilt extension packages and Docker images. Development is done with `pgrx`.
For instructions on setting up your development environment, building, and running
`pg_search` locally, see the [pg_search README](pg_search/README.md).

## Pull Request Workflow

All changes to ParadeDB happen through GitHub pull requests. Here is the recommended flow for making a change:

1. Before working on a change, please check if there is already a GitHub issue open for it.
2. If there is not, please open an issue first. This gives the community visibility into your work and allows others to make suggestions and leave comments.
3. Fork the ParadeDB repo and branch out from the `main` branch.
4. Install [prek](https://github.com/j178/prek) hooks within your fork with `prek install` to ensure code quality and consistency with upstream.
5. Make your changes and add tests; we will not merge a feature without appropriate tests. Evaluate deprecation and backwards compatibility relative to `main`: changes to already-released SQL objects or public APIs require a backwards-compatible migration path, whereas unreleased APIs or internal GUCs introduced on the current branch can be changed or removed directly.
6. Add any required [release fragments](#release-fragments) and update the [documentation](#documentation).
7. Open a pull request towards the `main` branch. Ensure that all tests and checks pass, and follow the [Conventional Commits spec](https://github.com/amannn/action-semantic-pull-request) for the title (enforced by CI). Because we merge via Squash and Merge, the PR description becomes the commit message on `main`: keep it concise and plain-language, put non-obvious design explanations in code comments or rustdocs and reference them rather than duplicating them, and do not repeat CI check results.
8. Keep your pull request focused on the scope of its associated issue. Pull requests that balloon in scope (e.g. bundling unrelated refactors, tangential cleanups, or additional features into a single change) will not be reviewed or merged. If you discover related work that should be done, please open a separate issue and pull request for it.
9. Include evidence that the change solves the problem, keeping all code, tests, docs, issues, and PRs free of customer or company names (and non-anonymized customer examples):
   - Bug fixes need a reproducer and a regression test that fails before the fix and passes with it.
   - Performance changes need reproducible CI benchmark results comparing before and after.
   - Features need a clear description of the intended behavior and relevant tests.
   - Explain any behavioral tradeoffs or limitations. Passing CI alone does not establish correctness or usefulness.

## Formatting and CI

Run `cargo fmt --all -- --check` from the repository root for Rust changes. If it reports differences, run `cargo fmt --all` and review the diff. Run the relevant [tests](#testing) locally before opening the pull request.

If CI fails, start with the failing job's logs and rerun the same command against the PostgreSQL version and features used by that job. If the same failure occurs on `main` or another PR, link the evidence in your PR.

## Release Fragments

### Changelog fragments

If your PR introduces a user-facing feature, fix, or improvement, add a fragment in `docs/project/changelog/unreleased/<PR_NUMBER>.<category>.mdx` (e.g. `1234.bugfix.mdx` or `1234.feature.mdx`). Include frontmatter specifying the section header:

```markdown
---
header: stability
---

Fixed an issue where blocks could get added to the free space map twice.
```

Available `header` keys in `.changelog_headers.json` include `features`, `performance`, `stability`, `breaking`, and `docs`.

For significant features spanning multiple paragraphs or including code examples, specify a `title` in frontmatter so the fragment renders as a dedicated subsection (`### <Title>`):

```markdown
---
header: features
title: Window Aggregate Pushdown over Joins
---

Global window aggregates are now pushed down over joins via the ParadeDB Join Scan.
...
```

Any fragment that is not formatted as a single bullet point must declare a `title` in its frontmatter (enforced in CI). Keep changelog entries concise, user-focused, and free of internal implementation jargon: prefer a single-line bullet unless a dedicated subsection is genuinely warranted.

### SQL migration fragments

If your PR modifies the SQL schema/DDL of `pg_search` (such as adding or modifying functions, procedures, types, or opclasses), add a migration fragment in `pg_search/sql/unreleased/<PR_NUMBER>.<short_description>.sql`. SchemaBot enforces this in CI and will suggest the exact SQL statements if missing.

**Fragment Rules & Dependencies:**

- **Idempotent & Non-Destructive:** Write migration fragments to be idempotent where possible, and avoid unnecessary `DROP` statements that could cascade onto dependent user objects (prefer `CREATE OR REPLACE` or `ALTER`).
- **Atomic & Identical:** Fragments on stable branches (`0.*.x`) must be byte-for-byte identical to their counterpart on `main`.
- **Separate Released vs. Unreleased Modifications:** Never modify an object introduced in an unreleased fragment in the same fragment that modifies previously released objects. If a PR touches both (e.g. adding `PARALLEL = SAFE` to an existing function and a newly introduced function), split them into two fragments:
  1. `<PR_NUMBER>.<desc>.sql`: touches released objects only (can be safely backported to stable branches).
  2. `<PR_NUMBER>.<desc>_<feature>.sql`: touches the unreleased object, with `-- depends-on: <ORIGINAL_PR>` in the header (remains on `main` only).
- **Declare Dependencies:** If a fragment depends on schema introduced in an earlier unreleased fragment, declare it at the top of the file:

  ```sql
  -- depends-on: 6099
  CREATE OR REPLACE AGGREGATE ...
  ```

  Multiple dependencies can be comma-separated: `-- depends-on: 1234, 5678`.

- **Backport Constraints:** A fragment declaring `-- depends-on: <PR>` cannot be backported to a stable branch unless that dependency PR is already present on the branch.

## Review Expectations

Maintainer time is limited, and not every pull request will be reviewed. We may close pull requests that lack tests or evidence, go beyond the scope of the issue, or need substantial work from maintainers before they can be merged. Repeated spam may result in an account being blocked.

## Use of AI Tools

We don't care what tools you use to write your code. You are free to use AI agents and assistants to help you write, refactor, or debug your contributions. However, by submitting a pull request, you confirm that you fully understand the code you are submitting and that you stand behind it. AI slop will be rejected.

Write pull request descriptions and review replies in your own words. You should be able to explain your changes and answer questions yourself. Do not use an AI agent to respond to maintainers on your behalf. Pull requests whose authors cannot explain their code or engage in the review themselves will be closed.

## Documentation

ParadeDB's public-facing documentation is stored in the `docs` folder. If you are adding a new feature that requires new documentation, please include the documentation in your pull request. We will not merge a feature without appropriate documentation.

## Testing

ParadeDB has four main test categories, listed below in descending order of preference (prefer fewer, higher-coverage tests over many small unit tests). For a full overview of how and when to use each category, see their respective documentation:

### 1. Integration and property tests

Located in the `tests/` directory.

- **Purpose:** These tests run outside the Postgres process as a client. Property tests in `tests/tests/qgen.rs` are the primary vehicle for correctness and PostgreSQL equivalence; parameterized case tests (`rstest`) in `tests/tests/` cover targeted client and multi-connection behavior where output is too complicated to inspect visually or is non-deterministic.
- **Running:** Since these run outside the process, they need the extension to already be installed. Run them with `cargo test -p tests -- a_specific_method_to_run`.
- **Details:** See [`tests/README.md`](tests/README.md) for more details.

### 2. Stress tests (Stressgres)

Located in the `stressgres/` directory.

- **Purpose:** Replicate representative workloads and PostgreSQL topologies against ParadeDB to surface concurrency, cancellation, replication, correctness, and performance regressions that don't show up in shorter-lived tests.
- **Running:** Run a suite interactively with `cargo run -p stressgres -- ui stressgres/suites/single-node-planner-paths.toml`, or headlessly with `cargo run -p stressgres -- headless stressgres/suites/single-node-planner-paths.toml --runtime=300000`.
- **Details:** See [`stressgres/README.md`](stressgres/README.md) for more details.

### 3. pg_regress tests

Located in `pg_search/tests/pg_regress`.

- **Purpose:** These are golden-output tests, primarily for demonstrating SQL UX, `EXPLAIN` plans, and small output that is easy to inspect visually for correctness.
- **Running:** From `pg_search/`, run them with `cargo pgrx regress`. To run a specific test, pass its name, for example `cargo pgrx regress pg19 PREFIX_your_test` (pass `--auto` only when intentionally updating expected output). There is no need to manually install the extension: it is handled automatically.
- **Details:** See [`pg_search/tests/pg_regress/README.md`](pg_search/tests/pg_regress/README.md) for more details.

### 4. Unit tests

Located across `pg_search` and its internal workspace crates (see [`pg_search/README.md`](pg_search/README.md#crate-layout)). Use sparingly, favoring high-value property or `rstest` case tests over scattered unit tests or mocks.

- **Purpose:** They are either:
  - **Unit tests without Postgres** (`#[test]` inside `#[cfg(test)] mod tests`). These run directly in the standalone test binary and must not reference any Postgres (`pgrx` / `pg_sys`) symbols, even transitively (for example via GUC readers, session builders, or plan codecs).
  - **Unit tests which run in Postgres as UDFs** (`#[pg_test]` inside `#[cfg(any(test, feature = "pg_test"))] #[pgrx::pg_schema] mod tests`). These have access to Postgres APIs via `pgrx`.
- **Troubleshooting missing symbol / linker errors:** If a plain `#[test]` transitively references Postgres backend symbols (such as `_BufferBlocks` or `_CurrentMemoryContext`), the standalone `cargo test` binary will fail to link on Linux or abort at startup on macOS with `dyld: symbol not found in flat namespace`. Prefer simplifying the test so it does not pull in `pgrx`/`pg_sys` symbols transitively; if the test genuinely needs Postgres, use `#[pg_test]` inside a `#[cfg(any(test, feature = "pg_test"))]` and `#[pgrx::pg_schema]` module.
- **Running:** Run them with `cargo test -p <crate> -- a_specific_method_to_run`. There is no need to pre-install the extension for `#[pg_test]` annotated tests (the annotation automatically handles it).
- **Details:** See [`pg_search/README.md`](pg_search/README.md#testing) for more details.

### Helper scripts

Two scripts in `scripts/` wrap the install-and-start dance for a throwaway instance, for when you want a psql prompt or a test run against a freshly built extension:

- `PGVER=19.0 ./scripts/pg_search_run.sh [--release] [psql arguments]` installs the extension, starts Postgres, creates a database, and connects to it.
- `PGVER=19.0 ./scripts/pg_search_test.sh [--release] [--test test_name]` does the same, then runs the integration tests against it.

## Legal Info

### Contributor License Agreement

In order for us, ParadeDB, Inc., to accept patches and other contributions from you, you need to adopt our ParadeDB Contributor License Agreement (the "**CLA**"). The current version of the CLA can be found on the [CLA Assistant website](https://cla-assistant.io/paradedb/paradedb).

ParadeDB uses a tool called CLA Assistant to help us track contributors' CLA status. CLA Assistant will post a comment to your pull request indicating whether you have signed the CLA. If you have not signed the CLA, you must do so before we can accept your contribution. Signing the CLA is a one-time process, is valid for all future contributions to ParadeDB, and can be done in under a minute by signing in with your GitHub account.

If you have any questions about the CLA, please reach out to us in the [ParadeDB Community Slack](https://www.paradedb.com/slack) or via email at [legal@paradedb.com](mailto:legal@paradedb.com).

### License

By contributing to ParadeDB, you agree that your contributions will be licensed under the [GNU Affero General Public License v3.0](LICENSE) and as commercial software.
