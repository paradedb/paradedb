// Copyright (c) 2023-2026 ParadeDB, Inc.
//
// This file is part of ParadeDB - Postgres for Search and Analytics
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// This program is distributed in the hope that it will be useful
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with this program. If not, see <http://www.gnu.org/licenses/>.

use anyhow::Result;
use cmd_lib::{run_cmd, run_fun};
use dotenvy::dotenv;
use rstest::*;
use sqlx::{Connection, Executor, PgConnection};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Once;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};
use tempfile::TempDir;
use tests::fixtures::db::Query;

// Static variables for initializing port assignment and ensuring one-time setup
static INIT: Once = Once::new();
static LAST_PORT: AtomicUsize = AtomicUsize::new(49152);

const RETRIES: u32 = 60;
const RETRY_DELAY: u64 = 1000; // measured in milliseconds

// Function to check if a port can be bound (i.e., is available)
fn can_bind(port: u16) -> bool {
    std::net::TcpListener::bind(("127.0.0.1", port)).is_ok()
}

// Function to get a free port in the dynamic port range
fn get_free_port() -> u16 {
    let port_upper_bound = 65535;
    let port_lower_bound = 49152;

    INIT.call_once(|| {
        LAST_PORT.store(port_lower_bound, Ordering::SeqCst);
    });

    loop {
        let port = LAST_PORT.fetch_add(1, Ordering::SeqCst);
        if port > port_upper_bound {
            LAST_PORT.store(port_lower_bound, Ordering::SeqCst);
            continue;
        }

        if can_bind(port as u16) {
            return port as u16;
        }
    }
}

// Superuser created by `initdb` for every ephemeral instance.
//
// This is pinned rather than left to `initdb`'s default (the OS user) because sqlx
// resolves an omitted username via `whoami`, which reports `anonymous` when neither
// `USER` nor `LOGNAME` is set — as is the case in our CI containers. Naming the role on
// both sides keeps the tests independent of the ambient environment.
const SUPERUSER: &str = "postgres";

// Struct to manage an ephemeral PostgreSQL instance
struct EphemeralPostgres {
    pub tempdir_path: String,
    pub host: String,
    pub port: u16,
    pub dbname: String,
    pub pg_ctl_path: PathBuf,
}

// Implement Drop trait to ensure the PostgreSQL instance is properly stopped
impl Drop for EphemeralPostgres {
    fn drop(&mut self) {
        let path = &self.tempdir_path;
        let pg_ctl_path = &self.pg_ctl_path;
        run_cmd!($pg_ctl_path -D $path stop &> /dev/null)
            .unwrap_or_else(|_| println!("postgres instance at {} already shut down", self.port));
        std::fs::remove_dir_all(self.tempdir_path.clone()).unwrap();
    }
}

// Implementation of EphemeralPostgres
impl EphemeralPostgres {
    fn pg_bin_path() -> PathBuf {
        let pg_config_path = std::env::var("PG_CONFIG").expect(
            "PG_CONFIG variable must be set to enable creating ephemeral Postgres instances",
        );
        if !PathBuf::from(&pg_config_path).exists() {
            panic!(
                "PG_CONFIG variable must be a valid path to enable creating ephemeral Postgres instances, received {pg_config_path}"
            );
        }
        match run_fun!($pg_config_path --bindir) {
            Ok(path) => PathBuf::from(path.trim().to_string()),
            Err(err) => panic!("could run pg_config --bindir to get Postgres bin folder: {err}"),
        }
    }

    fn pg_basebackup_path() -> PathBuf {
        Self::pg_bin_path().join("pg_basebackup")
    }

    fn major_version() -> u32 {
        dotenv().ok();
        let pg_config_path = std::env::var("PG_CONFIG").expect(
            "PG_CONFIG variable must be set to enable creating ephemeral Postgres instances",
        );
        // For example "PostgreSQL 18.1 (Ubuntu 18.1-1)" or "PostgreSQL 19beta1".
        let version = run_fun!($pg_config_path --version).expect("could not run pg_config");
        version
            .trim_start_matches("PostgreSQL ")
            .chars()
            .take_while(char::is_ascii_digit)
            .collect::<String>()
            .parse()
            .unwrap_or_else(|_| panic!("unexpected pg_config --version output: {version}"))
    }

    fn initdb_path() -> PathBuf {
        Self::pg_bin_path().join("initdb")
    }

    fn pg_ctl_path() -> PathBuf {
        Self::pg_bin_path().join("pg_ctl")
    }

    fn new_from_initialized(
        tempdir_path: &Path,
        postgresql_conf: Option<&str>,
        pg_hba_conf: Option<&str>,
    ) -> Self {
        let tempdir_path = tempdir_path.to_str().unwrap().to_string();
        let port = get_free_port();
        let pg_ctl_path = Self::pg_ctl_path();

        // Write to postgresql.conf
        let config_content = match postgresql_conf {
            Some(config) => format!("port = {}\n{}", port, config.trim()),
            None => format!("port = {port}"),
        };
        let config_path = format!("{tempdir_path}/postgresql.conf");
        std::fs::write(config_path, config_content).expect("Failed to write to postgresql.conf");

        // Write to pg_hba.conf
        if let Some(config_content) = pg_hba_conf {
            let config_path = format!("{tempdir_path}/pg_hba.conf");

            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .create(true)
                .open(config_path)
                .expect("Failed to open pg_hba.conf");

            writeln!(file, "{config_content}").expect("Failed to append to pg_hba.conf");
        }

        // Create log directory
        let timestamp = chrono::Utc::now().timestamp_millis();
        let logfile = format!("/tmp/ephemeral_postgres_logs/{timestamp}.log");
        std::fs::create_dir_all(Path::new(&logfile).parent().unwrap())
            .expect("Failed to create log directory");

        // Start PostgreSQL
        run_cmd!($pg_ctl_path -D $tempdir_path -l $logfile start)
            .expect("Failed to start Postgres");

        Self {
            // TempDir needs to be stored on the struct to avoid being dropped, otherwise the
            // temp folder will be deleted before the test finishes.
            tempdir_path,
            host: "localhost".to_string(),
            port,
            dbname: "postgres".to_string(),
            pg_ctl_path,
        }
    }

    fn new(postgresql_conf: Option<&str>, pg_hba_conf: Option<&str>) -> Self {
        // Make sure .env files are loaded before reading env vars.
        dotenv().ok();

        let init_db_path = Self::initdb_path();
        let tempdir = TempDir::new().expect("Failed to create temp dir");
        let tempdir_path = tempdir.keep();

        // Initialize PostgreSQL data directory
        run_cmd!($init_db_path -D $tempdir_path --username $SUPERUSER &> /dev/null)
            .expect("Failed to initialize Postgres data directory");

        Self::new_from_initialized(tempdir_path.as_path(), postgresql_conf, pg_hba_conf)
    }

    // Method to establish a connection to the PostgreSQL instance
    async fn connection(&self) -> Result<PgConnection> {
        Ok(PgConnection::connect(&format!(
            "postgresql://{}@{}:{}/{}",
            SUPERUSER, self.host, self.port, self.dbname
        ))
        .await?)
    }
}

