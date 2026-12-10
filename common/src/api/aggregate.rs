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
#![allow(unsafe_op_in_unsafe_fn)]

use std::num::NonZeroU64;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use pgrx::{FromDatum, JsonB};
use serde::{Deserialize, Serialize};

use crate::nodecast;
use crate::postgres::utils::lookup_pdb_function;

/// Get the OID of the pdb.agg_fn() placeholder function
/// Returns InvalidOid if the function doesn't exist yet (e.g., during extension creation)
pub fn agg_fn_oid() -> pgrx::pg_sys::Oid {
    lookup_pdb_function("agg_fn", &[pgrx::pg_sys::TEXTOID])
}

/// Get the OID of the pdb.combine_agg(jsonb) aggregate function.
/// Returns InvalidOid if the function doesn't exist yet (e.g., during extension creation).
pub fn combine_agg_funcoid() -> pgrx::pg_sys::Oid {
    lookup_pdb_function("combine_agg", &[pgrx::pg_sys::JSONBOID])
}

/// True when `funcoid` is `pdb.combine_agg(jsonb)`.
pub fn is_combine_agg_funcoid(funcoid: u32) -> bool {
    let oid = combine_agg_funcoid().to_u32();
    oid != pgrx::pg_sys::InvalidOid.to_u32() && funcoid == oid
}

/// Get the OID of the pdb.agg() aggregate function
/// Returns InvalidOid if the function doesn't exist yet (e.g., during extension creation)
pub fn agg_funcoid() -> pgrx::pg_sys::Oid {
    lookup_pdb_function("agg", &[pgrx::pg_sys::JSONBOID])
}

/// Get the OID of the deprecated pdb.agg(jsonb, bool) aggregate function
/// Returns InvalidOid if the function doesn't exist yet (e.g., during extension creation)
fn agg_with_solve_mvcc_funcoid() -> pgrx::pg_sys::Oid {
    lookup_pdb_function("agg", &[pgrx::pg_sys::JSONBOID, pgrx::pg_sys::BOOLOID])
}

/// Get the OID of the pdb.agg(jsonb, text) aggregate function with the `visibility` parameter
/// Returns InvalidOid if the function doesn't exist yet (e.g., during extension creation)
fn agg_with_visibility_funcoid() -> pgrx::pg_sys::Oid {
    lookup_pdb_function("agg", &[pgrx::pg_sys::JSONBOID, pgrx::pg_sys::TEXTOID])
}

/// The OIDs of every `pdb.agg()` overload: the one-argument form, the deprecated
/// `(jsonb, bool)` form, and the `(jsonb, text)` form.
///
/// Each entry is a catalog lookup, so hoist this out of any loop that walks an
/// expression tree rather than calling `is_agg_funcoid` per node.
pub fn agg_funcoids() -> [u32; 3] {
    [
        agg_funcoid().to_u32(),
        agg_with_solve_mvcc_funcoid().to_u32(),
        agg_with_visibility_funcoid().to_u32(),
    ]
}

/// True for any `pdb.agg()` overload. Convenient for a one-off check; use
/// `agg_funcoids()` when the check is inside a tree walk.
pub fn is_agg_funcoid(aggfnoid: u32) -> bool {
    agg_funcoids().contains(&aggfnoid)
}

/// Decode the visibility argument of a `pdb.agg()` call.
///
/// `second_arg` is the second argument's expression, or `None` for the one-argument
/// overload. A non-`Const` or NULL argument, and any overload without a visibility
/// argument, yield the default: an undecodable mode must not silently downgrade
/// accuracy.
///
/// # Safety
/// The caller must ensure `second_arg`, when present, is a valid `Node` pointer.
pub unsafe fn visibility_from_agg_arg(
    aggfnoid: u32,
    second_arg: Option<*mut pgrx::pg_sys::Node>,
) -> MvccVisibility {
    let Some(const_node) = second_arg.and_then(|node| nodecast!(Const, node)) else {
        return MvccVisibility::default();
    };

    if aggfnoid == agg_with_solve_mvcc_funcoid().to_u32() {
        if extract_solve_mvcc_from_const(const_node) {
            MvccVisibility::Transaction
        } else {
            MvccVisibility::Raw
        }
    } else if aggfnoid == agg_with_visibility_funcoid().to_u32() {
        extract_visibility_from_const(const_node)
    } else {
        MvccVisibility::default()
    }
}

