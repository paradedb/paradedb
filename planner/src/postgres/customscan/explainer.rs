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

use std::ffi::CStr;
use std::ptr::NonNull;

use pgrx::pg_sys;
use pgrx::pg_sys::AsPgCStr;

use crate::index::directory::open_stats::OpenStats;
use crate::index::reader::index::SegmentPruningEstimate;
use crate::index::reader::vector_scan_stats::{KindCount, SegmentKinds, VectorScanSummary};
use crate::postgres::customscan::explain;
use crate::postgres::customscan::explain::ExplainFormat;
use crate::query::SearchQueryInput;
use crate::query::estimate_tree::QueryWithEstimates;
use tantivy::vector::{ProbeField, ProbeSummary, ProbeValue};

pub trait ExplainSegmentPruning {
    /// Adds the `Segments` group: included and pruned segment counts.
    fn explain(&self, explainer: &mut Explainer) {
        self.explain_with(explainer, |_| {});
    }

    /// Adds the `Segments` group with `more` properties after the counts.
    fn explain_with(&self, explainer: &mut Explainer, more: impl FnOnce(&mut Explainer));
}

impl ExplainSegmentPruning for SegmentPruningEstimate {
    fn explain_with(&self, explainer: &mut Explainer, more: impl FnOnce(&mut Explainer)) {
        explainer.add_group("Segments", |explainer| {
            explainer.add_unsigned_integer("Included", self.candidate_segments as u64, None);
            explainer.add_unsigned_integer("Pruned", self.pruned_segments as u64, None);
            more(explainer);
        });
    }
}

pub struct Explainer {
    state: NonNull<pg_sys::ExplainState>,
}

impl Explainer {
    pub fn new(state: *mut pg_sys::ExplainState) -> Option<Self> {
        NonNull::new(state).map(|state| Self { state })
    }

    pub fn is_verbose(&self) -> bool {
        unsafe { (*self.state.as_ptr()).verbose }
    }

    pub fn is_analyze(&self) -> bool {
        unsafe { (*self.state.as_ptr()).analyze }
    }

    pub fn is_buffers(&self) -> bool {
        unsafe { (*self.state.as_ptr()).buffers }
    }

    pub fn is_timing(&self) -> bool {
        unsafe { (*self.state.as_ptr()).timing }
    }

    fn is_text(&self) -> bool {
        unsafe { (*self.state.as_ptr()).format == pg_sys::ExplainFormat::EXPLAIN_FORMAT_TEXT }
    }

    pub fn is_costs(&self) -> bool {
        unsafe { (*self.state.as_ptr()).costs }
    }

    pub fn add_query(&mut self, query: &SearchQueryInput) {
        self.add_explainable("Tantivy Query", query);
        self.add_synonym_indexes(query.synonym_indexes());
    }

    /// The query text leaves the synonym indexes out, since it prints no oid.
    pub fn add_synonym_indexes(&mut self, indexes: impl IntoIterator<Item = pg_sys::Oid>) {
        let mut unique = Vec::new();
        for index in indexes {
            if !unique.contains(&index) {
                unique.push(index);
            }
        }
        let names: Vec<String> = unique
            .into_iter()
            .map(|index| unsafe {
                let name = pg_sys::get_rel_name(index);
                if name.is_null() {
                    return index.to_u32().to_string();
                }
                CStr::from_ptr(name).to_string_lossy().into_owned()
            })
            .collect();
        if !names.is_empty() {
            self.add_text("Synonyms", names.join(", "));
        }
    }

    /// Add an explainable object to the output
    pub fn add_explainable<T: ExplainFormat>(&mut self, key: &str, value: &T) {
        self.add_text(key, value.explain_format());
    }

    /// Add a query with recursive estimates to the EXPLAIN output
    pub fn add_query_with_estimates(&mut self, query_tree: &QueryWithEstimates) {
        self.add_text(
            "Tantivy Query",
            explain::format_for_explain_with_estimates(query_tree),
        );
        self.add_synonym_indexes(query_tree.query.synonym_indexes());
    }

