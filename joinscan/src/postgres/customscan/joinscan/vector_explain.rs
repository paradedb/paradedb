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

//! The vector search summary of each table a Join Scan reads by vector distance, and the
//! segments of every table it reads, for EXPLAIN ANALYZE.

use std::sync::Arc;

use datafusion::physical_plan::ExecutionPlan;
use datafusion::physical_plan::metrics::MetricsSet;
use datafusion_distributed::DistributedLeafExec;

use super::scan_state::JoinScanState;
use crate::index::reader::vector_scan_stats::VectorScanSummary;
use crate::postgres::customscan::explainer::Explainer;
use crate::postgres::rel::PgSearchRelation;
use crate::scan::execution_plan::PgSearchScanPlan;
use crate::scan::vector_metrics::VectorScanMetrics;

/// One table's scan leaves: their summed metrics and the first leaf's plan.
struct TableLeaves<'a> {
    first: &'a PgSearchScanPlan,
    metrics: MetricsSet,
}

/// The scan leaves under `plan`, across stage boundaries, with the metrics each reports. A
/// distributed leaf stands for its tasks' variants of one scan and reports their merged metrics.
fn scan_leaves<'a>(
    plan: &'a Arc<dyn ExecutionPlan>,
    leaves: &mut Vec<(&'a PgSearchScanPlan, Option<MetricsSet>)>,
) {
    let scan = plan.downcast_ref::<PgSearchScanPlan>().or_else(|| {
        plan.downcast_ref::<DistributedLeafExec>()
            .and_then(|leaf| leaf.original().downcast_ref::<PgSearchScanPlan>())
    });
    if let Some(scan) = scan {
        leaves.push((scan, plan.metrics()));
        return;
    }
    for child in plan.children() {
        scan_leaves(child, leaves);
    }
}

