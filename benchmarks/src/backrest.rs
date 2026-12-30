// Copyright (c) 2023-2026 ParadeDB, Inc.
//
// This file is part of ParadeDB - Postgres for Search and Analytics
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with this program. If not, see <http://www.gnu.org/licenses/>.

use crate::config::load_dataset_config;
use crate::fingerprint::{
    ClosureMode, FingerprintManifest, FingerprintRequest, compute_fingerprint, normalize_arch,
    resolve_repo_root, safe_key_component, split_multiline_entries,
};
use anyhow::{Context, Result, bail};
use clap::{ArgAction, Parser};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

const AUTO_CONF_FILENAME: &str = "postgresql.auto.conf";

#[derive(Parser, Clone)]
pub struct BackrestRepoArgs {
    /// Benchmark dataset name (e.g. "stackoverflow", "cohere", "hackernews/vector").
    #[arg(long, default_value = "stackoverflow")]
    pub dataset: String,

    /// Size label for the snapshot (e.g. "100k", "1m", "20m").
    #[arg(long)]
    pub size: String,

    /// PostgreSQL data directory to snapshot or restore. Defaults to PGDATA when set.
    #[arg(long, env = "PGDATA")]
    pub pgdata: Option<PathBuf>,

    /// Existing pgBackRest config. When set, generated S3 options are ignored.
    #[arg(long)]
    pub config: Option<PathBuf>,

    /// pgBackRest stanza name.
    #[arg(long, default_value = "bench")]
    pub stanza: String,

    /// S3 bucket holding benchmark snapshots and index cache.
    #[arg(long, default_value = "paradedb-benchmark")]
    pub repo_bucket: String,

    /// PostgreSQL major version for heap snapshots and index cache keys.
    #[arg(long, default_value = "19")]
    pub pg_major: String,

    /// Override the default heap snapshot prefix for this PostgreSQL major.
    #[arg(long)]
    pub repo_path_prefix: Option<String>,

    /// S3 region.
    #[arg(long, default_value = "us-east-1")]
    pub repo_region: String,

    /// S3 endpoint.
    #[arg(long, default_value = "s3.us-east-1.amazonaws.com")]
    pub repo_endpoint: String,

    /// S3 credential mode for generated pgBackRest configs.
    #[arg(long, value_parser = ["shared", "auto", "web-id"], default_value = "shared")]
    pub repo_s3_key_type: String,

    /// Max pgBackRest worker processes. Defaults to available CPUs.
    #[arg(long)]
    pub process_max: Option<usize>,
}

#[derive(Parser)]
pub struct SnapshotHeapArgs {
    #[command(flatten)]
    pub repo: BackrestRepoArgs,

    /// Print the repository path without running pgBackRest.
    #[arg(long)]
    pub print_repo_path: bool,
}

#[derive(Parser)]
pub struct RestoreSnapshotArgs {
    #[command(flatten)]
    pub repo: BackrestRepoArgs,

    /// Restore without pgBackRest's --delta option.
    #[arg(long = "no-delta", action = ArgAction::SetFalse, default_value_t = true)]
    pub delta: bool,

    /// Optional explicit pgBackRest heap backup label (e.g. "20261102-224214F").
    #[arg(long, env = "PGBACKREST_SET")]
    pub backup: Option<String>,

    /// Index layout / engine identifier (e.g. "bm25", "pg_search", "vectorchord").
    /// When provided (without --heap-only), attempts S3 index cache restore before falling back
    /// to restoring the heap snapshot.
    #[arg(long)]
    pub index: Option<String>,

    /// Restore the heap snapshot directly, skipping index cache lookup.
    #[arg(long, default_value_t = false)]
    pub heap_only: bool,

    /// Force an index cache miss and restore the heap snapshot (still writes cache state so the
    /// caller can publish the freshly built index).
    #[arg(long, default_value_t = false)]
    pub force_rebuild: bool,

    /// CPU architecture label (normalized to arm64 / amd64 by default).
    #[arg(long)]
    pub arch: Option<String>,

    /// S3 path prefix for cached indexed snapshots.
    #[arg(long, default_value = "/index-cache")]
    pub cache_prefix: String,

    /// Index cache layout version.
    #[arg(long, default_value = "v1")]
    pub cache_version: String,

    /// Repository root for fingerprinting `index_write`. Auto-detected when omitted.
    #[arg(long)]
    pub repo_root: Option<PathBuf>,

    /// Optional runner/container class tag included in the fingerprint.
    #[arg(long)]
    pub runner_class: Option<String>,

    /// Skip ParadeDB's `index_write` Rust closure (for comparison engines).
    #[arg(long, default_value_t = false)]
    pub no_paradedb_closure: bool,

    /// Backfill mode for older commits: gracefully disable index caching if `index_write` does not
    /// exist and allow `index_read` in `index_write`'s closure.
    #[arg(long, default_value_t = false)]
    pub backfill: bool,

    /// Index-affecting files or directories (repeatable; each value may be newline-separated).
    #[arg(long = "index-input")]
    pub index_inputs: Vec<String>,

    /// KEY=VALUE build settings (repeatable; each value may be newline-separated).
    #[arg(long = "build-setting")]
    pub build_settings: Vec<String>,

    /// Optional JSON file path to persist cache state for `snapshot-index`.
    #[arg(long)]
    pub state_file: Option<PathBuf>,

