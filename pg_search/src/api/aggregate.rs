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

use crate::postgres::planner_warnings::{WarningText, window_decline};
use crate::postgres::utils::is_a;
use pgrx::pg_sys::panic::ErrorReport;
use pgrx::{PgLogLevel, PgSqlErrorCode, function_name, pg_sys};

// Older upgrade scripts create this C function before the final migration drops
// it. PostgreSQL validates the exported symbol even during extension upgrades.
#[pgrx::pg_extern(sql = false)]
fn aggregate() -> pgrx::JsonB {
    pgrx::error!("paradedb.aggregate() has been removed. Use pdb.agg() instead.")
}

// Some clients discard planner warnings.
fn report_agg_not_handled(fcinfo: pg_sys::FunctionCallInfo) -> ! {
    const NOT_HANDLED: &str = "pdb.agg() was not handled by a ParadeDB scan";
    let window = unsafe {
        let context = (*fcinfo).context;
        is_a(context, pg_sys::NodeTag::T_WindowAggState)
            .then(|| &*context.cast::<pg_sys::WindowAggState>())
    };
    let reason = window
        .and_then(|window| unsafe { window_decline(window) })
        .or_else(|| disabled_setting(window));
    let mut report = ErrorReport::new(
        PgSqlErrorCode::ERRCODE_FEATURE_NOT_SUPPORTED,
        reason.as_ref().map_or_else(
            || NOT_HANDLED.to_string(),
            |text| format!("{NOT_HANDLED}. {}", text.message),
        ),
        function_name!(),
    );
    if let Some(hint) = reason.and_then(|text| text.hint) {
        report = report.set_hint(hint);
    }
    report.report(PgLogLevel::ERROR);
    unreachable!()
}

// The setting can change after PostgreSQL caches the plan.
fn disabled_setting(window: Option<&pg_sys::WindowAggState>) -> Option<WarningText> {
    let scan = window.and_then(|window| {
        if unsafe { plan_has_join(window.ss.ps.plan) } {
            (!crate::gucs::enable_join_custom_scan()).then_some("paradedb.enable_join_custom_scan")
        } else {
            (!crate::gucs::enable_custom_scan()).then_some("paradedb.enable_custom_scan")
        }
    });
    if let Some(setting) = scan {
        return Some(WarningText {
            message: format!("{setting} is off."),
            hint: Some(format!(
                "Run SET {setting} = on. For a prepared statement, run DISCARD PLANS before retrying."
            )),
        });
    }
    (crate::gucs::planner_warnings() == crate::gucs::PlannerWarnings::Off).then(|| WarningText {
        message: "paradedb.planner_warnings is off.".into(),
        hint: Some("Run SET paradedb.planner_warnings = 'warning' and retry the query.".into()),
    })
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