// Test function to test the ephemeral PostgreSQL setup
#[rstest]
#[async_std::test]
async fn test_logical_replication() -> Result<()> {
    // Logical replication for versions < 17 is not implemented
    if EphemeralPostgres::major_version() < 17 {
        return Ok(());
    }

    let config = "
        wal_level = logical
        max_replication_slots = 4
        max_wal_senders = 4
        shared_preload_libraries = 'pg_search'
    ";

    let source_postgres = EphemeralPostgres::new(Some(config), None);
    let target_postgres = EphemeralPostgres::new(Some(config), None);

    let mut source_conn = source_postgres.connection().await?;
    let mut target_conn = target_postgres.connection().await?;

    // Create pg_search extension on both source and target databases
    "CREATE EXTENSION IF NOT EXISTS vector".execute(&mut source_conn);
    "CREATE EXTENSION IF NOT EXISTS vector".execute(&mut target_conn);
    "CREATE EXTENSION IF NOT EXISTS pg_search".execute(&mut source_conn);
    "CREATE EXTENSION IF NOT EXISTS pg_search".execute(&mut target_conn);

    // Create the mock_items table schema
    let schema = "
        CREATE TABLE mock_items (
          id SERIAL PRIMARY KEY,
          description TEXT,
          rating INTEGER CHECK (rating BETWEEN 1 AND 5),
          category VARCHAR(255),
          in_stock BOOLEAN,
          metadata JSONB,
          created_at TIMESTAMP,
          last_updated_date DATE,
          latest_available_time TIME
        )
    ";
    schema.execute(&mut source_conn);
    schema.execute(&mut target_conn);

    // Create the bm25 index on the description field
    "CREATE INDEX mock_items_bm25_idx ON public.mock_items
    USING paradedb (id, (description::pdb.unicode_words('lowercase=true')));
    "
    .execute(&mut source_conn);
    "CREATE INDEX mock_items_bm25_idx ON public.mock_items
    USING paradedb (id, (description::pdb.unicode_words('lowercase=true')));
    "
    .execute(&mut target_conn);

    // Create publication and subscription for replication
    "CREATE PUBLICATION mock_items_pub FOR TABLE mock_items".execute(&mut source_conn);
    format!(
        "CREATE SUBSCRIPTION mock_items_sub
         CONNECTION 'host={} port={} dbname={} user={}'
         PUBLICATION mock_items_pub;",
        source_postgres.host, source_postgres.port, source_postgres.dbname, SUPERUSER
    )
    .execute(&mut target_conn);

    // Verify initial state of the search results
    let source_results: Vec<(String,)> =
        "SELECT description FROM mock_items WHERE description ||| 'shoes'".fetch(&mut source_conn);
    let target_results: Vec<(String,)> =
        "SELECT description FROM mock_items WHERE description ||| 'shoes'".fetch(&mut target_conn);

    assert_eq!(source_results.len(), 0);
    assert_eq!(target_results.len(), 0);

    // Insert a new item into the source database
    "INSERT INTO mock_items (description, category, in_stock, latest_available_time, last_updated_date, metadata, created_at, rating)
    VALUES ('Red sports shoes', 'Footwear', true, '12:00:00', '2024-07-10', '{}', '2024-07-10 12:00:00', 1)".execute(&mut source_conn);

    // Verify the insert is replicated to the target database
    let source_results: Vec<(String,)> =
        "SELECT description FROM mock_items WHERE description ||| 'shoes'".fetch(&mut source_conn);

    // Wait for the replication to complete
    let target_results: Vec<(String,)> =
        "SELECT description FROM mock_items WHERE description ||| 'shoes'".fetch_retry(
            &mut target_conn,
            RETRIES,
            RETRY_DELAY,
            |result| !result.is_empty(),
        );

    assert_eq!(source_results.len(), 1);
    assert_eq!(target_results.len(), 1);

    // Additional insert test
    "INSERT INTO mock_items (description, category, in_stock, latest_available_time, last_updated_date, metadata, created_at, rating)
    VALUES ('Blue running shoes', 'Footwear', true, '14:00:00', '2024-07-10', '{}', '2024-07-10 14:00:00', 2)".execute(&mut source_conn);

    // Verify the additional insert is replicated to the target database
    let source_results: Vec<(String,)> =
        "SELECT description FROM mock_items WHERE id @@@ pdb.parse('description:\"running shoes\"')"
            .fetch(&mut source_conn);

    // Wait for the replication to complete
    let target_results: Vec<(String,)> =
        "SELECT description FROM mock_items WHERE id @@@ pdb.parse('description:\"running shoes\"')"
            .fetch_retry(&mut target_conn, RETRIES, RETRY_DELAY, |result| {
                result.len() == 1
            });

    assert_eq!(source_results.len(), 1);
    assert_eq!(target_results.len(), 1);

    // Update test
    "UPDATE mock_items SET rating = 5 WHERE description = 'Red sports shoes'"
        .execute(&mut source_conn);

    // Verify the update is replicated to the target database
    let source_results: Vec<(i32,)> =
        "SELECT rating FROM mock_items WHERE description = 'Red sports shoes'"
            .fetch(&mut source_conn);

    let target_results: Vec<(i32,)> =
        "SELECT rating FROM mock_items WHERE description = 'Red sports shoes'".fetch_retry(
            &mut target_conn,
            RETRIES,
            RETRY_DELAY,
            |result| result == [(5,)],
        );

    assert_eq!(source_results.len(), 1);
    assert_eq!(target_results.len(), 1);
    assert_eq!(source_results[0], target_results[0]);

    // Delete test
    "DELETE FROM mock_items WHERE description = 'Red sports shoes'".execute(&mut source_conn);

    // Verify the delete is replicated to the target database
    let source_results: Vec<(String,)> =
        "SELECT description FROM mock_items WHERE description = 'Red sports shoes'"
            .fetch(&mut source_conn);

    let target_results: Vec<(String,)> =
        "SELECT description FROM mock_items WHERE description = 'Red sports shoes'".fetch_retry(
            &mut target_conn,
            RETRIES,
            RETRY_DELAY,
            |result| result.is_empty(),
        );

    assert_eq!(source_results.len(), 0);
    assert_eq!(target_results.len(), 0);

    // COPY test
    let mut copyin = source_conn
        .copy_in_raw("COPY mock_items(description) FROM STDIN")
        .await?;
    copyin
        .send("replicated1\nreplicated2\nreplicated3".as_bytes())
        .await?;
    copyin.finish().await?;

    // verify the COPY worked
    let source_results: Vec<(String,)> =
        "SELECT description FROM mock_items WHERE description ||| 'replicated1' OR description ||| 'replicated2' OR description ||| 'replicated3'"
            .fetch(&mut source_conn);
    assert_eq!(source_results.len(), 3);

    let target_results: Vec<(String,)> =
        "SELECT description FROM mock_items WHERE description ||| 'replicated1' OR description ||| 'replicated2' OR description ||| 'replicated3'"
            .fetch_retry(&mut target_conn, RETRIES, RETRY_DELAY, |result| result.len() == 3);
    assert_eq!(target_results.len(), 3);

    Ok(())
}

#[rstest]
#[async_std::test]
async fn test_ephemeral_postgres_with_pg_basebackup() -> Result<()> {
    let config = "
        wal_level = logical
        max_replication_slots = 4
        max_wal_senders = 4
        # Adding pg_search to shared_preload_libraries in 17 doesn't do anything
        # but simplifies testing
        shared_preload_libraries = 'pg_search'
    ";

    let source_postgres = EphemeralPostgres::new(Some(config), None);
    let mut source_conn = source_postgres.connection().await?;
    let source_port = source_postgres.port;
    let source_username = "SELECT CURRENT_USER"
        .fetch_one::<(String,)>(&mut source_conn)
        .0;

    "CREATE TABLE text_array_table (
            id SERIAL PRIMARY KEY,
            text_array TEXT[]
        )"
    .execute(&mut source_conn);

    "INSERT INTO text_array_table (text_array) VALUES
        (ARRAY['apple', 'banana', 'cherry']),
        (ARRAY['dog', 'elephant', 'fox']),
        (ARRAY['grape', 'honeydew', 'kiwi']),
        (ARRAY['lion', 'monkey', 'newt']),
        (ARRAY['octopus', 'penguin', 'quail']),
        (ARRAY['rabbit', 'snake', 'tiger']),
        (ARRAY['umbrella', 'vulture', 'wolf']),
        (ARRAY['x-ray', 'yak', 'zebra']),
        (ARRAY['alpha', 'bravo', 'charlie']),
        (ARRAY['delta', 'echo', 'foxtrot'])"
        .execute(&mut source_conn);

    // Create pg_search extension and bm25 index
    "CREATE EXTENSION IF NOT EXISTS vector".execute(&mut source_conn);
    "CREATE EXTENSION IF NOT EXISTS pg_search".execute(&mut source_conn);

    "
    CREATE INDEX text_array_table_idx ON text_array_table
    USING paradedb (id, text_array);
    "
    .execute(&mut source_conn);

    // Verify search results before pg_basebackup
    let source_results: Vec<(i32,)> =
        sqlx::query_as("SELECT id FROM text_array_table WHERE text_array ||| 'dog' ORDER BY id")
            .fetch_all(&mut source_conn)
            .await?;
    assert_eq!(source_results.len(), 1);

    let target_tempdir = TempDir::new().expect("Failed to create temp dir");
    let target_tempdir_path = target_tempdir.keep();

    // Permissions for the --pgdata directory passed to pg_basebackup
    // should be u=rwx (0700) or u=rwx,g=rx (0750)
    std::fs::set_permissions(
        target_tempdir_path.as_path(),
        std::fs::Permissions::from_mode(0o700),
    )
    .expect("couldn't set permissions on target_tempdir path");

    // Run pg_basebackup
    let pg_basebackup = EphemeralPostgres::pg_basebackup_path();
    run_cmd!($pg_basebackup --pgdata $target_tempdir_path --host localhost --port $source_port --username $source_username --checkpoint=fast)
    .expect("Failed to run pg_basebackup");

    let target_postgres =
        EphemeralPostgres::new_from_initialized(target_tempdir_path.as_path(), Some(config), None);
    let mut target_conn = target_postgres.connection().await?;

    // Verify the content in the target database
    let target_results: Vec<(i32,)> =
        sqlx::query_as("SELECT id FROM text_array_table WHERE text_array ||| 'dog'")
            .fetch_all(&mut target_conn)
            .await?;

    assert_eq!(source_results.len(), target_results.len());

    // Verify the table content
    let source_count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM text_array_table")
        .fetch_one(&mut source_conn)
        .await?;
    let target_count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM text_array_table")
        .fetch_one(&mut target_conn)
        .await?;

    assert_eq!(source_count, target_count);

    Ok(())
}