    /// Deparse a PostgreSQL expression using PostgreSQL's active EXPLAIN context (`deparse_cxt`).
    pub fn deparse_expr(&self, node: *mut pg_sys::Node) -> Option<String> {
        use std::panic::AssertUnwindSafe;
        if node.is_null() {
            return None;
        }
        let es = self.state.as_ptr();
        let cxt = unsafe { (*es).deparse_cxt };
        if cxt.is_null() {
            return None;
        }
        pgrx::PgTryBuilder::new(AssertUnwindSafe(|| {
            let deparsed = unsafe { pg_sys::deparse_expression(node.cast(), cxt, true, false) };
            if deparsed.is_null() {
                None
            } else {
                Some(
                    unsafe { std::ffi::CStr::from_ptr(deparsed) }
                        .to_string_lossy()
                        .into_owned(),
                )
            }
        }))
        .catch_others(|_| None)
        .execute()
    }

    /// Deserializes a PostgreSQL node from string format and deparses it using the active context.
    /// Falls back to the raw string if deserialization or deparsing fails.
    pub fn deparse_serialized(&self, pg_node_string: &str) -> String {
        let Ok(c_str) = std::ffi::CString::new(pg_node_string) else {
            return pg_node_string.to_string();
        };
        let node = unsafe { pg_sys::stringToNode(c_str.as_ptr().cast_mut()) };
        if node.is_null() {
            return pg_node_string.to_string();
        }
        self.deparse_expr(node.cast())
            .unwrap_or_else(|| pg_node_string.to_string())
    }

    pub fn add_json<T: serde::Serialize>(&mut self, key: &str, value: T) {
        self.add_text(
            key,
            serde_json::to_string(&value)
                .unwrap_or_else(|e| panic!("{key} should serialize to json: {e}")),
        );
    }

    pub fn add_text<S: AsRef<str>>(&mut self, key: &str, value: S) {
        unsafe {
            pg_sys::ExplainPropertyText(
                key.as_pg_cstr(),
                value.as_ref().as_pg_cstr(),
                self.state.as_ptr(),
            );
        }
    }

    /// Groups related properties in text and structured EXPLAIN formats.
    pub fn add_group(&mut self, key: &str, properties: impl FnOnce(&mut Self)) {
        let state = self.state.as_ptr();
        unsafe {
            pg_sys::ExplainOpenGroup(key.as_pg_cstr(), key.as_pg_cstr(), true, state);
            if (*state).format == pg_sys::ExplainFormat::EXPLAIN_FORMAT_TEXT {
                let header = format!(
                    "{:indent$}{key}:\n",
                    "",
                    indent = 2 * (*state).indent as usize
                );
                pg_sys::appendStringInfoString((*state).str_, header.as_pg_cstr());
                (*state).indent += 1;
            }
        }
        properties(self);
        unsafe {
            if (*state).format == pg_sys::ExplainFormat::EXPLAIN_FORMAT_TEXT {
                (*state).indent -= 1;
            }
            pg_sys::ExplainCloseGroup(key.as_pg_cstr(), key.as_pg_cstr(), true, state);
        }
    }

    pub fn add_unsigned_integer_group(
        &mut self,
        key: &str,
        total: u64,
        properties: impl FnOnce(&mut Self),
    ) {
        let state = self.state.as_ptr();
        if unsafe { (*state).format == pg_sys::ExplainFormat::EXPLAIN_FORMAT_TEXT } {
            self.add_unsigned_integer(key, total, None);
            unsafe { (*state).indent += 1 };
            properties(self);
            unsafe { (*state).indent -= 1 };
        } else {
            self.add_group(key, |explainer| {
                explainer.add_unsigned_integer("Total", total, None);
                properties(explainer);
            });
        }
    }

    pub fn add_unsigned_integer(&mut self, key: &str, value: u64, unit: Option<&str>) {
        unsafe {
            pg_sys::ExplainPropertyUInteger(
                key.as_pg_cstr(),
                unit.as_pg_cstr(),
                value,
                self.state.as_ptr(),
            );
        }
    }

    pub fn add_float(&mut self, key: &str, value: f64, digits: i32, unit: Option<&str>) {
        unsafe {
            pg_sys::ExplainPropertyFloat(
                key.as_pg_cstr(),
                unit.as_pg_cstr(),
                value,
                digits,
                self.state.as_ptr(),
            );
        }
    }

