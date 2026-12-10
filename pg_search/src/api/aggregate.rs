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

//! Aggregate functions for ParadeDB search.

use crate::postgres::planner_warnings::scan_warnings_for_statement;
use crate::postgres::utils::is_a;
use pgrx::pg_sys::panic::ErrorReport;
use pgrx::{PgLogLevel, PgSqlErrorCode, function_name, pg_sys};

// Older upgrade scripts create this C function before the final migration drops
// it. PostgreSQL validates the exported symbol even during extension upgrades.
#[pgrx::pg_extern(sql = false)]
fn aggregate() -> pgrx::JsonB {
    pgrx::error!("paradedb.aggregate() has been removed. Use pdb.agg() instead.")
}

/// The error of a `pdb.agg()` call that no ParadeDB scan replaced. It repeats the join or
/// aggregate scan warnings of the plan, because many clients do not show warnings.
fn report_agg_not_handled(fcinfo: pg_sys::FunctionCallInfo) -> ! {
    const NOT_HANDLED: &str = "pdb.agg() was not handled by a ParadeDB scan";
    let reasons = unsafe { executing_statement(fcinfo) }
        .map(|(source_text, location, len)| unsafe {
            scan_warnings_for_statement(source_text, location, len)
        })
        .unwrap_or_default();
    let (message, hint) = match reasons.as_slice() {
        [] => (NOT_HANDLED.to_string(), Some(unknown_reason_hint())),
        [reason] => (format!("{NOT_HANDLED}. {reason}"), None),
        reasons => (format!("{NOT_HANDLED}:\n- {}", reasons.join("\n- ")), None),
    };
    let mut report = ErrorReport::new(
        PgSqlErrorCode::ERRCODE_FEATURE_NOT_SUPPORTED,
        message,
        function_name!(),
    );
    if let Some(hint) = hint {
        report = report.set_hint(hint);
    }
    report.report(PgLogLevel::ERROR);
    unreachable!()
}

/// A scan that is turned off records no warning, so the hint names the settings that are off.
fn unknown_reason_hint() -> String {
    let off = [
        (
            "paradedb.enable_custom_scan",
            crate::gucs::enable_custom_scan(),
        ),
        (
            "paradedb.enable_join_custom_scan",
            crate::gucs::enable_join_custom_scan(),
        ),
        (
            "paradedb.enable_aggregate_custom_scan",
            crate::gucs::enable_aggregate_custom_scan(),
        ),
    ]
    .into_iter()
    .filter_map(|(setting, on)| (!on).then_some(setting))
    .collect::<Vec<_>>();
    match off.as_slice() {
        [] => "Run EXPLAIN on the query with paradedb.planner_warnings set to 'warning' and look \
               for a warning that says why a ParadeDB scan was not used. If there is none, or \
               this query shape should be supported, file an issue at \
               https://github.com/paradedb/paradedb/issues with the query."
            .to_string(),
        [setting] => {
            format!("{setting} is off. Run SET {setting} = on, then run the query again.")
        }
        [settings @ .., last] => format!(
            "{} and {last} are off. Set them to on, then run the query again.",
            settings.join(", ")
        ),
    }
}

/// The source text and location of the statement that runs this aggregate call.
unsafe fn executing_statement(
    fcinfo: pg_sys::FunctionCallInfo,
) -> Option<(*const core::ffi::c_char, i32, i32)> {
    unsafe {
        let context = (*fcinfo).context;
        if !is_a(context, pg_sys::NodeTag::T_AggState)
            && !is_a(context, pg_sys::NodeTag::T_WindowAggState)
        {
            return None;
        }
        let estate = (*context.cast::<pg_sys::PlanState>()).state;
        if estate.is_null() || (*estate).es_plannedstmt.is_null() {
            return None;
        }
        let stmt = &*(*estate).es_plannedstmt;
        Some(((*estate).es_sourceText, stmt.stmt_location, stmt.stmt_len))
    }
}

#[pgrx::pg_schema]
mod pdb {
    use pgrx::aggregate::{Aggregate, ParallelOption};
    use pgrx::{Internal, JsonB, pg_extern};

    #[derive(pgrx::AggregateName, Default)]
    #[aggregate_name = "agg"]
    pub struct AggPlaceholder;

