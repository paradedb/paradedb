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

use anyhow::{Context, Result, bail};
use clap::Parser;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Extra extension paths outside `index_write`'s crate graph that affect the built index or
/// tokenizer definitions stored inside an index snapshot.
const EXTRA_WRITE_PATHS: &[&str] = &[
    "pg_search/src/api/tokenizers",
    "pg_search/src/postgres/mod.rs",
    "pg_search/pg_search.control",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClosureMode {
    ParadeDb { allow_index_read: bool },
    ComparisonEngine,
}

#[derive(Parser, Debug, Clone)]
pub struct IndexFingerprintArgs {
    /// Repository root containing the workspace Cargo.toml. Auto-detected when omitted.
    #[arg(long)]
    pub repo_root: Option<PathBuf>,

    /// Benchmark dataset name (e.g. "stackoverflow", "cohere", "hackernews/vector", "msmarco").
    #[arg(long)]
    pub dataset: String,

    /// Dataset size label (e.g. "100k", "1m", "20m", "10m", "28m", "113m").
    #[arg(long)]
    pub size: String,

    /// Index layout / engine identifier (e.g. "bm25", "pg_search", "vectorchord").
    #[arg(long)]
    pub index: String,

    /// PostgreSQL major version (e.g. "19").
    #[arg(long, default_value = "19")]
    pub pg_major: String,

    /// CPU architecture label (normalized to arm64 / amd64 by default).
    #[arg(long)]
    pub arch: Option<String>,

    /// Identifier of the underlying heap snapshot (e.g. pgBackRest backup label).
    #[arg(long)]
    pub heap_id: Option<String>,

    /// Optional runner/container class tag affecting parallel build layout.
    #[arg(long)]
    pub runner_class: Option<String>,

    /// Cache format version prefix (bump to force a global cache reset).
    #[arg(long, default_value = "v1")]
    pub cache_version: String,

    /// Skip the `index_write` Cargo dependency closure (for comparison engines).
    #[arg(long, default_value_t = false)]
    pub no_paradedb_closure: bool,

    /// Permit `index_read` in `index_write`'s transitive closure (for backfilling older commits).
    #[arg(long, default_value_t = false)]
    pub allow_index_read_in_closure: bool,

    /// Index-affecting files or directories (repeatable; each value may be newline-separated).
    #[arg(long = "index-input")]
    pub index_inputs: Vec<String>,

    /// KEY=VALUE build settings (repeatable; each value may be newline-separated).
    #[arg(long = "build-setting")]
    pub build_settings: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct FingerprintRequest {
    pub repo_root: Option<PathBuf>,
    pub dataset: String,
    pub size: String,
    pub index: String,
    pub pg_major: String,
    pub arch: Option<String>,
    pub heap_id: Option<String>,
    pub runner_class: Option<String>,
    pub cache_version: String,
    pub closure: ClosureMode,
    pub index_inputs: Vec<PathBuf>,
    pub build_settings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HashedFile {
    pub path: String,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FingerprintManifest {
    pub fingerprint: String,
    pub cache_version: String,
    pub dataset: String,
    pub size: String,
    pub index: String,
    pub pg_major: String,
    pub arch: String,
    pub heap_id: Option<String>,
    pub runner_class: Option<String>,
    pub workspace_crates: Vec<String>,
    pub index_inputs: Vec<HashedFile>,
    pub build_settings: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct CargoMetadata {
    packages: Vec<CargoPackage>,
    workspace_members: Vec<String>,
    resolve: CargoResolve,
}

#[derive(Deserialize)]
struct CargoPackage {
    id: String,
    name: String,
    version: String,
    source: Option<String>,
    manifest_path: PathBuf,
}

#[derive(Deserialize)]
struct CargoResolve {
    root: Option<String>,
    nodes: Vec<CargoResolveNode>,
}

#[derive(Deserialize)]
struct CargoResolveNode {
    id: String,
    #[serde(default)]
    features: Vec<String>,
    #[serde(default)]
    deps: Vec<CargoNodeDep>,
}

#[derive(Deserialize)]
struct CargoNodeDep {
    pkg: String,
    #[serde(default)]
    dep_kinds: Vec<CargoDepKind>,
}

#[derive(Deserialize)]
struct CargoDepKind {
    kind: Option<String>,
}

pub fn run_index_fingerprint(args: IndexFingerprintArgs) -> Result<()> {
    let closure = if args.no_paradedb_closure {
        ClosureMode::ComparisonEngine
    } else {
        ClosureMode::ParadeDb {
            allow_index_read: args.allow_index_read_in_closure,
        }
    };
    let manifest = compute_fingerprint(&FingerprintRequest {
        repo_root: args.repo_root,
        dataset: args.dataset,
        size: args.size,
        index: args.index,
        pg_major: args.pg_major,
        arch: args.arch,
        heap_id: args.heap_id,
        runner_class: args.runner_class,
        cache_version: args.cache_version,
        closure,
        index_inputs: split_multiline_entries(&args.index_inputs)
            .into_iter()
            .map(PathBuf::from)
            .collect(),
        build_settings: split_multiline_entries(&args.build_settings),
    })?;
    println!("{}", serde_json::to_string_pretty(&manifest)?);
    Ok(())
}

pub fn resolve_repo_root(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = explicit {
        return fs::canonicalize(path)
            .with_context(|| format!("Failed to resolve --repo-root '{}'", path.display()));
    }
    let cwd = std::env::current_dir().context("Failed to determine current directory")?;
    for dir in cwd.ancestors() {
        let cargo_toml = dir.join("Cargo.toml");
        if cargo_toml.is_file()
            && fs::read_to_string(&cargo_toml)
                .map(|contents| contents.contains("[workspace]"))
                .unwrap_or(false)
        {
            return fs::canonicalize(dir)
                .with_context(|| format!("Failed to canonicalize '{}'", dir.display()));
        }
    }
    bail!(
        "Could not locate workspace Cargo.toml above '{}'; pass --repo-root explicitly",
        cwd.display()
    );
}

pub fn compute_fingerprint(req: &FingerprintRequest) -> Result<FingerprintManifest> {
    let repo_root = resolve_repo_root(req.repo_root.as_deref())?;
    let arch = normalize_arch(req.arch.as_deref().unwrap_or(std::env::consts::ARCH));
    let build_settings = parse_build_settings(&req.build_settings)?;

    let mut inputs_hasher = Sha256::new();
    let input_paths =
        resolve_index_input_paths(&repo_root, &req.dataset, &req.index, &req.index_inputs)?;
    let index_inputs = hash_paths(&mut inputs_hasher, &repo_root, input_paths, "input")?;
    let index_inputs_hash = to_hex(&inputs_hasher.finalize());

    let (write_closure_hash, workspace_crates) = match req.closure {
        ClosureMode::ComparisonEngine => (None, Vec::new()),
        ClosureMode::ParadeDb { allow_index_read } => {
            let (hash, crates) =
                compute_paradedb_write_closure(&repo_root, &req.pg_major, allow_index_read)?;
            (Some(hash), crates)
        }
    };

    let mut hasher = Sha256::new();
    update_kv(&mut hasher, "cache_version", &req.cache_version);
    update_kv(&mut hasher, "dataset", &req.dataset);
    update_kv(&mut hasher, "size", &req.size);
    update_kv(&mut hasher, "index", &req.index);
    update_kv(&mut hasher, "pg_major", &req.pg_major);
    update_kv(&mut hasher, "arch", &arch);
    if let Some(heap_id) = &req.heap_id {
        update_kv(&mut hasher, "heap_id", heap_id);
    }
    if let Some(runner_class) = &req.runner_class {
        update_kv(&mut hasher, "runner_class", runner_class);
    }
    update_kv(
        &mut hasher,
        "paradedb_write_closure_hash",
        write_closure_hash.as_deref().unwrap_or("none"),
    );
    update_kv(&mut hasher, "index_inputs_hash", &index_inputs_hash);
    for (key, value) in &build_settings {
        update_kv(&mut hasher, &format!("setting:{key}"), value);
    }

    let fingerprint = to_hex(&hasher.finalize())[..32].to_string();
    Ok(FingerprintManifest {
        fingerprint,
        cache_version: req.cache_version.clone(),
        dataset: req.dataset.clone(),
        size: req.size.clone(),
        index: req.index.clone(),
        pg_major: req.pg_major.clone(),
        arch,
        heap_id: req.heap_id.clone(),
        runner_class: req.runner_class.clone(),
        workspace_crates,
        index_inputs,
        build_settings,
    })
}

pub fn split_multiline_entries(values: &[String]) -> Vec<String> {
    values
        .iter()
        .flat_map(|value| value.lines())
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

pub fn safe_key_component(value: &str) -> String {
    value
        .trim_matches('/')
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

pub fn normalize_arch(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "aarch64" | "arm64" => "arm64".to_string(),
        "x86_64" | "amd64" => "amd64".to_string(),
        other => other.to_string(),
    }
}

fn parse_build_settings(settings: &[String]) -> Result<BTreeMap<String, String>> {
    let mut parsed = BTreeMap::new();
    for entry in settings {
        let Some((key, value)) = entry.split_once('=') else {
            bail!("Invalid --build-setting '{entry}': expected KEY=VALUE");
        };
        let key = key.trim();
        if key.is_empty() {
            bail!("Invalid --build-setting '{entry}': empty key");
        }
        parsed.insert(key.to_string(), value.trim().to_string());
    }
    Ok(parsed)
}

fn compute_paradedb_write_closure(
    repo_root: &Path,
    pg_major: &str,
    allow_index_read: bool,
) -> Result<(String, Vec<String>)> {
    let manifest = repo_root.join("index_write/Cargo.toml");
    if !manifest.is_file() {
        bail!("Expected index_write manifest at '{}'", manifest.display());
    }

    let output = Command::new("cargo")
        .args([
            "metadata",
            "--locked",
            "--format-version",
            "1",
            "--no-default-features",
            "--features",
            &format!("pg{pg_major}"),
            "--manifest-path",
        ])
        .arg(&manifest)
        .output()
        .context("Failed to invoke `cargo metadata`")?;
    if !output.status.success() {
        bail!(
            "`cargo metadata` failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }

    let metadata: CargoMetadata =
        serde_json::from_slice(&output.stdout).context("Failed to parse `cargo metadata` JSON")?;
    let packages: HashMap<&str, &CargoPackage> = metadata
        .packages
        .iter()
        .map(|p| (p.id.as_str(), p))
        .collect();
    let workspace_members: HashSet<&str> = metadata
        .workspace_members
        .iter()
        .map(String::as_str)
        .collect();
    let nodes: HashMap<&str, &CargoResolveNode> = metadata
        .resolve
        .nodes
        .iter()
        .map(|n| (n.id.as_str(), n))
        .collect();
    let root_id = metadata
        .resolve
        .root
        .as_deref()
        .context("`cargo metadata` did not report a root package for index_write")?;

    let mut visited = HashSet::from([root_id]);
    let mut queue = VecDeque::from([root_id]);
    if let Some(macros_pkg) = metadata
        .packages
        .iter()
        .find(|p| p.name == "macros" && workspace_members.contains(p.id.as_str()))
        && visited.insert(macros_pkg.id.as_str())
    {
        queue.push_back(macros_pkg.id.as_str());
    }
    while let Some(pkg_id) = queue.pop_front() {
        let Some(node) = nodes.get(pkg_id) else {
            continue;
        };
        for dep in &node.deps {
            let is_non_dev = dep.dep_kinds.is_empty()
                || dep
                    .dep_kinds
                    .iter()
                    .any(|dk| dk.kind.as_deref() != Some("dev"));
            if is_non_dev && visited.insert(dep.pkg.as_str()) {
                queue.push_back(dep.pkg.as_str());
            }
        }
    }

    let mut workspace_pkgs = Vec::new();
    let mut external_pkgs = Vec::new();
    for pkg_id in visited {
        let pkg = packages
            .get(pkg_id)
            .with_context(|| format!("Resolved package '{pkg_id}' missing from packages list"))?;
        if workspace_members.contains(pkg_id) {
            workspace_pkgs.push(*pkg);
        } else {
            let mut features: Vec<&str> = nodes
                .get(pkg_id)
                .map(|n| n.features.iter().map(String::as_str).collect())
                .unwrap_or_default();
            features.sort_unstable();
            external_pkgs.push((*pkg, features));
        }
    }
    workspace_pkgs.sort_by(|a, b| a.name.cmp(&b.name));
    external_pkgs.sort_by(|(a, _), (b, _)| {
        a.name
            .cmp(&b.name)
            .then_with(|| a.version.cmp(&b.version))
            .then_with(|| a.source.cmp(&b.source))
    });

    if !allow_index_read && workspace_pkgs.iter().any(|p| p.name == "index_read") {
        bail!(
            "`index_write` transitively depends on `index_read`, which defeats index-cache isolation"
        );
    }

    let mut hasher = Sha256::new();
    let mut crate_names = Vec::with_capacity(workspace_pkgs.len());
    for pkg in &workspace_pkgs {
        crate_names.push(pkg.name.clone());
        update_kv(&mut hasher, "workspace_crate", &pkg.name);
        update_kv(&mut hasher, "workspace_version", &pkg.version);
        let crate_dir = pkg
            .manifest_path
            .parent()
            .with_context(|| format!("Manifest '{}' has no parent", pkg.manifest_path.display()))?;
        let mut paths = vec![crate_dir.join("Cargo.toml")];
        for candidate in [crate_dir.join("build.rs"), crate_dir.join("src")] {
            if candidate.exists() {
                paths.push(candidate);
            }
        }
        hash_paths(&mut hasher, repo_root, paths, "file")?;
    }

    let mut extra_paths = Vec::new();
    for rel in EXTRA_WRITE_PATHS {
        let path = repo_root.join(rel);
        if !path.exists() {
            bail!(
                "Expected write-affecting extension path '{}' to exist",
                path.display()
            );
        }
        extra_paths.push(path);
    }
    // Unreleased SQL fragments share the previous release's extension version, so hashing `*.sql`
    // fragments here forces a clean rebuild whenever unreleased SQL changes (~3% of commits).
    let unreleased_dir = repo_root.join("pg_search/sql/unreleased");
    if unreleased_dir.is_dir() {
        let mut unreleased = Vec::new();
        collect_files_recursively(&unreleased_dir, &mut unreleased)?;
        extra_paths.extend(
            unreleased
                .into_iter()
                .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("sql")),
        );
    }
    hash_paths(&mut hasher, repo_root, extra_paths, "file")?;

    for (pkg, features) in &external_pkgs {
        update_kv(&mut hasher, "ext_name", &pkg.name);
        update_kv(&mut hasher, "ext_version", &pkg.version);
        update_kv(
            &mut hasher,
            "ext_source",
            pkg.source.as_deref().unwrap_or("path"),
        );
        update_kv(&mut hasher, "ext_features", &features.join(","));
    }

    Ok((to_hex(&hasher.finalize()), crate_names))
}

fn resolve_index_input_paths(
    repo_root: &Path,
    dataset: &str,
    index: &str,
    explicit_inputs: &[PathBuf],
) -> Result<Vec<PathBuf>> {
    if explicit_inputs.is_empty() {
        let dataset_dir = repo_root.join("benchmarks/datasets").join(dataset);
        let found: Vec<PathBuf> = [
            dataset_dir.join("indexes").join(format!("{index}.sql")),
            dataset_dir.join("after_create_index.sql"),
            dataset_dir.join("config.toml"),
        ]
        .into_iter()
        .filter(|p| p.exists())
        .collect();
        if found.is_empty() {
            bail!(
                "No default index inputs found under '{}' for index '{}'; pass --index-input explicitly",
                dataset_dir.display(),
                index
            );
        }
        return Ok(found);
    }

    explicit_inputs
        .iter()
        .map(|input| {
            if input.exists() {
                Ok(input.clone())
            } else {
                let under_repo = repo_root.join(input);
                if under_repo.exists() {
                    Ok(under_repo)
                } else {
                    bail!(
                        "Index input '{}' does not exist (checked cwd and '{}')",
                        input.display(),
                        repo_root.display()
                    );
                }
            }
        })
        .collect()
}

fn hash_paths(
    hasher: &mut Sha256,
    repo_root: &Path,
    raw_paths: Vec<PathBuf>,
    key_prefix: &str,
) -> Result<Vec<HashedFile>> {
    let mut files = Vec::new();
    for path in raw_paths {
        if path.is_dir() {
            collect_files_recursively(&path, &mut files)?;
        } else {
            files.push(path);
        }
    }

    let unique: BTreeSet<(String, PathBuf)> = files
        .into_iter()
        .map(|path| {
            let canonical = fs::canonicalize(&path).unwrap_or(path);
            let label = canonical
                .strip_prefix(repo_root)
                .unwrap_or(&canonical)
                .to_string_lossy()
                .replace('\\', "/");
            (label, canonical)
        })
        .collect();

    let mut hashed = Vec::with_capacity(unique.len());
    for (label, path) in unique {
        let bytes =
            fs::read(&path).with_context(|| format!("Failed to read '{}'", path.display()))?;
        let file_sha = to_hex(&Sha256::digest(&bytes));
        update_kv(hasher, &format!("{key_prefix}:{label}"), &file_sha);
        hashed.push(HashedFile {
            path: label,
            sha256: file_sha,
        });
    }
    Ok(hashed)
}

fn collect_files_recursively(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .with_context(|| format!("Failed to read directory '{}'", dir.display()))?
        .collect::<std::io::Result<Vec<_>>>()
        .with_context(|| format!("Failed to iterate directory '{}'", dir.display()))?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        let file_type = entry
            .file_type()
            .with_context(|| format!("Failed to inspect '{}'", path.display()))?;
        if file_type.is_dir() {
            collect_files_recursively(&path, out)?;
        } else if file_type.is_file() {
            out.push(path);
        }
    }
    Ok(())
}

fn update_kv(hasher: &mut Sha256, key: &str, value: &str) {
    hasher.update((key.len() as u64).to_le_bytes());
    hasher.update(key.as_bytes());
    hasher.update((value.len() as u64).to_le_bytes());
    hasher.update(value.as_bytes());
}

pub(crate) fn to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("benchmarks crate sits under workspace root")
            .to_path_buf()
    }

    fn base_request() -> FingerprintRequest {
        FingerprintRequest {
            repo_root: Some(workspace_root()),
            dataset: "stackoverflow".to_string(),
            size: "1m".to_string(),
            index: "bm25".to_string(),
            pg_major: "18".to_string(),
            arch: Some("arm64".to_string()),
            heap_id: Some("20261101-000000F".to_string()),
            runner_class: Some("c8gd.metal-24xl".to_string()),
            cache_version: "v1".to_string(),
            closure: ClosureMode::ParadeDb {
                allow_index_read: false,
            },
            index_inputs: Vec::new(),
            build_settings: vec!["maintenance_work_mem=12GB".to_string()],
        }
    }

    #[test]
    fn fingerprint_is_deterministic_and_excludes_read_only_crates() {
        let a = compute_fingerprint(&base_request()).unwrap();
        let b = compute_fingerprint(&base_request()).unwrap();
        assert_eq!(a, b);
        assert_eq!(a.fingerprint.len(), 32);
        for expected in ["common", "index_write", "storage", "tokenizers"] {
            assert!(a.workspace_crates.iter().any(|c| c == expected));
        }
        for read_only in [
            "index_read",
            "scan",
            "basescan",
            "planner",
            "joinscan",
            "pg_search",
        ] {
            assert!(
                !a.workspace_crates.iter().any(|c| c == read_only),
                "unexpected read-only crate `{read_only}` in write closure: {:?}",
                a.workspace_crates
            );
        }
        assert!(
            a.index_inputs
                .iter()
                .any(|f| f.path == "benchmarks/datasets/stackoverflow/indexes/bm25.sql")
        );
    }

    #[test]
    fn fingerprint_sensitivity_and_setting_order_invariance() {
        let base = compute_fingerprint(&base_request()).unwrap();

        let mut different_heap = base_request();
        different_heap.heap_id = Some("20261201-000000F".to_string());
        assert_ne!(
            base.fingerprint,
            compute_fingerprint(&different_heap).unwrap().fingerprint
        );

        let mut different_setting = base_request();
        different_setting.build_settings = vec!["maintenance_work_mem=8GB".to_string()];
        assert_ne!(
            base.fingerprint,
            compute_fingerprint(&different_setting).unwrap().fingerprint
        );

        let mut comp_a = base_request();
        comp_a.closure = ClosureMode::ComparisonEngine;
        comp_a.build_settings = vec!["b=2".to_string(), "a=1".to_string()];
        let mut comp_b = comp_a.clone();
        comp_b.build_settings = vec!["a=1".to_string(), "b=2".to_string()];
        let ma = compute_fingerprint(&comp_a).unwrap();
        let mb = compute_fingerprint(&comp_b).unwrap();
        assert!(ma.workspace_crates.is_empty());
        assert_eq!(ma.fingerprint, mb.fingerprint);
        assert_ne!(base.fingerprint, ma.fingerprint);
        assert_eq!(
            split_multiline_entries(&[" a=1 \n\n b=2 ".to_string()]),
            vec!["a=1", "b=2"]
        );
        assert_eq!(safe_key_component("hackernews/vector"), "hackernews-vector");
    }
}