    pub fn add_bool(&mut self, key: &str, value: bool) {
        unsafe {
            pg_sys::ExplainPropertyBool(key.as_pg_cstr(), value, self.state.as_ptr());
        }
    }
}

// --- Vector search ---

/// A counter's name in a structured EXPLAIN format: `quantized_layer_0` is `Quantized Layer 0`.
fn title_case(name: &str) -> String {
    name.split('_')
        .map(|word| {
            let mut chars = word.chars();
            chars
                .next()
                .map(|first| first.to_uppercase().chain(chars).collect())
                .unwrap_or_default()
        })
        .collect::<Vec<String>>()
        .join(" ")
}

/// A counter's value in text format: counts as integers, work with one decimal, times in
/// milliseconds with one decimal.
fn text_value(value: ProbeValue) -> String {
    match value {
        ProbeValue::Count(count) => count.to_string(),
        ProbeValue::Work(work) => format!("{work:.1}"),
        ProbeValue::Nanos(nanos) => format!("{:.1}", nanos as f64 / 1e6),
    }
}

impl Explainer {
    /// Adds the `Vector Search` group: the filter plan of a filtered scan and, under ANALYZE, the
    /// summed probe counters, details under VERBOSE and times only when timing is on. `table`
    /// names the table on a node that scans several. Omitted when it would have no lines.
    pub fn add_vector_search(&mut self, table: Option<&str>, summary: &VectorScanSummary) {
        let mut probe = summary.probe.clone();
        if let Some(layers) = &summary.layers {
            probe.ensure_layers(layers.len());
        }
        let (verbose, timing) = (self.is_verbose(), self.is_timing());
        let fields: Vec<ProbeField> = if self.is_analyze() {
            probe
                .fields()
                .into_iter()
                .filter(|field| verbose || !field.detail)
                .filter(|field| timing || !matches!(field.value, ProbeValue::Nanos(_)))
                .collect()
        } else {
            Vec::new()
        };
        if summary.filtering.is_empty() && fields.is_empty() {
            return;
        }
        let schedule = summary.layers.as_ref().map(|layers| {
            let widths: Vec<String> = layers.iter().map(u8::to_string).collect();
            format!("[{}]", widths.join(","))
        });
        self.add_group("Vector Search", |explainer| {
            if let Some(table) = table {
                explainer.add_text("Table", table);
            }
            match summary.filtering.as_slice() {
                [] => {}
                [(label, _)] => explainer.add_text("Filtering", label),
                plans => {
                    let plans: Vec<String> = plans
                        .iter()
                        .map(|(label, tasks)| {
                            let noun = if *tasks == 1 { "task" } else { "tasks" };
                            format!("{label} ({tasks} {noun})")
                        })
                        .collect();
                    explainer.add_text("Filtering", plans.join(", "));
                }
            }
            for group in ProbeSummary::GROUPS {
                let group_fields: Vec<&ProbeField> =
                    fields.iter().filter(|field| field.group == group).collect();
                if group_fields.is_empty() {
                    continue;
                }
                let schedule = schedule
                    .as_deref()
                    .filter(|_| group == ProbeSummary::ROWS_SCORED);
                explainer.add_probe_group(group, schedule, &group_fields);
            }
        });
    }

    /// One counter group: a `name=value` line in text format, one property per counter otherwise.
    fn add_probe_group(&mut self, group: &str, schedule: Option<&str>, fields: &[&ProbeField]) {
        if self.is_text() {
            let mut parts: Vec<String> = schedule
                .map(|schedule| format!("layers={schedule}"))
                .into_iter()
                .collect();
            parts.extend(
                fields
                    .iter()
                    .map(|field| format!("{}={}", field.name, text_value(field.value))),
            );
            let mut line = parts.join(" ");
            if fields
                .iter()
                .any(|field| matches!(field.value, ProbeValue::Nanos(_)))
            {
                line.push_str(" ms");
            }
            self.add_text(group, line);
            return;
        }
        if let Some(schedule) = schedule {
            self.add_text(&format!("{group} Layers"), schedule);
        }
        for field in fields {
            let key = format!("{group} {}", title_case(&field.name));
            match field.value {
                ProbeValue::Count(count) => self.add_unsigned_integer(&key, count, None),
                ProbeValue::Work(work) => self.add_float(&key, work, 1, None),
                ProbeValue::Nanos(nanos) => self.add_float(&key, nanos as f64 / 1e6, 1, Some("ms")),
            }
        }
    }

