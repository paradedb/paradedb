// Copyright (c) 2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0

mod store;

use serde_json::{Value, json};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::ops::Range;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::MutexGuard;
use std::thread;
use std::time::{Duration, Instant};
pub use store::{Bucket, GetFault, Object, Request, Store};
use tempfile::TempDir;
use tokio::runtime::Runtime;
use uuid::Uuid;
use wait_timeout::ChildExt;

pub const TIMEOUT: Duration = Duration::from_secs(30);
pub const SHORT_WAIT: Duration = Duration::from_secs(8);
pub const BLOCK: usize = 256 * 1024;
pub const DEFAULT_BYTES: usize = 100 * 1024;
pub const ROWS: usize = 2000;
pub const PAYLOAD_ROWS: usize = 20_000;
pub const BUDGET: &str = "8MB";
pub const QUERY: &str =
    "SELECT id FROM docs WHERE body === 'match' AND category = 'shoe' ORDER BY id LIMIT 4";
pub const EXPECTED: &str = "1\n2\n3\n4";
pub const COUNT: &str = "SELECT count(*) FROM docs WHERE body === 'match' AND category = 'shoe'";
pub const VACUUM: &str = "VACUUM (INDEX_CLEANUP ON) docs";
pub const MERGE: &str = "SELECT paradedb.test_merge_index('idx')";
pub const OPT_IN: &str = "ALTER INDEX idx SET(s3_profile='test',s3_min_segment_size=0)";
pub const RESET: &str = "ALTER INDEX idx RESET(s3_profile)";
const POLL: Duration = Duration::from_millis(20);
const STATEMENT_TIMEOUT_MS: usize = 25_000;

fn read_pipe(mut pipe: impl Read) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    pipe.read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn capture(mut child: Child, timeout: Duration) -> io::Result<Output> {
    drop(child.stdin.take());
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let stdout = thread::spawn(move || read_pipe(stdout));
    let stderr = thread::spawn(move || read_pipe(stderr));
    let Some(status) = child.wait_timeout(timeout)? else {
        let _ = child.kill();
        child.wait()?;
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("subprocess exceeded {timeout:?}"),
        ));
    };
    Ok(Output {
        status,
        stdout: stdout.join().unwrap()?,
        stderr: stderr.join().unwrap()?,
    })
}

pub fn output(command: &mut Command) -> io::Result<Output> {
    let child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    capture(child, TIMEOUT)
}