    /// Optional GitHub Actions output file (`$GITHUB_OUTPUT`) to append restore outputs to.
    #[arg(long)]
    pub github_output: Option<PathBuf>,
}

#[derive(Parser)]
pub struct SnapshotIndexArgs {
    /// Cache state JSON produced by `restore-snapshot --state-file`.
    #[arg(long)]
    pub state_file: PathBuf,

    /// Stopped PostgreSQL data directory to snapshot. Defaults to PGDATA when set.
    #[arg(long, env = "PGDATA")]
    pub pgdata: Option<PathBuf>,

    /// Commit SHA that built this index snapshot.
    #[arg(long, env = "GITHUB_SHA")]
    pub builder_commit: Option<String>,

    /// Optional JSON file of build metrics to embed in ready.json for diagnostics.
    #[arg(long)]
    pub build_metrics: Option<PathBuf>,

    /// Max pgBackRest worker processes. Defaults to 8.
    #[arg(long, default_value_t = 8)]
    pub process_max: usize,

    /// Fail instead of warning if S3 write permissions are unavailable.
    #[arg(long, default_value_t = false)]
    pub require_publish: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CacheState {
    pub cache_active: bool,
    pub hit: bool,
    pub reason: String,
    pub dataset: String,
    pub size: String,
    pub index: String,
    pub pg_major: String,
    pub arch: String,
    pub cache_version: String,
    pub cache_prefix: String,
    pub stanza: String,
    pub repo_bucket: String,
    pub repo_region: String,
    pub repo_endpoint: String,
    pub repo_s3_key_type: String,
    pub fingerprint: String,
    pub ready_key: String,
    pub builder_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest: Option<FingerprintManifest>,
}

impl CacheState {
    pub fn s3_key_prefix(&self) -> String {
        index_cache_s3_prefix(
            &self.cache_prefix,
            &self.cache_version,
            &self.dataset,
            &self.size,
            &self.index,
            &self.pg_major,
            &self.arch,
            &self.fingerprint,
        )
    }

    pub fn needs_snapshot(&self) -> bool {
        self.cache_active && !self.hit
    }