/// Adds, when any table is read by vector distance, a `Vector Search` group per such table and a
/// `Segments` group with one line per table. Segment counts come from each table's index
/// metadata once; probe counters are the sum of the table's leaf metrics.
pub(super) fn explain_vector_tables(
    state: &JoinScanState,
    plan: &Arc<dyn ExecutionPlan>,
    explainer: &mut Explainer,
) {
    let mut leaves = Vec::new();
    scan_leaves(plan, &mut leaves);
    if leaves
        .iter()
        .all(|(scan, _)| scan.vector_order_by().is_none())
    {
        return;
    }
    let mut tables: Vec<TableLeaves> = Vec::new();
    for (scan, metrics) in leaves {
        let index = match tables
            .iter()
            .position(|table| table.first.table_alias() == scan.table_alias())
        {
            Some(index) => index,
            None => {
                tables.push(TableLeaves {
                    first: scan,
                    metrics: MetricsSet::new(),
                });
                tables.len() - 1
            }
        };
        for metric in metrics.iter().flat_map(MetricsSet::iter) {
            tables[index].metrics.push(Arc::clone(metric));
        }
    }

    for table in &tables {
        let Some(order) = table.first.vector_order_by() else {
            continue;
        };
        let layers = order.as_vector_distance().and_then(|(field, _, _)| {
            PgSearchRelation::open(table.first.indexrelid.into())
                .options()
                .field_config_or_default(field)
                .quantization_layers()
        });
        let summary = VectorScanSummary {
            probe: VectorScanMetrics::read(&table.metrics),
            filtering: VectorScanMetrics::read_filtering(&table.metrics),
            layers,
        };
        explainer.add_vector_search(Some(table.first.table_alias()), &summary);
    }

    let sources = state.join_clause.plan.sources();
    explainer.add_group("Segments", |explainer| {
        for table in &tables {
            let scan = table.first;
            let manifest = sources
                .iter()
                .filter(|source| u32::from(source.scan_info.indexrelid) == scan.indexrelid)
                .find(|source| {
                    source
                        .scan_info
                        .alias
                        .as_deref()
                        .is_none_or(|alias| alias == scan.table_alias())
                })
                .and_then(|source| state.source_manifests.get(source.plan_position));
            let Some(manifest) = manifest else {
                continue;
            };
            let pruning = scan.segment_pruning();
            explainer.add_table_segments(
                scan.table_alias(),
                pruning.candidate_segments as u64,
                pruning.pruned_segments as u64,
                &manifest.segment_kinds(),
                Some(&manifest.open_stats()),
            );
        }
    });
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use std::collections::BTreeMap;

    use pgrx::prelude::*;

    const SETUP: &str = "
        SET max_parallel_workers_per_gather = 0;
        CREATE TABLE join_parents (id int, category text);
        CREATE TABLE join_children (id int PRIMARY KEY, parent_id int NOT NULL, vec vector(3) NOT NULL);
        INSERT INTO join_parents SELECT g, CASE WHEN g % 2 = 0 THEN 'alpha' ELSE 'beta' END
        FROM generate_series(1, 20) g;
        INSERT INTO join_children SELECT g, 1 + g % 20,
            ARRAY[(g % 7)::real, (g % 5)::real, (g % 3)::real + 1]::vector
        FROM generate_series(1, 200) g;
        CREATE INDEX join_parents_idx ON join_parents USING paradedb (id, (category::pdb.literal));
        CREATE INDEX join_children_idx ON join_children
            USING paradedb (id, parent_id, vec vector_cosine_ops);
        ANALYZE join_parents, join_children;";

    const JOIN: &str = "
        SELECT c.id, c.parent_id FROM join_children c JOIN join_parents p ON p.id = c.parent_id
        WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all() AND p.category = 'alpha'
        ORDER BY c.vec <=> '[1,0,0]'::vector, c.id LIMIT 3";

    const ALONE: &str = "
        SELECT id FROM join_children WHERE id @@@ pdb.all()
        ORDER BY vec <=> '[1,0,0]'::vector LIMIT 3";

    fn explain(query: &str) -> Vec<String> {
        Spi::connect(|client| {
            client
                .select(
                    &format!(
                        "EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, BUFFERS OFF, SUMMARY OFF) {query}"
                    ),
                    None,
                    &[],
                )
                .unwrap()
                .map(|row| row.get::<String>(1).unwrap().unwrap())
                .collect()
        })
    }

    /// The `Vector Search` counters under `node`'s first line containing `node`, keyed by their
    /// leaf metric name.
    fn header(lines: &[String], node: &str) -> BTreeMap<String, u64> {
        let start = lines
            .iter()
            .position(|line| line.contains(node))
            .unwrap_or_else(|| panic!("no {node}: {lines:#?}"));
        let group = lines[start..]
            .iter()
            .position(|line| line.trim() == "Vector Search:")
            .map(|offset| start + offset)
            .unwrap_or_else(|| panic!("no Vector Search: {lines:#?}"));
        let indent = lines[group].len() - lines[group].trim_start().len();
        let mut counters = BTreeMap::new();
        for line in &lines[group + 1..] {
            if line.len() - line.trim_start().len() <= indent {
                break;
            }
            let Some((name, values)) = line.trim().split_once(": ") else {
                continue;
            };
            let prefix = format!("vector_{}", name.to_lowercase().replace(' ', "_"));
            for pair in values.split(' ') {
                if let Some((key, value)) = pair.split_once('=')
                    && let Ok(value) = value.parse::<u64>()
                {
                    counters.insert(format!("{prefix}_{key}"), value);
                }
            }
        }
        counters
    }

    /// The `vector_*` metrics of every scan leaf on `table`, summed by name.
    fn leaf_metrics(lines: &[String], table: &str) -> BTreeMap<String, u64> {
        let mut metrics = BTreeMap::new();
        let leaf = format!("PgSearchScan: table={table},");
        for line in lines.iter().filter(|line| line.contains(&leaf)) {
            let list = line.split("metrics=[").nth(1).unwrap_or_default();
            for pair in list.trim_end_matches(']').split(", ") {
                if let Some((name, value)) = pair.split_once('=')
                    && name.starts_with("vector_")
                    && let Ok(value) = value.parse::<u64>()
                {
                    *metrics.entry(name.to_string()).or_default() += value;
                }
            }
        }
        metrics
    }

    /// Every counter in the Join Scan's header for a table is the sum of that table's leaf
    /// metrics, and its segment counts match the same scan run alone.
    #[pg_test]
    fn join_header_sums_leaf_metrics() {
        Spi::run(SETUP).unwrap();
        let lines = explain(JOIN);
        assert!(
            lines.iter().any(|line| line.contains("ParadeDB Join Scan")),
            "{lines:#?}"
        );
        let node = header(&lines, "ParadeDB Join Scan");
        assert!(
            lines.iter().any(|line| line.trim() == "Table: c"),
            "{lines:#?}"
        );
        let leaves = leaf_metrics(&lines, "c");
        assert!(!leaves.is_empty(), "{lines:#?}");
        assert!(!node.is_empty(), "{lines:#?}");
        for (name, value) in &node {
            assert_eq!(leaves.get(name), Some(value), "{name}: {lines:#?}");
        }
        assert!(node["vector_segments_flat"] + node["vector_segments_ivf"] > 0);
        assert!(
            lines
                .iter()
                .any(|line| line.trim().starts_with("c: included=")),
            "{lines:#?}"
        );

        let alone = header(&explain(ALONE), "ParadeDB Base Scan");
        for name in [
            "vector_segments_ivf",
            "vector_segments_flat",
            "vector_segments_empty",
            "vector_clusters_total",
        ] {
            assert_eq!(node[name], alone[name], "{name}");
        }
    }
}
