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

//! The vector search summary of each table a Join Scan reads by vector distance, for EXPLAIN
//! ANALYZE.

use std::sync::Arc;

use datafusion::physical_plan::ExecutionPlan;
use datafusion::physical_plan::metrics::MetricsSet;
use datafusion_distributed::DistributedLeafExec;

use crate::api::FieldName;
use crate::index::reader::vector_scan_stats::VectorScanSummary;
use crate::postgres::customscan::explainer::Explainer;
use crate::postgres::rel::PgSearchRelation;
use crate::scan::execution_plan::PgSearchScanPlan;
use crate::scan::vector_cluster_scan_exec::VectorClusterScanExec;
use crate::scan::vector_metrics::VectorScanMetrics;
use crate::scan::vector_score_exec::VectorScoreExec;

/// One table's vector search identity and summed metrics (across leaf scans and `VectorScoreExec`).
struct VectorTableMetrics {
    table_alias: String,
    indexrelid: u32,
    vector_field: FieldName,
    metrics: MetricsSet,
}

/// Collects every vector search operator (`PgSearchScanPlan` with `vector_order_by`,
/// `VectorClusterScanExec`, and `VectorScoreExec`) under `plan`, across stage boundaries.
fn collect_vector_nodes(
    plan: &Arc<dyn ExecutionPlan>,
    out: &mut Vec<(String, u32, FieldName, Option<MetricsSet>)>,
) {
    let leaf_node = plan
        .downcast_ref::<DistributedLeafExec>()
        .map(|leaf| leaf.original())
        .unwrap_or(plan);

    if let Some(scan) = leaf_node.downcast_ref::<PgSearchScanPlan>() {
        if let Some((field, _, _)) = scan
            .vector_order_by()
            .and_then(|ob| ob.as_vector_distance())
        {
            out.push((
                scan.table_alias().to_string(),
                scan.indexrelid(),
                field.clone(),
                plan.metrics(),
            ));
        }
        return;
    }
    if let Some(scan) = leaf_node.downcast_ref::<VectorClusterScanExec>() {
        out.push((
            scan.table_alias().to_string(),
            scan.indexrelid(),
            scan.vector_field().clone(),
            plan.metrics(),
        ));
        return;
    }
    if let Some(score) = plan.downcast_ref::<VectorScoreExec>() {
        out.push((
            score.table_alias().to_string(),
            score.indexrelid(),
            score.vector_field().clone(),
            plan.metrics(),
        ));
    }
    for child in plan.children() {
        collect_vector_nodes(child, out);
    }
}

/// Adds a `Vector Search` group per table read by vector distance, from the sum of that table's
/// leaf and exact-scoring metrics.
pub(super) fn explain_vector_tables(plan: &Arc<dyn ExecutionPlan>, explainer: &mut Explainer) {
    let mut nodes = Vec::new();
    collect_vector_nodes(plan, &mut nodes);
    if nodes.is_empty() {
        return;
    }

    let mut tables: Vec<VectorTableMetrics> = Vec::new();
    for (table_alias, indexrelid, vector_field, metrics) in nodes {
        let index = match tables
            .iter()
            .position(|table| table.table_alias == table_alias)
        {
            Some(index) => index,
            None => {
                tables.push(VectorTableMetrics {
                    table_alias,
                    indexrelid,
                    vector_field,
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
        let layers = PgSearchRelation::open(table.indexrelid.into())
            .options()
            .field_config_or_default(&table.vector_field)
            .quantization_layers();
        let summary = VectorScanSummary {
            probe: VectorScanMetrics::read(&table.metrics),
            filtering: VectorScanMetrics::read_filtering(&table.metrics),
            layers,
        };
        explainer.add_vector_search(Some(&table.table_alias), &summary);
    }
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use std::collections::BTreeMap;

    use pgrx::prelude::*;

    const SETUP: &str = "
        SET max_parallel_workers_per_gather = 0;
        CREATE TABLE join_parents (id int, category text);
        CREATE TABLE join_children (id int PRIMARY KEY, parent_id int NOT NULL, vec pdb.vector(3) NOT NULL);
        INSERT INTO join_parents SELECT g, CASE WHEN g % 2 = 0 THEN 'alpha' ELSE 'beta' END
        FROM generate_series(1, 20) g;
        INSERT INTO join_children SELECT g, 1 + g % 20,
            ARRAY[(g % 7)::real, (g % 5)::real, (g % 3)::real + 1]::pdb.vector
        FROM generate_series(1, 200) g;
        CREATE INDEX join_parents_idx ON join_parents USING paradedb (id, (category::pdb.literal));
        CREATE INDEX join_children_idx ON join_children
            USING paradedb (id, parent_id, vec pdb.vector_cosine_ops);
        ANALYZE join_parents, join_children;";

    const JOIN: &str = "
        SELECT c.id, c.parent_id FROM join_children c JOIN join_parents p ON p.id = c.parent_id
        WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all() AND p.category = 'alpha'
        ORDER BY c.vec <=> '[1,0,0]'::pdb.vector, c.id LIMIT 3";

    const ALONE: &str = "
        SELECT id FROM join_children WHERE id @@@ pdb.all()
        ORDER BY vec <=> '[1,0,0]'::pdb.vector LIMIT 3";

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

    /// The `vector_*` metrics of every vector operator (`PgSearchScan`, `VectorClusterScan`,
    /// `VectorScoreExec`) on `table`, summed by name.
    fn leaf_metrics(lines: &[String], table: &str) -> BTreeMap<String, u64> {
        let mut metrics = BTreeMap::new();
        let prefixes = [
            format!("PgSearchScan: table={table},"),
            format!("VectorClusterScan: table={table},"),
            format!("VectorScoreExec: table={table},"),
        ];
        for line in lines
            .iter()
            .filter(|line| prefixes.iter().any(|p| line.contains(p)))
        {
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
    /// metrics, and its probed segment counts match the same scan run alone.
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

        let alone = header(&explain(ALONE), "ParadeDB Base Scan");
        for name in [
            "vector_segments_ivf",
            "vector_segments_flat",
            "vector_segments_empty",
            "vector_clusters_total",
        ] {
            assert_eq!(node[name], alone[name], "{name}");
        }

        // Also verify header summation across two-pass `VectorClusterScan` + `VectorScoreExec`.
        Spi::run("SET paradedb.vector_join_probe_mode = 'two_pass';").unwrap();
        let two_pass_lines = explain(JOIN);
        assert!(
            two_pass_lines
                .iter()
                .any(|line| line.contains("VectorClusterScan: table=c,")),
            "{two_pass_lines:#?}"
        );
        assert!(
            two_pass_lines
                .iter()
                .any(|line| line.contains("VectorScoreExec: table=c,")),
            "{two_pass_lines:#?}"
        );
        let two_pass_node = header(&two_pass_lines, "ParadeDB Join Scan");
        let two_pass_ops = leaf_metrics(&two_pass_lines, "c");
        assert!(!two_pass_ops.is_empty(), "{two_pass_lines:#?}");
        for (name, value) in &two_pass_node {
            assert_eq!(
                two_pass_ops.get(name),
                Some(value),
                "two_pass {name}: {two_pass_lines:#?}"
            );
        }
        Spi::run("RESET paradedb.vector_join_probe_mode;").unwrap();
    }
}