/// A `pdb.agg()` call as written: its Tantivy spec, its visibility, and its
/// count limit. The `"track_total_hits"` key is ParadeDB's, so it is held here and is not
/// part of `spec`.
#[derive(Debug, Clone, PartialEq)]
pub struct PdbAggSpec {
    pub spec: serde_json::Value,
    pub visibility: MvccVisibility,
    pub count_limit: Option<CountLimit>,
}

impl PdbAggSpec {
    /// The spec as the user wrote it, for EXPLAIN and error text.
    pub fn written(&self) -> serde_json::Value {
        CountLimit::written(&self.spec, self.count_limit)
    }
}

/// The parts of a `pdb.agg()` call, or `None` when the spec is not
/// a non-null constant. Field validation and the plan shape both need the spec at
/// plan time, so a parameter cannot stand in for it.
///
/// # Safety
/// The caller must ensure `spec_arg` and `visibility_arg`, when present, are valid
/// `Node` pointers.
pub unsafe fn pdb_agg_spec(
    aggfnoid: u32,
    spec_arg: *mut pgrx::pg_sys::Node,
    visibility_arg: Option<*mut pgrx::pg_sys::Node>,
) -> Option<PdbAggSpec> {
    let const_node = nodecast!(Const, spec_arg)?;
    let mut spec = JsonB::from_datum((*const_node).constvalue, (*const_node).constisnull)?.0;
    let count_limit =
        CountLimit::try_take(&mut spec).unwrap_or_else(|reason| pgrx::error!("{reason}"));
    Some(PdbAggSpec {
        spec,
        visibility: visibility_from_agg_arg(aggfnoid, visibility_arg),
        count_limit,
    })
}

/// A cap on a `pdb.agg()` count, written as a top-level `"track_total_hits"` beside `filter`
/// or `value_count`: `{"filter": "*", "track_total_hits": 1000}`.
///
/// A capped count reports at most the limit and adds a `relation`: `"eq"` when
/// the number is exact, `"gte"` when more rows matched than the limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CountLimit(NonZeroU64);

impl CountLimit {
    const KEY: &'static str = "track_total_hits";