    pub fn summary_markdown(&self) -> String {
        if !self.cache_active {
            return format!(
                "Index cache (`{}` / `{}` / `{}`): `DISABLED` (reason: `{}`)",
                self.dataset, self.size, self.index, self.reason
            );
        }
        let status = if self.hit { "HIT" } else { "MISS" };
        let builder = self
            .builder_commit
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|sha| format!(", built by `{}`", &sha[..sha.len().min(12)]))
            .unwrap_or_default();
        format!(
            "Index cache (`{}` / `{}` / `{}`): `{status}` (reason: `{}`, fingerprint: `{}`{builder})",
            self.dataset, self.size, self.index, self.reason, self.fingerprint
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct ReadyManifest {
    schema_version: u32,
    repo_subpath: String,
    backup_label: Option<String>,
    builder_commit: Option<String>,
    created_at_unix: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    manifest: Option<FingerprintManifest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    build_metrics: Option<Value>,
}

struct PreparedConfig {
    path: PathBuf,
    stanza: String,
    generated: bool,
}

impl Drop for PreparedConfig {
    fn drop(&mut self) {
        if self.generated {
            let _ = fs::remove_file(&self.path);
        }
    }
}

struct AwsCredentials {
    access_key_id: String,
    secret_access_key: String,
    session_token: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AwsErrorKind {
    NotFound,
    AccessDenied,
    PreconditionFailed,
    Other,
}

pub fn run_snapshot_heap(args: SnapshotHeapArgs) -> Result<()> {
    if args.print_repo_path {
        println!("{}", heap_repo_path(&args.repo)?);
        return Ok(());
    }
    let config = prepare_heap_config(&args.repo)?;
    run_pgbackrest(&config, &["--no-online", "stanza-create"])?;
    run_pgbackrest(&config, &["--type=full", "--no-online", "backup"])?;
    run_pgbackrest(&config, &["info"])?;
    Ok(())
}

pub fn run_restore_snapshot(args: RestoreSnapshotArgs) -> Result<()> {
    let explicit_backup = args
        .backup
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let Some(index) = args.index.as_deref().filter(|s| !s.is_empty()) else {
        return restore_heap_inner(&args.repo, args.delta, explicit_backup);
    };
    if args.heap_only {
        return restore_heap_inner(&args.repo, args.delta, explicit_backup);
    }

    let arch = normalize_arch(args.arch.as_deref().unwrap_or(std::env::consts::ARCH));
    let repo_root = resolve_repo_root(args.repo_root.as_deref())?;

    if !args.no_paradedb_closure
        && args.backfill
        && !repo_root.join("index_write/Cargo.toml").is_file()
    {
        println!(
            "::notice::index_write crate not present in {}; disabling index cache for backfill.",
            repo_root.display()
        );
        let state = build_cache_state(
            &args,
            index,
            &arch,
            CacheOutcome::Disabled {
                reason: "legacy_backfill".to_string(),
            },
        );
        restore_heap_inner(&args.repo, args.delta, explicit_backup)?;
        return persist_cache_state(
            &state,
            args.state_file.as_deref(),
            args.github_output.as_deref(),
        );
    }

    let heap_id = resolve_heap_id(&args.repo, explicit_backup)?;
    let closure = if args.no_paradedb_closure {
        ClosureMode::ComparisonEngine
    } else {
        ClosureMode::ParadeDb {
            allow_index_read: args.backfill,
        }
    };
    let manifest = compute_fingerprint(&FingerprintRequest {
        repo_root: Some(repo_root),
        dataset: args.repo.dataset.clone(),
        size: args.repo.size.clone(),
        index: index.to_string(),
        pg_major: args.repo.pg_major.clone(),
        arch: Some(arch.clone()),
        heap_id: Some(heap_id),
        runner_class: args.runner_class.clone(),
        cache_version: args.cache_version.clone(),
        closure,
        index_inputs: split_multiline_entries(&args.index_inputs)
            .into_iter()
            .map(PathBuf::from)
            .collect(),
        build_settings: split_multiline_entries(&args.build_settings),
    })?;

    let outcome = if args.force_rebuild {
        println!(
            "Index cache bypass requested (--force-rebuild) for fingerprint {}.",
            manifest.fingerprint
        );
        CacheOutcome::Miss {
            manifest,
            reason: "rebuild_requested".to_string(),
        }
    } else {
        match attempt_index_restore(&args, index, &arch, &manifest.fingerprint)? {
            (true, _, builder_commit) => CacheOutcome::Hit {
                manifest,
                builder_commit,
            },
            (false, reason, _) => CacheOutcome::Miss { manifest, reason },
        }
    };

    if let CacheOutcome::Miss { manifest, .. } = &outcome {
        restore_heap_inner(&args.repo, args.delta, manifest.heap_id.as_deref())?;
    }

    let state = build_cache_state(&args, index, &arch, outcome);
    persist_cache_state(
        &state,
        args.state_file.as_deref(),
        args.github_output.as_deref(),
    )
}

pub fn run_snapshot_index(args: SnapshotIndexArgs) -> Result<()> {
    let state_json = fs::read_to_string(&args.state_file)
        .with_context(|| format!("Failed to read '{}'", args.state_file.display()))?;
    let state: CacheState = serde_json::from_str(&state_json)
        .with_context(|| format!("Failed to parse '{}'", args.state_file.display()))?;

    if !state.cache_active {
        println!("Index cache disabled for this run; skipping upload.");
        return Ok(());
    }

    let key_prefix = state.s3_key_prefix();
    let ready_key = format!("{key_prefix}/ready.json");

    match s3_check_exists(
        &state.repo_bucket,
        &ready_key,
        &state.repo_region,
        &state.repo_endpoint,
    )? {
        Some(true) => {
            println!(
                "Index snapshot already published at s3://{}/{}; skipping upload.",
                state.repo_bucket, ready_key
            );
            return Ok(());
        }
        Some(false) => {}
        None => {
            return handle_publish_denied(
                args.require_publish,
                &format!("checking s3://{}/{ready_key}", state.repo_bucket),
            );
        }
    }

    let upload_id = default_upload_id();
    let repo_subpath = format!("runs/{}/pg_backrest", safe_key_component(&upload_id));
    let full_repo_path = format!("/{key_prefix}/{repo_subpath}");

    let repo = BackrestRepoArgs {
        dataset: state.dataset.clone(),
        size: state.size.clone(),
        pgdata: args.pgdata.clone(),
        config: None,
        stanza: state.stanza.clone(),
        repo_bucket: state.repo_bucket.clone(),
        pg_major: state.pg_major.clone(),
        repo_path_prefix: None,
        repo_region: state.repo_region.clone(),
        repo_endpoint: state.repo_endpoint.clone(),
        repo_s3_key_type: state.repo_s3_key_type.clone(),
        process_max: Some(args.process_max),
    };
    let config = match prepare_config_for_repo_path(&repo, full_repo_path) {
        Ok(cfg) => cfg,
        Err(err) if !args.require_publish => {
            eprintln!("::warning::Skipping index snapshot upload: {err:#}");
            return Ok(());
        }
        Err(err) => return Err(err),
    };

    for backrest_args in [
        &["--no-online", "stanza-create"][..],
        &["--type=full", "--no-online", "backup"][..],
    ] {
        let output = pgbackrest_command(&config)
            .args(backrest_args)
            .output()
            .with_context(|| format!("Failed to execute pgbackrest {}", backrest_args.join(" ")))?;
        if !output.status.success() {
            let details = command_output(&output);
            if classify_aws_error(&details) == AwsErrorKind::AccessDenied {
                return handle_publish_denied(
                    args.require_publish,
                    &format!("pgbackrest {}", backrest_args.join(" ")),
                );
            }
            bail!("pgbackrest {} failed: {details}", backrest_args.join(" "));
        }
        print!("{}", String::from_utf8_lossy(&output.stdout));
    }

    let backup_label = latest_backup_label_from_info_json(&pgbackrest_info_json(&config)?);
    let build_metrics = match &args.build_metrics {
        Some(path) if path.is_file() => Some(
            serde_json::from_str::<Value>(
                &fs::read_to_string(path)
                    .with_context(|| format!("Failed to read '{}'", path.display()))?,
            )
            .with_context(|| format!("Failed to parse '{}'", path.display()))?,
        ),
        _ => None,
    };

    let ready = ReadyManifest {
        schema_version: 1,
        repo_subpath: repo_subpath.clone(),
        backup_label,
        builder_commit: args.builder_commit.clone(),
        created_at_unix: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
        manifest: state.manifest.clone(),
        build_metrics,
    };

    let tmp_ready = env::temp_dir().join(format!(
        "paradedb-ready-{}-{}.json",
        safe_key_component(&state.fingerprint),
        std::process::id()
    ));
    fs::write(&tmp_ready, serde_json::to_vec_pretty(&ready)?)
        .with_context(|| format!("Failed to write '{}'", tmp_ready.display()))?;

    let put = run_aws_s3api(
        &state.repo_region,
        &state.repo_endpoint,
        &[
            "put-object",
            "--bucket",
            &state.repo_bucket,
            "--key",
            &ready_key,
            "--content-type",
            "application/json",
            "--if-none-match",
            "*",
            "--body",
            &tmp_ready.to_string_lossy(),
        ],
    );
    let _ = fs::remove_file(&tmp_ready);

    match put {
        Ok(()) => {
            println!(
                "Published index snapshot s3://{}/{ready_key} (repo_subpath={repo_subpath})",
                state.repo_bucket
            );
            Ok(())
        }
        Err((AwsErrorKind::PreconditionFailed, _)) => {
            println!(
                "Index snapshot s3://{}/{ready_key} was already published by a concurrent run.",
                state.repo_bucket
            );
            Ok(())
        }
        Err((AwsErrorKind::AccessDenied, _)) => handle_publish_denied(
            args.require_publish,
            &format!("writing s3://{}/{ready_key}", state.repo_bucket),
        ),
        Err((_, details)) => bail!(
            "`aws s3api put-object` failed for s3://{}/{ready_key}: {details}",
            state.repo_bucket
        ),
    }
}

fn handle_publish_denied(require_publish: bool, action: &str) -> Result<()> {
    if require_publish {
        bail!("AccessDenied while {action}");
    }
    eprintln!("::warning::Skipping index snapshot publish: AccessDenied while {action}");
    Ok(())
}

fn attempt_index_restore(
    args: &RestoreSnapshotArgs,
    index: &str,
    arch: &str,
    fingerprint: &str,
) -> Result<(bool, String, Option<String>)> {
    let key_prefix = index_cache_s3_prefix(
        &args.cache_prefix,
        &args.cache_version,
        &args.repo.dataset,
        &args.repo.size,
        index,
        &args.repo.pg_major,
        arch,
        fingerprint,
    );
    let ready_key = format!("{key_prefix}/ready.json");
    let tmp_ready = env::temp_dir().join(format!(
        "paradedb-fetch-ready-{}-{}.json",
        safe_key_component(fingerprint),
        std::process::id()
    ));
    let _ = fs::remove_file(&tmp_ready);

    let fetch = run_aws_s3api(
        &args.repo.repo_region,
        &args.repo.repo_endpoint,
        &[
            "get-object",
            "--bucket",
            &args.repo.repo_bucket,
            "--key",
            &ready_key,
            &tmp_ready.to_string_lossy(),
        ],
    );
    let ready_bytes = match fetch {
        Ok(()) => {
            let bytes = fs::read(&tmp_ready)
                .with_context(|| format!("Failed to read '{}'", tmp_ready.display()))?;
            let _ = fs::remove_file(&tmp_ready);
            bytes
        }
        Err((AwsErrorKind::NotFound | AwsErrorKind::AccessDenied, _)) => {
            let _ = fs::remove_file(&tmp_ready);
            println!(
                "Index cache MISS at s3://{}/{ready_key}",
                args.repo.repo_bucket
            );
            return Ok((false, "cache_miss".to_string(), None));
        }
        Err((_, details)) => {
            let _ = fs::remove_file(&tmp_ready);
            bail!(
                "`aws s3api get-object` failed for s3://{}/{ready_key}: {details}",
                args.repo.repo_bucket
            );
        }
    };

    let ready: ReadyManifest = match serde_json::from_slice(&ready_bytes) {
        Ok(manifest) => manifest,
        Err(err) => {
            eprintln!(
                "::warning::Corrupt ready.json at s3://{}/{ready_key}: {err}; falling back to heap",
                args.repo.repo_bucket
            );
            return Ok((false, "corrupt_ready_manifest".to_string(), None));
        }
    };

    let repo_subpath = ready.repo_subpath.trim_matches('/');
    if repo_subpath.is_empty() || repo_subpath.contains("..") {
        eprintln!(
            "::warning::Invalid repo_subpath '{}' in s3://{}/{ready_key}; falling back to heap",
            ready.repo_subpath, args.repo.repo_bucket
        );
        return Ok((false, "invalid_repo_subpath".to_string(), None));
    }

    let full_repo_path = format!("/{key_prefix}/{repo_subpath}");
    let config = prepare_config_for_repo_path(&args.repo, full_repo_path.clone())?;
    let count = match backup_count(&config) {
        Ok(n) if n > 0 => n,
        Ok(_) => {
            eprintln!(
                "::warning::Cached index snapshot at s3://{}{full_repo_path} has 0 backups; falling back to heap",
                args.repo.repo_bucket
            );
            return Ok((false, "missing_or_corrupt_backup".to_string(), None));
        }
        Err(err) => {
            eprintln!(
                "::warning::Failed to inspect cached backup at s3://{}{full_repo_path}: {err:#}; falling back to heap",
                args.repo.repo_bucket
            );
            return Ok((false, "missing_or_corrupt_backup".to_string(), None));
        }
    };

    println!(
        "Index cache HIT at s3://{}/{ready_key} (builder={}, backups={count}). Restoring...",
        args.repo.repo_bucket,
        ready.builder_commit.as_deref().unwrap_or("unknown")
    );

    if let Err(err) = restore_from_config(&config, args.repo.pgdata.as_deref(), args.delta, None) {
        eprintln!(
            "::warning::Failed to restore cached index snapshot s3://{}/{ready_key}: {err:#}; falling back to heap",
            args.repo.repo_bucket
        );
        return Ok((false, "restore_failed".to_string(), None));
    }

    Ok((true, "cache_hit".to_string(), ready.builder_commit))
}

enum CacheOutcome {
    Disabled {
        reason: String,
    },
    Hit {
        manifest: FingerprintManifest,
        builder_commit: Option<String>,
    },
    Miss {
        manifest: FingerprintManifest,
        reason: String,
    },
}

fn build_cache_state(
    args: &RestoreSnapshotArgs,
    index: &str,
    arch: &str,
    outcome: CacheOutcome,
) -> CacheState {
    let (cache_active, hit, reason, builder_commit, manifest) = match outcome {
        CacheOutcome::Disabled { reason } => (false, false, reason, None, None),
        CacheOutcome::Hit {
            manifest,
            builder_commit,
        } => (
            true,
            true,
            "cache_hit".to_string(),
            builder_commit,
            Some(manifest),
        ),
        CacheOutcome::Miss { manifest, reason } => (true, false, reason, None, Some(manifest)),
    };
    let fingerprint = manifest
        .as_ref()
        .map(|m| m.fingerprint.clone())
        .unwrap_or_default();
    let ready_key = if cache_active {
        format!(
            "{}/ready.json",
            index_cache_s3_prefix(
                &args.cache_prefix,
                &args.cache_version,
                &args.repo.dataset,
                &args.repo.size,
                index,
                &args.repo.pg_major,
                arch,
                &fingerprint,
            )
        )
    } else {
        String::new()
    };
    CacheState {
        cache_active,
        hit,
        reason,
        dataset: args.repo.dataset.clone(),
        size: args.repo.size.clone(),
        index: index.to_string(),
        pg_major: args.repo.pg_major.clone(),
        arch: arch.to_string(),
        cache_version: args.cache_version.clone(),
        cache_prefix: args.cache_prefix.clone(),
        stanza: args.repo.stanza.clone(),
        repo_bucket: args.repo.repo_bucket.clone(),
        repo_region: args.repo.repo_region.clone(),
        repo_endpoint: args.repo.repo_endpoint.clone(),
        repo_s3_key_type: args.repo.repo_s3_key_type.clone(),
        fingerprint,
        ready_key,
        builder_commit,
        manifest,
    }
}

fn persist_cache_state(
    state: &CacheState,
    state_file: Option<&Path>,
    github_output: Option<&Path>,
) -> Result<()> {
    if let Some(path) = state_file {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)
                .with_context(|| format!("Failed to create '{}'", parent.display()))?;
        }
        fs::write(path, serde_json::to_string_pretty(state)?)
            .with_context(|| format!("Failed to write '{}'", path.display()))?;
    }
    if let Some(path) = github_output {
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .with_context(|| format!("Failed to open '{}'", path.display()))?;
        writeln!(file, "cache_active={}", state.cache_active)?;
        writeln!(file, "cache_hit={}", state.hit)?;
        writeln!(file, "needs_snapshot={}", state.needs_snapshot())?;
        writeln!(file, "cache_reason={}", state.reason)?;
        writeln!(file, "fingerprint={}", state.fingerprint)?;
        writeln!(file, "cache_summary={}", state.summary_markdown())?;
    }
    Ok(())
}

fn resolve_heap_id(repo: &BackrestRepoArgs, explicit_backup: Option<&str>) -> Result<String> {
    if let Some(backup) = explicit_backup {
        return Ok(backup.to_string());
    }
    let mut query_repo = repo.clone();
    if query_repo.pgdata.is_none() && query_repo.config.is_none() {
        query_repo.pgdata = Some(env::temp_dir());
    }
    let config = prepare_heap_config(&query_repo)?;
    let info = pgbackrest_info_json(&config)?;
    latest_backup_label_from_info_json(&info).with_context(|| {
        format!(
            "No pgBackRest backup found for '{}' ({})",
            repo.dataset, repo.size
        )
    })
}

fn restore_heap_inner(repo: &BackrestRepoArgs, delta: bool, backup: Option<&str>) -> Result<()> {
    let config = prepare_heap_config(repo)?;
    let count = backup_count(&config)?;
    if count == 0 {
        bail!(
            "No pgBackRest snapshot found for '{}' ({})",
            repo.dataset,
            repo.size
        );
    }
    println!(
        "Found {count} heap snapshot backup(s) for '{}' ({}). Restoring...",
        repo.dataset, repo.size
    );
    restore_from_config(&config, repo.pgdata.as_deref(), delta, backup)
}

fn restore_from_config(
    config: &PreparedConfig,
    pgdata: Option<&Path>,
    delta: bool,
    backup: Option<&str>,
) -> Result<()> {
    let mut args: Vec<String> = Vec::new();
    if delta {
        args.push("--delta".to_string());
    }
    if let Some(label) = backup {
        args.push(format!("--set={label}"));
    }
    args.push("restore".to_string());
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    restore_preserving_auto_conf(pgdata, || run_pgbackrest(config, &arg_refs))
}

fn heap_repo_path(repo: &BackrestRepoArgs) -> Result<String> {
    let default_prefix = format!("/snapshots/pg{}", repo.pg_major);
    let prefix = repo
        .repo_path_prefix
        .as_deref()
        .unwrap_or(&default_prefix)
        .trim_end_matches('/');
    let version = heap_data_version(&repo.dataset)?;
    Ok(format!(
        "{prefix}/{}/{version}/{}/pg_backrest",
        repo.dataset, repo.size
    ))
}

/// A dataset with no config in `datasets/`, such as `hackernews/vector`, has `v1` snapshots only.
const UNCONFIGURED_DATA_VERSION: &str = "v1";

fn heap_data_version(dataset: &str) -> Result<String> {
    if !Path::new("datasets").is_dir() {
        bail!(
            "No `datasets/` in the working directory, so the data version of '{dataset}' is unknown"
        );
    }
    let path = format!("datasets/{dataset}/config.toml");
    if !Path::new(&path).is_file() {
        return Ok(UNCONFIGURED_DATA_VERSION.to_string());
    }
    let (config, _) = load_dataset_config(&path)?;
    Ok(config.data_version()?.to_string())
}

fn prepare_heap_config(repo: &BackrestRepoArgs) -> Result<PreparedConfig> {
    prepare_config_for_repo_path(repo, heap_repo_path(repo)?)
}

fn prepare_config_for_repo_path(
    repo: &BackrestRepoArgs,
    full_repo_path: String,
) -> Result<PreparedConfig> {
    if let Some(config) = &repo.config {
        return Ok(PreparedConfig {
            path: config.clone(),
            stanza: repo.stanza.clone(),
            generated: false,
        });
    }
    let pgdata = repo
        .pgdata
        .as_deref()
        .with_context(|| "Provide --pgdata, set PGDATA, or pass --config")?;
    let temp_dir = env::temp_dir();
    let log_path = temp_dir.join("pgbackrest-log");
    let spool_path = temp_dir.join("pgbackrest-spool");
    fs::create_dir_all(&log_path)
        .with_context(|| format!("Failed to create '{}'", log_path.display()))?;
    fs::create_dir_all(&spool_path)
        .with_context(|| format!("Failed to create '{}'", spool_path.display()))?;

    let unique_suffix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let config_path = temp_dir.join(format!(
        "pgbackrest-{}-{}-{}-{unique_suffix}.conf",
        safe_key_component(&repo.dataset),
        safe_key_component(&repo.size),
        std::process::id()
    ));
    let credentials = match repo.repo_s3_key_type.as_str() {
        "shared" => Some(load_aws_credentials()?),
        "auto" | "web-id" => None,
        _ => unreachable!("clap validates repo_s3_key_type"),
    };
    let process_max = repo.process_max.unwrap_or_else(|| {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
    });

    let mut rendered = format!(
        "[global]\n\
         repo1-type=s3\n\
         repo1-s3-bucket={}\n\
         repo1-s3-region={}\n\
         repo1-s3-endpoint={}\n",
        repo.repo_bucket, repo.repo_region, repo.repo_endpoint
    );
    match &credentials {
        Some(creds) => {
            rendered.push_str(&format!(
                "repo1-s3-key={}\nrepo1-s3-key-secret={}\n",
                creds.access_key_id, creds.secret_access_key
            ));
            if let Some(token) = &creds.session_token {
                rendered.push_str(&format!("repo1-s3-token={token}\n"));
            }
        }
        None => rendered.push_str(&format!("repo1-s3-key-type={}\n", repo.repo_s3_key_type)),
    }
    rendered.push_str(&format!(
        "repo1-path={full_repo_path}\n\
         repo1-cipher-type=none\n\
         repo1-retention-full=1\n\
         repo1-bundle=y\n\
         log-path={}\n\
         spool-path={}\n\
         log-level-console=info\n\
         start-fast=y\n\
         process-max={process_max}\n\
         compress-type=lz4\n\
         \n\
         [{}]\n\
         pg1-path={}\n",
        log_path.display(),
        spool_path.display(),
        repo.stanza,
        pgdata.display(),
    ));

    write_private_config(&config_path, rendered.as_bytes())
        .with_context(|| format!("Failed to write '{}'", config_path.display()))?;
    Ok(PreparedConfig {
        path: config_path,
        stanza: repo.stanza.clone(),
        generated: true,
    })
}

#[allow(clippy::too_many_arguments)]
fn index_cache_s3_prefix(
    cache_prefix: &str,
    cache_version: &str,
    dataset: &str,
    size: &str,
    index: &str,
    pg_major: &str,
    arch: &str,
    fingerprint: &str,
) -> String {
    let prefix = cache_prefix.trim_matches('/');
    let suffix = format!(
        "{}/{}/{}/{}/pg{}-{}/{}",
        safe_key_component(cache_version),
        safe_key_component(dataset),
        safe_key_component(size),
        safe_key_component(index),
        safe_key_component(pg_major),
        safe_key_component(arch),
        safe_key_component(fingerprint),
    );
    if prefix.is_empty() {
        suffix
    } else {
        format!("{prefix}/{suffix}")
    }
}

fn default_upload_id() -> String {
    if let Ok(run_id) = env::var("GITHUB_RUN_ID") {
        let attempt = env::var("GITHUB_RUN_ATTEMPT").unwrap_or_else(|_| "1".to_string());
        return format!("{run_id}-{attempt}-{}", std::process::id());
    }
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    format!("local-{secs}-{}", std::process::id())
}

fn s3_check_exists(bucket: &str, key: &str, region: &str, endpoint: &str) -> Result<Option<bool>> {
    match run_aws_s3api(
        region,
        endpoint,
        &["head-object", "--bucket", bucket, "--key", key],
    ) {
        Ok(()) => Ok(Some(true)),
        Err((AwsErrorKind::NotFound, _)) => Ok(Some(false)),
        Err((AwsErrorKind::AccessDenied, _)) => Ok(None),
        Err((_, details)) => {
            bail!("`aws s3api head-object` failed for s3://{bucket}/{key}: {details}")
        }
    }
}

fn run_aws_s3api(
    region: &str,
    endpoint: &str,
    args: &[&str],
) -> std::result::Result<(), (AwsErrorKind, String)> {
    let mut cmd = Command::new("aws");
    cmd.arg("s3api").arg("--region").arg(region);
    let default_endpoint = format!("s3.{region}.amazonaws.com");
    if !endpoint.is_empty() && endpoint != default_endpoint && endpoint != "s3.amazonaws.com" {
        let url = if endpoint.starts_with("http://") || endpoint.starts_with("https://") {
            endpoint.to_string()
        } else {
            format!("https://{endpoint}")
        };
        cmd.arg("--endpoint-url").arg(url);
    }
    let output = cmd.args(args).output().map_err(|err| {
        (
            AwsErrorKind::Other,
            format!("Failed to run aws s3api: {err}"),
        )
    })?;
    if output.status.success() {
        Ok(())
    } else {
        let details = command_output(&output);
        Err((classify_aws_error(&details), details))
    }
}

fn classify_aws_error(details: &str) -> AwsErrorKind {
    if details.contains("PreconditionFailed") || details.contains("(412)") {
        AwsErrorKind::PreconditionFailed
    } else if details.contains("NoSuchKey")
        || details.contains("(404)")
        || details.contains("Not Found")
    {
        AwsErrorKind::NotFound
    } else if details.contains("AccessDenied")
        || details.contains("(403)")
        || details.contains("Forbidden")
        || details.contains("Unable to locate credentials")
    {
        AwsErrorKind::AccessDenied
    } else {
        AwsErrorKind::Other
    }
}

fn restore_preserving_auto_conf(
    pgdata: Option<&Path>,
    restore: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let auto_conf = match pgdata {
        Some(dir) => {
            let path = dir.join(AUTO_CONF_FILENAME);
            match fs::read(&path) {
                Ok(contents) => Some((path, contents)),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
                Err(err) => {
                    return Err(err)
                        .with_context(|| format!("Failed to read '{}'", path.display()));
                }
            }
        }
        None => None,
    };

    restore()?;

    if let Some((path, contents)) = auto_conf {
        fs::write(&path, contents)
            .with_context(|| format!("Failed to restore '{}'", path.display()))?;
    }
    Ok(())
}

fn write_private_config(path: &Path, contents: &[u8]) -> Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)?.write_all(contents)?;
    Ok(())
}