#[rstest]
#[async_std::test]
async fn test_physical_streaming_replication() -> Result<()> {
    // Create a unique directory for WAL archiving
    let archive_dir = TempDir::new().expect("Failed to create archive dir for WALs");
    // No need to set custom permissions, but you could if desired.

    // Adjust the archive_command to avoid file existence checks since this is a new directory.
    let primary_config = format!(
        "
        listen_addresses = 'localhost'
        wal_level = replica
        archive_mode = on
        archive_command = 'cp %p {}/%f'
        max_wal_senders = 3
        wal_keep_size = '160MB'
        # Adding pg_search to shared_preload_libraries in 17 doesn't do anything
        # but simplifies testing
        shared_preload_libraries = 'pg_search'
        ",
        archive_dir.path().display()
    );

    let primary_pg_hba = "
        host replication replicator 127.0.0.1/32 md5
        host replication replicator ::1/128 md5
    ";

    // Step 1: Create and start the primary Postgres instance
    let primary_postgres = EphemeralPostgres::new(Some(&primary_config), Some(primary_pg_hba));
    let mut primary_conn = primary_postgres.connection().await?;

    // Create a replication user and test table on primary
    "CREATE USER replicator WITH REPLICATION ENCRYPTED PASSWORD 'replicator_pass';"
        .execute(&mut primary_conn);
    "CREATE EXTENSION IF NOT EXISTS vector;".execute(&mut primary_conn);
    "CREATE EXTENSION IF NOT EXISTS pg_search;".execute(&mut primary_conn);
    "CREATE TABLE test_data (id SERIAL PRIMARY KEY, info TEXT);".execute(&mut primary_conn);

    // Insert initial data on primary
    "INSERT INTO test_data (info) VALUES ('initial');".execute(&mut primary_conn);

    let primary_port = primary_postgres.port;

    // Step 2: Create the standby using pg_basebackup
    let standby_tempdir = TempDir::new().expect("Failed to create temp dir for standby");
    std::fs::set_permissions(
        standby_tempdir.path(),
        std::fs::Permissions::from_mode(0o700),
    )?;

    let pg_basebackup = EphemeralPostgres::pg_basebackup_path();
    let standby_tempdir = standby_tempdir.path();
    run_cmd!(
        $pg_basebackup
        -D $standby_tempdir
        -Fp -Xs -P -R --checkpoint=fast
        -h localhost
        -U replicator
        --port $primary_port
        &> /dev/null
    )
    .expect("Failed to run pg_basebackup for standby setup");

    let standby_config = "
        # Adding pg_search to shared_preload_libraries in 17 doesn't do anything
        # but simplifies testing
        shared_preload_libraries = 'pg_search'
        hot_standby = on
    ";

    // Start the standby
    let standby_postgres =
        EphemeralPostgres::new_from_initialized(standby_tempdir, Some(standby_config), None);
    let mut standby_conn = standby_postgres.connection().await?;

    // Verify that the initial data replicated
    let standby_data: Vec<(String,)> = "SELECT info FROM test_data".fetch_retry(
        &mut standby_conn,
        RETRIES,
        RETRY_DELAY,
        |result| !result.is_empty(),
    );

    assert_eq!(standby_data.len(), 1);
    assert_eq!(standby_data[0].0, "initial");

    // (Optional) Insert more data on primary and verify it appears on standby
    "INSERT INTO test_data (info) VALUES ('from_primary');".execute(&mut primary_conn);

    let standby_data: Vec<(String,)> = "SELECT info FROM test_data WHERE info='from_primary'"
        .fetch_retry(&mut standby_conn, RETRIES, RETRY_DELAY, |result| {
            !result.is_empty()
        });

    assert_eq!(standby_data.len(), 1);

    // Insert a different value into the primary and ensure it streams over
    "INSERT INTO test_data (info) VALUES ('from_primary_2');".execute(&mut primary_conn);

    // Now, check for 'from_primary_2'
    let standby_data: Vec<(String,)> = "SELECT info FROM test_data WHERE info='from_primary_2'"
        .fetch_retry(&mut standby_conn, RETRIES, RETRY_DELAY, |result| {
            !result.is_empty()
        });

    assert_eq!(standby_data.len(), 1);

    // Optional: Test synchronous replication
    // Reconfigure primary to require synchronous replication
    // This ensures commits wait for replication confirmation.
    "ALTER SYSTEM SET synchronous_standby_names = '*';".execute(&mut primary_conn);
    let pg_ctl_path = primary_postgres.pg_ctl_path.clone();
    let tempdir_path = primary_postgres.tempdir_path.clone();
    run_cmd!($pg_ctl_path -D $tempdir_path restart &> /dev/null)
        .expect("Failed to restart primary with sync config");

    // Reconnect after restart
    let mut primary_conn = primary_postgres.connection().await?;
    // Insert a row, then check standby to ensure synchronous commit.
    // If no connected standby matches, the commit on the primary will block indefinitely.
    "BEGIN; INSERT INTO test_data (info) VALUES ('sync_test'); COMMIT;".execute(&mut primary_conn);

    let sync_row: Vec<(String,)> = "SELECT info FROM test_data WHERE info='sync_test'".fetch_retry(
        &mut standby_conn,
        RETRIES,
        RETRY_DELAY,
        |result| !result.is_empty(),
    );
    assert_eq!(sync_row.len(), 1);

    // Optional: Failover test - Stop primary and promote standby
    let pg_ctl_path = primary_postgres.pg_ctl_path.clone();
    let tempdir_path = primary_postgres.tempdir_path.clone();
    run_cmd!($pg_ctl_path -D $tempdir_path stop &> /dev/null).unwrap();

    // Promote standby using pg_ctl promote
    let tempdir_path = standby_postgres.tempdir_path.clone();
    let pg_ctl_path = standby_postgres.pg_ctl_path.clone();
    run_cmd!($pg_ctl_path -D $tempdir_path promote -w &> /dev/null)
        .expect("Failed to promote standby");

    let mut standby_conn = standby_postgres.connection().await?;
    "SELECT pg_is_in_recovery()".fetch_retry::<(bool,)>(
        &mut standby_conn,
        RETRIES,
        RETRY_DELAY,
        |result| result.first().is_some_and(|(in_recovery,)| !in_recovery),
    );
    "INSERT INTO test_data (info) VALUES ('promoted_standby');".execute(&mut standby_conn);

    // Ensure we can read back the inserted row from the now promoted standby
    let promoted_data: Vec<(String,)> = "SELECT info FROM test_data WHERE info='promoted_standby'"
        .fetch_retry(&mut standby_conn, RETRIES, RETRY_DELAY, |result| {
            !result.is_empty()
        });
    assert_eq!(promoted_data.len(), 1);

    Ok(())
}