    /// What a planner answers a capped count under a `GROUP BY`: the key caps
    /// the one total of a query, as it does in Elasticsearch.
    pub const WITH_GROUP_BY: &'static str =
        "\"track_total_hits\" is not supported with GROUP BY: it caps the single count of a query";
    /// The aggregations whose result is a single count.
    const COUNTS: [&'static str; 2] = ["filter", "value_count"];

    pub fn get(self) -> u64 {
        self.0.get()
    }

    /// How many rows a scan has to count before the result can only be `"gte"`.
    pub fn rows_needed(self) -> u64 {
        self.get().saturating_add(1)
    }

    /// Removes the limit from `spec` and returns it. `spec` is left as Tantivy
    /// expects it.
    ///
    /// Kept free of `pgrx::error!` for the reason given on
    /// [`MvccVisibility::try_from_sql_value`].
    pub fn try_take(spec: &mut serde_json::Value) -> Result<Option<Self>, String> {
        let Some(node) = spec.as_object_mut() else {
            return Ok(None);
        };
        for (name, body) in node.iter() {
            if name == "aggs" || name == "aggregations" {
                if Self::appears_in(body) {
                    return Err(format!(
                        "pdb.agg() \"{}\" is only supported on the outermost aggregation",
                        Self::KEY
                    ));
                }
            } else if Self::COUNTS.contains(&name.as_str()) && body.get(Self::KEY).is_some() {
                return Err(format!(
                    "pdb.agg() \"{key}\" belongs beside \"{name}\", not inside it: \
                     {{\"{name}\": ..., \"{key}\": 1000}}",
                    key = Self::KEY
                ));
            }
        }
        let Some(value) = node.remove(Self::KEY) else {
            return Ok(None);
        };
        let is_bare_count = node.len() == 1
            && node
                .keys()
                .all(|name| Self::COUNTS.contains(&name.as_str()));
        if !is_bare_count {
            return Err(format!(
                "pdb.agg() \"{}\" is only supported with \"filter\" or \"value_count\", \
                 without nested aggregations",
                Self::KEY
            ));
        }
        // `true` asks for the exact count, which is what a count without the
        // key returns.
        if value == serde_json::Value::Bool(true) {
            return Ok(None);
        }
        let limit = value.as_u64().and_then(NonZeroU64::new).ok_or_else(|| {
            format!(
                "pdb.agg() \"{}\" must be a positive integer or true, got {value}",
                Self::KEY
            )
        })?;
        Ok(Some(Self(limit)))
    }

    /// True when a `"track_total_hits"` is written anywhere under `aggs`, a map of named
    /// aggregations.
    fn appears_in(aggs: &serde_json::Value) -> bool {
        let Some(aggs) = aggs.as_object() else {
            return false;
        };
        aggs.values().filter_map(|agg| agg.as_object()).any(|node| {
            node.iter().any(|(name, body)| {
                name == Self::KEY
                    || ((name == "aggs" || name == "aggregations") && Self::appears_in(body))
            })
        })
    }

    /// `spec` with `limit` written back beside the aggregation.
    pub fn written(spec: &serde_json::Value, limit: Option<Self>) -> serde_json::Value {
        let mut written = spec.clone();
        if let (Some(limit), Some(node)) = (limit, written.as_object_mut()) {
            node.insert(Self::KEY.to_string(), limit.get().into());
        }
        written
    }

    /// Caps a finished count and records whether it is exact. `result` is the
    /// JSON of a `filter` (`doc_count`) or of a `value_count` (`value`); any
    /// other shape, such as the null of an empty result, is left alone.
    pub fn apply(self, result: &mut serde_json::Value) {
        let Some(result) = result.as_object_mut() else {
            return;
        };
        let limit = self.get();
        let exceeded = if let Some(count) = result.get("doc_count").and_then(|v| v.as_u64()) {
            if count > limit {
                result.insert("doc_count".to_string(), limit.into());
            }
            count > limit
        } else if let Some(count) = result.get("value").and_then(|v| v.as_f64()) {
            if count > limit as f64 {
                result.insert("value".to_string(), (limit as f64).into());
            }
            count > limit as f64
        } else {
            return;
        };
        let relation = if exceeded { "gte" } else { "eq" };
        result.insert("relation".to_string(), relation.into());
    }
}

/// Extract solve_mvcc boolean from a Const node.
/// Returns true (MVCC enabled) if the value can't be extracted or is null.
fn extract_solve_mvcc_from_const(const_node: *mut pgrx::pg_sys::Const) -> bool {
    if const_node.is_null() || unsafe { (*const_node).constisnull } {
        return true;
    }
    let bool_datum = unsafe { (*const_node).constvalue };
    unsafe { pgrx::FromDatum::from_datum(bool_datum, false) }.unwrap_or(true)
}

/// Extract a `visibility` mode from a `text` Const node. A NULL or undecodable
/// value yields the default; an unrecognized string is an error.
fn extract_visibility_from_const(const_node: *mut pgrx::pg_sys::Const) -> MvccVisibility {
    if const_node.is_null() || unsafe { (*const_node).constisnull } {
        return MvccVisibility::default();
    }
    let datum = unsafe { (*const_node).constvalue };
    match unsafe { <String as pgrx::FromDatum>::from_datum(datum, false) } {
        Some(value) => MvccVisibility::from_sql_value(&value),
        None => MvccVisibility::default(),
    }
}

/// Controls transaction visibility filtering for aggregate computations.
///
/// Aggregates read the index rather than the heap, so an index entry for a row that
/// is dead or invisible to the current snapshot is only excluded if it is checked
/// against the heap. This enum decides whether that check runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum MvccVisibility {
    /// Apply visibility checking, so aggregates count only rows visible to the
    /// current transaction. The default, and the only mode that matches vanilla
    /// Postgres semantics.
    #[default]
    Transaction,
    /// Skip visibility checking and aggregate raw index data. Faster, and
    /// approximate whenever the index holds entries for rows the transaction
    /// cannot see.
    Raw,
    /// Apply visibility checking only when the query's estimated matching row
    /// count is below `paradedb.visibility_threshold`. Resolved per execution,
    /// not per plan.
    Threshold,
}