fn load_aws_credentials() -> Result<AwsCredentials> {
    let access_key_id = env::var("AWS_ACCESS_KEY_ID")
        .with_context(|| "Set AWS_ACCESS_KEY_ID/AWS_SECRET_ACCESS_KEY or pass --config")?;
    let secret_access_key = env::var("AWS_SECRET_ACCESS_KEY")
        .with_context(|| "Set AWS_ACCESS_KEY_ID/AWS_SECRET_ACCESS_KEY or pass --config")?;
    Ok(AwsCredentials {
        access_key_id,
        secret_access_key,
        session_token: env::var("AWS_SESSION_TOKEN").ok(),
    })
}

fn pgbackrest_info_json(config: &PreparedConfig) -> Result<Value> {
    let output = pgbackrest_command(config)
        .args(["--output=json", "info"])
        .output()
        .context("Failed to execute pgbackrest info")?;
    if !output.status.success() {
        bail!(
            "Failed to inspect pgBackRest repository: {}",
            command_output(&output)
        );
    }
    serde_json::from_slice(&output.stdout).context("Failed to parse pgbackrest info JSON")
}

fn latest_backup_label_from_info_json(info: &Value) -> Option<String> {
    info.as_array()?
        .iter()
        .filter_map(|stanza| stanza.get("backup").and_then(Value::as_array))
        .flat_map(|backups| backups.iter())
        .filter_map(|backup| backup.get("label").and_then(Value::as_str))
        .next_back()
        .map(ToOwned::to_owned)
}

