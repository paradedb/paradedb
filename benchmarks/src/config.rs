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

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;

#[derive(Deserialize, Default, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum LoadFormat {
    #[default]
    Csv,
    Parquet,
}

impl LoadFormat {
    pub fn as_str(&self) -> &'static str {
        match self {
            LoadFormat::Csv => "csv",
            LoadFormat::Parquet => "parquet",
        }
    }
}

#[derive(Deserialize)]
pub struct DatasetConfig {
    pub root_table: RootTableConfig,
    pub sampling_seed: u64,
    pub tables: Vec<TableConfig>,
    /// Ends in the data version, such as `v2`, which also names the heap snapshot of a size.
    #[serde(default)]
    pub s3_base_path: Option<String>,
    /// `s3_base_path` of a size whose data is not in the version of `s3_base_path` yet.
    #[serde(default)]
    pub s3_base_path_by_size: HashMap<String, String>,
    /// Storage format LoadHeap reads from `sampled/{size}/{load_format}/`. Defaults to CSV.
    #[serde(default)]
    pub load_format: LoadFormat,
    /// Replacement for NUL bytes when loading Parquet strings into Postgres; empty removes them.
    #[serde(default)]
    pub pg_null_byte_replacement: Option<String>,
    #[serde(default)]
    pub parquet_load_workers: Option<NonZeroUsize>,
    /// Named index parameters. Each value is an expression (evaluated as a SQL scalar) over
    /// recognized variables such as `dataset_size`, e.g. `lists = "{{ dataset_size }} / 100"`.
    /// Index SQL references them with `{{ name }}`.
    #[serde(default)]
    pub params: HashMap<String, String>,
    /// Settings of an index variant, keyed by its `--index` name. A variant without an entry
    /// gets the defaults of [`IndexConfig`].
    #[serde(default)]
    pub indexes: HashMap<String, IndexConfig>,
}

/// The query set of a query file that has no `-- @query_set` annotation.
pub const DEFAULT_QUERY_SET: &str = "default";

/// The data version of a dataset whose `s3_base_path` does not end in a version.
pub const DEFAULT_DATA_VERSION: &str = "v1";

#[derive(Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct IndexConfig {
    /// Query sets this index variant runs. A query file joins a set with `-- @query_set <name>`.
    #[serde(default = "default_query_sets")]
    pub query_sets: Vec<String>,
    /// Whether `prewarm.sql` runs for this index variant.
    #[serde(default = "default_prewarm")]
    pub prewarm: bool,
    /// Whether `benchmark --recall` checks the queries of this index variant. Only a variant
    /// whose queries can return an approximate result needs the check.
    #[serde(default)]
    pub recall: bool,
    /// The `statement_timeout` of each query of this index variant. A query that reaches it is
    /// recorded at the timeout, so one slow plan cannot use up the time of the benchmark job.
    #[serde(default)]
    pub statement_timeout_ms: Option<u64>,
}

fn default_query_sets() -> Vec<String> {
    vec![DEFAULT_QUERY_SET.to_owned()]
}

fn default_prewarm() -> bool {
    true
}

impl Default for IndexConfig {
    fn default() -> Self {
        Self {
            query_sets: default_query_sets(),
            prewarm: default_prewarm(),
            recall: false,
            statement_timeout_ms: None,
        }
    }
}

impl DatasetConfig {
    pub(crate) fn index(&self, name: &str) -> IndexConfig {
        self.indexes.get(name).cloned().unwrap_or_default()
    }

    pub(crate) fn s3_base_path_for(&self, size: &str) -> Option<&str> {
        self.s3_base_path_by_size
            .get(size)
            .or(self.s3_base_path.as_ref())
            .map(String::as_str)
    }