    /// Adds immutable and mutable segment counts inside an open `Segments` group, and with `open`
    /// the cost of rebuilding mutable segments and of opening the reader; times only when timing
    /// is on.
    pub fn add_segment_kinds(&mut self, kinds: &SegmentKinds, open: Option<&OpenStats>) {
        self.add_kind_count("Immutable", &kinds.immutable);
        self.add_kind_count("Mutable", &kinds.mutable);
        let Some(open) = open else {
            return;
        };
        let timing = self.is_timing();
        if kinds.mutable.count > 0 || open.mutable_rebuilt + open.mutable_cached > 0 {
            let counts = [
                ("rebuilt", open.mutable_rebuilt),
                ("cached", open.mutable_cached),
                ("heap_fetches", open.rebuild_heap_fetches),
            ];
            self.add_counts_and_time(
                "Mutable Rebuild",
                &counts,
                timing.then_some(open.rebuild_ns),
            );
        }
        if timing {
            self.add_counts_and_time("Open", &[], Some(open.open_ns));
        }
    }

    /// Adds one table's segments inside an open `Segments` group of a node that scans several
    /// tables: included and pruned counts, immutable and mutable segments, and with `open` the
    /// cost of rebuilding mutable segments and of opening the table's index.
    pub fn add_table_segments(
        &mut self,
        table: &str,
        included: u64,
        pruned: u64,
        kinds: &SegmentKinds,
        open: Option<&OpenStats>,
    ) {
        let counts = [
            ("included", included),
            ("pruned", pruned),
            ("immutable", kinds.immutable.count),
            ("mutable", kinds.mutable.count),
        ];
        self.add_counts_and_time(table, &counts, None);
        let Some(open) = open else {
            return;
        };
        let timing = self.is_timing();
        if kinds.mutable.count > 0 || open.mutable_rebuilt + open.mutable_cached > 0 {
            let counts = [
                ("rebuilt", open.mutable_rebuilt),
                ("cached", open.mutable_cached),
                ("heap_fetches", open.rebuild_heap_fetches),
            ];
            self.add_counts_and_time(
                &format!("{table} Mutable Rebuild"),
                &counts,
                timing.then_some(open.rebuild_ns),
            );
        }
        if timing {
            self.add_counts_and_time(&format!("{table} Open"), &[], Some(open.open_ns));
        }
    }

    /// One line of `name=value` counts and an optional time in text format, one property per
    /// value otherwise.
    fn add_counts_and_time(&mut self, key: &str, counts: &[(&str, u64)], nanos: Option<u64>) {
        let millis = nanos.map(|nanos| nanos as f64 / 1e6);
        if self.is_text() {
            let mut parts: Vec<String> = counts
                .iter()
                .map(|(name, value)| format!("{name}={value}"))
                .collect();
            if let Some(millis) = millis {
                parts.push(format!("time={millis:.1} ms"));
            }
            self.add_text(key, parts.join(" "));
            return;
        }
        for (name, value) in counts {
            self.add_unsigned_integer(&format!("{key} {}", title_case(name)), *value, None);
        }
        if let Some(millis) = millis {
            self.add_float(&format!("{key} Time"), millis, 1, Some("ms"));
        }
    }

    fn add_kind_count(&mut self, kind: &str, count: &KindCount) {
        let values = [
            ("count", count.count),
            ("docs", count.docs),
            ("min", count.min),
            ("max", count.max),
        ];
        if self.is_text() {
            let line: Vec<String> = values
                .iter()
                .map(|(name, value)| format!("{name}={value}"))
                .collect();
            self.add_text(kind, line.join(" "));
        } else {
            for (name, value) in values {
                self.add_unsigned_integer(&format!("{kind} {}", title_case(name)), value, None);
            }
        }
    }
}
