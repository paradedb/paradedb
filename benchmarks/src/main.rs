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

use anyhow::{Context, bail};
use clap::{Parser, Subcommand, ValueEnum};
use regex::Regex;
use serde::Serialize;
use sqlx::{AssertSqlSafe, Connection, PgConnection};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

mod backrest;
mod config;
mod convert;
mod fingerprint;
mod sample;
mod utils;
mod visibility;

use config::{DEFAULT_QUERY_SET, LoadFormat, load_dataset_config};

#[derive(Parser)]
#[command(author, version, about, long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Build, vacuum, and checkpoint an index layout for a benchmarking snapshot.
    BuildIndex(BuildIndexArgs),
    /// Prepare SQL fixtures and write a manifest of queries for k6.
    PrepareQueries(PrepareQueriesArgs),
    /// Convert parquet datasets in S3 to CSV format using DuckDB.
    Convert(convert::ConvertArgs),
    /// Sample a Parquet dataset to a target row count, preserving table relationships.
    Sample(sample::SampleArgs),
    /// Load a dataset's heap without building the index or running queries, so the resulting
    /// cluster can be captured as a snapshot (e.g. by pgBackRest).
    LoadHeap(LoadHeapArgs),
    /// Capture a loaded heap as a pgBackRest snapshot.
    SnapshotHeap(backrest::SnapshotHeapArgs),
    /// Restore a cached indexed snapshot when `--index` is given (falling back to the heap
    /// snapshot on a miss), or restore the heap snapshot directly when `--index` is omitted.
    RestoreSnapshot(Box<backrest::RestoreSnapshotArgs>),
    /// Compute the deterministic index cache fingerprint JSON for local inspection.
    IndexFingerprint(fingerprint::IndexFingerprintArgs),
    /// Capture a stopped indexed cluster as an S3-cached pgBackRest snapshot.
    SnapshotIndex(backrest::SnapshotIndexArgs),
    /// Refresh and verify the `pg_search` extension after restoring a heap or indexed snapshot.
    RefreshExtension(RefreshExtensionArgs),
    /// Inspect actual visibility-map pages (`pg_visibility_map_summary`) and catalog stats for a dataset.
    CheckVisibilityMap(visibility::CheckVisibilityMapArgs),
}

#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
enum RefreshMode {
    Heap,
    Index,
}

#[derive(Parser)]
struct RefreshExtensionArgs {
    /// Postgres URL.
    #[arg(long)]
    url: String,

    /// `heap` recreates `pg_search`; `index` preserves existing indexes and verifies them.
    #[arg(long, value_enum)]
    mode: RefreshMode,
}

#[derive(Parser)]
struct IndexTarget {
    #[arg(long)]
    url: String,
    #[arg(long, default_value = "stackoverflow")]
    dataset: String,
    #[arg(long)]
    index: String,
    #[arg(long)]
    size: Option<String>,
}

#[derive(Parser)]
struct BuildIndexArgs {
    #[command(flatten)]
    target: IndexTarget,
    #[arg(long)]
    metrics_out: PathBuf,
}

#[derive(Parser)]
struct PrepareQueriesArgs {
    #[command(flatten)]
    target: IndexTarget,
    /// Match the benchmark query names, including variant names.
    #[arg(long)]
    query_filter: Option<Regex>,
    /// Dirty the heap and emit only the MVCC-sensitive variants.
    #[arg(long)]
    dirty: bool,
    /// k6 workload manifest path.
    #[arg(long)]
    output: PathBuf,
}

#[derive(Parser)]
struct LoadHeapArgs {
    /// Postgres URL.
    #[arg(long)]
    url: String,

    /// Dataset to load.
    #[arg(long, default_value = "stackoverflow")]
    dataset: String,

    /// Size label for the pre-sampled dataset (e.g. "10k", "100k", "1m").
    #[arg(long)]
    size: String,

    /// Base path to external data (S3 or local). Overrides s3_base_path in config.toml.
    #[arg(long)]
    data_source: Option<String>,

    /// Override the dataset's number of concurrent Parquet shard loaders.
    #[arg(long)]
    parquet_load_workers: Option<NonZeroUsize>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Commands::BuildIndex(args) => run_build_index(&args.target, &args.metrics_out).await,
        Commands::PrepareQueries(args) => run_prepare_queries(&args).await,
        Commands::Convert(args) => convert::run_convert(args),
        Commands::Sample(args) => sample::run_sample(args),
        // Load the heap without building the index or running queries, leaving a heap-only cluster
        // ready to be captured as a snapshot. Benchmark jobs restore a cached index snapshot on a
        // cache hit, or rebuild the index from the heap snapshot on a miss.
        Commands::LoadHeap(args) => {
            load_external_data(
                &args.url,
                &args.dataset,
                &args.size,
                args.data_source.as_deref(),
                args.parquet_load_workers,
            )
            .await
        }
        Commands::SnapshotHeap(args) => backrest::run_snapshot_heap(args),
        Commands::RestoreSnapshot(args) => backrest::run_restore_snapshot(*args),
        Commands::IndexFingerprint(args) => fingerprint::run_index_fingerprint(args),
        Commands::SnapshotIndex(args) => backrest::run_snapshot_index(args),
        Commands::RefreshExtension(args) => run_refresh_extension(&args).await,
        Commands::CheckVisibilityMap(args) => visibility::run_check_visibility_map(&args).await,
    }
}