impl MvccVisibility {
    /// Parse a SQL-level `visibility` value (case-insensitive), or `None` when the
    /// value is not one of the recognized spellings.
    ///
    /// The legacy `solve_mvcc` spellings are accepted as aliases so that queries
    /// written against the old parameter keep working.
    ///
    /// Kept free of `pgrx::error!` so it stays a pure function. Reporting the error
    /// is `from_sql_value`'s job: a unit test that reached the reporting path would
    /// pull Postgres's `ereport` symbols into the test binary, which does not link
    /// on Linux.
    pub fn try_from_sql_value(value: &str) -> Option<Self> {
        Some(match value.trim().to_lowercase().as_str() {
            // The boolean spellings are the ones Postgres itself accepts for a
            // `boolean` input, since this value used to be one.
            "transaction" | "true" | "t" | "yes" | "y" | "on" | "1" | "enabled" | "always" => {
                MvccVisibility::Transaction
            }
            "raw" | "false" | "f" | "no" | "n" | "off" | "0" | "disabled" | "never" => {
                MvccVisibility::Raw
            }
            "threshold" | "estimated" => MvccVisibility::Threshold,
            _ => return None,
        })
    }

    /// Parse a SQL-level `visibility` value, erroring on an unrecognized one rather
    /// than guessing. Guessing wrong either costs accuracy silently or costs the
    /// performance the caller asked for.
    pub fn from_sql_value(value: &str) -> Self {
        Self::try_from_sql_value(value).unwrap_or_else(|| {
            pgrx::error!(
                "unrecognized visibility mode '{value}'. \
                 Valid values: 'transaction' (default), 'raw', 'threshold'."
            )
        })
    }

    /// The single visibility a query runs under, given every `pdb.agg()` setting in
    /// it. Two different settings are an error even when one of them came from an
    /// omitted argument, since an omitted argument is indistinguishable from an
    /// explicit `'transaction'` by the time it is seen here.
    pub fn resolve_shared(settings: impl Iterator<Item = MvccVisibility>) -> MvccVisibility {
        let mut resolved: Option<MvccVisibility> = None;
        for visibility in settings {
            match resolved {
                None => resolved = Some(visibility),
                Some(previous) if previous == visibility => {}
                Some(previous) => pgrx::error!(
                    "pdb.agg() calls have contradicting visibility settings: \
                     '{}' and '{}'. All pdb.agg() calls in a query must use the same \
                     visibility value, and omitting the argument selects '{}'.",
                    previous.as_sql_value(),
                    visibility.as_sql_value(),
                    MvccVisibility::default().as_sql_value()
                ),
            }
        }
        resolved.unwrap_or_default()
    }

    /// The canonical SQL spelling, for error and deprecation messages.
    pub fn as_sql_value(&self) -> &'static str {
        match self {
            MvccVisibility::Transaction => "transaction",
            MvccVisibility::Raw => "raw",
            MvccVisibility::Threshold => "threshold",
        }
    }
}

/// What each capped count of a query has collected, against the rows that
/// settle it. The counter adds to the totals, and the scan that feeds it
/// stops once [`Self::all_reached`]: nothing more can change a capped result.
///
/// Clones share the totals. They are private to the process unless built
/// with [`Self::shared`], which lets the participants of a parallel query
/// stop together.
#[derive(Debug, Clone)]
pub struct CountTotals {
    totals: Totals,
    /// The rows that settle each count: one more than its limit.
    rows_needed: Arc<[u64]>,
}

#[derive(Debug, Clone)]
enum Totals {
    Local(Arc<[AtomicU64]>),
    Shared(SharedTotals),
}

/// Room for the totals of a query in memory its participants share.
#[derive(Debug, Clone, Copy)]
pub struct SharedTotals {
    totals: *const AtomicU64,
    len: usize,
}

