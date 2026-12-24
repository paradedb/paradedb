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

use crate::postgres::planner_warnings::{
    WarningText, combine_warning_texts, scan_warnings_for_statement,
};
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
    let text = match reasons.as_slice() {
        [] => unsafe { unknown_reason(NOT_HANDLED, fcinfo) },
        [reason] => WarningText {
            message: format!("{NOT_HANDLED}. {}", reason.message),
            hint: reason.hint.clone(),
        },
        reasons => combine_warning_texts(NOT_HANDLED, reasons),
    };
    let mut report = ErrorReport::new(
        PgSqlErrorCode::ERRCODE_FEATURE_NOT_SUPPORTED,
        text.message,
        function_name!(),
    );
    if let Some(hint) = text.hint {
        report = report.set_hint(hint);
    }
    report.report(PgLogLevel::ERROR);
    unreachable!()
}

/// The error when the plan recorded no reason. No setting turns off the Aggregate Scan for
/// `pdb.agg()`, but a window needs `paradedb.enable_custom_scan` and, over a join, the Join Scan.
unsafe fn unknown_reason(not_handled: &str, fcinfo: pg_sys::FunctionCallInfo) -> WarningText {
    let window = unsafe { window_plan(fcinfo) };
    let over_join = window.is_some_and(|plan| unsafe { plan_has_join(plan) });
    let off = [
        (
            "paradedb.enable_custom_scan",
            window.is_some() && !crate::gucs::enable_custom_scan(),
        ),
        (
            "paradedb.enable_join_custom_scan",
            over_join && !crate::gucs::enable_join_custom_scan(),
        ),
    ]
    .into_iter()
    .filter_map(|(setting, off)| off.then_some(setting))
    .collect::<Vec<_>>();
    match off.as_slice() {
        [] if crate::gucs::planner_warnings() == crate::gucs::PlannerWarnings::Off => WarningText {
            message: format!(
                "{not_handled}, and paradedb.planner_warnings is off, so this error cannot say \
                 why. Turn on paradedb.planner_warnings as shown in the HINT."
            ),
            hint: Some(
                "Run SET paradedb.planner_warnings = 'warning' and rerun the query.".to_string(),
            ),
        },
        [] => WarningText::from(not_handled),
        [setting] => WarningText {
            message: format!(
                "{not_handled}, because {setting} is off. Turn on {setting} as shown in the HINT."
            ),
            hint: Some(format!("Run SET {setting} = on and rerun the query.")),
        },
        settings => WarningText {
            message: format!(
                "{not_handled}, because {} are off. Turn them on as shown in the HINT.",
                settings.join(" and ")
            ),
            hint: Some(format!(
                "Run {}, then rerun the query.",
                settings
                    .iter()
                    .map(|setting| format!("SET {setting} = on"))
                    .collect::<Vec<_>>()
                    .join(" and ")
            )),
        },
    }
}

/// The plan of the window that runs this call, if the call is a window function.
unsafe fn window_plan(fcinfo: pg_sys::FunctionCallInfo) -> Option<*mut pg_sys::Plan> {
    unsafe {
        let context = (*fcinfo).context;
        is_a(context, pg_sys::NodeTag::T_WindowAggState)
            .then(|| (*context.cast::<pg_sys::PlanState>()).plan)
    }
}

unsafe fn plan_has_join(plan: *mut pg_sys::Plan) -> bool {
    unsafe {
        if plan.is_null() {
            return false;
        }
        match (*plan).type_ {
            pg_sys::NodeTag::T_NestLoop
            | pg_sys::NodeTag::T_HashJoin
            | pg_sys::NodeTag::T_MergeJoin => true,
            pg_sys::NodeTag::T_SubqueryScan => {
                plan_has_join((*plan.cast::<pg_sys::SubqueryScan>()).subplan)
            }
            _ => plan_has_join((*plan).lefttree) || plan_has_join((*plan).righttree),
        }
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