/// `query` fails with SQLSTATE 0A000 and a message containing `fragment`.
fn assert_feature_not_supported(connection: &mut PgConnection, query: &str, fragment: &str) {
    let Err(err) = query.execute_result(connection) else {
        panic!("query on a ParadeDB index must fail: {query}");
    };
    let db_err = match &err {
        sqlx::Error::Database(db_err) => db_err,
        other => panic!("expected a database error, got {other:?}"),
    };
    assert_eq!(db_err.code().as_deref(), Some("0A000"), "{db_err}");
    assert!(
        db_err.message().contains(fragment),
        "unexpected message: {}",
        db_err.message()
    );
}

#[rstest]
#[async_std::test]
async fn test_wal_streaming_replication_with_pg_search() -> Result<()> {
    // Primary Postgres setup + insert data
    // wal_consistency_checking makes the standby compare every page a record touches with the
    // primary's image; the taint set during replay must live where no record ever looks.
    let postgresql_conf = "
        listen_addresses = 'localhost'
        wal_level = replica
        max_wal_senders = 4
        shared_preload_libraries = 'pg_search'
        wal_consistency_checking = 'all'
        # It's often helpful to have a short wal_keep_size or max_wal_senders for testing
    ";
    let pg_hba_conf = "
        host replication all 127.0.0.1/32 md5
        host replication all ::1/128 md5
    ";
    let source_postgres = EphemeralPostgres::new(Some(postgresql_conf), Some(pg_hba_conf));
    let mut source_conn = source_postgres.connection().await?;
    let source_port = source_postgres.port;
    let source_username = "replicator";

    // Create a replication user and slot on primary
    format!("CREATE USER {source_username} WITH REPLICATION ENCRYPTED PASSWORD 'replicator_pass'")
        .execute(&mut source_conn);
    "SELECT pg_create_physical_replication_slot('wal_receiver_1');".execute(&mut source_conn);

    // Install pg_search on primary and create a test table
    "CREATE EXTENSION IF NOT EXISTS vector".execute(&mut source_conn);
    "CREATE EXTENSION IF NOT EXISTS pg_search".execute(&mut source_conn);
    "CREATE TABLE items (
        id SERIAL PRIMARY KEY,
        description TEXT,
        category TEXT,
        created_at TIMESTAMP
    )"
    .execute(&mut source_conn);

    // Insert initial data
    "INSERT INTO items (description, category, created_at) VALUES
        ('Red running shoes', 'Footwear', NOW()),
        ('Blue sports shoes', 'Footwear', NOW()),
        ('Wireless headphones', 'Electronics', NOW()),
        ('4K television', 'Electronics', NOW())"
        .execute(&mut source_conn);

    // Indexes built before the standby is cloned: the clone carries their files and replays no
    // build record for them. A VACUUM or ANALYZE on the primary names them to the standby,
    // whether or not VACUUM finds a dead row.
    "
    CREATE TABLE early (id INT, body TEXT);
    INSERT INTO early VALUES (1, 'early shoes'), (2, 'early boots');
    CREATE INDEX early_idx ON early USING paradedb (id, body);
    CREATE TABLE append_only (id INT, body TEXT);
    INSERT INTO append_only VALUES (1, 'appended shoes');
    CREATE INDEX append_only_idx ON append_only USING paradedb (id, body);
    CREATE TABLE analyzed (id INT, body TEXT);
    INSERT INTO analyzed VALUES (1, 'analyzed shoes');
    CREATE INDEX analyzed_idx ON analyzed USING paradedb (id, body);
    "
    .execute(&mut source_conn);

    // Set up the standby using pg_basebackup
    let target_tempdir = TempDir::new().expect("Failed to create temp dir for standby");
    let target_tempdir_path = target_tempdir.keep();

    // Permissions for the --pgdata directory passed to pg_basebackup
    // should be u=rwx (0700) or u=rwx,g=rx (0750)
    std::fs::set_permissions(
        target_tempdir_path.as_path(),
        std::fs::Permissions::from_mode(0o700),
    )?;

    let pg_basebackup = EphemeralPostgres::pg_basebackup_path();
    run_cmd!(
        $pg_basebackup
        --pgdata $target_tempdir_path
        --host localhost
        --port $source_port
        --username $source_username
        -Fp -Xs -P -R --checkpoint=fast
        &> /dev/null
    )
    .expect("Failed to run pg_basebackup for standby setup");

    // Start the standby also with pg_search preloaded
    let standby_config = "
        shared_preload_libraries = 'pg_search'
        hot_standby = on
        primary_slot_name = wal_receiver_1
    ";

    let standby_postgres = EphemeralPostgres::new_from_initialized(
        target_tempdir_path.as_path(),
        Some(standby_config),
        None,
    );
    let mut standby_conn = standby_postgres.connection().await?;

    // Confirm baseline streaming: the standby sees the four pre-bm25 rows.
    let standby_rows: Vec<(String,)> = "SELECT description FROM items ORDER BY id".fetch_retry(
        &mut standby_conn,
        RETRIES,
        RETRY_DELAY,
        |result| result.len() == 4,
    );
    assert_eq!(standby_rows.len(), 4);

    // Build a ParadeDB index on the primary. ambuild logs the index pages and then emits the
    // rmgr 137 INIT_INDEX record; replaying that record must not stop recovery (#6007).
    "
    CREATE INDEX items_search_idx ON items
    USING paradedb (id, description, category);
    "
    .execute(&mut source_conn);

    // A partitioned index has no storage of its own; each leaf refuses on its own after promotion.
    "
    CREATE TABLE events (id INT, body TEXT, region INT) PARTITION BY LIST (region);
    CREATE TABLE events_1 PARTITION OF events FOR VALUES IN (1);
    CREATE TABLE events_2 PARTITION OF events FOR VALUES IN (2);
    INSERT INTO events VALUES (1, 'quarterly shoes sale', 1), (2, 'winter shoes', 2);
    CREATE INDEX events_idx ON events USING paradedb (id, body);
    "
    .execute(&mut source_conn);

    // Two rounds on `early`, so the primary rewrites its metapage twice after the taint and the
    // standby compares both images. `append_only` gives VACUUM no dead row. `analyzed` is only
    // analyzed.
    "DELETE FROM early WHERE id = 2".execute(&mut source_conn);
    "VACUUM early".execute(&mut source_conn);
    "INSERT INTO early VALUES (3, 'early sandals')".execute(&mut source_conn);
    "DELETE FROM early WHERE id = 3".execute(&mut source_conn);
    "VACUUM early".execute(&mut source_conn);
    "INSERT INTO append_only VALUES (2, 'appended boots')".execute(&mut source_conn);
    "VACUUM append_only".execute(&mut source_conn);
    "ANALYZE analyzed".execute(&mut source_conn);

    // Replay continues past the records: heap WAL written after them still arrives.
    "INSERT INTO items (description, category, created_at) VALUES
        ('Green hiking shoes', 'Footwear', NOW())"
        .execute(&mut source_conn);
    let standby_rows: Vec<(String,)> = "SELECT description FROM items ORDER BY id".fetch_retry(
        &mut standby_conn,
        RETRIES,
        RETRY_DELAY,
        |result| result.len() == 5,
    );
    assert_eq!(standby_rows[4].0, "Green hiking shoes");

    // Using the index on the standby fails with a targeted error, and only that statement fails.
    assert_feature_not_supported(
        &mut standby_conn,
        "SELECT description FROM items WHERE description ||| 'shoes'",
        "Serving reads from a standby requires write-ahead log (WAL) integration",
    );
    let standby_rows: Vec<(String,)> =
        "SELECT description FROM items WHERE category = 'Footwear' ORDER BY id"
            .fetch(&mut standby_conn);
    assert_eq!(standby_rows.len(), 3);
    // An admin function opens the index without going through the planner; the metapage
    // refuses it.
    assert_feature_not_supported(
        &mut standby_conn,
        "SELECT name FROM paradedb.schema('items_search_idx')",
        "Serving reads from a standby requires write-ahead log (WAL) integration",
    );

    // A refused query on the standby does not disturb replay.
    "INSERT INTO items (description, category, created_at) VALUES
        ('Bluetooth speaker', 'Electronics', NOW())"
        .execute(&mut source_conn);
    let standby_rows: Vec<(String,)> = "SELECT description FROM items ORDER BY id".fetch_retry(
        &mut standby_conn,
        RETRIES,
        RETRY_DELAY,
        |result| result.len() == 6,
    );
    assert_eq!(standby_rows[5].0, "Bluetooth speaker");

    // Promote. The backend behind `standby_conn` lives through it.
    let pg_ctl_path = &standby_postgres.pg_ctl_path;
    let standby_dir = &standby_postgres.tempdir_path;
    run_cmd!($pg_ctl_path -D $standby_dir promote -w &> /dev/null).expect("Failed to promote");
    "SELECT pg_is_in_recovery()".fetch_retry::<(bool,)>(
        &mut standby_conn,
        RETRIES,
        RETRY_DELAY,
        |result| result.first().is_some_and(|(in_recovery,)| !in_recovery),
    );

    // The tainted indexes refuse queries on the promoted server, with a REINDEX hint. Three of
    // them predate the clone; the VACUUM and ANALYZE records are what tainted them.
    for query in [
        "SELECT description FROM items WHERE description ||| 'shoes'",
        "SELECT id FROM items WHERE description @@@ 'shoes'",
        "SELECT body FROM events WHERE body ||| 'shoes'",
        "SELECT body FROM events_1 WHERE body ||| 'shoes'",
        "SELECT body FROM early WHERE body ||| 'shoes'",
        "SELECT body FROM append_only WHERE body ||| 'shoes'",
        "SELECT body FROM analyzed WHERE body ||| 'shoes'",
    ] {
        assert_feature_not_supported(&mut standby_conn, query, "has since been promoted");
    }

    // The table itself keeps working, reads and writes alike, and so do the admin functions
    // on the tainted index.
    let count: Vec<(i64,)> = "SELECT count(*) FROM items".fetch(&mut standby_conn);
    assert_eq!(count[0].0, 6);
    let fields: Vec<(String,)> =
        "SELECT name FROM paradedb.schema('items_search_idx')".fetch(&mut standby_conn);
    assert!(!fields.is_empty());
    "INSERT INTO items (description, category, created_at) VALUES
        ('Promoted insert', 'Misc', NOW())"
        .execute(&mut standby_conn);
    let count: Vec<(i64,)> = "SELECT count(*) FROM items".fetch(&mut standby_conn);
    assert_eq!(count[0].0, 7);

    // REINDEX builds a fresh index on this server, which clears the mark. On a partitioned
    // index it rebuilds every leaf.
    for (index, query, matches) in [
        (
            "items_search_idx",
            "SELECT description FROM items WHERE description ||| 'shoes'",
            3,
        ),
        (
            "events_idx",
            "SELECT body FROM events WHERE body ||| 'shoes'",
            2,
        ),
        (
            "early_idx",
            "SELECT body FROM early WHERE body ||| 'shoes'",
            1,
        ),
        (
            "append_only_idx",
            "SELECT body FROM append_only WHERE body ||| 'shoes'",
            1,
        ),
        (
            "analyzed_idx",
            "SELECT body FROM analyzed WHERE body ||| 'shoes'",
            1,
        ),
    ] {
        format!("REINDEX INDEX {index}").execute(&mut standby_conn);
        let rows: Vec<(String,)> = query.fetch(&mut standby_conn);
        assert_eq!(rows.len(), matches, "{index}");
    }

    // An index built after promotion is usable at once.
    "CREATE TABLE after_promotion (id SERIAL PRIMARY KEY, body TEXT)".execute(&mut standby_conn);
    "INSERT INTO after_promotion (body) VALUES ('built after promotion')"
        .execute(&mut standby_conn);
    "CREATE INDEX after_promotion_idx ON after_promotion USING paradedb (id, body)"
        .execute(&mut standby_conn);
    let rows: Vec<(String,)> =
        "SELECT body FROM after_promotion WHERE body ||| 'promotion'".fetch(&mut standby_conn);
    assert_eq!(rows.len(), 1);

    // The old primary never ran as a standby and is untouched.
    let rows: Vec<(String,)> =
        "SELECT description FROM items WHERE description ||| 'shoes'".fetch(&mut source_conn);
    assert_eq!(rows.len(), 3);

    Ok(())
}