// SAFETY: the totals are only read and written through their atomics, and
// `SharedTotals::over` has its caller keep them mapped: a parallel aggregate
// uses them on the main thread while its parallel context is alive, and a
// distributed join reaches them off it under a `DsmLease`.
unsafe impl Send for SharedTotals {}
unsafe impl Sync for SharedTotals {}

impl SharedTotals {
    /// How many `u64`s to reserve for `counts` totals. Never zero, so that
    /// the region exists for a query without capped counts too.
    pub fn len_for(counts: usize) -> usize {
        counts.max(1)
    }

    /// True when the region has room for `counts` totals.
    pub fn holds(&self, counts: usize) -> bool {
        counts <= self.len
    }

    /// # Safety
    ///
    /// `totals` must stay mapped for as long as a [`CountTotals`] over it is
    /// used, and every participant must reach it through this type alone.
    pub unsafe fn over(totals: &mut [u64]) -> Self {
        Self {
            // `AtomicU64` has the layout of `u64`.
            totals: totals.as_mut_ptr().cast(),
            len: totals.len(),
        }
    }
}

impl CountTotals {
    /// Totals of this process alone, for counts settled by `rows_needed` rows
    /// each.
    pub fn local(rows_needed: impl Into<Arc<[u64]>>) -> Self {
        let rows_needed = rows_needed.into();
        Self {
            totals: Totals::Local(rows_needed.iter().map(|_| AtomicU64::new(0)).collect()),
            rows_needed,
        }
    }

    /// Totals kept in `shared`, which every participant of the query builds
    /// its own `CountTotals` over.
    pub fn shared(shared: SharedTotals, rows_needed: impl Into<Arc<[u64]>>) -> Self {
        let rows_needed = rows_needed.into();
        assert!(
            rows_needed.len() <= shared.len,
            "{} totals reserved for {} capped counts",
            shared.len,
            rows_needed.len()
        );
        Self {
            totals: Totals::Shared(shared),
            rows_needed,
        }
    }

    fn totals(&self) -> &[AtomicU64] {
        match &self.totals {
            Totals::Local(totals) => totals,
            // SAFETY: mapped and atomic-only, see `SharedTotals::over`.
            Totals::Shared(shared) => unsafe {
                std::slice::from_raw_parts(shared.totals, self.rows_needed.len())
            },
        }
    }

    /// Adds `collected` rows to the total of the `count`th count.
    pub fn add(&self, count: usize, collected: u64) {
        self.totals()[count].fetch_add(collected, Ordering::Relaxed);
    }

    /// True once every count has the rows that settle it. Never true without
    /// counts: there is then nothing to settle a result early.
    pub fn all_reached(&self) -> bool {
        !self.rows_needed.is_empty()
            && self
                .totals()
                .iter()
                .zip(self.rows_needed.iter())
                .all(|(total, rows_needed)| total.load(Ordering::Relaxed) >= *rows_needed)
    }
}

impl tantivy::aggregation::SharedCounts for CountTotals {
    fn add(&self, count: usize, collected: u64) {
        CountTotals::add(self, count, collected);
    }
}

#[cfg(test)]
mod count_totals_tests {
    use super::*;

    #[test]
    fn reached_once_every_count_has_its_rows() {
        let totals = CountTotals::local(vec![3, 1]);
        assert!(!totals.all_reached());
        totals.add(0, 5);
        assert!(!totals.all_reached());
        totals.add(1, 1);
        assert!(totals.all_reached());
    }

    #[test]
    fn clones_share_their_totals() {
        let totals = CountTotals::local(vec![2]);
        let clone = totals.clone();
        clone.add(0, 1);
        totals.add(0, 1);
        assert!(clone.all_reached());
    }

    #[test]
    fn participants_share_totals_kept_in_shared_memory() {
        let mut region = vec![0u64; SharedTotals::len_for(2)];
        let shared = unsafe { SharedTotals::over(&mut region) };
        let leader = CountTotals::shared(shared, vec![2, 2]);
        let worker = CountTotals::shared(shared, vec![2, 2]);
        leader.add(0, 1);
        worker.add(0, 1);
        worker.add(1, 2);
        assert!(leader.all_reached());
    }

