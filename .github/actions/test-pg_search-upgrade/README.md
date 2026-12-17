# Version Upgrade Testing

New versions of ParadeDB must maintain compatibility with old versions so that users can upgrade the extension smoothly. This action tests the upgrade flow by creating an instance with the old version of the extension, arranging some data, upgrading to the latest version, and verifying that queries can still be run against the upgraded version.

To add a test, add a folder containing files called `setup.sql` and `queries.sql`. `setup.sql` should create the tables, indexes, and data necessary to arrange your test case and will be run on the old version of the DB. `queries.sql` should contain the queries to run against the upgraded DB. The folder name will be used as the name of the DB so that there is isolation between test cases.

<<<<<<< HEAD
The `Preserve SQL Files` step skips the legacy regex, key-field tokenizer, and vector-storage cases for starting releases at or after 0.26.0. The pinned 0.25.0 row, the first stable release with vector indexes, covers legacy tokenizer behavior and the old vector storage format. The latest-release row covers the current upgrade path.
=======
The workflow tests upgrades from `v0.26.0`, the newest release in the checkout's SQL chain, and the newest released patch of any prior minor series (`>= v0.26.0`) present in the checkout's SQL scripts that is not visited on the shortest path from `v0.26.0` to the newest release (such as a maintenance release cut after the next minor branched). It installs pgvector for older releases that require it. Once the oldest starting release is `v0.28.0`, we can drop the pgvector dependency from these upgrade tests.
>>>>>>> 75f433a (fix: Fix the upgrade path from `0.27.2` to `0.28.x` releases. (#8098))

After upgrading, we also assert that the upgraded schema is byte-for-byte identical to a fresh `CREATE EXTENSION` of the new version (the "Verify Upgraded Schema Matches Fresh Install" step, using `schema_snapshot.sql`). This catches migrations that are incomplete on the `ALTER EXTENSION ... UPDATE` path -- e.g. when an object's DDL is emitted into an already-shipped migration file, so it reaches fresh installs but never reaches users upgrading from a later version. This is independent of the per-case `queries.sql`, which only catches drift in objects a query happens to touch.

A SQL smoke test creates a new index in the upgraded database, inserts another row, and checks that search finds rows from both the initial build and the subsequent insert. The main PostgreSQL workflow runs the full Rust integration suite.