// A background merger commits with synchronous_commit = local, so a synchronous standby that is
// missing cannot park it at commit holding its merge slot. With such a standby configured, the
// merge must still publish, every merger must exit on its own, and none may wait in SyncRep.
//
// Every test in this file needs PG_CONFIG for an ephemeral server; the main CI job skips them
// by name with `--skip replication --skip ephemeral`, so keep one of those words in the name.
#[async_std::test]
async fn test_background_merge_commits_without_synchronous_replication_standby() -> Result<()> {
    let primary = EphemeralPostgres::new(
        Some(
            "shared_preload_libraries = 'pg_search'\nsynchronous_standby_names = 'missing_standby'",
        ),
        None,
    );
    let mut conn = primary.connection().await?;
    conn.execute("SET synchronous_commit = off").await?;
    conn.execute("CREATE EXTENSION pg_search CASCADE").await?;
    conn.execute("CREATE TABLE merge_die (id bigint, body text)")
        .await?;
    // Seal segments during each insert instead of letting this small fixture remain
    // in mutable segments, which would not fill the configured background layers.
    conn.execute(
        "CREATE INDEX merge_die_idx ON merge_die USING paradedb (id, body) \
         WITH (layer_sizes = '0', background_layer_sizes = '0', target_segment_count = 1, mutable_segment_rows = 1)",
    )
    .await?;
    for _ in 0..12 {
        conn.execute(
            "INSERT INTO merge_die SELECT i, 'beer wine cheese ' || i FROM generate_series(1, 1000) s(i)",
        ).await?;
    }
    let segments = "SELECT count(*) FROM paradedb.index_info('merge_die_idx') WHERE visible";
    let (before,): (i64,) = sqlx::query_as(segments).fetch_one(&mut conn).await?;
    conn.execute("ALTER INDEX merge_die_idx SET (background_layer_sizes = '1kb,10kb,64kb')")
        .await?;
    conn.execute(
        "INSERT INTO merge_die SELECT i, 'beer wine cheese ' || i FROM generate_series(1, 1000) s(i)",
    ).await?;

    let result: Result<()> = async {
        // The merged segment becomes visible at the merger's local commit, which happens before
        // any wait for a standby, so a falling segment count proves the merge published; the
        // check below then proves the worker did not stay parked waiting for the standby.
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let waiting: Vec<(i32,)> = sqlx::query_as(
                "SELECT pid FROM pg_stat_activity WHERE backend_type LIKE 'background merger%'
                 AND wait_event = 'SyncRep'",
            )
            .fetch_all(&mut conn)
            .await?;
            anyhow::ensure!(
                waiting.is_empty(),
                "merge worker {} waited for the missing synchronous standby",
                waiting[0].0
            );
            let (after,): (i64,) = sqlx::query_as(segments).fetch_one(&mut conn).await?;
            if after < before {
                break;
            }
            anyhow::ensure!(
                Instant::now() < deadline,
                "no background merge published within the deadline ({before} segments)"
            );
            async_std::task::sleep(Duration::from_millis(50)).await;
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let alive: Vec<(i32, Option<String>)> = sqlx::query_as(
                "SELECT pid, wait_event FROM pg_stat_activity
                 WHERE backend_type LIKE 'background merger%'",
            )
            .fetch_all(&mut conn)
            .await?;
            if alive.is_empty() {
                break;
            }
            anyhow::ensure!(
                Instant::now() < deadline,
                "merge worker(s) still running after publishing: {alive:?}"
            );
            async_std::task::sleep(Duration::from_millis(50)).await;
        }
        let passed: Option<bool> = sqlx::query_scalar(
            "SELECT bool_and(passed) FROM pdb.verify_index('merge_die_idx', heapallindexed => true)",
        )
        .fetch_one(&mut conn)
        .await?;
        anyhow::ensure!(passed == Some(true), "verify_index failed after the merge");
        Ok(())
    }
    .await;

    // Let `Drop` stop the server even if a worker is parked.
    conn.execute("ALTER SYSTEM SET synchronous_standby_names = ''")
        .await?;
    conn.execute("SELECT pg_reload_conf()").await?;
    result
}