    #[test]
    fn a_region_holds_no_more_totals_than_it_reserved() {
        let mut region = vec![0u64; SharedTotals::len_for(0)];
        let shared = unsafe { SharedTotals::over(&mut region) };
        assert!(shared.holds(1));
        assert!(!shared.holds(2));
    }

    #[test]
    fn never_reached_without_counts() {
        assert!(!CountTotals::local(Vec::new()).all_reached());
    }
}

#[cfg(test)]
mod count_limit_tests {
    use super::CountLimit;
    use serde_json::json;

    fn take(mut spec: serde_json::Value) -> (Result<Option<u64>, String>, serde_json::Value) {
        let limit = CountLimit::try_take(&mut spec).map(|limit| limit.map(CountLimit::get));
        (limit, spec)
    }

    #[test]
    fn takes_the_limit_and_leaves_a_tantivy_spec() {
        let (limit, spec) = take(json!({"filter": "*", "track_total_hits": 1000}));
        assert_eq!(limit, Ok(Some(1000)));
        assert_eq!(spec, json!({"filter": "*"}));

        let (limit, spec) = take(json!({"value_count": {"field": "id"}, "track_total_hits": 1}));
        assert_eq!(limit, Ok(Some(1)));
        assert_eq!(spec, json!({"value_count": {"field": "id"}}));
    }

    #[test]
    fn a_spec_without_a_limit_is_untouched() {
        for spec in [
            json!({"filter": "*"}),
            json!({"terms": {"field": "brand"}, "aggs": {"n": {"value_count": {"field": "id"}}}}),
            json!("not an object"),
        ] {
            assert_eq!(take(spec.clone()), (Ok(None), spec));
        }
    }

    #[test]
    fn true_counts_every_row() {
        let (limit, spec) = take(json!({"filter": "*", "track_total_hits": true}));
        assert_eq!(limit, Ok(None));
        assert_eq!(spec, json!({"filter": "*"}));
    }

    #[test]
    fn rejects_limits_that_are_not_positive_integers() {
        for limit in [
            json!(0),
            json!(-1),
            json!(1.5),
            json!("many"),
            json!(null),
            json!(false),
        ] {
            let (result, _) = take(json!({"filter": "*", "track_total_hits": limit}));
            assert!(result.is_err(), "{limit} should be rejected");
        }
    }

    #[test]
    fn rejects_a_limit_on_anything_but_a_bare_count() {
        for spec in [
            json!({"terms": {"field": "brand"}, "track_total_hits": 10}),
            json!({"avg": {"field": "price"}, "track_total_hits": 10}),
            json!({"filter": "*", "aggs": {"a": {"avg": {"field": "price"}}}, "track_total_hits": 10}),
            json!({"track_total_hits": 10}),
        ] {
            assert!(take(spec.clone()).0.is_err(), "{spec} should be rejected");
        }
    }

    #[test]
    fn rejects_a_misplaced_limit() {
        for spec in [
            json!({"value_count": {"field": "id", "track_total_hits": 10}}),
            json!({"terms": {"field": "brand"}, "aggs": {"n": {"filter": "*", "track_total_hits": 10}}}),
            json!({"terms": {"field": "b"}, "aggs": {"t": {"terms": {"field": "c"},
                "aggs": {"n": {"filter": "*", "track_total_hits": 10}}}}}),
        ] {
            assert!(take(spec.clone()).0.is_err(), "{spec} should be rejected");
        }
    }

    #[test]
    fn written_puts_the_limit_back() {
        let written = json!({"filter": "*", "track_total_hits": 1000});
        let mut spec = written.clone();
        let limit = CountLimit::try_take(&mut spec).unwrap();
        assert_eq!(CountLimit::written(&spec, limit), written);
        assert_eq!(CountLimit::written(&spec, None), spec);
    }

    fn apply(limit: u64, mut result: serde_json::Value) -> serde_json::Value {
        let mut spec = json!({"filter": "*", "track_total_hits": limit});
        CountLimit::try_take(&mut spec)
            .unwrap()
            .unwrap()
            .apply(&mut result);
        result
    }