async fn run_refresh_extension(args: &RefreshExtensionArgs) -> anyhow::Result<()> {
    let mut conn = PgConnection::connect(&args.url)
        .await
        .with_context(|| "Failed to connect to database")?;

    match args.mode {
        RefreshMode::Heap => {
            // A build has the version number of the last release until the next release, so
            // `ALTER EXTENSION pg_search UPDATE` would skip the SQL that the build adds or changes.
            println!("Refreshing pg_search extension in heap mode (DROP + CREATE EXTENSION)...");
            let mut tx = conn
                .begin()
                .await
                .with_context(|| "Failed to begin extension refresh transaction")?;
            sqlx::raw_sql("DROP EXTENSION IF EXISTS pg_search; CREATE EXTENSION pg_search;")
                .execute(&mut *tx)
                .await
                .with_context(|| "Failed to recreate pg_search extension")?;
            tx.commit()
                .await
                .with_context(|| "Failed to commit extension refresh transaction")?;
        }
        RefreshMode::Index => {
            let installed: Option<String> = sqlx::query_scalar(
                "SELECT extversion FROM pg_extension WHERE extname = 'pg_search'",
            )
            .fetch_optional(&mut conn)
            .await
            .with_context(|| "Failed to query installed pg_search version")?;
            let Some(installed) = installed else {
                bail!("pg_search extension is not installed in the restored index snapshot");
            };

            let default_version: Option<String> = sqlx::query_scalar(
                "SELECT default_version FROM pg_available_extensions WHERE name = 'pg_search'",
            )
            .fetch_optional(&mut conn)
            .await
            .with_context(|| "Failed to query available pg_search version")?;
            let Some(default_version) = default_version else {
                bail!("pg_search extension is not available in this PostgreSQL installation");
            };

            println!(
                "Restored pg_search catalog version: {installed}; installed build version: {default_version}"
            );
            if installed != default_version {
                if !default_version
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+' | '_'))
                {
                    bail!("Unexpected pg_search default_version '{default_version}'");
                }
                println!("Running ALTER EXTENSION pg_search UPDATE TO '{default_version}'...");
                sqlx::query(AssertSqlSafe(format!(
                    "ALTER EXTENSION pg_search UPDATE TO '{default_version}'"
                )))
                .execute(&mut conn)
                .await
                .with_context(|| format!("Failed to update pg_search to '{default_version}'"))?;
            }
        }
    }

    let (version, build_mode): (String, String) =
        sqlx::query_as("SELECT version, build_mode FROM pdb.version_info()")
            .fetch_one(&mut conn)
            .await
            .with_context(|| "Failed to verify pdb.version_info()")?;
    println!("Verified pg_search shared library: version={version}, build_mode={build_mode}");

    if args.mode == RefreshMode::Index {
        // TODO(#4391): Remove `'bm25'`, the V1 access method.
        let indexes: Vec<String> = sqlx::query_scalar(
            "SELECT c.oid::regclass::text \
             FROM pg_class c \
             JOIN pg_index i ON i.indexrelid = c.oid \
             JOIN pg_am am ON am.oid = c.relam \
             WHERE am.amname IN ('paradedb', 'bm25') \
               AND i.indisvalid AND i.indisready AND i.indislive \
             ORDER BY 1",
        )
        .fetch_all(&mut conn)
        .await
        .with_context(|| "Failed to list ParadeDB indexes")?;

        if indexes.is_empty() {
            bail!("No valid ParadeDB indexes found in restored index snapshot");
        }
        for idx in &indexes {
            let seg_count: i64 =
                sqlx::query_scalar("SELECT count(*) FROM pdb.index_info($1::regclass)")
                    .bind(idx)
                    .fetch_one(&mut conn)
                    .await
                    .with_context(|| format!("Failed to open ParadeDB index '{idx}'"))?;
            println!("Verified ParadeDB index {idx} ({seg_count} segments).");
        }
    }

    Ok(())
}

async fn run_build_index(args: &IndexTarget, metrics_out: &Path) -> anyhow::Result<()> {
    let build_results = process_index_creation(args).await?;
    process_after_create_index_sql(args).await?;

    let mut conn = PgConnection::connect(&args.url).await?;
    vacuum(&mut conn, "VACUUM (FREEZE, ANALYZE)").await?;
    sqlx::raw_sql("CHECKPOINT;").execute(&mut conn).await?;
    let report = visibility::inspect_visibility_map(
        &mut conn,
        &args.dataset,
        visibility::TableScope::DatasetAndParadeDbIndexed,
        visibility::VmLevel::AllFrozen,
        visibility::NewPagesPolicy::Disallow,
    )
    .await?;
    visibility::enforce_vm_report(
        &report,
        visibility::StaleVmPolicy::Fail,
        "after index build",
    )?;

    let metrics: Vec<_> = build_results
        .iter()
        .flat_map(IndexMetric::from_index_creation)
        .collect();
    write_json(metrics_out, &metrics)
}

fn write_json(path: &Path, value: &impl Serialize) -> anyhow::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, serde_json::to_vec_pretty(value)?)
        .with_context(|| format!("Failed to write '{}'", path.display()))
}

const DIRTY_FRACTION: f64 = 0.005;

#[derive(Serialize)]
struct K6Query {
    name: String,
    sql: String,
    reached: bool,
    statement_timeout_ms: Option<u64>,
}