// A background merger works through all of its candidates in one transaction, so it must release
// the buffer pins of each segment it merges. Otherwise a merge over many small segments pins all
// of shared_buffers and fails with "no unpinned buffers available" (paradedb/paradedb#6796).
#[async_std::test]
async fn test_ephemeral_background_merge_releases_merged_segment_pins() -> Result<()> {
    // 2048 buffers: without the release, the merger fills them after about 125 small segments.
    let postgres = EphemeralPostgres::new(
        Some("shared_preload_libraries = 'pg_search'\nshared_buffers = '16MB'\nautovacuum = off"),
        None,
    );
    let mut conn = postgres.connection().await?;
    conn.execute("CREATE EXTENSION pg_search CASCADE").await?;
    conn.execute("CREATE TABLE merge_pins (id bigint, body text)")
        .await?;
    // Each insert seals its own segment, and nothing merges them until the background layers
    // are set below.
    conn.execute(
        "CREATE INDEX merge_pins_idx ON merge_pins USING paradedb (id, body) \
         WITH (background_layer_sizes = '0', target_segment_count = 1, mutable_segment_rows = 0)",
    )
    .await?;
    for id in 0..500_i64 {
        sqlx::query("INSERT INTO merge_pins VALUES ($1, 'beer wine cheese ' || $1)")
            .bind(id)
            .execute(&mut conn)
            .await?;
    }
    let segments = "SELECT count(*) FROM paradedb.index_info('merge_pins_idx')";
    let (before,): (i64,) = sqlx::query_as(segments).fetch_one(&mut conn).await?;
    conn.execute("ALTER INDEX merge_pins_idx SET (background_layer_sizes = '1kb,10kb,64kb')")
        .await?;
    // This insert launches the background merger.
    conn.execute("INSERT INTO merge_pins VALUES (500, 'beer wine cheese 500')")
        .await?;

    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let (after,): (i64,) = sqlx::query_as(segments).fetch_one(&mut conn).await?;
        if after < before / 10 {
            break;
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "the background merge stopped at {after} of {before} segments"
        );
        async_std::task::sleep(Duration::from_millis(50)).await;
    }
    let passed: Option<bool> = sqlx::query_scalar(
        "SELECT bool_and(passed) FROM pdb.verify_index('merge_pins_idx', heapallindexed => true)",
    )
    .fetch_one(&mut conn)
    .await?;
    anyhow::ensure!(passed == Some(true), "verify_index failed after the merge");
    Ok(())
}

// Backpressure must not prevent an available background worker from starting.
#[async_std::test]
async fn test_ephemeral_insert_under_backpressure_launches_background_merger() -> Result<()> {
    let postgres = EphemeralPostgres::new(
        Some("shared_preload_libraries = 'pg_search'\nautovacuum = off"),
        None,
    );
    let mut conn = postgres.connection().await?;
    conn.execute("CREATE EXTENSION pg_search CASCADE").await?;
    conn.execute("CREATE TABLE merge_launch (id bigint, body text)")
        .await?;
    conn.execute(
        "CREATE INDEX merge_launch_idx ON merge_launch USING paradedb (id, body) \
         WITH (background_layer_sizes = '0', target_segment_count = 4)",
    )
    .await?;
    // Immutable segments, which only the background merger merges.
    conn.execute("SET paradedb.global_mutable_segment_rows = 0")
        .await?;
    for _ in 0..12 {
        conn.execute(
            "INSERT INTO merge_launch SELECT i, 'beer wine cheese ' || i FROM generate_series(1, 1000) s(i)",
        )
        .await?;
    }
    // Single-row inserts alternately create a mutable segment and fill it, which leaves two
    // frozen mutable segments.
    conn.execute("SET paradedb.global_mutable_segment_rows = 1")
        .await?;
    for id in 0..4_i64 {
        sqlx::query("INSERT INTO merge_launch VALUES ($1, 'single row')")
            .bind(id)
            .execute(&mut conn)
            .await?;
    }
    let immutable =
        "SELECT count(*) FROM paradedb.index_info('merge_launch_idx') WHERE NOT mutable";
    let (before,): (i64,) = sqlx::query_as(immutable).fetch_one(&mut conn).await?;
    conn.execute("ALTER INDEX merge_launch_idx SET (background_layer_sizes = '1mb')")
        .await?;
    // The next inserts leave three frozen mutable segments eligible for backpressure.
    conn.execute("INSERT INTO merge_launch VALUES (4, 'single row'); INSERT INTO merge_launch VALUES (5, 'single row'); INSERT INTO merge_launch VALUES (6, 'single row')")
        .await?;

    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let (after,): (i64,) = sqlx::query_as(immutable).fetch_one(&mut conn).await?;
        if after < before {
            break;
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "no background merge of the {before} immutable segments within the deadline"
        );
        async_std::task::sleep(Duration::from_millis(50)).await;
    }
    let passed: Option<bool> = sqlx::query_scalar(
        "SELECT bool_and(passed) FROM pdb.verify_index('merge_launch_idx', heapallindexed => true)",
    )
    .fetch_one(&mut conn)
    .await?;
    anyhow::ensure!(passed == Some(true), "verify_index failed after the merge");
    Ok(())
}

#[async_std::test]
async fn test_ephemeral_mutable_backpressure_preserves_immutable_segments() -> Result<()> {
    let postgres = EphemeralPostgres::new(
        Some("shared_preload_libraries = 'pg_search'\nmax_worker_processes = 0\nautovacuum = off"),
        None,
    );
    let mut conn = postgres.connection().await?;
    conn.execute(
        "CREATE EXTENSION pg_search CASCADE;
        CREATE TABLE backpressure (id bigint, body text);
        CREATE INDEX backpressure_idx ON backpressure USING paradedb (id, body)
        WITH (target_segment_count=4, mutable_segment_rows=0, background_layer_sizes='0')",
    )
    .await?;
    for id in 0..12_i64 {
        sqlx::query("INSERT INTO backpressure VALUES ($1, 'beer wine cheese')")
            .bind(id)
            .execute(&mut conn)
            .await?;
    }
    let immutable = "SELECT segno FROM paradedb.index_info('backpressure_idx') WHERE NOT mutable";
    let before: Vec<String> = sqlx::query_scalar(immutable).fetch_all(&mut conn).await?;
    anyhow::ensure!(before.len() == 12, "expected 12 immutable segments");
    conn.execute("ALTER INDEX backpressure_idx SET (mutable_segment_rows=1)")
        .await?;
    for id in 12..16_i64 {
        sqlx::query("INSERT INTO backpressure VALUES ($1, 'beer wine cheese')")
            .bind(id)
            .execute(&mut conn)
            .await?;
    }
    let mutable = "SELECT count(*) FROM paradedb.index_info('backpressure_idx') WHERE mutable";
    let mutable_before: i64 = sqlx::query_scalar(mutable).fetch_one(&mut conn).await?;
    anyhow::ensure!(mutable_before == 2, "expected two mutable segments");
    // Use a layer larger than this fixture so target-size clamping groups enough
    // immutable segments to include original segments. With 1KB batches, the newly
    // frozen segment can repeatedly merge with new inserts instead.
    conn.execute(
        "ALTER INDEX backpressure_idx SET (background_layer_sizes='20kb,100mb');
        INSERT INTO backpressure VALUES (16, 'beer wine cheese');
        INSERT INTO backpressure VALUES (17, 'beer wine cheese');
        INSERT INTO backpressure VALUES (18, 'beer wine cheese')",
    )
    .await?;
    let after: Vec<String> = sqlx::query_scalar(immutable).fetch_all(&mut conn).await?;
    anyhow::ensure!(
        before.iter().all(|id| after.contains(id)),
        "mutable backpressure merged immutable segments"
    );
    let mutable_after: i64 = sqlx::query_scalar(mutable).fetch_one(&mut conn).await?;
    anyhow::ensure!(mutable_after < 3, "mutable segments were not merged");
    conn.execute(
        "ALTER INDEX backpressure_idx SET (target_segment_count=1, mutable_segment_rows=0);
        INSERT INTO backpressure VALUES (19, 'beer wine cheese')",
    )
    .await?;
    conn.execute("INSERT INTO backpressure VALUES (20, 'beer wine cheese')")
        .await?;
    let merged: Vec<String> = sqlx::query_scalar(immutable).fetch_all(&mut conn).await?;
    anyhow::ensure!(
        before.iter().any(|id| !merged.contains(id)),
        "immutable backpressure did not merge immutable segments"
    );
    let passed: Option<bool> = sqlx::query_scalar(
        "SELECT bool_and(passed) FROM pdb.verify_index('backpressure_idx', heapallindexed => true)",
    )
    .fetch_one(&mut conn)
    .await?;
    anyhow::ensure!(
        passed == Some(true),
        "verify_index failed after backpressure"
    );
    Ok(())
}

