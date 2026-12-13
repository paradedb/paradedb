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
use anyhow::{Context, Result, bail};
use clap::{Parser, ValueEnum};
use sqlx::{Connection, PgConnection};
use std::collections::HashSet;
use std::fmt;

/// Maximum number of unmarked pages to inspect with `pageinspect` when distinguishing bulk-extended
/// all-zero (`PageIsNew`) pages from real populated unmarked pages. `RelationAddBlocks` extends by
/// at most 64 pages per worker, so even 16 concurrent loaders leave well under this cap, while an
/// un-vacuumed or dirtied large table skips `pageinspect` immediately.
const MAX_UNMARKED_PAGES_FOR_PAGEINSPECT: i64 = 4096;

#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum VmLevel {
    /// Every populated heap page must be marked all-visible in `_vm` and `pg_class.relallvisible`.
    AllVisible,
    /// Every populated heap page must be marked both all-visible and all-frozen in `_vm`,
    /// as well as all-visible in `pg_class.relallvisible`.
    AllFrozen,
}

impl VmLevel {
    pub fn label(self) -> &'static str {
        match self {
            Self::AllVisible => "all-visible",
            Self::AllFrozen => "all-visible and all-frozen",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StaleVmPolicy {
    Warn,
    Fail,
}

/// How to handle uninitialized all-zero (`PageIsNew`, i.e. `pd_upper == 0`) pages left behind by
/// Postgres bulk relation extension (`RelationAddBlocks`), which regular `VACUUM` intentionally
/// never adds to the visibility map.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NewPagesPolicy {
    /// Require zero `PageIsNew` pages (enforced after `VACUUM FULL` + `VACUUM (FREEZE, ANALYZE)`).
    Disallow,
    /// Allow `PageIsNew` pages while still failing on any populated (`pd_upper > 0`) unmarked page.
    /// Interior `PageIsNew` pages (below the highest marked block) emit a warning because they sit
    /// inside segment `[first, last]` CTID bounds and can disable `is_segment_all_visible`.
    // TODO: Tighten to reject interior `PageIsNew` pages once all heap snapshots (`stackoverflow`,
    // `cohere`, `hackernews/vector`, `msmarco`) are regenerated with `VACUUM FULL` in `load-heap`.
    AllowWithInteriorWarning,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TableScope {
    /// Check only the tables declared in `datasets/{dataset}/config.toml`.
    DatasetOnly,
    /// Check dataset tables plus any table with a ParadeDB (`bm25`/`paradedb`) index
    /// (such as auxiliary tables created by `after_create_index.sql`, e.g. `bench_synonyms`).
    DatasetAndParadeDbIndexed,
}

#[derive(Parser)]
pub struct CheckVisibilityMapArgs {
    /// Postgres URL.
    #[arg(long)]
    pub url: String,

    /// Dataset name under `datasets/` (e.g. "stackoverflow", "cohere", "hackernews/vector", "msmarco").
    #[arg(long, default_value = "stackoverflow")]
    pub dataset: String,

    /// Required visibility-map coverage level.
    #[arg(long, value_enum, default_value_t = VmLevel::AllFrozen)]
    pub level: VmLevel,

    /// Exit non-zero if any checked table has stale visibility-map coverage or missing catalog stats.
    #[arg(long, default_value_t = false)]
    pub fail_on_stale: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TotalPages(pub i64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VisiblePages(pub i64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrozenPages(pub i64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CatalogVisiblePages(pub i64);

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CatalogReltuples(pub f64);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TailNewPages(pub i64);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InteriorNewPages(pub i64);

/// All-zero (`PageIsNew`, `pd_upper == 0`) pages found among a table's unmarked blocks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NewPages {
    pub tail: TailNewPages,
    pub interior: InteriorNewPages,
}

impl NewPages {
    pub fn total(self) -> i64 {
        self.tail.0 + self.interior.0
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct TableVisibility {
    pub table_name: String,
    pub total_pages: TotalPages,
    pub all_visible: VisiblePages,
    pub all_frozen: FrozenPages,
    pub catalog_all_visible: CatalogVisiblePages,
    pub catalog_reltuples: CatalogReltuples,
    pub new_pages: NewPages,
}

impl TableVisibility {
    /// Returns human-readable reasons this table does not satisfy `level` and `new_pages_policy`,
    /// or an empty `Vec` when the table is clean.
    pub fn stale_reasons(&self, level: VmLevel, new_pages_policy: NewPagesPolicy) -> Vec<String> {
        let total = self.total_pages.0;
        if total <= 0 {
            return Vec::new();
        }
        let new_total = self.new_pages.total().clamp(0, total);
        let expected_marked = match new_pages_policy {
            NewPagesPolicy::Disallow => total,
            NewPagesPolicy::AllowWithInteriorWarning => total - new_total,
        };
        let mut reasons = Vec::new();
        if new_pages_policy == NewPagesPolicy::Disallow && new_total > 0 {
            reasons.push(format!(
                "{new_total} PageIsNew all-zero page(s) ({} interior, {} tail)",
                self.new_pages.interior.0, self.new_pages.tail.0
            ));
        }
        if self.all_visible.0 < expected_marked {
            reasons.push(format!(
                "{}/{expected_marked} populated pages visible in _vm",
                self.all_visible.0
            ));
        }
        if level == VmLevel::AllFrozen && self.all_frozen.0 < expected_marked {
            reasons.push(format!(
                "{}/{expected_marked} populated pages frozen in _vm",
                self.all_frozen.0
            ));
        }
        if self.catalog_all_visible.0 < expected_marked {
            reasons.push(format!(
                "catalog relallvisible={}/{expected_marked}",
                self.catalog_all_visible.0
            ));
        }
        if expected_marked > 0 && self.catalog_reltuples.0 <= 0.0 {
            reasons.push(format!("catalog reltuples={}", self.catalog_reltuples.0));
        }
        reasons
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct StaleTable {
    pub table_name: String,
    pub reasons: Vec<String>,
}

impl fmt::Display for StaleTable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", self.table_name, self.reasons.join(", "))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct VmReport {
    pub level: VmLevel,
    pub new_pages_policy: NewPagesPolicy,
    pub checked_tables: Vec<TableVisibility>,
    pub stale_tables: Vec<StaleTable>,
    pub missing_tables: Vec<String>,
}

impl VmReport {
    pub fn evaluate(
        expected_tables: &[String],
        observed: Vec<TableVisibility>,
        level: VmLevel,
        new_pages_policy: NewPagesPolicy,
    ) -> Self {
        let observed_names: HashSet<&str> =
            observed.iter().map(|t| t.table_name.as_str()).collect();
        let mut missing_tables: Vec<String> = expected_tables
            .iter()
            .filter(|name| !observed_names.contains(name.as_str()))
            .cloned()
            .collect();
        missing_tables.sort();

        let stale_tables: Vec<StaleTable> = observed
            .iter()
            .filter_map(|table| {
                let reasons = table.stale_reasons(level, new_pages_policy);
                (!reasons.is_empty()).then(|| StaleTable {
                    table_name: table.table_name.clone(),
                    reasons,
                })
            })
            .collect();

        Self {
            level,
            new_pages_policy,
            checked_tables: observed,
            stale_tables,
            missing_tables,
        }
    }

    pub fn is_clean(&self) -> bool {
        self.stale_tables.is_empty() && self.missing_tables.is_empty()
    }

    pub fn total_pages(&self) -> i64 {
        self.checked_tables.iter().map(|t| t.total_pages.0).sum()
    }

    pub fn total_tail_new_pages(&self) -> i64 {
        self.checked_tables.iter().map(|t| t.new_pages.tail.0).sum()
    }

    pub fn interior_new_page_tables(&self) -> Vec<String> {
        self.checked_tables
            .iter()
            .filter(|t| t.new_pages.interior.0 > 0)
            .map(|t| {
                format!(
                    "{} ({} interior, {} tail PageIsNew pages)",
                    t.table_name, t.new_pages.interior.0, t.new_pages.tail.0
                )
            })
            .collect()
    }

    pub fn stale_summary(&self) -> String {
        self.stale_tables
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("; ")
    }
}

pub async fn run_check_visibility_map(args: &CheckVisibilityMapArgs) -> Result<()> {
    let mut conn = PgConnection::connect(&args.url)
        .await
        .with_context(|| "Failed to connect to database")?;
    let report = inspect_visibility_map(
        &mut conn,
        &args.dataset,
        TableScope::DatasetAndParadeDbIndexed,
        args.level,
        NewPagesPolicy::AllowWithInteriorWarning,
    )
    .await?;
    let policy = if args.fail_on_stale {
        StaleVmPolicy::Fail
    } else {
        StaleVmPolicy::Warn
    };
    enforce_vm_report(&report, policy, "restored snapshot")
}

/// Inspects the actual `_vm` fork via `pg_visibility_map_summary` (not just `pg_class.relallvisible`,
/// which is not decremented by `UPDATE`s such as `dirty.sql`) alongside catalog statistics. When a
/// small number of unmarked pages are present, checks them with `pageinspect` to distinguish
/// bulk-extended all-zero (`PageIsNew`) pages from populated unmarked pages.
pub async fn inspect_visibility_map(
    conn: &mut PgConnection,
    dataset: &str,
    scope: TableScope,
    level: VmLevel,
    new_pages_policy: NewPagesPolicy,
) -> Result<VmReport> {
    let config_path = format!("datasets/{dataset}/config.toml");
    let (config, _) = load_dataset_config(&config_path)
        .with_context(|| format!("Failed to load dataset config '{config_path}'"))?;
    let expected_tables: Vec<String> = config.all_table_names().map(ToOwned::to_owned).collect();

    sqlx::query("CREATE EXTENSION IF NOT EXISTS pg_visibility")
        .execute(&mut *conn)
        .await
        .with_context(|| "Failed to ensure pg_visibility extension")?;

    let include_paradedb = scope == TableScope::DatasetAndParadeDbIndexed;
    let rows = sqlx::query_as::<_, (String, String, i64, i64, i64, i64, f64)>(
        "SELECT \
             c.relname, \
             quote_ident(n.nspname) || '.' || quote_ident(c.relname) AS qualified_name, \
             COALESCE(pg_relation_size(c.oid, 'main') / current_setting('block_size')::bigint, 0) AS total_pages, \
             s.all_visible, \
             s.all_frozen, \
             c.relallvisible::bigint AS catalog_all_visible, \
             c.reltuples::float8 AS catalog_reltuples \
         FROM pg_class c \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         CROSS JOIN LATERAL pg_visibility_map_summary(c.oid) AS s \
         WHERE c.relkind = 'r' \
           AND c.relpersistence = 'p' \
           AND ( \
               (n.nspname = 'public' AND c.relname = ANY($1)) \
               OR ( \
                   $2 \
                   AND EXISTS ( \
                       SELECT 1 \
                       FROM pg_index i \
                       JOIN pg_class ic ON ic.oid = i.indexrelid \
                       JOIN pg_am am ON am.oid = ic.relam \
                       WHERE i.indrelid = c.oid \
                         AND am.amname IN ('bm25', 'paradedb') \
                   ) \
               ) \
           ) \
         ORDER BY c.relname",
    )
    .bind(&expected_tables)
    .bind(include_paradedb)
    .fetch_all(&mut *conn)
    .await
    .with_context(|| "Failed to inspect visibility map via pg_visibility_map_summary")?;

    let mut pageinspect_ready = false;
    let mut observed = Vec::with_capacity(rows.len());
    for (
        table_name,
        qualified_name,
        total_pages,
        all_visible,
        all_frozen,
        catalog_all_visible,
        catalog_reltuples,
    ) in rows
    {
        let unmarked = match level {
            VmLevel::AllVisible => total_pages - all_visible,
            VmLevel::AllFrozen => (total_pages - all_visible).max(total_pages - all_frozen),
        };
        let new_pages = if unmarked > 0
            && unmarked <= MAX_UNMARKED_PAGES_FOR_PAGEINSPECT
            && (all_visible > 0 || total_pages <= 64)
        {
            if !pageinspect_ready {
                sqlx::query("CREATE EXTENSION IF NOT EXISTS pageinspect")
                    .execute(&mut *conn)
                    .await
                    .with_context(|| "Failed to ensure pageinspect extension")?;
                pageinspect_ready = true;
            }
            classify_new_pages(conn, &qualified_name, total_pages, unmarked, level).await?
        } else {
            NewPages::default()
        };

        observed.push(TableVisibility {
            table_name,
            total_pages: TotalPages(total_pages),
            all_visible: VisiblePages(all_visible),
            all_frozen: FrozenPages(all_frozen),
            catalog_all_visible: CatalogVisiblePages(catalog_all_visible),
            catalog_reltuples: CatalogReltuples(catalog_reltuples),
            new_pages,
        });
    }

    Ok(VmReport::evaluate(
        &expected_tables,
        observed,
        level,
        new_pages_policy,
    ))
}

/// Counts how many of a table's unmarked blocks are all-zero `PageIsNew` (`pd_upper == 0`) pages,
/// separated into tail pages (past the highest marked block) and interior pages (below it).
async fn classify_new_pages(
    conn: &mut PgConnection,
    qualified_name: &str,
    total_pages: i64,
    unmarked: i64,
    level: VmLevel,
) -> Result<NewPages> {
    let require_frozen = level == VmLevel::AllFrozen;

    // Fast path: probe only the final `unmarked` blocks. If all of them are unmarked `PageIsNew`
    // pages, there are no interior holes and we avoid scanning the full VM via `pg_visibility_map`.
    let tail_start = (total_pages - unmarked).max(0);
    let tail_end = total_pages - 1;
    let tail_new: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint \
         FROM generate_series($2::bigint, $3::bigint) AS blkno \
         CROSS JOIN LATERAL pg_visibility_map($1::regclass, blkno) AS vm \
         CROSS JOIN LATERAL page_header(get_raw_page($1, blkno)) AS hdr \
         WHERE (NOT vm.all_visible OR ($4 AND NOT vm.all_frozen)) \
           AND hdr.upper = 0",
    )
    .bind(qualified_name)
    .bind(tail_start)
    .bind(tail_end)
    .bind(require_frozen)
    .fetch_one(&mut *conn)
    .await
    .with_context(|| format!("Failed to inspect tail pages of '{qualified_name}'"))?;

    if tail_new == unmarked {
        return Ok(NewPages {
            tail: TailNewPages(tail_new),
            interior: InteriorNewPages(0),
        });
    }

    // Slow path: some unmarked pages lie before the tail (either interior `PageIsNew` pages from
    // parallel bulk-extension or populated dirty pages). Classify every unmarked block.
    let (tail, interior): (i64, i64) = sqlx::query_as(
        "WITH vm AS ( \
             SELECT blkno, all_visible, all_frozen \
             FROM pg_visibility_map($1::regclass) \
         ), \
         bounds AS ( \
             SELECT COALESCE( \
                 MAX(blkno) FILTER (WHERE all_visible AND (NOT $2 OR all_frozen)), \
                 -1 \
             ) AS last_marked \
             FROM vm \
         ), \
         unmarked AS ( \
             SELECT \
                 vm.blkno, \
                 (page_header(get_raw_page($1, vm.blkno))).upper = 0 AS is_new \
             FROM vm \
             WHERE NOT vm.all_visible OR ($2 AND NOT vm.all_frozen) \
         ) \
         SELECT \
             COUNT(*) FILTER (WHERE u.is_new AND u.blkno > b.last_marked)::bigint AS tail_new, \
             COUNT(*) FILTER (WHERE u.is_new AND u.blkno < b.last_marked)::bigint AS interior_new \
         FROM unmarked u \
         CROSS JOIN bounds b",
    )
    .bind(qualified_name)
    .bind(require_frozen)
    .fetch_one(&mut *conn)
    .await
    .with_context(|| format!("Failed to classify unmarked pages of '{qualified_name}'"))?;

    Ok(NewPages {
        tail: TailNewPages(tail),
        interior: InteriorNewPages(interior),
    })
}

/// Logs the visibility-map report and enforces `policy` (missing dataset tables always fail).
pub fn enforce_vm_report(report: &VmReport, policy: StaleVmPolicy, context: &str) -> Result<()> {
    if !report.missing_tables.is_empty() {
        bail!(
            "Visibility map check ({context}): expected dataset table(s) missing: {}",
            report.missing_tables.join(", ")
        );
    }
    if report.is_clean() {
        let interior_warnings = report.interior_new_page_tables();
        if !interior_warnings.is_empty() {
            eprintln!(
                "::warning::Visibility map check ({context}): interior PageIsNew pages present (regenerate heap snapshots with VACUUM FULL): {}",
                interior_warnings.join("; "),
            );
        }
        let tail_new = report.total_tail_new_pages();
        if tail_new > 0 {
            println!(
                "Visibility map check ({context}): all {} table(s) ({} pages, excluding {tail_new} tail PageIsNew pages) are 100% {}.",
                report.checked_tables.len(),
                report.total_pages(),
                report.level.label(),
            );
        } else {
            println!(
                "Visibility map check ({context}): all {} table(s) ({} pages) are 100% {}.",
                report.checked_tables.len(),
                report.total_pages(),
                report.level.label(),
            );
        }
        return Ok(());
    }
    let details = report.stale_summary();
    match policy {
        StaleVmPolicy::Warn => {
            eprintln!(
                "::warning::Visibility map check ({context}): {} table(s) not 100% {}: {details}",
                report.stale_tables.len(),
                report.level.label(),
            );
            Ok(())
        }
        StaleVmPolicy::Fail => {
            bail!(
                "Visibility map check ({context}): {} table(s) not 100% {}: {details}",
                report.stale_tables.len(),
                report.level.label(),
            );
        }
    }
}
