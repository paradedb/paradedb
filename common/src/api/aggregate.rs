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

use pgrx::{FromDatum, JsonB};
use serde::{Deserialize, Serialize};
use tantivy::aggregation::agg_req::{Aggregation, AggregationVariants};
use tantivy::aggregation::metric::RowCountAggregation;

use crate::nodecast;
use crate::postgres::customscan::parameterized_value::ParameterizedValue;
use crate::postgres::utils::lookup_pdb_function;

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

/// The visibility argument of a `pdb.agg()` call: a value known when the query
/// is planned, or a query parameter whose value each execution brings.
pub type AggVisibility = ParameterizedValue<MvccVisibility>;

impl AggVisibility {
    /// The visibility of this execution, with a query parameter read from `estate`.
    pub fn at_execution(&self, estate: *mut pgrx::pg_sys::EState) -> MvccVisibility {
        self.resolve(estate)
            .expect("pdb.agg() visibility must be resolvable from EState (param missing)")
    }

    /// The one setting that the `pdb.agg()` calls of a query share, from those
    /// known when it is planned. A query parameter has no value yet and is left
    /// out: [`Self::shared_at_execution`] compares it.
    pub fn shared_when_planned<'a>(settings: impl Iterator<Item = &'a Self>) -> MvccVisibility {
        MvccVisibility::resolve_shared(settings.filter_map(|s| s.static_value().copied()))
    }

    /// The one setting that the `pdb.agg()` calls of a query share for this
    /// execution, with query parameters read from `estate`. Takes the spec of each
    /// call beside its setting, and errors if the spec does not support the setting.
    pub fn shared_at_execution<'a>(
        calls: impl Iterator<Item = (&'a serde_json::Value, &'a Self)>,
        estate: *mut pgrx::pg_sys::EState,
    ) -> MvccVisibility {
        MvccVisibility::resolve_shared(calls.map(|(spec, setting)| {
            let visibility = setting.at_execution(estate);
            CountLimit::check_visibility(spec, visibility);
            visibility
        }))
    }
}

/// Decode the visibility argument of a `pdb.agg()` call.
///
/// `second_arg` is the second argument's expression, or `None` for the one-argument
/// overload. A NULL argument, and any overload without a visibility argument, yield
/// the default: an undecodable mode must not silently downgrade accuracy. An argument
/// that does not fold to a constant and is not a query parameter is an error.
///
/// # Safety
/// The caller must ensure `second_arg`, when present, is a valid `Node` pointer.
pub unsafe fn visibility_from_agg_arg(
    aggfnoid: u32,
    second_arg: Option<*mut pgrx::pg_sys::Node>,
) -> AggVisibility {
    let default = AggVisibility::Static(MvccVisibility::default());
    let Some(arg) = second_arg else {
        return default;
    };
    // What follows the spec of the one-argument overload is an ORDER BY expression.
    if aggfnoid == agg_funcoid().to_u32() {
        return default;
    }
    // The window form is read from the parse tree, before Postgres folds constants.
    let arg = pgrx::pg_sys::eval_const_expressions(std::ptr::null_mut(), arg);
    AggVisibility::from_bare_node(arg).unwrap_or_else(|| {
        pgrx::error!("pdb.agg() visibility must be a constant or a bare query parameter such as $1")
    })
}

/// The spec and visibility of a `pdb.agg()` call, or `None` when the spec is not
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
) -> Option<(serde_json::Value, AggVisibility)> {
    let const_node = nodecast!(Const, spec_arg)?;
    let spec = JsonB::from_datum((*const_node).constvalue, (*const_node).constisnull)?.0;
    let visibility = visibility_from_agg_arg(aggfnoid, visibility_arg);
    // A parameter has no value yet: `AggVisibility::shared_at_execution` checks it.
    if let Some(known) = visibility.static_value() {
        CountLimit::check_visibility(&spec, *known);
    }
    // An empty index has no segment collector to check the interval.
    if (spec.get("histogram").is_some()
        || spec.get("date_histogram").is_some()
        || spec.get("aggs").is_some())
        && let Ok(request) = Aggregation::deserialize(&spec)
    {
        check_histogram_intervals(&request);
    }
    Some((spec, visibility))
}