#[test]
fn subprocess_deadline() {
    let child = Command::new("sleep")
        .arg("1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let err = capture(child, Duration::from_millis(50)).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::TimedOut);
}

#[track_caller]
pub fn wait_until(timeout: Duration, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while !condition() {
        assert!(Instant::now() < deadline, "timed out after {timeout:?}");
        thread::sleep(POLL);
    }
}

pub fn nodes(plan: &Value) -> Vec<&Value> {
    let mut nodes = vec![&plan[0]["Plan"]];
    let mut i = 0;
    while i < nodes.len() {
        if let Some(children) = nodes[i]["Plans"].as_array() {
            nodes.extend(children);
        }
        i += 1;
    }
    nodes
}

pub fn total_s3(plan: &Value, key: &str) -> u64 {
    let nodes = nodes(plan);
    let count = |io: &Value| io[key].as_u64().unwrap();
    let nested = |group: &str| {
        nodes
            .iter()
            .filter_map(|node| node.get(group))
            .map(count)
            .sum::<u64>()
    };
    let phase = |group: &str| plan[0].get(group).map_or_else(|| nested(group), count);
    nested("S3") + phase("S3 Planning") + phase("S3 Execution")
}

pub struct Cluster {
    root: TempDir,
    pub data: PathBuf,
    pub cache: PathBuf,
    bin: PathBuf,
    pub store: Store,
    _server: Runtime,
    pub database: &'static str,
    live: bool,
}

impl Cluster {
    pub fn new() -> Self {
        Self::with_cache("0")
    }
    pub fn with_cache(budget: &str) -> Self {
        Self::configured(budget, "1s")
    }
    pub fn configured(budget: &str, sweep: &str) -> Self {
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let data = root.path().join("data");
        let cache = root.path().join("cache");
        fs::create_dir(&cache).unwrap();
        fs::set_permissions(&cache, fs::Permissions::from_mode(0o700)).unwrap();
        let pg_config =
            env::var_os("PG_CONFIG").expect("Set PG_CONFIG to a PostgreSQL 18 pg_config");
        let out = output(Command::new(pg_config).arg("--bindir")).unwrap();
        assert!(out.status.success());
        let bin = PathBuf::from(String::from_utf8(out.stdout).unwrap().trim());
        let store = Store::default();
        let (server, endpoint) = store.start();
        let db = Self {
            root,
            data,
            cache,
            bin,
            store,
            _server: server,
            database: "postgres",
            live: false,
        };
        let profiles = json!({"test":{"bucket":"search-test","prefix":"primary","region":"us-east-1","endpoint":endpoint}});
        db.run(
            "initdb",
            &[
                "-U",
                "postgres",
                "-D",
                db.data.to_str().unwrap(),
                "--no-locale",
                "-E",
                "UTF8",
            ],
        );
        db.configure(&format!(
            "
listen_addresses = ''
unix_socket_directories = '{}'
shared_preload_libraries = 'pg_search'
paradedb.s3_profiles = '{profiles}'
paradedb.s3_cache_dir = '{}'
paradedb.s3_cache_size = '{budget}'
paradedb.mutable_sweep_interval = '{sweep}'
max_parallel_workers_per_gather = 0
max_prepared_transactions = 4
autovacuum = off
wal_keep_size = '128MB'",
            db.root().display(),
            db.cache.display()
        ));
        db.ctl("start");
        db.sql("CREATE EXTENSION pg_search");
        db
    }

    pub fn root(&self) -> &Path {
        self.root.path()
    }
    pub fn bucket(&self) -> MutexGuard<'_, Bucket> {
        self.store.lock()
    }
    pub fn gets(&self) -> Vec<Request> {
        self.bucket().gets()
    }
    #[track_caller]
    pub fn assert_downloads(&self, plans: &[Value]) {
        let total = |key: &str| plans.iter().map(|plan| total_s3(plan, key)).sum::<u64>();
        assert_eq!(
            total("Range Requests"),
            self.gets().len() as u64,
            "{plans:?}"
        );
        assert_eq!(
            total("Bytes Downloaded"),
            self.bucket().downloaded as u64,
            "{plans:?}"
        );
    }

    pub fn objects(&self) -> Vec<Object> {
        self.bucket().objects.clone()
    }
    pub fn offline(&self) {
        let mut bucket = self.bucket();
        bucket.clear();
        bucket.offline = true;
    }
    pub fn configure(&self, settings: &str) {
        let mut file = OpenOptions::new()
            .append(true)
            .open(self.data.join("postgresql.conf"))
            .unwrap();
        writeln!(file, "\n{settings}").unwrap();
    }
    pub fn restart_with(&self, settings: &str) {
        self.ctl("stop");
        self.configure(settings);
        self.ctl("start");
    }
    pub fn live(&mut self, profile: Value) -> String {
        let prefix = profile["prefix"].as_str().unwrap().to_owned();
        self.live = true;
        self.restart_with(&format!(
            "paradedb.s3_profiles='{}'",
            json!({"test":profile})
        ));
        prefix
    }

    fn command(&self, name: &str) -> Command {
        let mut cmd = Command::new(self.bin.join(name));
        cmd.env_remove("PGHOSTADDR")
            .env_remove("PGSERVICE")
            .env("PGHOST", self.root())
            .env("PGUSER", "postgres")
            .env("PGDATABASE", self.database)
            .env("PGPORT", "5432")
            .env(
                "PGOPTIONS",
                format!("-c statement_timeout={STATEMENT_TIMEOUT_MS}"),
            )
            .env("PGCONNECT_TIMEOUT", TIMEOUT.as_secs().to_string());
        if !self.live {
            cmd.env("AWS_ACCESS_KEY_ID", "fixture")
                .env("AWS_SECRET_ACCESS_KEY", "fixture")
                .env_remove("AWS_SESSION_TOKEN")
                .env("AWS_EC2_METADATA_DISABLED", "true");
        }
        cmd
    }

    pub fn log(&self) -> String {
        fs::read_to_string(self.root().join("pg.log")).unwrap_or_default()
    }

    #[track_caller]
    fn check(&self, output: Output) -> String {
        if !output.status.success() {
            let log = self.log();
            panic!(
                "{}\n{}",
                String::from_utf8_lossy(&output.stderr),
                log.lines().rev().take(12).collect::<Vec<_>>().join("\n")
            );
        }
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    #[track_caller]
    pub fn run(&self, name: &str, args: &[&str]) -> String {
        self.check(output(self.command(name).args(args)).unwrap())
    }

    pub fn ctl(&self, action: &str) {
        let (command, mode) = if action == "crash" {
            ("stop", "immediate")
        } else {
            (action, "fast")
        };
        self.run(
            "pg_ctl",
            &[
                "-D",
                self.data.to_str().unwrap(),
                "-l",
                self.root().join("pg.log").to_str().unwrap(),
                "-w",
                "-t",
                &TIMEOUT.as_secs().to_string(),
                "-m",
                mode,
                command,
            ],
        );
    }

    pub fn wait_ready(&self) {
        wait_until(TIMEOUT, || {
            output(&mut self.command("pg_isready"))
                .unwrap()
                .status
                .success()
        });
    }

    fn psql(&self) -> Command {
        let mut cmd = self.command("psql");
        cmd.args(["-XqAt", "-v", "ON_ERROR_STOP=1"]);
        cmd
    }
    pub fn client(&self) -> Child {
        self.psql()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }
    pub fn finish(&self, mut child: Child, query: &str) -> String {
        writeln!(child.stdin.take().unwrap(), "{query}").unwrap();
        self.check(capture(child, TIMEOUT).unwrap())
    }
    #[track_caller]
    pub fn sql(&self, query: &str) -> String {
        self.run("psql", &["-XqAt", "-v", "ON_ERROR_STOP=1", "-c", query])
    }
    pub fn notices(&self, query: &str) -> String {
        let out = output(self.psql().arg("-c").arg(query)).unwrap();
        let notices = String::from_utf8_lossy(&out.stderr).into_owned();
        self.check(out);
        notices
    }
    #[track_caller]
    pub fn error(&self, query: &str) -> String {
        let result = output(self.psql().arg("-c").arg(query)).unwrap();
        assert!(!result.status.success(), "unexpected success: {query}");
        let err = String::from_utf8(result.stderr).unwrap();
        assert!(!err.is_empty());
        err
    }
    pub fn json(&self, sql: &str) -> Value {
        serde_json::from_str(&self.sql(sql)).unwrap()
    }
    pub fn number(&self, sql: &str) -> usize {
        self.sql(sql).parse().unwrap()
    }
    pub fn count(&self) -> usize {
        self.number(COUNT)
    }
    pub fn create(&self, rows: usize, remote: bool, mutable: usize) {
        self.sql("CREATE TABLE docs (id bigint PRIMARY KEY, body text, category text, note text)");
        if rows > 0 {
            self.insert(1, rows);
        }
        self.index(remote, mutable);
    }
    pub fn index(&self, remote: bool, mutable: usize) {
        let profile = if remote {
            ",s3_profile='test',s3_min_segment_size=0"
        } else {
            ""
        };
        self.sql(&format!("CREATE INDEX idx ON docs USING paradedb (id, body, (category::pdb.literal))
                   WITH (mutable_segment_rows={mutable},layer_sizes='0',background_layer_sizes='0'{profile})"));
    }
    pub fn insert(&self, first: usize, last: usize) {
        self.sql(&format!(
            "INSERT INTO docs SELECT i, 'match ' || md5(i::text), 'shoe', 'initial'
             FROM generate_series({first},{last}) i"
        ));
    }
    pub fn cache_file(&self) -> PathBuf {
        let entries: Vec<_> = fs::read_dir(&self.cache)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(entries.len(), 1);
        entries[0].clone()
    }
}

impl Default for Cluster {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Cluster {
    fn drop(&mut self) {
        self.store.read.release();
        self.store.verify.release();
        if self.data.join("postmaster.pid").exists() {
            let _ = output(self.command("pg_ctl").arg("-D").arg(&self.data).args([
                "-w",
                "-m",
                "immediate",
                "stop",
            ]));
        }
    }
}

pub fn live_profile(input: &str) -> Result<Value, &'static str> {
    let mut profile: Value = serde_json::from_str(input).map_err(|_| "invalid profile")?;
    if profile.as_object().is_none_or(|o| o.len() != 3)
        || ["region", "bucket", "prefix"].iter().any(|key| {
            profile[*key].as_str().is_none_or(|v| {
                v.trim_matches('/').is_empty()
                    || v.contains(['\'', '\\'])
                    || v.chars().any(char::is_control)
            })
        })
    {
        return Err("set a dedicated region, bucket and nonempty prefix");
    }
    profile["prefix"] = json!(format!(
        "{}/{}",
        profile["prefix"].as_str().unwrap(),
        Uuid::new_v4().simple()
    ));
    Ok(profile)
}

impl Object {
    pub fn footer(&self) -> (Value, &[u8]) {
        let (content, trailer) = self.data.split_at(self.data.len() - size_of::<u64>());
        let len = u64::from_le_bytes(trailer.try_into().unwrap()) as usize;
        let (payload, footer) = content.split_at(content.len() - len);
        (serde_json::from_slice(footer).unwrap(), payload)
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Cancel {
    User,
    Timeout,
    CatchUser,
    CatchTimeout,
    BeforeFetch,
    CacheWait,
}

impl Cluster {
    pub fn cancel_read(
        &self,
        object: &Object,
        offset: usize,
        query: &str,
        cause: Cancel,
        inspect: impl FnOnce(usize),
    ) -> (Child, usize) {
        let timed = matches!(cause, Cancel::Timeout | Cancel::CatchTimeout);
        let timeout = if timed { SHORT_WAIT.as_millis() / 2 } else { 0 };
        let mut client = self.client();
        let input = client.stdin.as_mut().unwrap();
        writeln!(
            input,
            "SET statement_timeout={timeout}; SET application_name='cancel_read';"
        )
        .unwrap();
        let reader = "SELECT pid FROM pg_stat_activity WHERE application_name='cancel_read' AND backend_type='client backend'";
        wait_until(SHORT_WAIT, || !self.sql(reader).is_empty());
        let pid = self.number(reader);
        if cause != Cancel::CacheWait {
            self.bucket().clear();
        }
        let hook = match cause {
            Cancel::BeforeFetch => Some("pg_search.test_cancel_s3_offset"),
            Cancel::CacheWait => Some("pg_search.test_cancel_s3_wait_offset"),
            _ => None,
        };
        if let Some(setting) = hook {
            writeln!(input, "SET {setting}='{offset}';").unwrap();
        } else {
            self.bucket().pause_key = Some(object.key.clone());
            self.bucket().pause_read_covering = Some(offset);
            self.store.read.pause();
        }
        let result = self.root().join("diagnostics");
        writeln!(input,
            "\\o {}\n\\set ON_ERROR_STOP off\n{query};\n\\set ON_ERROR_STOP on\nSELECT pg_backend_pid(), :'SQLSTATE', :'LAST_ERROR_MESSAGE';\n\\o",
            result.display()).unwrap();
        if hook.is_none() {
            self.store.read.wait();
            assert!(object.requested(self, offset), "{:?}", self.gets());
            inspect(pid);
            if !timed {
                assert_eq!(self.sql(&format!("SELECT pg_cancel_backend({pid})")), "t");
            }
        }
        wait_until(SHORT_WAIT, || {
            fs::read_to_string(&result)
                .is_ok_and(|s| s.ends_with('\n') && s.contains(&format!("{pid}|")))
        });
        let reason = if timed {
            "statement timeout"
        } else {
            "user request"
        };
        let diagnostic = match cause {
            Cancel::CatchUser | Cancel::CatchTimeout => "P0001|caught ",
            _ => "57014|",
        };
        assert_eq!(
            fs::read_to_string(result).unwrap(),
            format!("{pid}|{diagnostic}canceling statement due to {reason}\n")
        );
        if cause == Cancel::BeforeFetch {
            assert!(!object.requested(self, offset));
        }
        self.store.read.release();
        writeln!(input, "RESET statement_timeout;").unwrap();
        if let Some(setting) = hook {
            writeln!(input, "RESET {setting};").unwrap();
        }
        (client, pid)
    }
}

impl Object {
    pub fn requested(&self, db: &Cluster, offset: usize) -> bool {
        let payload_len = self.footer().1.len();
        let end = (offset + BLOCK).min(payload_len);
        db.gets().iter().any(|r| {
            let (first, last) = r.byte_range().unwrap();
            r.key == self.key
                && r.version.as_ref() == Some(&self.version)
                && first <= offset
                && last < payload_len
                && last + 1 >= end
        })
    }

    pub fn interior_blocks(&self, name: &str) -> Option<Range<usize>> {
        let (footer, _) = self.footer();
        let file = footer["files"]
            .as_array()?
            .iter()
            .find(|f| f["name"] == name)?;
        let start = file["offset"].as_u64()? as usize;
        let end = start + file["length"].as_u64()? as usize;
        Some(start.div_ceil(BLOCK)..end / BLOCK)
    }
}