fn backup_count(config: &PreparedConfig) -> Result<usize> {
    let info = pgbackrest_info_json(config)?;
    let Some(stanzas) = info.as_array() else {
        return Ok(0);
    };
    Ok(stanzas
        .iter()
        .map(|s| {
            s.get("backup")
                .and_then(Value::as_array)
                .map_or(0, Vec::len)
        })
        .sum())
}

fn run_pgbackrest(config: &PreparedConfig, args: &[&str]) -> Result<()> {
    let status = pgbackrest_command(config)
        .args(args)
        .status()
        .context("Failed to execute pgbackrest")?;
    if !status.success() {
        bail!("pgbackrest {} failed", args.join(" "));
    }
    Ok(())
}

fn pgbackrest_command(config: &PreparedConfig) -> Command {
    let mut cmd = Command::new("pgbackrest");
    cmd.arg(format!("--config={}", config.path.display()))
        .arg(format!("--stanza={}", config.stanza));
    cmd
}

fn command_output(output: &std::process::Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if !stderr.is_empty() {
        stderr
    } else {
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_config_targets_versioned_snapshot_repository() {
        for (dataset, size, version_flag, value, expected) in [
            (
                "stackoverflow",
                "100k",
                "--pg-major",
                "18",
                "/snapshots/pg18/stackoverflow/v2/100k/pg_backrest",
            ),
            (
                "stackoverflow",
                "20m",
                "--repo-path-prefix",
                "/snapshots/",
                "/snapshots/stackoverflow/v2/20m/pg_backrest",
            ),
            (
                "cohere",
                "10m",
                "--pg-major",
                "18",
                "/snapshots/pg18/cohere/v1/10m/pg_backrest",
            ),
            (
                "cohere",
                "10m",
                "--pg-major",
                "19",
                "/snapshots/pg19/cohere/v1/10m/pg_backrest",
            ),
            (
                "hackernews/vector",
                "28m/39152428323-1",
                "--pg-major",
                "18",
                "/snapshots/pg18/hackernews/vector/v1/28m/39152428323-1/pg_backrest",
            ),
        ] {
            let args = RestoreSnapshotArgs::try_parse_from([
                "restore-snapshot",
                "--dataset",
                dataset,
                "--size",
                size,
                "--pgdata",
                "/tmp/benchmark-pgdata",
                version_flag,
                value,
                "--repo-s3-key-type",
                "auto",
            ])
            .unwrap();
            let config = prepare_heap_config(&args.repo).unwrap();
            let contents = fs::read_to_string(&config.path).unwrap();
            assert!(
                contents
                    .lines()
                    .any(|line| line == format!("repo1-path={expected}"))
            );
            assert!(
                contents
                    .lines()
                    .any(|line| line == "repo1-s3-bucket=paradedb-benchmark")
            );
        }
    }

    #[test]
    fn cache_state_prefix_summary_and_aws_error_classification() {
        let state = CacheState {
            cache_active: true,
            hit: true,
            reason: "cache_hit".to_string(),
            dataset: "hackernews/vector".to_string(),
            size: "28m/39152428323-1".to_string(),
            index: "pg_search".to_string(),
            pg_major: "18".to_string(),
            arch: "arm64".to_string(),
            cache_version: "v1".to_string(),
            cache_prefix: "/index-cache/".to_string(),
            stanza: "bench".to_string(),
            repo_bucket: "paradedb-benchmark".to_string(),
            repo_region: "us-east-1".to_string(),
            repo_endpoint: "s3.us-east-1.amazonaws.com".to_string(),
            repo_s3_key_type: "shared".to_string(),
            fingerprint: "0123456789abcdef0123456789abcdef".to_string(),
            ready_key: "ready.json".to_string(),
            builder_commit: Some("abcdef0123456789".to_string()),
            manifest: None,
        };
        assert_eq!(
            state.s3_key_prefix(),
            "index-cache/v1/hackernews-vector/28m-39152428323-1/pg_search/pg18-arm64/0123456789abcdef0123456789abcdef"
        );
        assert!(!state.needs_snapshot());
        assert!(state.summary_markdown().contains("`HIT`"));
        assert!(state.summary_markdown().contains("`abcdef012345`"));

        let info = serde_json::json!([
            { "name": "bench", "backup": [{"label": "20261018-214625F"}, {"label": "20261102-224214F"}] }
        ]);
        assert_eq!(
            latest_backup_label_from_info_json(&info).as_deref(),
            Some("20261102-224214F")
        );
        assert_eq!(
            classify_aws_error("An error occurred (PreconditionFailed) when calling PutObject"),
            AwsErrorKind::PreconditionFailed
        );
        assert_eq!(
            classify_aws_error("An error occurred (404) when calling HeadObject: Not Found"),
            AwsErrorKind::NotFound
        );
        assert_eq!(
            classify_aws_error("An error occurred (AccessDenied) when calling PutObject"),
            AwsErrorKind::AccessDenied
        );
    }

    fn test_path(name: &str) -> PathBuf {
        env::temp_dir().join(format!(
            "paradedb-benchmarks-{name}-{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("unnamed")
        ))
    }

    #[test]
    fn generated_config_permissions_cleanup_and_auto_conf_preservation() {
        let path = test_path("cleanup");
        let _ = fs::remove_file(&path);
        write_private_config(&path, b"secret").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let config = PreparedConfig {
            path: path.clone(),
            stanza: "bench".to_string(),
            generated: true,
        };
        drop(config);
        assert!(!path.exists());

        let dir = test_path("auto-conf");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let auto_conf = dir.join(AUTO_CONF_FILENAME);

        restore_preserving_auto_conf(Some(&dir), || {
            fs::write(&auto_conf, "max_worker_processes = '8'\n")?;
            Ok(())
        })
        .unwrap();
        assert_eq!(
            fs::read_to_string(&auto_conf).unwrap(),
            "max_worker_processes = '8'\n"
        );

        fs::write(&auto_conf, "max_worker_processes = '32'\n").unwrap();
        restore_preserving_auto_conf(Some(&dir), || {
            fs::write(&auto_conf, "max_worker_processes = '8'\n")?;
            Ok(())
        })
        .unwrap();
        assert_eq!(
            fs::read_to_string(&auto_conf).unwrap(),
            "max_worker_processes = '32'\n"
        );
        fs::remove_dir_all(dir).unwrap();
    }
}