fn check_histogram_intervals(request: &Aggregation) {
    let invalid = match &request.agg {
        AggregationVariants::Histogram(histogram) if histogram.interval <= 0.0 => {
            Some(("histogram", "interval", &histogram.field))
        }
        AggregationVariants::DateHistogram(date)
            if date
                .fixed_interval
                .as_deref()
                .is_some_and(|value| value.starts_with('-'))
                || date
                    .to_histogram_req()
                    .is_ok_and(|histogram| histogram.interval <= 0.0) =>
        {
            Some(("date_histogram", "fixed_interval", &date.field))
        }
        _ => None,
    };
    if let Some((kind, option, field)) = invalid {
        pgrx::ereport!(
            ERROR,
            pgrx::PgSqlErrorCode::ERRCODE_INVALID_PARAMETER_VALUE,
            format!("{kind} on field '{field}' requires a positive {option}")
        );
    }
    for child in request.sub_aggregation.values() {
        check_histogram_intervals(child);
    }
}

/// A `{"count": {"up_to": 1000}}` at the top of a `pdb.agg()` spec: Tantivy's
/// count of rows that is exact up to its limit.
#[derive(Clone, Copy)]
pub struct CountLimit(RowCountAggregation);

impl CountLimit {
    /// What a planner answers a capped count under a `GROUP BY`.
    pub const WITH_GROUP_BY: &'static str = "`count` is not supported with GROUP BY: for a count per group, nest it under `terms` \
         in the pdb.agg() spec";

    /// The count `spec` asks for, if that is what it is. A spec Tantivy does
    /// not accept has none: whoever runs it reports why.
    pub fn of(spec: &serde_json::Value) -> Option<Self> {
        let AggregationVariants::RowCount(count) = Aggregation::deserialize(spec).ok()?.agg else {
            return None;
        };
        Some(Self(count))
    }

    /// True when `spec` holds a count anywhere, the top or under a bucket.
    fn is_in(spec: &serde_json::Value) -> bool {
        fn holds_a_count(request: &Aggregation) -> bool {
            matches!(request.agg, AggregationVariants::RowCount(_))
                || request.sub_aggregation.values().any(holds_a_count)
        }
        Aggregation::deserialize(spec).is_ok_and(|request| holds_a_count(&request))
    }

    /// Refuses a count in `spec` under a visibility other than the default:
    /// `"eq"` and `"gte"` are claims about the rows the transaction can see.
    fn check_visibility(spec: &serde_json::Value, visibility: MvccVisibility) {
        if visibility != MvccVisibility::Transaction && Self::is_in(spec) {
            pgrx::error!(
                "pdb.agg() `count` only supports visibility '{}'",
                MvccVisibility::Transaction.as_sql_value()
            );
        }
    }

    /// The result of a count over no rows.
    pub fn result_of_no_rows(self) -> serde_json::Value {
        serde_json::to_value(self.0.result(0)).expect("a count result is plain JSON")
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

/// The boolean of the deprecated `solve_mvcc` overload, or the name of a mode.
/// NULL is the default.
impl FromDatum for MvccVisibility {
    unsafe fn from_polymorphic_datum(
        datum: pgrx::pg_sys::Datum,
        is_null: bool,
        typoid: pgrx::pg_sys::Oid,
    ) -> Option<Self> {
        if is_null {
            return Some(Self::default());
        }
        // A value read as a type it is not can crash the backend. `try_from_datum`
        // also accepts a type that PostgreSQL only relabels: a domain, or `citext`.
        if let Ok(mode) = String::try_from_datum(datum, false, typoid) {
            return Some(Self::from_sql_value(&mode?));
        }
        match bool::try_from_datum(datum, false, typoid) {
            Ok(solve_mvcc) => Some(match solve_mvcc? {
                true => Self::Transaction,
                false => Self::Raw,
            }),
            Err(_) => pgrx::error!(
                "pdb.agg() visibility must be text or boolean, not {}",
                std::ffi::CStr::from_ptr(pgrx::pg_sys::format_type_be(typoid)).to_string_lossy()
            ),
        }
    }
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