    #[test]
    fn caps_only_counts_above_the_limit() {
        assert_eq!(
            apply(1000, json!({"doc_count": 6000})),
            json!({"doc_count": 1000, "relation": "gte"})
        );
        assert_eq!(
            apply(40, json!({"doc_count": 41})),
            json!({"doc_count": 40, "relation": "gte"})
        );
        assert_eq!(
            apply(40, json!({"doc_count": 40})),
            json!({"doc_count": 40, "relation": "eq"})
        );
        assert_eq!(
            apply(40, json!({"doc_count": 0})),
            json!({"doc_count": 0, "relation": "eq"})
        );
        assert_eq!(
            apply(1000, json!({"value": 6000.0})),
            json!({"value": 1000.0, "relation": "gte"})
        );
        assert_eq!(
            apply(1000, json!({"value": 40.0})),
            json!({"value": 40.0, "relation": "eq"})
        );
    }

    #[test]
    fn leaves_results_that_are_not_counts() {
        for result in [json!(null), json!({"value": null}), json!({"buckets": []})] {
            assert_eq!(apply(10, result.clone()), result);
        }
    }

    #[test]
    fn rows_needed_is_one_past_the_limit() {
        let mut spec = json!({"filter": "*", "track_total_hits": 1000});
        let limit = CountLimit::try_take(&mut spec).unwrap().unwrap();
        assert_eq!(limit.rows_needed(), 1001);
        let mut spec = json!({"filter": "*", "track_total_hits": u64::MAX});
        let limit = CountLimit::try_take(&mut spec).unwrap().unwrap();
        assert_eq!(limit.rows_needed(), u64::MAX);
    }
}

#[cfg(test)]
mod tests {
    use super::MvccVisibility;

    #[test]
    fn parses_canonical_visibility_values() {
        assert_eq!(
            MvccVisibility::try_from_sql_value("transaction"),
            Some(MvccVisibility::Transaction)
        );
        assert_eq!(
            MvccVisibility::try_from_sql_value("raw"),
            Some(MvccVisibility::Raw)
        );
        assert_eq!(
            MvccVisibility::try_from_sql_value("threshold"),
            Some(MvccVisibility::Threshold)
        );
    }

    #[test]
    fn parses_legacy_solve_mvcc_spellings() {
        for value in ["true", "t", "yes", "y", "on", "1", "enabled", "always"] {
            assert_eq!(
                MvccVisibility::try_from_sql_value(value),
                Some(MvccVisibility::Transaction),
                "{value} should map to transaction"
            );
        }
        for value in ["false", "f", "no", "n", "off", "0", "disabled", "never"] {
            assert_eq!(
                MvccVisibility::try_from_sql_value(value),
                Some(MvccVisibility::Raw),
                "{value} should map to raw"
            );
        }
        assert_eq!(
            MvccVisibility::try_from_sql_value("estimated"),
            Some(MvccVisibility::Threshold)
        );
    }

    #[test]
    fn parsing_ignores_case_and_surrounding_whitespace() {
        assert_eq!(
            MvccVisibility::try_from_sql_value("  ThReSHoLd \t"),
            Some(MvccVisibility::Threshold)
        );
        assert_eq!(
            MvccVisibility::try_from_sql_value("RAW"),
            Some(MvccVisibility::Raw)
        );
    }

    #[test]
    fn rejects_unrecognized_values() {
        for value in ["nonsense", "", "  ", "transactional", "rawish", "10000"] {
            assert_eq!(
                MvccVisibility::try_from_sql_value(value),
                None,
                "{value:?} should not parse"
            );
        }
    }

    #[test]
    fn transaction_is_the_default() {
        assert_eq!(MvccVisibility::default(), MvccVisibility::Transaction);
    }

    #[test]
    fn sql_values_round_trip() {
        for visibility in [
            MvccVisibility::Transaction,
            MvccVisibility::Raw,
            MvccVisibility::Threshold,
        ] {
            assert_eq!(
                MvccVisibility::try_from_sql_value(visibility.as_sql_value()),
                Some(visibility)
            );
        }
    }
}