#[async_std::test]
async fn test_ephemeral_immutable_backpressure_with_one_mutable_segment() -> Result<()> {
    let postgres = EphemeralPostgres::new(
        Some("shared_preload_libraries = 'pg_search'\nmax_worker_processes = 0\nautovacuum = off"),
        None,
    );
    let mut conn = postgres.connection().await?;
    conn.execute(
        "CREATE EXTENSION pg_search CASCADE;
        CREATE TABLE backpressure (id bigint, body text);
        CREATE INDEX backpressure_idx ON backpressure USING paradedb (id, body)
        WITH (target_segment_count=2, mutable_segment_rows=0, background_layer_sizes='0')",
    )
    .await?;
    for id in 0..12_i64 {
        sqlx::query("INSERT INTO backpressure VALUES ($1, 'beer wine cheese')")
            .bind(id)
            .execute(&mut conn)
            .await?;
    }
    conn.execute(
        "ALTER INDEX backpressure_idx SET (mutable_segment_rows=1);
        INSERT INTO backpressure VALUES (12, 'beer wine cheese');
        INSERT INTO backpressure VALUES (13, 'beer wine cheese')",
    )
    .await?;
    let segments = "SELECT count(*) FROM paradedb.index_info('backpressure_idx') WHERE visible";
    let before: i64 = sqlx::query_scalar(segments).fetch_one(&mut conn).await?;
    anyhow::ensure!(
        before == 13,
        "expected 12 immutable segments and one mutable"
    );
    conn.execute(
        "ALTER INDEX backpressure_idx SET (background_layer_sizes='1kb,10kb,100kb');
        INSERT INTO backpressure VALUES (14, 'beer wine cheese')",
    )
    .await?;
    let after: i64 = sqlx::query_scalar(segments).fetch_one(&mut conn).await?;
    anyhow::ensure!(
        after <= before,
        "immutable backpressure did not offset the new segment: {before} -> {after}"
    );
    let passed: Option<bool> = sqlx::query_scalar(
        "SELECT bool_and(passed) FROM pdb.verify_index('backpressure_idx', heapallindexed => true)",
    )
    .fetch_one(&mut conn)
    .await?;
    anyhow::ensure!(
        passed == Some(true),
        "verify_index failed after backpressure"
    );
    Ok(())
}