async fn run_prepare_queries(args: &PrepareQueriesArgs) -> anyhow::Result<()> {
    let target = &args.target;
    let (config, _) = load_dataset_config(&format!("datasets/{}/config.toml", target.dataset))?;
    let index = config.index(&target.index);
    let mut queries = select_queries(target, &index.query_sets, args.query_filter.as_ref())?;
    if args.dirty {
        queries.retain(|query| query.is_mvcc_sensitive);
    }
    if queries.is_empty() {
        return write_json(&args.output, &Vec::<K6Query>::new());
    }

    let mut conn = PgConnection::connect(&target.url).await?;
    let visible = format_percent((1.0 - DIRTY_FRACTION) * 100.0);
    if args.dirty {
        process_dirty_sql(&mut conn, target, &visible).await?;
    } else {
        process_query_fixtures(&mut conn, target, &index.query_sets).await?;
    }

    let statements: Vec<_> = queries.iter().map(|query| query.query.clone()).collect();
    let params = resolve_template_params(
        &mut conn,
        &target.dataset,
        target.size.as_deref(),
        &statements,
    )
    .await?;
    let workloads = queries
        .into_iter()
        .map(|query| {
            let name = if args.dirty {
                format!("{} ({}% visible)", query.query_type, visible)
            } else {
                query.query_type
            };
            Ok(K6Query {
                name,
                sql: substitute_vars(&query.query, &params)?,
                reached: true,
                statement_timeout_ms: index.statement_timeout_ms,
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    write_json(&args.output, &workloads)
}

enum IndexCreationResult {
    Bm25 {
        duration_minutes: f64,
        index_name: String,
        index_size: i64,
        segment_count: i64,
    },
    /// Non-bm25 access methods have no segments.
    Other {
        duration_minutes: f64,
        index_name: String,
        index_size: i64,
    },
}

impl IndexCreationResult {
    fn index_name(&self) -> &str {
        match self {
            Self::Bm25 { index_name, .. } | Self::Other { index_name, .. } => index_name,
        }
    }

    fn duration_minutes(&self) -> f64 {
        match self {
            Self::Bm25 {
                duration_minutes, ..
            }
            | Self::Other {
                duration_minutes, ..
            } => *duration_minutes,
        }
    }

    fn index_size(&self) -> i64 {
        match self {
            Self::Bm25 { index_size, .. } | Self::Other { index_size, .. } => *index_size,
        }
    }

    /// Segment count, or `None` for access methods without segments (non-bm25).
    fn segment_count(&self) -> Option<i64> {
        match self {
            Self::Bm25 { segment_count, .. } => Some(*segment_count),
            Self::Other { .. } => None,
        }
    }
}

struct BenchmarkQuery {
    query_type: String,
    query: String,
    is_mvcc_sensitive: bool,
    query_set: String,
}

#[derive(Serialize)]
struct IndexMetric {
    name: String,
    unit: Cow<'static, str>,
    value: f64,
    range: String,
    extra: String,
}

impl IndexMetric {
    fn from_index_creation(result: &IndexCreationResult) -> [Self; 2] {
        let extra = result
            .segment_count()
            .map_or_else(String::new, |count| format!("segments={count}"));

        [
            Self {
                name: format!("{} build time", result.index_name()),
                unit: Cow::Borrowed("min"),
                value: result.duration_minutes(),
                range: String::new(),
                extra: extra.clone(),
            },
            Self {
                name: format!("{} index size", result.index_name()),
                unit: Cow::Borrowed("MB"),
                value: result.index_size() as f64,
                range: String::new(),
                extra,
            },
        ]
    }
}

/// Nominal row count for a size label like `100k`, `1m`, `20m`.
fn dataset_rows(size: &str) -> anyhow::Result<i64> {
    let s = size.trim().to_lowercase();
    let (digits, mult) = if let Some(d) = s.strip_suffix('k') {
        (d, 1_000)
    } else if let Some(d) = s.strip_suffix('m') {
        (d, 1_000_000)
    } else {
        (s.as_str(), 1)
    };
    let n: i64 = digits
        .parse()
        .with_context(|| format!("Invalid --size label `{size}`"))?;
    Ok(n * mult)
}

/// The `{{ name }}` references in a template string.
fn template_names(s: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut rest = s;
    while let Some(open) = rest.find("{{") {
        let after = &rest[open + 2..];
        let Some(close) = after.find("}}") else { break };
        names.push(after[..close].trim().to_owned());
        rest = &after[close + 2..];
    }
    names
}

/// Replace every `{{ name }}` in `s` with `vars[name]`, erroring on an unknown name.
fn substitute_vars(s: &str, vars: &HashMap<String, String>) -> anyhow::Result<String> {
    let mut out = String::new();
    let mut rest = s;
    while let Some(open) = rest.find("{{") {
        out.push_str(&rest[..open]);
        let after = &rest[open + 2..];
        let close = after
            .find("}}")
            .with_context(|| format!("Unterminated '{{{{' in `{s}`"))?;
        let name = after[..close].trim();
        let value = vars
            .get(name)
            .with_context(|| format!("Unknown template variable `{name}` in `{s}`"))?;
        out.push_str(value);
        rest = &after[close + 2..];
    }
    out.push_str(rest);
    Ok(out)
}

/// Resolve the dataset's `[params]` referenced by SQL (index DDL or query files) into concrete
/// values. Each param is an expression over recognized variables (currently `dataset_size`, from
/// `--size`) and is evaluated as a SQL scalar — so the SQL stays plain (e.g. per-query probes).
async fn resolve_template_params(
    conn: &mut PgConnection,
    dataset: &str,
    size: Option<&str>,
    statements: &[String],
) -> anyhow::Result<HashMap<String, String>> {
    resolve_template_params_except(conn, dataset, size, statements, &HashSet::new()).await
}

/// As [`resolve_template_params`], but skips names supplied by the caller.
async fn resolve_template_params_except(
    conn: &mut PgConnection,
    dataset: &str,
    size: Option<&str>,
    statements: &[String],
    skip: &HashSet<String>,
) -> anyhow::Result<HashMap<String, String>> {
    let referenced: HashSet<String> = statements
        .iter()
        .flat_map(|s| template_names(s))
        .filter(|name| !skip.contains(name))
        .collect();
    if referenced.is_empty() {
        return Ok(HashMap::new());
    }

    let (config, _) = load_dataset_config(&format!("datasets/{dataset}/config.toml"))?;

    let mut vars = HashMap::new();
    if let Some(size) = size {
        vars.insert("dataset_size".to_owned(), dataset_rows(size)?.to_string());
    }

    let mut params = HashMap::new();
    for name in referenced {
        let expr = config.params.get(&name).with_context(|| {
            format!("SQL references `{{{{ {name} }}}}` but the dataset's [params] has no `{name}`")
        })?;
        let value = eval_param(conn, &name, expr, &vars).await?;
        params.insert(name, value);
    }
    Ok(params)
}

/// Substitute `vars` into a `[params]` expression and evaluate it server-side.
///
/// Evaluated through `numeric` (not `bigint`) so fractional params keep their decimals; integer
/// values still render without a trailing `.0`.
async fn eval_param(
    conn: &mut PgConnection,
    name: &str,
    expr: &str,
    vars: &HashMap<String, String>,
) -> anyhow::Result<String> {
    let expr = substitute_vars(expr, vars).with_context(|| format!("In [params] `{name}`"))?;
    sqlx::query_scalar(AssertSqlSafe(format!("SELECT ({expr})::numeric::text")))
        .fetch_one(&mut *conn)
        .await
        .with_context(|| format!("Failed to evaluate [params] `{name}` = `{expr}`"))
}

/// Sets `settings` on the index build session.
async fn apply_build_settings(
    conn: &mut PgConnection,
    settings: &BTreeMap<String, String>,
) -> anyhow::Result<()> {
    for (name, value) in settings {
        sqlx::query("SELECT set_config($1, $2, false)")
            .bind(name)
            .bind(value)
            .execute(&mut *conn)
            .await
            .with_context(|| format!("Failed to set `{name}`"))?;
    }
    Ok(())
}

async fn process_index_creation(args: &IndexTarget) -> anyhow::Result<Vec<IndexCreationResult>> {
    let mut conn = PgConnection::connect(&args.url)
        .await
        .with_context(|| "Failed to connect to database")?;
    // Newly generated heap snapshots are already compacted (`VACUUM FULL`), frozen, and analyzed
    // by `load-heap`. Check the actual `_vm` fork and `reltuples` (used by `pg_search` to size
    // segments).
    // TODO: After regenerating the `stackoverflow` heap snapshots via
    // `.github/workflows/generate-benchmark-snapshots.yml`, replace this warn-and-repair fallback
    // with `StaleVmPolicy::Fail` (remove the `if !report.is_clean()` repair branch below).
    {
        let report = visibility::inspect_visibility_map(
            &mut conn,
            &args.dataset,
            visibility::TableScope::DatasetOnly,
            visibility::VmLevel::AllFrozen,
            visibility::NewPagesPolicy::Disallow,
        )
        .await?;
        visibility::enforce_vm_report(&report, visibility::StaleVmPolicy::Warn, "pre-index heap")?;
        if !report.is_clean() {
            println!(
                "Restored heap has stale visibility map, PageIsNew holes, or missing stats; running VACUUM FULL + VACUUM (FREEZE, ANALYZE) before index creation..."
            );
            // `VACUUM FULL` eliminates bulk-extended all-zero (`PageIsNew`) pages that regular
            // `VACUUM` intentionally never enters into `_vm`.
            vacuum(&mut conn, "VACUUM FULL").await?;
            vacuum(&mut conn, "VACUUM (FREEZE, ANALYZE)").await?;
            let post_report = visibility::inspect_visibility_map(
                &mut conn,
                &args.dataset,
                visibility::TableScope::DatasetOnly,
                visibility::VmLevel::AllFrozen,
                visibility::NewPagesPolicy::Disallow,
            )
            .await?;
            visibility::enforce_vm_report(
                &post_report,
                visibility::StaleVmPolicy::Fail,
                "pre-index heap after vacuum",
            )?;
        }
    }

    let (config, _) = load_dataset_config(&format!("datasets/{}/config.toml", args.dataset))?;
    apply_build_settings(&mut conn, &config.index(&args.index).build_settings).await?;

    let index_sql = format!("datasets/{}/indexes/{}.sql", args.dataset, args.index);
    let statements = queries(Path::new(&index_sql));
    let params =
        resolve_template_params(&mut conn, &args.dataset, args.size.as_deref(), &statements)
            .await?;
    let mut results = Vec::new();

    for statement in statements {
        let statement = substitute_vars(&statement, &params)?;
        println!("{statement}");

        let start = Instant::now();
        sqlx::query(AssertSqlSafe(statement.as_str()))
            .execute(&mut conn)
            .await
            .with_context(|| "Failed to execute index creation SQL")?;
        let duration_minutes = start.elapsed().as_secs_f64() / 60.0;

        let index_name = extract_index_name(&statement).to_owned();
        let (index_size, amname) = sqlx::query_as::<_, (i64, String)>(
            "SELECT pg_relation_size(c.oid) / (1024 * 1024), am.amname \
             FROM pg_class c JOIN pg_am am ON am.oid = c.relam WHERE c.relname = $1",
        )
        .bind(&index_name)
        .fetch_one(&mut conn)
        .await
        .with_context(|| "Failed to get index metadata")?;

        let result = match segment_count(&mut conn, &index_name, &amname).await? {
            Some(segment_count) => IndexCreationResult::Bm25 {
                duration_minutes,
                index_name,
                index_size,
                segment_count,
            },
            None => IndexCreationResult::Other {
                duration_minutes,
                index_name,
                index_size,
            },
        };
        results.push(result);
    }

    Ok(results)
}

async fn process_after_create_index_sql(args: &IndexTarget) -> anyhow::Result<()> {
    let after_create_index_sql = format!("datasets/{}/after_create_index.sql", args.dataset);
    if !Path::new(&after_create_index_sql).exists() {
        return Ok(());
    }

    let mut conn = PgConnection::connect(&args.url)
        .await
        .with_context(|| "Failed to connect to database")?;
    run_sql_file(&mut conn, args, Path::new(&after_create_index_sql)).await
}

async fn run_sql_file(
    conn: &mut PgConnection,
    args: &IndexTarget,
    file: &Path,
) -> anyhow::Result<()> {
    let statements = queries(file);
    let params =
        resolve_template_params(conn, &args.dataset, args.size.as_deref(), &statements).await?;
    for statement in statements {
        let statement = substitute_vars(&statement, &params)?;
        sqlx::query(AssertSqlSafe(statement.as_str()))
            .execute(&mut *conn)
            .await
            .with_context(|| {
                let preview: String = statement.chars().take(60).collect();
                format!("Failed to run `{}` statement: {preview}", file.display())
            })?;
    }
    Ok(())
}

/// `query_fixtures/{query_set}.sql` holds what the queries of a set read, such as query vectors.
/// It is not an input of the index cache key, so a new query vector needs no index rebuild.
async fn process_query_fixtures(
    conn: &mut PgConnection,
    args: &IndexTarget,
    query_sets: &[String],
) -> anyhow::Result<()> {
    for query_set in query_sets {
        let fixture = format!("datasets/{}/query_fixtures/{query_set}.sql", args.dataset);
        if Path::new(&fixture).exists() {
            run_sql_file(conn, args, Path::new(&fixture)).await?;
        }
    }
    Ok(())
}

fn format_percent(pct: f64) -> String {
    if (pct.round() - pct).abs() < 1e-6 {
        format!("{pct:.0}")
    } else {
        format!("{pct:.1}")
    }
}

async fn process_dirty_sql(
    conn: &mut PgConnection,
    args: &IndexTarget,
    visible_label: &str,
) -> anyhow::Result<()> {
    let dirty_sql = format!("datasets/{}/dirty.sql", args.dataset);
    if !Path::new(&dirty_sql).exists() {
        bail!(
            "Dataset '{}' has queries marked with -- @mvcc_sensitive, but no dirtying script found at '{}'",
            args.dataset,
            dirty_sql
        );
    }

    let dirty_pct = DIRTY_FRACTION * 100.0;
    let dirty_pct_str = format_percent(dirty_pct);
    let modulus = (1.0 / DIRTY_FRACTION).round().max(1.0) as u64;

    println!(
        "Dirtying tables ({dirty_pct_str}% dirty / {visible_label}% visible, 1 tuple per {modulus} blocks)..."
    );
    let statements = queries(Path::new(&dirty_sql));

    let mut vars = HashMap::new();
    vars.insert("dirty_pct".to_string(), dirty_pct_str);
    vars.insert("dirty_fraction".to_string(), DIRTY_FRACTION.to_string());
    vars.insert("dirty_modulus".to_string(), modulus.to_string());
    vars.insert("visible_pct".to_string(), visible_label.to_string());
    if let Some(size) = args.size.as_deref() {
        vars.insert("dataset_size".to_string(), dataset_rows(size)?.to_string());
    }

    let skip: HashSet<String> = vars.keys().cloned().collect();
    let dataset_params = resolve_template_params_except(
        conn,
        &args.dataset,
        args.size.as_deref(),
        &statements,
        &skip,
    )
    .await?;
    vars.extend(dataset_params);

    for statement in statements {
        let statement = substitute_vars(&statement, &vars)?;
        let start = Instant::now();
        let rows_affected = sqlx::query(AssertSqlSafe(statement.as_str()))
            .execute(&mut *conn)
            .await
            .with_context(|| {
                let preview: String = statement.chars().take(60).collect();
                format!("Failed to run dirty statement: {preview}")
            })?
            .rows_affected();
        let preview: String = statement
            .lines()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("")
            .chars()
            .take(50)
            .collect();
        println!(
            "  Executed '{preview}' in {:.2?} ({rows_affected} rows modified)",
            start.elapsed()
        );
    }

    sqlx::raw_sql("CHECKPOINT;")
        .execute(conn)
        .await
        .with_context(|| "Failed to execute checkpoint after dirtying tables.")?;

    Ok(())
}

async fn vacuum(conn: &mut PgConnection, statement: &'static str) -> anyhow::Result<()> {
    println!("{statement}");
    let start = Instant::now();
    sqlx::query(statement)
        .execute(&mut *conn)
        .await
        .with_context(|| "Failed to vacuum")?;
    println!("{statement} took {:.2?}", start.elapsed());
    Ok(())
}

/// `pdb.index_info()` only applies to `pg_search` indexes, under either name of the access
/// method. Other access methods (e.g. pgvector's hnsw/ivfflat) have no segments.
async fn segment_count(
    conn: &mut PgConnection,
    index_name: &str,
    amname: &str,
) -> anyhow::Result<Option<i64>> {
    if amname != "bm25" && amname != "paradedb" {
        return Ok(None);
    }
    let count = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT count(*) FROM pdb.index_info('{index_name}')"
    )))
    .fetch_one(conn)
    .await
    .with_context(|| format!("Failed to get segment count for '{index_name}'"))?;
    Ok(Some(count))
}

async fn load_external_data(
    url: &str,
    dataset: &str,
    size_label: &str,
    data_source: Option<&str>,
    parquet_load_workers: Option<NonZeroUsize>,
) -> anyhow::Result<()> {
    // Read dataset config for table names and S3 path.
    let config_path = format!("datasets/{dataset}/config.toml");
    let (mut config, _) = config::load_dataset_config(&config_path)
        .with_context(|| format!("Failed to load config '{config_path}'"))?;
    if let Some(workers) = parquet_load_workers {
        if config.load_format != LoadFormat::Parquet {
            bail!("--parquet-load-workers requires a Parquet dataset");
        }
        config.parquet_load_workers = Some(workers);
    }

    // Determine data source path.
    let base_path = match data_source {
        Some(path) => path,
        None => config.s3_base_path.as_deref().with_context(|| {
            format!(
                "Dataset '{dataset}' has no S3 base path. Provide --data-source or set \
                 s3_base_path in datasets/{dataset}/config.toml"
            )
        })?,
    };
    let source_path = format!(
        "{}/sampled/{}/{}",
        base_path.trim_end_matches('/'),
        size_label,
        config.load_format.as_str(),
    );
    println!("Data source: {source_path}");

    // Create tables via DDL.
    let create_tables_sql = format!("datasets/{dataset}/create_tables.sql");
    if !Path::new(&create_tables_sql).exists() {
        bail!(
            "Dataset '{dataset}' requires create_tables.sql but none found at {create_tables_sql}"
        );
    }
    let status = Command::new("psql")
        .arg(url)
        .arg("-f")
        .arg(&create_tables_sql)
        .status()
        .with_context(|| "Failed to execute create_tables.sql")?;
    if !status.success() {
        bail!("Failed to create tables from {create_tables_sql}");
    }

    match config.load_format {
        LoadFormat::Csv => load_tables_csv(url, dataset, &config, &source_path)?,
        LoadFormat::Parquet => load_tables_parquet(url, &config, &source_path)?,
    }

    // Compact with `VACUUM FULL` first to eliminate bulk-extended all-zero (`PageIsNew`) pages
    // that regular `VACUUM` intentionally never enters into `_vm` (including interior holes from
    // parallel Parquet loaders), then freeze tuples, populate `_vm`, and collect planner stats
    // before snapshotting.
    let mut conn = PgConnection::connect(url)
        .await
        .with_context(|| "Failed to connect to database after loading heap")?;
    vacuum(&mut conn, "VACUUM FULL").await?;
    vacuum(&mut conn, "VACUUM (FREEZE, ANALYZE)").await?;
    sqlx::raw_sql("CHECKPOINT;")
        .execute(&mut conn)
        .await
        .with_context(|| "Failed to execute checkpoint after loading heap")?;
    let report = visibility::inspect_visibility_map(
        &mut conn,
        dataset,
        visibility::TableScope::DatasetOnly,
        visibility::VmLevel::AllFrozen,
        visibility::NewPagesPolicy::Disallow,
    )
    .await?;
    visibility::enforce_vm_report(&report, visibility::StaleVmPolicy::Fail, "load-heap")?;

    println!("External data loaded successfully.");
    Ok(())
}

/// Download each table's CSV files locally via DuckDB, then `psql \copy` them into Postgres.
fn load_tables_csv(
    url: &str,
    dataset: &str,
    config: &config::DatasetConfig,
    source_path: &str,
) -> anyhow::Result<()> {
    let temp_dir = format!("/tmp/benchmark_data/{dataset}");
    if Path::new(&temp_dir).exists() {
        std::fs::remove_dir_all(&temp_dir)
            .with_context(|| format!("Failed to clean temp directory '{temp_dir}'"))?;
    }
    std::fs::create_dir_all(&temp_dir)
        .with_context(|| format!("Failed to create temp directory '{temp_dir}'"))?;

    let duckdb_conn =
        utils::open_duckdb_conn().with_context(|| "Failed to open DuckDB connection")?;

    for table_name in config.all_table_names() {
        let csv_source = format!("{source_path}/{table_name}");
        let table_temp_dir = format!("{temp_dir}/{table_name}");
        std::fs::create_dir_all(&table_temp_dir)
            .with_context(|| format!("Failed to create temp directory '{table_temp_dir}'"))?;

        // Download CSV files from source to local temp dir.
        // We must use parallel=false because some datasets (stackoverflow for instance) contain a
        // bunch of code or json that duckdbs parallel parser can't handle if one of its chunk
        // boundaries ends up in one of the complicated-quote/line-break blocks common to those
        // datasets
        println!("Downloading CSVs for '{table_name}' from {csv_source}...");
        let download_sql = format!(
            "COPY (SELECT * FROM read_csv('{csv_source}/*.csv', header=true, parallel=false)) \
             TO '{table_temp_dir}' (FORMAT CSV, HEADER true, PER_THREAD_OUTPUT true)"
        );
        duckdb_conn
            .execute_batch(&download_sql)
            .with_context(|| format!("Failed to download CSV for table '{table_name}'"))?;

        // Load each local CSV file into PostgreSQL.
        println!("Loading '{table_name}' into PostgreSQL...");
        let local_csvs: Vec<_> = std::fs::read_dir(&table_temp_dir)
            .with_context(|| format!("Failed to read temp directory '{table_temp_dir}'"))?
            .filter_map(|entry| {
                let path = entry.ok()?.path();
                if path.extension().and_then(|s| s.to_str()) == Some("csv") {
                    Some(path)
                } else {
                    None
                }
            })
            .collect();

        for csv_path in &local_csvs {
            let csv_str = csv_path.to_string_lossy();
            let copy_cmd = format!("\\copy \"{table_name}\" FROM '{csv_str}' CSV HEADER");
            let status = Command::new("psql")
                .arg(url)
                .arg("-c")
                .arg(&copy_cmd)
                .status()
                .with_context(|| "Failed to execute psql copy")?;
            if !status.success() {
                bail!("Failed to load '{csv_str}' into table '{table_name}'");
            }
        }
        println!("  Loaded {} file(s) into '{table_name}'.", local_csvs.len());
    }

    // Cleanup temp files.
    println!("Cleaning up temp files...");
    if let Err(e) = std::fs::remove_dir_all(&temp_dir) {
        eprintln!("Warning: Failed to clean up temp directory '{temp_dir}': {e}");
    }

    Ok(())
}

/// Load each table's parquet files directly into Postgres via DuckDB's postgres extension,
/// preserving native column types (e.g. embedding vectors) and float precision.
fn load_tables_parquet(
    url: &str,
    config: &config::DatasetConfig,
    source_path: &str,
) -> anyhow::Result<()> {
    let conn = open_parquet_load_conn(url, config)?;
    for table_name in config.all_table_names() {
        let glob = format!("{source_path}/{table_name}/*.parquet");
        println!("Loading '{table_name}' from {glob} into PostgreSQL...");
        let insert_sql = parquet_insert_sql(&conn, table_name)?;
        if let Some(workers) = config.parquet_load_workers {
            println!("  Reading shard metadata...");
            let mut statement = conn.prepare(
                "SELECT file_name, num_rows FROM parquet_file_metadata(?) ORDER BY file_name",
            )?;
            let files = statement
                .query_map([&glob], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, usize>(1)?))
                })?
                .collect::<Result<Vec<_>, _>>()
                .with_context(|| format!("Failed to read parquet metadata at '{glob}'"))?;
            if files.is_empty() {
                bail!("No parquet files found at '{glob}'");
            }
            load_parquet_shards(url, config, table_name, &insert_sql, &files, workers.get())?;
        } else {
            conn.execute(&insert_sql, [&glob])
                .with_context(|| format!("Failed to load parquet into table '{table_name}'"))?;
        }
        println!("  Loaded '{table_name}'.");
    }
    Ok(())
}

