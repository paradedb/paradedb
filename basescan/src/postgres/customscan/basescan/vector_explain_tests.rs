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

//! The `Vector Search` EXPLAIN group of a Base Scan.

#[pgrx::pg_schema]
mod tests {
    use pgrx::prelude::*;
    use serde_json::Value;

    /// Properties printed under ANALYZE.
    const DEFAULT: &[&str] = &[
        "Segments Ivf",
        "Segments Flat",
        "Segments Empty",
        "Clusters Probed",
        "Clusters Total",
        "Stop Recall",
        "Stop Budget",
        "Stop Exhausted",
        "Rows Scored Full Precision",
        "Rows Scored Flat",
    ];

    /// Properties printed only under VERBOSE.
    const DETAIL: &[&str] = &[
        "Rows Visited Total",
        "Rows Visited Filter",
        "Rows Visited Deleted",
        "Access Routed",
        "Access Located",
        "Work Charged",
        "Work Budget",
        "Time Filter",
        "Time Routing",
        "Time Full Precision Fetch",
        "Time Full Precision Score",
        "Time Flat Scan",
    ];

    /// The `Vector Search` object of the scan on `index`.
    fn vector_search(explain: &str, index: &str) -> serde_json::Map<String, Value> {
        let plan = Spi::get_one::<pgrx::Json>(explain).unwrap().unwrap().0;
        let mut nodes = vec![&plan[0]["Plan"]];
        while let Some(node) = nodes.pop() {
            if node["Index"] == index {
                return node["Vector Search"]
                    .as_object()
                    .unwrap_or_else(|| panic!("no Vector Search group: {plan}"))
                    .clone();
            }
            if let Some(children) = node["Plans"].as_array() {
                nodes.extend(children);
            }
        }
        panic!("no scan on {index}: {plan}");
    }

    fn count(group: &serde_json::Map<String, Value>, key: &str) -> u64 {
        group[key]
            .as_u64()
            .unwrap_or_else(|| panic!("{key}: {group:?}"))
    }

    /// Vector rows with integer coordinates; `n` picks the row.
    const FIXTURE_VECTOR: &str = "CREATE FUNCTION explain_vector(d integer, n integer)
         RETURNS pdb.vector LANGUAGE SQL IMMUTABLE PARALLEL SAFE AS $$
             SELECT ('[' || string_agg((((n * 31 + i * 17) % 101) - 50)::text, ','
                     ORDER BY i) || ']')::pdb.vector
             FROM generate_series(1, d) i
         $$;";

    /// A filtered top-k on one clustered segment: default counters under ANALYZE, details under
    /// VERBOSE, and the probe budget ending the scan at one cluster.
    #[pg_test]
    fn vector_search_counters_follow_explain_options() {
        Spi::run(FIXTURE_VECTOR).unwrap();
        Spi::run(
            "SET max_parallel_workers_per_gather = 0;
             SET paradedb.vector_clustering_threshold = 64;
             CREATE TABLE explain_items (id integer PRIMARY KEY, category integer, vec pdb.vector(768));
             CREATE INDEX explain_items_idx ON explain_items
             USING paradedb (id, category, vec pdb.vector_l2_ops)
             WITH (target_leaf_size = 5, training_sample_ratio = 1.0, target_segment_count = 1,
                   mutable_segment_rows = 0, layer_sizes = '400kb', background_layer_sizes = '0');
             INSERT INTO explain_items
             SELECT g, g % 50, explain_vector(768, g) FROM generate_series(1, 100) g;
             INSERT INTO explain_items
             SELECT g, g % 50, explain_vector(768, g) FROM generate_series(101, 200) g;
             SET paradedb.vector_adaptive_probing = on;
             SET paradedb.vector_cluster_max_probe = 1;",
        )
        .unwrap();
        let query = "SELECT id FROM explain_items
             WHERE category @@@ pdb.range(int4range(0, 45, '[)'))
             ORDER BY vec <-> explain_vector(768, 7) LIMIT 5";

        let plain = vector_search(
            &format!("EXPLAIN (ANALYZE, FORMAT JSON) {query}"),
            "explain_items_idx",
        );
        assert_eq!(plain["Filtering"], "Pre (fast fields)", "{plain:?}");
        for key in DEFAULT {
            assert!(plain.contains_key(*key), "{key}: {plain:?}");
        }
        assert!(plain.contains_key("Rows Scored Layers"), "{plain:?}");
        assert!(
            plain.contains_key("Rows Scored Quantized Layer 0"),
            "{plain:?}"
        );
        for key in DETAIL {
            assert!(!plain.contains_key(*key), "{key}: {plain:?}");
        }
        assert_eq!(count(&plain, "Segments Ivf"), 1, "{plain:?}");
        assert!(count(&plain, "Stop Budget") > 0, "{plain:?}");
        assert!(
            count(&plain, "Clusters Probed") < count(&plain, "Clusters Total"),
            "{plain:?}"
        );

        let verbose = vector_search(
            &format!("EXPLAIN (ANALYZE, VERBOSE, FORMAT JSON) {query}"),
            "explain_items_idx",
        );
        for key in DEFAULT.iter().chain(DETAIL) {
            assert!(verbose.contains_key(*key), "{key}: {verbose:?}");
        }
        assert_eq!(count(&verbose, "Access Routed"), 1, "{verbose:?}");

        let untimed = vector_search(
            &format!("EXPLAIN (ANALYZE, VERBOSE, TIMING OFF, FORMAT JSON) {query}"),
            "explain_items_idx",
        );
        assert!(untimed.contains_key("Work Charged"), "{untimed:?}");
        assert!(!untimed.contains_key("Time Filter"), "{untimed:?}");

        let planned = vector_search(
            &format!("EXPLAIN (FORMAT JSON) {query}"),
            "explain_items_idx",
        );
        assert_eq!(
            planned.keys().collect::<Vec<_>>(),
            vec!["Filtering"],
            "{planned:?}"
        );
    }

    /// Segments below the clustering threshold are flat: no clusters, every row scored flat.
    #[pg_test]
    fn vector_search_counts_flat_segments() {
        Spi::run(FIXTURE_VECTOR).unwrap();
        Spi::run(
            "SET max_parallel_workers_per_gather = 0;
             SET paradedb.vector_clustering_threshold = 100000;
             CREATE TABLE explain_flat (id integer PRIMARY KEY, category integer, vec pdb.vector(128));
             CREATE INDEX explain_flat_idx ON explain_flat
             USING paradedb (id, category, vec pdb.vector_l2_ops)
             WITH (mutable_segment_rows = 0);
             INSERT INTO explain_flat
             SELECT g, g % 50, explain_vector(128, g) FROM generate_series(1, 200) g;",
        )
        .unwrap();
        let group = vector_search(
            "EXPLAIN (ANALYZE, FORMAT JSON) SELECT id FROM explain_flat
             WHERE id @@@ pdb.all() ORDER BY vec <-> explain_vector(128, 7) LIMIT 5",
            "explain_flat_idx",
        );
        assert!(!group.contains_key("Filtering"), "{group:?}");
        assert!(count(&group, "Segments Flat") > 0, "{group:?}");
        assert_eq!(count(&group, "Clusters Total"), 0, "{group:?}");
        assert_eq!(count(&group, "Rows Scored Flat"), 200, "{group:?}");
    }
}
