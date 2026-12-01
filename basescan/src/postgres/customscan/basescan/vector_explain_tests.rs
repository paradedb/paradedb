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

//! The `Vector Search` EXPLAIN group of a Base Scan and the mutable-segments warning.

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

    /// The `WARNING`s raised while `run` runs, as message, detail and hint.
    fn warnings(run: impl FnOnce()) -> Vec<(String, Option<String>, Option<String>)> {
        type Captured = Vec<(String, Option<String>, Option<String>)>;
        static CAPTURED: std::sync::Mutex<Captured> = std::sync::Mutex::new(Vec::new());

        #[pg_guard]
        unsafe extern "C-unwind" fn capture(edata: *mut pg_sys::ErrorData) {
            // SAFETY: Postgres calls the hook with the report being emitted, whose message, detail
            // and hint are null or NUL-terminated strings that live until the report is done.
            unsafe {
                if (*edata).elevel != pg_sys::WARNING as i32 {
                    return;
                }
                let text = |text: *mut std::ffi::c_char| {
                    (!text.is_null()).then(|| {
                        std::ffi::CStr::from_ptr(text)
                            .to_string_lossy()
                            .into_owned()
                    })
                };
                CAPTURED.lock().unwrap().push((
                    text((*edata).message).unwrap_or_default(),
                    text((*edata).detail),
                    text((*edata).hint),
                ));
            }
        }

        // SAFETY: the hook is a backend-global; this test is the only code in the backend that
        // sets it, and it restores the previous hook before returning.
        unsafe {
            let previous = pg_sys::emit_log_hook;
            pg_sys::emit_log_hook = Some(capture);
            run();
            pg_sys::emit_log_hook = previous;
        }
        std::mem::take(&mut *CAPTURED.lock().unwrap())
    }

    /// Adds `segments` empty mutable segments to `index`'s metadata, standing in for an index whose
    /// mutable segments could not be merged.
    fn add_mutable_segments(index: &str, segments: usize) {
        use crate::postgres::rel::PgSearchRelation;
        use crate::postgres::storage::block::{SegmentMetaEntry, SegmentMetaEntryMutable};
        use crate::postgres::storage::metadata::MetaPage;
        use tantivy::index::SegmentId;

        let oid = Spi::get_one::<pg_sys::Oid>(&format!("SELECT '{index}'::regclass::oid"))
            .unwrap()
            .unwrap();
        let indexrel = PgSearchRelation::open(oid);
        for _ in 0..segments {
            let (content, _) = SegmentMetaEntryMutable::create(&indexrel);
            let entry = SegmentMetaEntry::new_mutable(
                SegmentId::generate_random(),
                0,
                pg_sys::InvalidTransactionId,
                content,
            );
            // SAFETY: the test holds the index open and adds whole entries, as an insert does.
            unsafe {
                MetaPage::open(&indexrel)
                    .segment_metas()
                    .add_items(&[entry], None)
            };
        }
    }

    /// Plain EXPLAIN of a vector scan warns from twenty mutable segments, counted from the
    /// index's metadata.
    #[pg_test]
    fn plain_explain_warns_on_many_mutable_segments() {
        Spi::run(
            "CREATE TABLE explain_mutable (id integer PRIMARY KEY, vec vector(3));
             CREATE INDEX explain_mutable_idx ON explain_mutable
             USING paradedb (id, vec vector_l2_ops)
             WITH (layer_sizes = '1gb', target_segment_count = 1000,
                   background_layer_sizes = '0');
             INSERT INTO explain_mutable VALUES (1, '[1,0,0]'), (2, '[0,1,0]');",
        )
        .unwrap();
        let explain = "EXPLAIN SELECT id FROM explain_mutable WHERE id @@@ pdb.all()
                       ORDER BY vec <-> '[1,1,0]' LIMIT 1";
        let count = || {
            Spi::get_one::<i64>(
                "SELECT count(*) FROM paradedb.index_info('explain_mutable_idx')
                 WHERE visible AND mutable",
            )
            .unwrap()
            .unwrap()
        };

        add_mutable_segments("explain_mutable_idx", 18);
        assert_eq!(count(), 19);
        let few = warnings(|| Spi::run(explain).unwrap());
        assert!(
            few.iter().all(|(message, ..)| !message.contains("mutable")),
            "{few:?}"
        );

        add_mutable_segments("explain_mutable_idx", 1);
        let many = warnings(|| Spi::run(explain).unwrap());
        let warning = many
            .iter()
            .find(|(message, ..)| message.contains("mutable"))
            .unwrap_or_else(|| panic!("no warning: {many:?}"));
        assert_eq!(
            warning,
            &(
                "index \"explain_mutable_idx\" has 20 mutable segments waiting to be merged"
                    .to_string(),
                Some("Each is rebuilt from the table when a query first reads it.".to_string()),
                Some(
                    "Check that background merging is running: SELECT pid, backend_type, state \
                     FROM pg_stat_activity WHERE backend_type LIKE 'pg_search%';"
                        .to_string()
                ),
            )
        );
    }

    /// Vector rows with integer coordinates; `n` picks the row.
    const FIXTURE_VECTOR: &str = "CREATE FUNCTION explain_vector(d integer, n integer)
         RETURNS vector LANGUAGE SQL IMMUTABLE PARALLEL SAFE AS $$
             SELECT ('[' || string_agg((((n * 31 + i * 17) % 101) - 50)::text, ','
                     ORDER BY i) || ']')::vector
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
             CREATE TABLE explain_items (id integer PRIMARY KEY, category integer, vec vector(768));
             CREATE INDEX explain_items_idx ON explain_items
             USING paradedb (id, category, vec vector_l2_ops)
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
             CREATE TABLE explain_flat (id integer PRIMARY KEY, category integer, vec vector(128));
             CREATE INDEX explain_flat_idx ON explain_flat
             USING paradedb (id, category, vec vector_l2_ops)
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