/// The `INSERT` lists the columns, because Postgres rejects a value for a `GENERATED` column. A
/// Parquet file must have every other column of its table.
fn parquet_insert_sql(conn: &duckdb::Connection, table_name: &str) -> anyhow::Result<String> {
    let table = format!("\"{}\"", table_name.replace('"', "\"\""));
    let catalog_sql = format!(
        "SELECT attname FROM pg_attribute \
         WHERE attrelid = 'public.{}'::regclass AND attnum > 0 AND NOT attisdropped \
         AND attgenerated = '' ORDER BY attnum",
        table.replace('\'', "''")
    );
    let columns = conn
        .prepare(&format!(
            "SELECT attname FROM postgres_query('pg', '{}')",
            catalog_sql.replace('\'', "''")
        ))?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()
        .with_context(|| format!("Failed to read the columns of table '{table_name}'"))?;
    Ok(parquet_insert_statement(&table, &columns))
}

fn parquet_insert_statement(quoted_table: &str, columns: &[String]) -> String {
    let columns = columns
        .iter()
        .map(|column| format!("\"{}\"", column.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "INSERT INTO pg.public.{quoted_table} ({columns}) SELECT {columns} FROM read_parquet(?)"
    )
}

fn open_parquet_load_conn(
    url: &str,
    config: &config::DatasetConfig,
) -> anyhow::Result<duckdb::Connection> {
    let conn = utils::open_duckdb_conn().with_context(|| "Failed to open DuckDB connection")?;
    if config.parquet_load_workers.is_some() {
        conn.execute_batch("SET threads = 2; SET memory_limit = '2GB';")?;
    }
    conn.execute_batch("INSTALL postgres; LOAD postgres;")
        .with_context(|| "Failed to load DuckDB postgres extension")?;
    if let Some(replacement) = &config.pg_null_byte_replacement {
        conn.execute("SET pg_null_byte_replacement = ?", [replacement])
            .with_context(|| "Failed to configure Postgres NUL-byte replacement")?;
    }
    conn.execute_batch(&format!(
        "ATTACH '{}' AS pg (TYPE postgres);",
        url.replace('\'', "''")
    ))
    .with_context(|| "Failed to ATTACH target Postgres from DuckDB")?;
    Ok(conn)
}

fn load_parquet_shards(
    url: &str,
    config: &config::DatasetConfig,
    table_name: &str,
    sql: &str,
    files: &[(String, usize)],
    workers: usize,
) -> anyhow::Result<()> {
    let workers = workers.min(files.len());
    let next = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    let total_rows = files.iter().map(|(_, rows)| rows).sum();
    let started = Instant::now();
    println!(
        "  Loading {} shards ({total_rows} rows) with {workers} workers.",
        files.len()
    );

    std::thread::scope(|scope| {
        let (sender, receiver) = mpsc::channel();
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                let sender = sender.clone();
                let next = &next;
                let failed = &failed;
                scope.spawn(move || {
                    let result = (|| -> anyhow::Result<()> {
                        let conn = open_parquet_load_conn(url, config)?;
                        while !failed.load(Ordering::Relaxed) {
                            let index = next.fetch_add(1, Ordering::Relaxed);
                            let Some((file, expected_rows)) = files.get(index) else {
                                break;
                            };
                            let rows = conn.execute(sql, [file]).with_context(|| {
                                format!("Failed to load shard '{file}' into '{table_name}'")
                            })?;
                            if rows != *expected_rows {
                                bail!(
                                    "Shard '{file}' loaded {rows} rows; expected {expected_rows}"
                                );
                            }
                            sender.send(rows)?;
                        }
                        Ok(())
                    })();
                    if result.is_err() {
                        failed.store(true, Ordering::Relaxed);
                    }
                    result
                })
            })
            .collect();
        drop(sender);
        let mut shards = 0;
        let mut rows = 0;
        let mut last_rows = 0;
        let mut last_report = Instant::now();
        println!(
            "{}",
            parquet_load_progress(
                (shards, files.len()),
                (rows, total_rows),
                started.elapsed(),
                0.0
            )
        );
        loop {
            let wait = Duration::from_secs(60).saturating_sub(last_report.elapsed());
            match receiver.recv_timeout(wait) {
                Ok(loaded) => {
                    shards += 1;
                    rows += loaded;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
            if last_report.elapsed() >= Duration::from_secs(60) {
                let rate = (rows - last_rows) as f64 / last_report.elapsed().as_secs_f64();
                println!(
                    "{}",
                    parquet_load_progress(
                        (shards, files.len()),
                        (rows, total_rows),
                        started.elapsed(),
                        rate
                    )
                );
                last_rows = rows;
                last_report = Instant::now();
            }
        }
        let mut error = None;
        for handle in handles {
            let result = handle
                .join()
                .unwrap_or_else(|_| Err(anyhow::anyhow!("Parquet load worker panicked")));
            if let Err(err) = result {
                failed.store(true, Ordering::Relaxed);
                error.get_or_insert(err);
            }
        }
        let rate = (rows - last_rows) as f64 / last_report.elapsed().as_secs_f64().max(0.001);
        println!(
            "{}",
            parquet_load_progress(
                (shards, files.len()),
                (rows, total_rows),
                started.elapsed(),
                rate
            )
        );
        error.map_or(Ok(()), Err)
    })
}

fn parquet_load_progress(
    (shards, total_shards): (usize, usize),
    (rows, total_rows): (usize, usize),
    elapsed: Duration,
    recent_rate: f64,
) -> String {
    let fraction = if total_rows == 0 {
        shards as f64 / total_shards.max(1) as f64
    } else {
        rows as f64 / total_rows as f64
    };
    let filled = ((fraction * 30.0) as usize).min(30);
    let bar = format!("{}{}", "#".repeat(filled), "-".repeat(30 - filled));
    let average = rows as f64 / elapsed.as_secs_f64().max(0.001);
    let eta = if shards == total_shards {
        "0m 00s".to_string()
    } else if rows == 0 {
        "pending first committed shard".to_string()
    } else {
        let seconds = (total_rows.saturating_sub(rows) as f64 / average).ceil() as u64;
        format!("{}m {:02}s", seconds / 60, seconds % 60)
    };
    format!(
        "[{bar}] {:5.1}% | {shards}/{total_shards} shards | {rows}/{total_rows} rows committed | {recent_rate:.0} rows/s recent, {average:.0} avg | elapsed {}m {:02}s | ETA {eta}",
        fraction * 100.0,
        elapsed.as_secs() / 60,
        elapsed.as_secs() % 60,
    )
}

/// Strip line comments and flatten a SQL statement onto one line, but keep the interior of
/// dollar-quoted ($$...$$) blocks verbatim (e.g. a TOML index `options` that needs its newlines).
/// Splitting on `$$` alternates outside/inside (even = outside, odd = inside); flatten only the outside.
fn parse_sql_statement(statement: &str) -> String {
    statement
        .split("$$")
        .enumerate()
        .map(|(i, seg)| {
            if i % 2 == 1 {
                seg.to_owned()
            } else {
                seg.split('\n')
                    .map(|line| line.split("--").next().unwrap().trim())
                    .collect::<Vec<_>>()
                    .join(" ")
            }
        })
        .collect::<Vec<_>>()
        .join("$$")
        .trim()
        .to_owned()
}

/// Strips comments and flattens each query onto a single line.
///
/// Will only split on semicolons with trailing newlines, which allows for applying GUCs to queries.
fn queries(file: &Path) -> Vec<String> {
    let content = std::fs::read_to_string(file)
        .unwrap_or_else(|e| panic!("Failed to read file `{file:?}`: {e}"));

    content
        .split(";\n")
        .filter_map(|query| {
            let query = parse_sql_statement(query);
            if query.is_empty() { None } else { Some(query) }
        })
        .collect()
}

fn extract_index_name(statement: &str) -> &str {
    statement
        .split_whitespace()
        .nth(2)
        .expect("Failed to parse index name")
}

/// Whether a query file has a `-- @{annotation}` line, such as `-- @mvcc_sensitive`.
fn has_annotation(content: &str, annotation: &str) -> bool {
    content
        .lines()
        .filter_map(|line| line.trim().strip_prefix("-- @"))
        .any(|marker| marker.starts_with(annotation))
}

/// The query set that a query file joins with a `-- @query_set <name>` line.
fn file_query_set(content: &str) -> String {
    content
        .lines()
        .find_map(|line| line.trim().strip_prefix("-- @query_set "))
        .map_or(DEFAULT_QUERY_SET, str::trim)
        .to_owned()
}

fn load_benchmark_query(sql_path: &Path, query_type: String) -> anyhow::Result<BenchmarkQuery> {
    let content = std::fs::read_to_string(sql_path)
        .unwrap_or_else(|e| panic!("Failed to read file `{sql_path:?}`: {e}"));
    let query = parse_sql_statement(&content)
        .trim()
        .trim_end_matches(';')
        .trim()
        .to_owned();
    if query.is_empty() {
        bail!("Query file `{}` is empty", sql_path.display());
    }
    Ok(BenchmarkQuery {
        query_type,
        query,
        is_mvcc_sensitive: has_annotation(&content, "mvcc_sensitive"),
        query_set: file_query_set(&content),
    })
}

/// A filter that matches no query of the dataset is an error. A filter that matches only the
/// queries of other indexes selects nothing.
fn select_queries(
    args: &IndexTarget,
    query_sets: &[String],
    filter: Option<&Regex>,
) -> anyhow::Result<Vec<BenchmarkQuery>> {
    // An index may have its own queries under `queries/{index}/`.
    let queries_dir = {
        let index_specific = format!("datasets/{}/queries/{}", args.dataset, args.index);
        if Path::new(&index_specific).is_dir() {
            index_specific
        } else {
            format!("datasets/{}/queries", args.dataset)
        }
    };
    let mut queries = load_benchmark_queries(Path::new(&queries_dir))?;
    if let Some(filter) = filter
        && !queries.iter().any(|q| filter.is_match(&q.query_type))
    {
        bail!("No query in `{queries_dir}` matches `{filter}`");
    }
    queries.retain(|q| query_sets.contains(&q.query_set));
    if queries.is_empty() {
        bail!(
            "No query in `{queries_dir}` is in the query sets {query_sets:?} of index `{}`",
            args.index
        );
    }
    if let Some(filter) = filter {
        queries.retain(|q| filter.is_match(&q.query_type));
    }
    Ok(queries)
}

/// Load all benchmark queries from `queries_dir`.
///
/// Queries can be structured in two ways:
/// 1. A nested directory `queries/{query_name}/` containing one or more `*.sql` variant files
///    (e.g. `postgres.sql`, `hash_partitioned.sql`, `range_partitioned.sql`) alongside optional
///    documentation like `README.md`. When multiple variants exist, each is labeled
///    `{query_name} - {variant_stem}`. When a single variant exists, it is labeled `{query_name}`.
/// 2. A flat `queries/{query_name}.sql` file, supported for single queries or legacy files.
///    If a directory of the same stem exists, the directory takes precedence over the flat file.
fn load_benchmark_queries(queries_dir: &Path) -> anyhow::Result<Vec<BenchmarkQuery>> {
    let mut entries: Vec<_> = std::fs::read_dir(queries_dir)
        .with_context(|| {
            format!(
                "Failed to read queries directory `{}`",
                queries_dir.display()
            )
        })?
        .collect::<Result<Vec<_>, _>>()
        .with_context(|| "Failed to read directory entry")?;
    entries.sort_by_key(|e| e.path());

    let mut queries = Vec::new();
    for entry in entries {
        let path = entry.path();
        if path.is_dir() {
            let query_name = path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();

            let mut sql_files: Vec<_> = std::fs::read_dir(&path)
                .with_context(|| format!("Failed to read query directory `{}`", path.display()))?
                .collect::<Result<Vec<_>, _>>()
                .with_context(|| "Failed to read directory entry")?
                .into_iter()
                .map(|e| e.path())
                .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("sql"))
                .collect();
            sql_files.sort_unstable();

            let multi_variants = sql_files.len() > 1;
            for sql_path in sql_files {
                let stem = sql_path.file_stem().unwrap_or_default().to_string_lossy();
                let query_type = if multi_variants {
                    format!("{query_name} - {stem}")
                } else if stem == "default" || stem == "query" || stem == query_name {
                    query_name.clone()
                } else {
                    format!("{query_name} - {stem}")
                };

                queries.push(load_benchmark_query(&sql_path, query_type)?);
            }
        } else if path.extension().and_then(|s| s.to_str()) == Some("sql") {
            // If a directory with the same stem exists, the directory supersedes this file.
            if path.with_extension("").is_dir() {
                continue;
            }
            let query_type = path
                .file_stem()
                .unwrap_or_else(|| panic!("Failed to get file stem for `{}`", path.display()))
                .to_string_lossy()
                .into_owned();
            queries.push(load_benchmark_query(&path, query_type)?);
        }
    }

    Ok(queries)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parquet_progress_uses_rows_instead_of_shard_count() {
        let progress = parquet_load_progress((1, 2), (10, 100), Duration::from_secs(10), 2.0);
        assert!(progress.contains("10.0% | 1/2 shards | 10/100 rows committed"));
        assert!(progress.contains("2 rows/s recent, 1 avg"));
        assert!(progress.contains("ETA 1m 30s"));
    }

    #[test]
    fn parquet_progress_handles_start_and_empty_shards() {
        let start = parquet_load_progress((0, 2), (0, 100), Duration::ZERO, 0.0);
        assert!(start.contains("0.0%"));
        assert!(start.contains("ETA pending first committed shard"));
        assert!(!start.contains("NaN"));
        let empty = parquet_load_progress((2, 2), (0, 0), Duration::from_secs(1), 0.0);
        assert!(empty.contains("100.0%"));
        assert!(empty.contains("ETA 0m 00s"));
    }

    #[test]
    fn bm25_index_publishes_build_time_and_size_with_segments_in_extra() {
        let series = IndexMetric::from_index_creation(&IndexCreationResult::Bm25 {
            duration_minutes: 4.25,
            index_name: "search_idx".to_owned(),
            index_size: 1234,
            segment_count: 8,
        });

        assert_eq!(series[0].name, "search_idx build time");
        assert_eq!(series[0].unit, "min");
        assert_eq!(series[0].value, 4.25);
        assert_eq!(series[1].name, "search_idx index size");
        assert_eq!(series[1].unit, "MB");
        assert_eq!(series[1].value, 1234.0);
        assert!(series.iter().all(|s| s.extra == "segments=8"));
    }

    /// Other access methods have no segments to report.
    #[test]
    fn non_bm25_index_publishes_the_same_series_without_segments() {
        let series = IndexMetric::from_index_creation(&IndexCreationResult::Other {
            duration_minutes: 12.5,
            index_name: "btree_idx".to_owned(),
            index_size: 40960,
        });

        assert_eq!(
            series.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            ["btree_idx build time", "btree_idx index size"]
        );
        assert!(series.iter().all(|s| s.extra.is_empty()));
    }

    /// github-action-benchmark's customSmallerIsBetter parser keys off these exact field names; a
    /// rename would publish entries it silently drops.
    #[test]
    fn results_json_uses_the_field_names_the_publish_action_expects() {
        let json = serde_json::to_string(
            &IndexMetric::from_index_creation(&IndexCreationResult::Other {
                duration_minutes: 1.0,
                index_name: "i".to_owned(),
                index_size: 2,
            })[0],
        )
        .unwrap();

        assert_eq!(
            json,
            r#"{"name":"i build time","unit":"min","value":1.0,"range":"","extra":""}"#
        );
    }

    #[test]
    fn parse_sql_statement_strips_comments_and_preserves_dollar_quotes() {
        let sql = r#"
-- Line comment 1
SET work_mem TO '4GB'; -- Inline comment
SET paradedb.options = $$
multiline
options
$$;
SELECT * FROM table;
"#;
        assert_eq!(
            parse_sql_statement(sql),
            "SET work_mem TO '4GB'; SET paradedb.options =$$\nmultiline\noptions\n$$; SELECT * FROM table;"
        );
    }

    #[test]
    fn detects_query_annotations() {
        assert!(has_annotation(
            "-- Some comment\n  -- @mvcc_sensitive\nSELECT 1;",
            "mvcc_sensitive"
        ));
        assert!(!has_annotation(
            "-- Some comment\nSELECT 1;",
            "mvcc_sensitive"
        ));
    }

    #[test]
    fn query_set_comes_from_the_annotation_or_the_default() {
        assert_eq!(
            file_query_set("-- A vector query.\n  -- @query_set vector \nSELECT 1;"),
            "vector"
        );
        assert_eq!(file_query_set("-- @mvcc_sensitive\nSELECT 1;"), "default");
    }

    /// A `SELECT *` load fails on a table with a `GENERATED` column, so the statement lists its
    /// columns.
    #[test]
    fn parquet_insert_names_the_given_columns() {
        assert_eq!(
            parquet_insert_statement(
                "\"comments\"",
                &["id".to_owned(), "user \"name\"".to_owned()]
            ),
            "INSERT INTO pg.public.\"comments\" (\"id\", \"user \"\"name\"\"\") \
             SELECT \"id\", \"user \"\"name\"\"\" FROM read_parquet(?)"
        );
    }

    #[test]
    fn formats_percent_cleanly() {
        assert_eq!(format_percent(99.5), "99.5");
        assert_eq!(format_percent(95.0), "95");
        assert_eq!(format_percent(99.0), "99");
        assert_eq!(format_percent(0.5), "0.5");
        assert_eq!(format_percent(0.0), "0");
        assert_eq!(format_percent(100.0), "100");
    }

    #[test]
    fn parses_build_index_and_snapshot_validation_commands() {
        let cli = Cli::try_parse_from([
            "benchmarks",
            "build-index",
            "--url",
            "postgresql://localhost/postgres",
            "--index",
            "bm25",
            "--metrics-out",
            "/tmp/build.json",
        ])
        .unwrap();
        match cli.command {
            Commands::BuildIndex(args) => {
                assert_eq!(args.target.index, "bm25");
                assert_eq!(args.metrics_out, PathBuf::from("/tmp/build.json"));
            }
            _ => panic!("Expected Commands::BuildIndex"),
        }

        let refresh = Cli::try_parse_from([
            "benchmarks",
            "refresh-extension",
            "--url",
            "postgresql://localhost/postgres",
            "--mode",
            "index",
        ])
        .unwrap();
        match refresh.command {
            Commands::RefreshExtension(args) => {
                assert_eq!(args.mode, RefreshMode::Index);
            }
            _ => panic!("Expected Commands::RefreshExtension"),
        }

        let check_vm = Cli::try_parse_from([
            "benchmarks",
            "check-visibility-map",
            "--url",
            "postgresql://localhost/postgres",
            "--dataset",
            "cohere",
            "--level",
            "all-visible",
            "--fail-on-stale",
        ])
        .unwrap();
        match check_vm.command {
            Commands::CheckVisibilityMap(args) => {
                assert_eq!(args.dataset, "cohere");
                assert_eq!(args.level, visibility::VmLevel::AllVisible);
                assert!(args.fail_on_stale);
            }
            _ => panic!("Expected Commands::CheckVisibilityMap"),
        }
    }
}