    /// The data version of a size. A heap snapshot holds the data of one version, so a new
    /// version gets new snapshots and the old ones stay for the sizes that still use them.
    pub(crate) fn data_version(&self, size: &str) -> &str {
        self.s3_base_path_for(size)
            .and_then(|path| path.trim_end_matches('/').rsplit('/').next())
            .filter(|segment| {
                segment
                    .strip_prefix('v')
                    .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            })
            .unwrap_or(DEFAULT_DATA_VERSION)
    }

    /// Returns an iterator containing the root table name, then all of the other table names
    pub(crate) fn all_table_names(&self) -> impl Iterator<Item = &str> {
        let tables_iter = self.tables.iter().map(|t| t.name.as_str());
        let root_iter = std::iter::once(self.root_table.name.as_str());
        root_iter.chain(tables_iter)
    }
}

#[derive(Deserialize)]
pub struct RootTableConfig {
    pub name: String,
    /// For deterministic sampling, `primary_key` must reference a column with unique, non-null values for all rows
    pub primary_key: String,
}

#[derive(Deserialize)]
pub struct TableConfig {
    pub name: String,
    pub parent: String,
    pub parent_join_col: String,
    pub join_col: String,
}

/// Returns the dataset config, and the topological order for the non-root tables
pub fn load_dataset_config(path: &str) -> Result<(DatasetConfig, Vec<usize>)> {
    let content =
        std::fs::read_to_string(path).with_context(|| format!("Failed to read config '{path}'"))?;
    let config: DatasetConfig =
        toml::from_str(&content).with_context(|| format!("Failed to parse config '{path}'"))?;
    let order = validate_config_and_table_order(&config)
        .with_context(|| format!("Invalid config '{path}'"))?;
    Ok((config, order))
}

fn validate_config_and_table_order(config: &DatasetConfig) -> Result<Vec<usize>> {
    let mut seen_names: HashSet<&str> = HashSet::new();
    seen_names.insert(config.root_table.name.as_str());
    for table in &config.tables {
        if !seen_names.insert(table.name.as_str()) {
            bail!("Duplicate table name '{}'", table.name);
        }
    }
    let order = topological_order(config)?;
    Ok(order)
}