    #[pgrx::pg_aggregate]
    impl Aggregate<AggPlaceholder> for AggPlaceholder {
        const PARALLEL: Option<ParallelOption> = Some(ParallelOption::Safe);
        type Args = JsonB;
        type State = Internal;
        type Finalize = JsonB;

        fn state(
            _current: Self::State,
            _arg: Self::Args,
            fcinfo: pgrx::pg_sys::FunctionCallInfo,
        ) -> Self::State {
            super::report_agg_not_handled(fcinfo)
        }

        fn finalize(
            _current: Self::State,
            _direct_arg: Self::OrderedSetArgs,
            fcinfo: pgrx::pg_sys::FunctionCallInfo,
        ) -> Self::Finalize {
            super::report_agg_not_handled(fcinfo)
        }
    }

    #[derive(pgrx::AggregateName, Default)]
    #[aggregate_name = "agg"]
    pub struct AggPlaceholderWithMvcc;

    #[pgrx::pg_aggregate]
    impl Aggregate<AggPlaceholderWithMvcc> for AggPlaceholderWithMvcc {
        const PARALLEL: Option<ParallelOption> = Some(ParallelOption::Safe);
        type Args = (JsonB, bool);
        type State = Internal;
        type Finalize = JsonB;

        fn state(
            _current: Self::State,
            _arg: Self::Args,
            fcinfo: pgrx::pg_sys::FunctionCallInfo,
        ) -> Self::State {
            super::report_agg_not_handled(fcinfo)
        }

        fn finalize(
            _current: Self::State,
            _direct_arg: Self::OrderedSetArgs,
            fcinfo: pgrx::pg_sys::FunctionCallInfo,
        ) -> Self::Finalize {
            super::report_agg_not_handled(fcinfo)
        }
    }

    #[derive(pgrx::AggregateName, Default)]
    #[aggregate_name = "agg"]
    pub struct AggPlaceholderVisibility;

    #[pgrx::pg_aggregate]
    impl Aggregate<AggPlaceholderVisibility> for AggPlaceholderVisibility {
        const PARALLEL: Option<ParallelOption> = Some(ParallelOption::Safe);
        type Args = (JsonB, String);
        type State = Internal;
        type Finalize = JsonB;

        fn state(
            _current: Self::State,
            _arg: Self::Args,
            fcinfo: pgrx::pg_sys::FunctionCallInfo,
        ) -> Self::State {
            super::report_agg_not_handled(fcinfo)
        }

        fn finalize(
            _current: Self::State,
            _direct_arg: Self::OrderedSetArgs,
            fcinfo: pgrx::pg_sys::FunctionCallInfo,
        ) -> Self::Finalize {
            super::report_agg_not_handled(fcinfo)
        }
    }

    #[derive(pgrx::AggregateName, Default)]
    #[aggregate_name = "combine_agg"]
    pub struct CombineAggStub;

    #[pgrx::pg_aggregate]
    impl Aggregate<CombineAggStub> for CombineAggStub {
        const PARALLEL: Option<ParallelOption> = Some(ParallelOption::Safe);
        type Args = JsonB;
        type State = Internal;
        type Finalize = JsonB;

        fn state(
            _current: Self::State,
            _arg: Self::Args,
            _fcinfo: pgrx::pg_sys::FunctionCallInfo,
        ) -> Self::State {
            pgrx::error!(
                "`pdb.combine_agg()` must be used as `pdb.combine_agg(pdb.agg(...)) OVER ()` \
                 in a `GROUP BY` query handled by ParadeDB's custom scan."
            )
        }

        fn finalize(
            _current: Self::State,
            _direct_arg: Self::OrderedSetArgs,
            _fcinfo: pgrx::pg_sys::FunctionCallInfo,
        ) -> Self::Finalize {
            pgrx::error!(
                "`pdb.combine_agg()` must be used as `pdb.combine_agg(pdb.agg(...)) OVER ()` \
                 in a `GROUP BY` query handled by ParadeDB's custom scan."
            )
        }
    }

    // Older upgrade scripts create this C function before the final migration drops
    // it. PostgreSQL validates the exported symbol even during extension upgrades.
    #[pg_extern(sql = false)]
    fn agg_fn_placeholder(_agg_name: &str) -> JsonB {
        pgrx::error!("pdb.agg_fn() has been removed.")
    }
}