#[async_std::test]
async fn test_ephemeral_backpressure_merges_each_statement_in_transaction() -> Result<()> {
    let postgres = EphemeralPostgres::new(
        Some("shared_preload_libraries = 'pg_search'\nmax_worker_processes = 0\nautovacuum = off"),
        None,
    );
    let mut conn = postgres.connection().await?;
    conn.execute(
        "CREATE EXTENSION pg_search CASCADE;
        CREATE TABLE backpressure (id bigint, body text);
        CREATE INDEX backpressure_idx ON backpressure USING paradedb (id, body)
        WITH (target_segment_count=2, mutable_segment_rows=0, background_layer_sizes='0')",
    )
    .await?;
    for id in 0..40_i64 {
        sqlx::query("INSERT INTO backpressure VALUES ($1, 'beer wine cheese')")
            .bind(id)
            .execute(&mut conn)
            .await?;
    }
    conn.execute("ALTER INDEX backpressure_idx SET (background_layer_sizes='1kb,10kb,100kb')")
        .await?;
    let count_segments = "SELECT count(*) FROM paradedb.index_info('backpressure_idx')";
    conn.execute("BEGIN; INSERT INTO backpressure VALUES (40, 'beer wine cheese')")
        .await?;
    let first: i64 = sqlx::query_scalar(count_segments)
        .fetch_one(&mut conn)
        .await?;
    anyhow::ensure!(first < 41, "the first insert did not merge");
    conn.execute("INSERT INTO backpressure VALUES (41, 'beer wine cheese')")
        .await?;
    let second: i64 = sqlx::query_scalar(count_segments)
        .fetch_one(&mut conn)
        .await?;
    anyhow::ensure!(
        second <= first,
        "the second statement in the same transaction did not merge"
    );
    conn.execute("COMMIT").await?;
    conn.execute("INSERT INTO backpressure VALUES (42, 'beer wine cheese')")
        .await?;
    let third: i64 = sqlx::query_scalar(count_segments)
        .fetch_one(&mut conn)
        .await?;
    anyhow::ensure!(
        third <= second,
        "the next transaction did not resume merging"
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM backpressure WHERE id @@@ pdb.all()")
        .fetch_one(&mut conn)
        .await?;
    anyhow::ensure!(count == 43, "unexpected indexed row count: {count}");
    let passed: Option<bool> = sqlx::query_scalar(
        "SELECT bool_and(passed) FROM pdb.verify_index('backpressure_idx', heapallindexed => true)",
    )
    .fetch_one(&mut conn)
    .await?;
    anyhow::ensure!(
        passed == Some(true),
        "verify_index failed after backpressure"
    );
    Ok(())
}

#[async_std::test]
async fn test_ephemeral_small_immutable_backpressure_merges_concurrent_writes() -> Result<()> {
    const TARGET_SEGMENT_COUNT: i64 = 8;
    const WRITERS: i64 = 8;
    let postgres = EphemeralPostgres::new(
        Some(
            "shared_preload_libraries = 'pg_search'\nshared_buffers = '128MB'\nmax_worker_processes = 0\nautovacuum = off\nstatement_timeout = '30s'",
        ),
        None,
    );
    let mut conn = postgres.connection().await?;
    conn.execute(sqlx::AssertSqlSafe(format!(
        "CREATE EXTENSION pg_search CASCADE;
        CREATE TABLE backpressure (id bigint PRIMARY KEY, body text);
        CREATE INDEX backpressure_idx ON backpressure USING paradedb (id, body)
        WITH (target_segment_count={TARGET_SEGMENT_COUNT}, mutable_segment_rows=0,
              background_layer_sizes='1kb,10kb,100kb')",
    )))
    .await?;
    let mut writers = Vec::new();
    for writer in 0..WRITERS {
        let mut writer_conn = postgres.connection().await?;
        writers.push(async_std::task::spawn(async move {
            for row in 0..120_i64 {
                sqlx::query("INSERT INTO backpressure VALUES ($1, 'beer wine cheese')")
                    .bind(writer * 120 + row)
                    .execute(&mut writer_conn)
                    .await?;
            }
            Ok::<_, anyhow::Error>(())
        }));
    }
    for writer in writers {
        writer.await?;
    }
    let layer_counts: Vec<(i64, i64)> = sqlx::query_as(
        "WITH segments AS (
            SELECT byte_size,
                   CASE WHEN byte_size <= 1024 THEN 1024
                        WHEN byte_size <= 10240 THEN 10240 ELSE 102400 END AS layer_size
            FROM paradedb.index_info('backpressure_idx') WHERE NOT mutable
         )
         SELECT count(*), floor((layer_size + layer_size / 3 - 1) / min(byte_size))::bigint
         FROM segments GROUP BY layer_size",
    )
    .fetch_all(&mut conn)
    .await?;
    // The trigger counts complete merge batches; allow one partial batch and in-flight writers.
    anyhow::ensure!(
        layer_counts
            .iter()
            .all(|(count, partial_batch)| *count
                <= 4 * TARGET_SEGMENT_COUNT + WRITERS + partial_batch),
        "segment counts and partial-batch allowances per layer reached {layer_counts:?}"
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM backpressure WHERE id @@@ pdb.all()")
        .fetch_one(&mut conn)
        .await?;
    anyhow::ensure!(
        count == WRITERS * 120,
        "unexpected indexed row count: {count}"
    );
    let passed: Option<bool> = sqlx::query_scalar(
        "SELECT bool_and(passed) FROM pdb.verify_index('backpressure_idx', heapallindexed => true)",
    )
    .fetch_one(&mut conn)
    .await?;
    anyhow::ensure!(
        passed == Some(true),
        "verify_index failed after backpressure"
    );
    Ok(())
}

// Index conversion must conflict with old replica snapshots even when a heap-page
// pin prevented pruning from logging its usual snapshot-conflict WAL record.
#[rstest]
#[async_std::test]
#[ignore = "requires Enterprise WAL replay and standby index reads"]
async fn test_replica_snapshot_conflicts_with_dead_mutable_content() -> Result<()> {
    let config = "
        listen_addresses = 'localhost'
        shared_preload_libraries = 'pg_search'
        wal_level = replica
        max_wal_senders = 5
        max_replication_slots = 5
        wal_keep_size = '256MB'
        autovacuum = off
        paradedb.mutable_sweep_interval = 600000
    ";
    let primary = EphemeralPostgres::new(Some(config), None);
    let mut source = primary.connection().await?;
    sqlx::raw_sql(
        "CREATE EXTENSION pg_search CASCADE;
        CREATE TABLE test(id bigint PRIMARY KEY,message text);
        INSERT INTO test SELECT id,CASE WHEN id IN (1,2,3,4,8,9,10,11)
          THEN 'beer a' ELSE 'wine a' END FROM generate_series(1,14) id;
        CREATE INDEX idxtest ON test USING paradedb(id,message)
          WITH(mutable_segment_rows=32,layer_sizes='10kb,100kb,1mb',
               background_layer_sizes='10kb,100kb,1mb');
        UPDATE test SET message=replace(message,' a',' v1') WHERE id<10;",
    )
    .execute(&mut source)
    .await?;
    let mutable_id: String =
        sqlx::query_scalar("SELECT segno::text FROM paradedb.index_info('idxtest') WHERE mutable")
            .fetch_one(&mut source)
            .await?;

    let clone = |slot: &str| {
        let directory = TempDir::new().unwrap().keep();
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
        let backup = EphemeralPostgres::pg_basebackup_path();
        let port = primary.port;
        run_cmd!($backup -D $directory -h localhost -p $port -U $SUPERUSER
                 -Xs -R -C -S $slot --checkpoint=fast &> /dev/null)
        .unwrap();
        let replica_config = format!(
            "{config}\n hot_standby=on\n hot_standby_feedback=on\n
            max_standby_streaming_delay='100ms'\n wal_retrieve_retry_interval='100ms'"
        );
        EphemeralPostgres::new_from_initialized(&directory, Some(&replica_config), None)
    };
    let candidate = clone("candidate_slot");
    let replica = clone("reader_slot");
    let mut old_reader = replica.connection().await?;
    // Establish only a heap snapshot: an index reader could pin the old segment
    // and block replacement WAL, masking the missing conflict record.
    sqlx::raw_sql(
        "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY;
        SET LOCAL max_parallel_workers_per_gather=0;",
    )
    .execute(&mut old_reader)
    .await?;
    let before: i64 = sqlx::query_scalar("SELECT count(*) FROM test WHERE message LIKE '%beer%'")
        .fetch_one(&mut old_reader)
        .await?;
    assert_eq!(before, 8);

    let ctl = primary.pg_ctl_path.clone();
    let directory = &primary.tempdir_path;
    run_cmd!($ctl -D $directory -m fast -w stop &> /dev/null)?;
    let directory = &candidate.tempdir_path;
    run_cmd!($ctl -D $directory -w promote &> /dev/null)?;
    let mut promoted = candidate.connection().await?;
    sqlx::query("UPDATE test SET message=replace(message,'v1','v2') WHERE id<10")
        .execute(&mut promoted)
        .await?;
    let mut heap_pin = candidate.connection().await?;
    sqlx::raw_sql(
        "SET enable_indexscan=off; SET enable_indexonlyscan=off;
        SET enable_bitmapscan=off; BEGIN;
        DECLARE heap_pin CURSOR FOR SELECT id FROM test; FETCH 1 FROM heap_pin;",
    )
    .execute(&mut heap_pin)
    .await?;
    // The promoted primary has no feedback from the remaining replica yet.
    // These inserts freeze and convert the segment containing the old versions.
    for batch in 0..8_i64 {
        sqlx::query(
            "INSERT INTO test SELECT id,'Z' FROM generate_series($1::bigint,$2::bigint) id",
        )
        .bind(100 + batch * 32)
        .bind(131 + batch * 32)
        .execute(&mut promoted)
        .await?;
        thread::sleep(Duration::from_millis(200));
    }
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let old_visible: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM paradedb.index_info('idxtest') WHERE segno::text=$1",
        )
        .bind(&mutable_id)
        .fetch_one(&mut promoted)
        .await?;
        if old_visible == 0 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "mutable segment was not converted"
        );
        thread::sleep(Duration::from_millis(50));
    }
    let target_lsn: String = sqlx::query_scalar("SELECT pg_current_wal_lsn()::text")
        .fetch_one(&mut promoted)
        .await?;
    sqlx::query("SELECT pg_create_physical_replication_slot('reader_slot',true)")
        .execute(&mut promoted)
        .await?;
    let mut control = replica.connection().await?;
    let candidate_port = candidate.port;
    control
        .execute(sqlx::AssertSqlSafe(format!(
            "ALTER SYSTEM SET primary_conninfo =
        'host=localhost port={candidate_port} user=postgres application_name=count_reader'"
        )))
        .await?;
    sqlx::query("SELECT pg_reload_conf()")
        .execute(&mut control)
        .await?;
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let caught_up =
            sqlx::query_scalar::<_, bool>("SELECT pg_last_wal_replay_lsn()>=$1::text::pg_lsn")
                .bind(&target_lsn)
                .fetch_one(&mut control)
                .await;
        match caught_up {
            Ok(true) => break,
            Ok(false) => (),
            Err(_) => control = replica.connection().await?,
        }
        assert!(
            Instant::now() < deadline,
            "replica did not replay the conversion"
        );
        thread::sleep(Duration::from_millis(50));
    }
    match sqlx::query_scalar::<_, i64>("SELECT count(*) FROM test WHERE id @@@ 'message:beer'")
        .fetch_one(&mut old_reader)
        .await
    {
        Ok(count) => assert_eq!(count, 8, "old replica snapshot silently lost matches"),
        Err(error) => assert_eq!(
            error
                .as_database_error()
                .and_then(|error| error.code())
                .as_deref(),
            Some("40001"),
            "unexpected replica error: {error}"
        ),
    }
    let mut fresh = replica.connection().await?;
    let counts: (i64, i64) = sqlx::query_as(
        "SELECT
        (SELECT count(*) FROM test WHERE message LIKE '%beer%'),
        (SELECT count(*) FROM test WHERE id @@@ 'message:beer')",
    )
    .fetch_one(&mut fresh)
    .await?;
    assert_eq!(counts, (8, 8));
    Ok(())
}