/// Returns table indices in topological order (children only, excludes root).
fn topological_order(config: &DatasetConfig) -> Result<Vec<usize>> {
    let mut order = Vec::with_capacity(config.tables.len());
    let mut processed: HashSet<&str> = HashSet::new();

    // Start with the root table.
    processed.insert(&config.root_table.name);

    // Iteratively add tables whose parent has been processed. Repeat until no progress is made
    let mut progress = true;
    while progress {
        progress = false;
        for (i, table) in config.tables.iter().enumerate() {
            if processed.contains(table.name.as_str()) {
                continue;
            }
            if processed.contains(table.parent.as_str()) {
                order.push(i);
                processed.insert(&table.name);
                progress = true;
            }
        }
    }

    // Check for unprocessed tables (cycle or missing parent).
    for table in &config.tables {
        if !processed.contains(table.name.as_str()) {
            bail!(
                "Table '{}' could not be processed. Its parent '{}' is not the root table '{}', or is not in the config, or there is a cycle.",
                table.name,
                config.root_table.name,
                table.parent,
            );
        }
    }

    Ok(order)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_table(name: &str, parent: &str) -> TableConfig {
        TableConfig {
            name: name.to_string(),
            parent: parent.to_string(),
            parent_join_col: "parent_id".to_string(),
            join_col: "id".to_string(),
        }
    }

    fn make_config(root_table: &str, tables: Vec<TableConfig>) -> DatasetConfig {
        DatasetConfig {
            root_table: RootTableConfig {
                name: root_table.to_string(),
                primary_key: format!("{root_table}_pk"),
            },
            sampling_seed: 42,
            tables,
            s3_base_path: None,
            s3_base_path_by_size: HashMap::new(),
            load_format: LoadFormat::default(),
            pg_null_byte_replacement: None,
            parquet_load_workers: None,
            params: HashMap::new(),
            indexes: HashMap::new(),
        }
    }

    #[test]
    fn index_variant_settings_default_per_field() {
        let config: DatasetConfig = toml::from_str(
            r#"
            sampling_seed = 1
            tables = []

            [root_table]
            name = "posts"
            primary_key = "id"

            [indexes.vector]
            query_sets = ["vector"]
            statement_timeout_ms = 60000
            "#,
        )
        .unwrap();

        assert_eq!(
            config.index("vector"),
            IndexConfig {
                query_sets: vec!["vector".to_owned()],
                prewarm: true,
                recall: false,
                statement_timeout_ms: Some(60000),
            }
        );
        assert_eq!(
            config.index("bm25"),
            IndexConfig {
                query_sets: vec![DEFAULT_QUERY_SET.to_owned()],
                prewarm: true,
                recall: false,
                statement_timeout_ms: None,
            }
        );
    }

    #[test]
    fn single_root_table() {
        let config = make_config("orders", vec![]);
        let order = validate_config_and_table_order(&config).unwrap();
        assert_eq!(order, Vec::<usize>::new());
    }

    #[test]
    fn root_with_one_child() {
        let config = make_config("orders", vec![make_table("line_items", "orders")]);
        let order = validate_config_and_table_order(&config).unwrap();
        assert_eq!(order, vec![0]);
    }

    #[test]
    fn root_with_multiple_children() {
        let config = make_config(
            "orders",
            vec![
                make_table("line_items", "orders"),
                make_table("payments", "orders"),
            ],
        );
        let order = validate_config_and_table_order(&config).unwrap();
        let rest: HashSet<usize> = order[..].iter().copied().collect();
        assert_eq!(rest, HashSet::from([0, 1]));
    }

    #[test]
    fn multi_level_hierarchy() {
        // orders -> line_items -> shipments
        let config = make_config(
            "orders",
            vec![
                make_table("line_items", "orders"),
                make_table("shipments", "line_items"),
            ],
        );
        let order = validate_config_and_table_order(&config).unwrap();
        assert_eq!(order, vec![0, 1]);
    }

    #[test]
    fn tables_listed_in_reverse_dependency_order() {
        // Config lists child before parent — should still resolve correctly.
        let config = make_config(
            "orders",
            vec![
                make_table("shipments", "line_items"),
                make_table("line_items", "orders"),
            ],
        );
        let order = validate_config_and_table_order(&config).unwrap();
        assert_eq!(order, vec![1, 0]);
    }

    #[test]
    fn error_missing_parent_reference() {
        let config = make_config("orders", vec![make_table("line_items", "nonexistent")]);
        assert!(topological_order(&config).is_err());
    }

    #[test]
    fn error_duplicate_of_root_in_tables() {
        let config = make_config("orders", vec![make_table("orders", "orders")]);
        assert!(validate_config_and_table_order(&config).is_err());
    }

    #[test]
    fn error_duplicate_within_tables() {
        let config = make_config(
            "orders",
            vec![
                make_table("line_items", "orders"),
                make_table("line_items", "orders"),
            ],
        );
        assert!(validate_config_and_table_order(&config).is_err());
    }

    #[test]
    fn data_version_follows_the_base_path_of_each_size() {
        let mut config = make_config("posts", vec![]);
        assert_eq!(config.data_version("100k"), "v1");

        config.s3_base_path = Some("s3://bucket/datasets/posts/v2/".to_string());
        config.s3_base_path_by_size.insert(
            "20m".to_string(),
            "s3://bucket/datasets/posts/v1".to_string(),
        );
        assert_eq!(
            config.s3_base_path_for("100k"),
            Some("s3://bucket/datasets/posts/v2/")
        );
        assert_eq!(config.data_version("100k"), "v2");
        assert_eq!(
            config.s3_base_path_for("20m"),
            Some("s3://bucket/datasets/posts/v1")
        );
        assert_eq!(config.data_version("20m"), "v1");

        config.s3_base_path = Some("benchmark-artifacts/fixtures".to_string());
        assert_eq!(config.data_version("100k"), "v1");
    }
}
