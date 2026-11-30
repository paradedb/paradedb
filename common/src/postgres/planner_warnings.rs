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
#![allow(clippy::missing_safety_doc, unsafe_op_in_unsafe_fn)]

use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::thread::LocalKey;

use pgrx::pg_sys;

use crate::api::HashMap;

pub const JOIN_SCAN_NAME: &std::ffi::CStr = c"ParadeDB Join Scan";
pub const AGGREGATE_SCAN_NAME: &std::ffi::CStr = c"ParadeDB Aggregate Scan";

#[derive(Default)]
pub struct WarningData {
    pub contexts: BTreeSet<String>,
    pub details: BTreeSet<String>,
    pub has_contexts: bool,
}

#[derive(Default)]
struct PlannerWarningState {
    /// Maps Category -> Generic warning message -> WarningData
    warnings: HashMap<String, HashMap<String, WarningData>>,
    /// Contexts (e.g., table aliases) that have successfully been planned in the current query planning phase.
    /// If a context is in this set, we suppress any future warnings for it across all categories.
    successful_contexts: BTreeSet<String>,
}

thread_local! {
    /// Global state for planner warnings and successes to deduplicate them across the query planning phase.
    static PLANNER_STATE: RefCell<PlannerWarningState> = RefCell::new(PlannerWarningState::default());
}

/// Trait to convert various types into a list of warning contexts (strings).
pub trait ToWarningContexts {
    fn to_warning_contexts(self) -> Vec<String>;
}

impl ToWarningContexts for () {
    fn to_warning_contexts(self) -> Vec<String> {
        Vec::new()
    }
}

impl ToWarningContexts for &Vec<String> {
    fn to_warning_contexts(self) -> Vec<String> {
        self.to_vec()
    }
}

impl ToWarningContexts for &[String] {
    fn to_warning_contexts(self) -> Vec<String> {
        self.to_vec()
    }
}

impl ToWarningContexts for &str {
    fn to_warning_contexts(self) -> Vec<String> {
        vec![self.to_string()]
    }
}

impl ToWarningContexts for String {
    fn to_warning_contexts(self) -> Vec<String> {
        vec![self]
    }
}

impl ToWarningContexts for Vec<String> {
    fn to_warning_contexts(self) -> Vec<String> {
        self
    }
}

/// Add a warning to be emitted at the end of the planning phase.
///
/// # Arguments
/// * `category` - The category of the warning (e.g., Join, Top K)
/// * `message` - The generic warning message (e.g., "JoinScan not used: query must have a LIMIT clause")
/// * `contexts` - Contexts (e.g., table aliases) to associate with this warning.
///   Supported types:
///   - `()`: No context (global warning)
///   - `&str`: Single context
///   - `&Vec<String>`: List of contexts
pub fn add_planner_warning<S1: Into<String>, S2: Into<String>, C: ToWarningContexts>(
    category: S1,
    message: S2,
    contexts: C,
) {
    add_detailed_planner_warning(category, message, contexts, Vec::<String>::new())
}

/// Add a detailed warning to be emitted at the end of the planning phase.
///
/// # Arguments
/// * `category` - The category of the warning (e.g., Join, Top K)
/// * `message` - The generic warning message (e.g., "JoinScan not used: query must have a LIMIT clause")
/// * `contexts` - Contexts (e.g., table aliases) to associate with this warning.
/// * `details` - Additional details (e.g. types) to union for this warning.
pub fn add_detailed_planner_warning<
    S1: Into<String>,
    S2: Into<String>,
    C: ToWarningContexts,
    D: IntoIterator<Item = String>,
>(
    category: S1,
    message: S2,
    contexts: C,
    details: D,
) {
    let ctxs = contexts.to_warning_contexts();
    let category_str = category.into();
    let message_str = message.into();
    let had_contexts = !ctxs.is_empty();

    let details_vec: Vec<String> = details.into_iter().collect();

    PLANNER_STATE.with(|state| {
        let mut state = state.borrow_mut();

        // Filter out contexts that have already been successfully planned
        let filtered_ctxs: Vec<String> = ctxs
            .into_iter()
            .filter(|c| !state.successful_contexts.contains(c))
            .collect();

        // If we originally had contexts, but all of them were filtered out because they were successful,
        // we should completely suppress this warning.
        if had_contexts && filtered_ctxs.is_empty() {
            return;
        }

        let category_entry = state.warnings.entry(category_str).or_default();
        let entry = category_entry.entry(message_str).or_default();
        if !filtered_ctxs.is_empty() {
            entry.has_contexts = true;
        }
        entry.contexts.extend(filtered_ctxs);
        entry.details.extend(details_vec);
    });
}

/// Mark contexts as successful and clear any previous warnings for them across all categories.
/// This is used when a successful plan is found for a set of tables, invalidating previous
/// warnings about why a plan couldn't be generated.
pub fn mark_contexts_successful<C: ToWarningContexts>(contexts: C) {
    let ctxs_to_remove = contexts.to_warning_contexts();
    if ctxs_to_remove.is_empty() {
        return;
    }

    PLANNER_STATE.with(|state| {
        let mut state = state.borrow_mut();

        for category_warnings in state.warnings.values_mut() {
            for warning_data in category_warnings.values_mut() {
                for ctx in &ctxs_to_remove {
                    warning_data.contexts.remove(ctx);
                }
            }
            // Optional: Clean up empty entries
            category_warnings.retain(|_, warning_data| {
                !warning_data.has_contexts || !warning_data.contexts.is_empty()
            });
        }

        state.successful_contexts.extend(ctxs_to_remove);
    });
}

/// Runs `nested`, a query that the planner executes while it plans another query. The planner
/// hook of the nested query clears the warnings, so the ones of the outer query are kept aside.
pub fn with_nested_planning<T>(nested: impl FnOnce() -> T) -> T {
    let warnings = PLANNER_STATE.with(|state| std::mem::take(&mut *state.borrow_mut()));
    let cycle = PLANNING_CYCLE_ID.with(|id| id.get());
    let result = nested();
    PLANNING_CYCLE_ID.with(|id| id.set(cycle));
    PLANNER_STATE.with(|state| *state.borrow_mut() = warnings);
    result
}

pub fn clear_planner_warnings() {
    // Increment the planning cycle counter so multiple queries planned within a single
    // top-level statement (e.g. SPI queries inside a SQL or PL/pgSQL function, which all
    // share `GetCurrentStatementStartTimestamp()`) each get their own deduplication key,
    // while multiple physical-plan builds for the same planned query (e.g. `exec_custom_scan`
    // followed by `explain_custom_scan` during `EXPLAIN ANALYZE`) share one key.
    PLANNING_CYCLE_ID.with(|id| id.set(id.get().wrapping_add(1)));
    PLANNER_STATE.with(|state| {
        let mut state = state.borrow_mut();
        state.warnings.clear();
        state.successful_contexts.clear();
    });
}

/// Tracks whether the current thread is executing inside an `EXPLAIN` command, and whether
/// `ANALYZE` is enabled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExplainMode {
    /// Not inside an `EXPLAIN` command.
    None,
    /// Inside `EXPLAIN` without `ANALYZE`. `emit_planner_warnings()` downgrades
    /// `paradedb.planner_warnings = 'error'` to `WARNING`s so users can inspect fallback plans.
    PlanOnly,
    /// Inside `EXPLAIN ANALYZE`, which executes the query and therefore enforces
    /// `paradedb.planner_warnings = 'error'` on scan fallbacks, while still enabling
    /// `EXPLAIN`-only `WARNING` diagnostics.
    Analyze,
}

thread_local! {
    static EXPLAIN_MODE: Cell<ExplainMode> = const { Cell::new(ExplainMode::None) };
}

/// An RAII guard that sets `EXPLAIN_MODE` to `mode`, and restores
/// the previous state when dropped (supporting nested utility statements and clean unwinds).
pub struct ExplainGuard {
    prev: ExplainMode,
}

impl ExplainGuard {
    /// Creates a new `ExplainGuard` that sets the thread-local `ExplainMode`.
    pub fn new(mode: ExplainMode) -> Self {
        let prev = EXPLAIN_MODE.with(|cell| cell.replace(mode));
        Self { prev }
    }
}

// NOTE: We intentionally do NOT use `impl_safe_drop!` here because the body only restores a thread
// local, and the flag has to be reset when EXPLAIN raises too.
impl Drop for ExplainGuard {
    fn drop(&mut self) {
        EXPLAIN_MODE.with(|cell| cell.set(self.prev));
    }
}

/// Returns the current thread's [`ExplainMode`].
pub fn explain_mode() -> ExplainMode {
    EXPLAIN_MODE.with(|cell| cell.get())
}

// EXPLAIN EXECUTE bypasses ExplainOneQuery_hook. Cover utility statements too,
// and invalidate plans built while errors were downgraded before they can execute.
static mut PREV_PROCESS_UTILITY_HOOK: pg_sys::ProcessUtility_hook_type = None;

struct ExplainUtilityGuard {
    _explain: ExplainGuard,
    invalidate: bool,
}

crate::impl_safe_drop!(ExplainUtilityGuard, |self| {
    if self.invalidate {
        unsafe { pg_sys::ResetPlanCache() };
    }
});

#[allow(clippy::too_many_arguments)]
#[rustfmt::skip]
#[pgrx::pg_guard]
unsafe extern "C-unwind" fn explain_process_utility_hook(
    pstmt: *mut pg_sys::PlannedStmt,
    query_string: *const core::ffi::c_char,
    read_only_tree: bool,
    context: pg_sys::ProcessUtilityContext::Type,
    params: pg_sys::ParamListInfo,
    query_env: *mut pg_sys::QueryEnvironment,
    dest: *mut pg_sys::DestReceiver,
    qc: *mut pg_sys::QueryCompletion,
) {
    let node = (*pstmt).utilityStmt;
    let _guard = if !node.is_null() && (*node).type_ == pg_sys::NodeTag::T_ExplainStmt {
        let explain = &*node.cast::<pg_sys::ExplainStmt>();
        let mut analyze = false;
        for option in pgrx::PgList::<pg_sys::DefElem>::from_pg(explain.options).iter_ptr() {
            if std::ffi::CStr::from_ptr((*option).defname).to_bytes() == b"analyze" {
                analyze = pg_sys::defGetBoolean(option);
            }
        }
        let mode = if analyze {
            ExplainMode::Analyze
        } else {
            ExplainMode::PlanOnly
        };
        Some(ExplainUtilityGuard {
            _explain: ExplainGuard::new(mode),
            invalidate: !analyze && crate::gucs::planner_warnings() == crate::gucs::PlannerWarnings::Error,
        })
    } else {
        None
    };
    if let Some(prev_hook) = PREV_PROCESS_UTILITY_HOOK {
        prev_hook(pstmt, query_string, read_only_tree, context, params, query_env, dest, qc);
    } else {
        pg_sys::standard_ProcessUtility(pstmt, query_string, read_only_tree, context, params, query_env, dest, qc);
    }
}

static mut PREV_EXPLAIN_ONE_QUERY_HOOK: pg_sys::ExplainOneQuery_hook_type = None;

#[allow(clippy::too_many_arguments)]
#[rustfmt::skip]
#[pgrx::pg_guard]
unsafe extern "C-unwind" fn paradedb_explain_one_query_hook(
    query: *mut pg_sys::Query,
    cursor_options: ::core::ffi::c_int,
    into: *mut pg_sys::IntoClause,
    es: *mut pg_sys::ExplainState,
    query_string: *const ::core::ffi::c_char,
    params: pg_sys::ParamListInfo,
    query_env: *mut pg_sys::QueryEnvironment,
) {
    // ANALYZE executes the query, so it must enforce the same policy as SELECT.
    let mode = if (*es).analyze {
        ExplainMode::Analyze
    } else {
        ExplainMode::PlanOnly
    };
    let _explain_guard = ExplainGuard::new(mode);

    if let Some(prev_hook) = PREV_EXPLAIN_ONE_QUERY_HOOK {
        prev_hook(query, cursor_options, into, es, query_string, params, query_env);
    } else {
        #[cfg(any(feature = "pg15", feature = "pg16"))]
        {
            let plan = pg_sys::pg_plan_query(query, query_string, cursor_options, params);
            pg_sys::ExplainOnePlan(
                plan,
                into,
                es,
                query_string,
                params,
                query_env,
                core::ptr::null(),
                core::ptr::null(),
            );
        }
        #[cfg(not(any(feature = "pg15", feature = "pg16")))]
        {
            pg_sys::standard_ExplainOneQuery(
                query,
                cursor_options,
                into,
                es,
                query_string,
                params,
                query_env,
            );
        }
    }
}

/// Register an `ExplainOneQuery_hook` to track when queries are being planned/executed under `EXPLAIN`.
///
/// This allows `emit_planner_warnings()` to downgrade `paradedb.planner_warnings = 'error'`
/// to warnings during `EXPLAIN` without `ANALYZE`, allowing users to inspect the query plan.
pub unsafe fn register_explain_hook() {
    PREV_PROCESS_UTILITY_HOOK = pg_sys::ProcessUtility_hook;
    pg_sys::ProcessUtility_hook = Some(explain_process_utility_hook);
    PREV_EXPLAIN_ONE_QUERY_HOOK = pg_sys::ExplainOneQuery_hook;
    pg_sys::ExplainOneQuery_hook = Some(paradedb_explain_one_query_hook);
}

pub fn emit_planner_warnings() {
    let mode = crate::gucs::planner_warnings();
    if mode == crate::gucs::PlannerWarnings::Off {
        return;
    }

    let in_plan_only_explain = explain_mode() == ExplainMode::PlanOnly;

    PLANNER_STATE.with(|state| {
        let state = state.borrow();
        let mut messages = Vec::new();

        // Flatten the map to iterate over all messages regardless of category
        for category_warnings in state.warnings.values() {
            for (message, warning_data) in category_warnings.iter() {
                let mut output = message.clone();

                if !warning_data.details.is_empty() {
                    let details_label = if warning_data.details.len() > 1 {
                        "types"
                    } else {
                        "type"
                    };
                    let details_str = warning_data
                        .details
                        .iter()
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(", ");
                    output = format!("{output} ({details_label}: {details_str})");
                }

                if warning_data.contexts.is_empty() {
                    messages.push(output);
                } else {
                    let label = if warning_data.contexts.len() > 1 {
                        "tables"
                    } else {
                        "table"
                    };

                    let context_str = warning_data
                        .contexts
                        .iter()
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(", ");
                    messages.push(format!("{output} ({label}: {context_str})"));
                }
            }
        }

        if messages.is_empty() {
            return;
        }

        if mode == crate::gucs::PlannerWarnings::Error && !in_plan_only_explain {
            if messages.len() == 1 {
                pgrx::error!("{}", messages[0]);
            } else {
                let combined = messages.join("\n- ");
                pgrx::error!("ParadeDB planner scan errors:\n- {combined}");
            }
        } else {
            for msg in messages {
                pgrx::warning!("{msg}");
            }
        }
    });
}

//
// Per-statement execution-time warnings.
//
// Unlike the planner warnings above, which are batched and flushed at the end of planning, these
// fire during execution and dedup against the currently-executing statement so a warning raised
// from many search-operator predicate nodes surfaces just once.
//

type StatementId = pg_sys::TimestampTz;
type PlanningCycleKey = (u64, StatementId);

const NEVER: StatementId = pg_sys::TimestampTz::MIN;

thread_local! {
    static PLANNING_CYCLE_ID: Cell<u64> = const { Cell::new(0) };
    static WARNED_SEQ_SCAN_AT: Cell<StatementId> = const { Cell::new(NEVER) };
    static WARNED_SPILLED_AT: Cell<StatementId> = const { Cell::new(NEVER) };
    static WARNED_STALE_VM_AT: Cell<StatementId> = const { Cell::new(NEVER) };
    static WARNED_LARGE_TERM_SET_AT: Cell<StatementId> = const { Cell::new(NEVER) };
    static WARNED_RANK_JOIN_AT: Cell<PlanningCycleKey> = const { Cell::new((0, NEVER)) };
    static WARNED_MUTABLE_SEGMENTS_AT: Cell<PlanningCycleKey> = const { Cell::new((0, NEVER)) };
}

fn current_statement_id() -> StatementId {
    unsafe { pg_sys::GetCurrentStatementStartTimestamp() }
}

fn warn_once_per_statement(warned_at: &'static LocalKey<Cell<StatementId>>, message: &str) {
    match crate::gucs::planner_warnings() {
        crate::gucs::PlannerWarnings::Off => return,
        // Do not deduplicate errors: catching one in a subtransaction must not allow a
        // subsequent attempt in the same statement to bypass the diagnostic.
        crate::gucs::PlannerWarnings::Error => pgrx::error!("{message}"),
        crate::gucs::PlannerWarnings::Warning => {}
    }
    let stmt_id = current_statement_id();
    if warned_at.with(|last| last.replace(stmt_id)) != stmt_id {
        pgrx::warning!("{message}");
    }
}

/// Whether the planner already warned (this statement) that a join or aggregate scan wasn't used.
/// Those warnings name a concrete alternative, so the sequential-scan/spill warnings below would
/// just be noise next to them. The planner state is populated during planning and only cleared at
/// the start of the next planning cycle, so it is still readable while the plan executes.
fn superseded_by_scan_warning() -> bool {
    let categories = [
        JOIN_SCAN_NAME.to_str().expect("scan NAME is valid UTF-8"),
        AGGREGATE_SCAN_NAME
            .to_str()
            .expect("scan NAME is valid UTF-8"),
    ];
    PLANNER_STATE.with(|state| {
        let state = state.borrow();
        categories.iter().any(|cat| {
            state
                .warnings
                .get(*cat)
                .is_some_and(|msgs| !msgs.is_empty())
        })
    })
}

/// Warn (once per statement) that a search-operator predicate is being applied as a per-row filter
/// over a sequential scan rather than via the index.
pub fn warn_sequential_scan() {
    if crate::gucs::planner_warnings() == crate::gucs::PlannerWarnings::Warning
        && superseded_by_scan_warning()
    {
        return;
    }
    warn_once_per_statement(
        &WARNED_SEQ_SCAN_AT,
        "the table is being sequentially scanned for this query, so performance may be slow\n\
         if you are not sure why, please file an issue: https://github.com/paradedb/paradedb/issues/new/choose",
    );
}

/// Warn (once per statement) that the materialized filter match set exceeded `work_mem` and
/// spilled to a temporary file.
pub fn warn_filter_spilled() {
    if crate::gucs::planner_warnings() == crate::gucs::PlannerWarnings::Warning
        && superseded_by_scan_warning()
    {
        return;
    }
    warn_once_per_statement(
        &WARNED_SPILLED_AT,
        "the query's filter match set exceeded work_mem and spilled to a temporary file; query performance may be degraded",
    );
}

/// Warn (once per statement, on the leader only) that a table's visibility map is significantly
/// out of date, degrading visibility-map shortcuts. Errors must also be raised by workers,
/// since the leader need not participate in the scan.
pub fn warn_stale_visibility_map(table_name: &str) {
    if crate::gucs::planner_warnings() == crate::gucs::PlannerWarnings::Off {
        return;
    }
    if unsafe { pg_sys::ParallelWorkerNumber } != -1
        && crate::gucs::planner_warnings() != crate::gucs::PlannerWarnings::Error
    {
        return;
    }
    let message = format!(
        "visibility map for table \"{table_name}\" is significantly out of date, which may degrade \
         query performance; consider running VACUUM and tuning autovacuum: \
         https://www.paradedb.com/docs/operate/performance-tuning/reads#configuring-autovacuum\n\
         To disable this warning: SET paradedb.planner_warnings = 'off'"
    );
    warn_once_per_statement(&WARNED_STALE_VM_AT, &message);
}

/// Warn (once per statement, on the leader only) that a term set is more than half of
/// `paradedb.max_term_set_size`. The query is built more than once per statement (planning,
/// execution, parallel workers), so this dedups on the statement. Silenced by
/// `paradedb.planner_warnings = 'off'`, but never escalated to an error: exceeding the hard
/// limit is what errors.
pub fn warn_large_term_set(num_terms: usize, max: usize) {
    if crate::gucs::planner_warnings() == crate::gucs::PlannerWarnings::Off
        || unsafe { pg_sys::ParallelWorkerNumber } != -1
    {
        return;
    }
    let stmt_id = current_statement_id();
    if WARNED_LARGE_TERM_SET_AT.with(|last| last.replace(stmt_id)) == stmt_id {
        return;
    }
    pgrx::pg_sys::panic::ErrorReport::new(
        pgrx::PgSqlErrorCode::ERRCODE_WARNING,
        format!(
            "term set contains {num_terms} terms, which is more than half of \
             paradedb.max_term_set_size ({max})"
        ),
        pgrx::function_name!(),
    )
    .set_hint(LARGE_TERM_SET_HINT)
    .report(pgrx::PgLogLevel::WARNING);
}

/// Hint shared by the `paradedb.max_term_set_size` warning and error.
pub const LARGE_TERM_SET_HINT: &str = "Rewrite the query to join against a table of the terms \
     instead of passing them as a term set. If that is not possible, raise \
     paradedb.max_term_set_size.";

/// Emits an `EXPLAIN`-only `WARNING` (once per query planning/execution cycle, on the leader
/// only) for diagnostics explaining why a faster plan variant within a ParadeDB scan was not used.
///
/// Because the query still executes inside a ParadeDB scan, these diagnostics only surface during
/// `EXPLAIN` (and `EXPLAIN ANALYZE`) when `paradedb.planner_warnings` is not `'off'`, and do not
/// raise an error in `'error'` mode.
fn warn_in_explain_once_per_cycle(
    warned_at: &'static LocalKey<Cell<PlanningCycleKey>>,
    message: &str,
) {
    if explain_warning_due(warned_at) {
        pgrx::warning!("{message}. To disable this warning: SET paradedb.planner_warnings = 'off'");
    }
}

/// Whether an `EXPLAIN`-only warning tracked by `warned_at` should be raised now: during
/// `EXPLAIN` with `paradedb.planner_warnings` on, on the leader, and once per planning/execution
/// cycle.
fn explain_warning_due(warned_at: &'static LocalKey<Cell<PlanningCycleKey>>) -> bool {
    if explain_mode() == ExplainMode::None
        || crate::gucs::planner_warnings() == crate::gucs::PlannerWarnings::Off
        || unsafe { pg_sys::ParallelWorkerNumber } != -1
    {
        return false;
    }
    let key = (
        PLANNING_CYCLE_ID.with(|id| id.get()),
        current_statement_id(),
    );
    warned_at.with(|last| last.replace(key)) != key
}

/// Emits a `WARNING` during `EXPLAIN` (once per query planning/execution cycle, on the leader
/// only) when `RankJoinRule` declines to rewrite a score-ordered top-K join into `RankJoinExec`.
pub fn warn_rank_join_not_used(reason: &str) {
    warn_in_explain_once_per_cycle(
        &WARNED_RANK_JOIN_AT,
        &format!("RankJoinExec not used: {reason}"),
    );
}

// --- Mutable segments ---

// Policy thresholds for the mutable-segments warning, chosen by judgment and not measured: an
// `EXPLAIN ANALYZE` warns when opening and rebuilding mutable segments took at least
// `MUTABLE_WARNING_MIN_NS` and `MUTABLE_WARNING_MIN_SHARE` of the scan; a plain `EXPLAIN` warns
// from `MUTABLE_WARNING_MIN_SEGMENTS` segments.
const MUTABLE_WARNING_MIN_NS: u64 = 100_000_000;
const MUTABLE_WARNING_MIN_SHARE: f64 = 0.2;
const MUTABLE_WARNING_MIN_SEGMENTS: u64 = 20;

const MUTABLE_WARNING_HINT: &str = "Check that background merging is running: SELECT pid, \
     backend_type, state FROM pg_stat_activity WHERE backend_type LIKE 'pg_search%';";

/// What an `EXPLAIN ANALYZE` measured: nanoseconds opening the index and materializing mutable
/// segments, and nanoseconds in the scan.
#[derive(Debug, Clone, Copy)]
pub struct MutableSegmentCost {
    pub opening_ns: u64,
    pub scan_ns: u64,
}

/// The `DETAIL` of the mutable-segments warning, or `None` when no trigger fires: `cost` under
/// `EXPLAIN ANALYZE`, `None` under plain `EXPLAIN`.
fn mutable_segments_detail(segments: u64, cost: Option<MutableSegmentCost>) -> Option<String> {
    const REBUILT: &str = "Each is rebuilt from the table when a query first reads it";
    if segments == 0 {
        return None;
    }
    match cost {
        Some(MutableSegmentCost {
            opening_ns,
            scan_ns,
        }) => {
            // The reader can open before the scan's clock starts.
            let scan_ns = scan_ns.max(opening_ns);
            (opening_ns >= MUTABLE_WARNING_MIN_NS
                && opening_ns as f64 >= MUTABLE_WARNING_MIN_SHARE * scan_ns as f64)
                .then(|| {
                    format!(
                        "{REBUILT}; this query spent {:.1} s of {:.1} s on that.",
                        opening_ns as f64 / 1e9,
                        scan_ns as f64 / 1e9
                    )
                })
        }
        None => (segments >= MUTABLE_WARNING_MIN_SEGMENTS).then(|| format!("{REBUILT}.")),
    }
}

/// Emits an `EXPLAIN`-only `WARNING` (once per planning/execution cycle, on the leader only) that
/// `index` has `segments` mutable segments waiting to be merged, when rebuilding them cost this
/// `EXPLAIN ANALYZE` enough (`cost`) or, under plain `EXPLAIN`, when there are many.
pub fn warn_mutable_segments(index: &str, segments: u64, cost: Option<MutableSegmentCost>) {
    let Some(detail) = mutable_segments_detail(segments, cost) else {
        return;
    };
    if !explain_warning_due(&WARNED_MUTABLE_SEGMENTS_AT) {
        return;
    }
    pgrx::pg_sys::panic::ErrorReport::new(
        pgrx::PgSqlErrorCode::ERRCODE_WARNING,
        format!("index \"{index}\" has {segments} mutable segments waiting to be merged"),
        pgrx::function_name!(),
    )
    .set_detail(detail)
    .set_hint(MUTABLE_WARNING_HINT)
    .report(pgrx::PgLogLevel::WARNING);
}

#[cfg(test)]
mod mutable_segments_tests {
    use super::{MutableSegmentCost, mutable_segments_detail};

    fn cost(opening_ms: u64, scan_ms: u64) -> Option<MutableSegmentCost> {
        Some(MutableSegmentCost {
            opening_ns: opening_ms * 1_000_000,
            scan_ns: scan_ms * 1_000_000,
        })
    }

    /// Plain `EXPLAIN` warns from twenty mutable segments.
    #[test]
    fn plain_explain_segment_threshold() {
        assert_eq!(mutable_segments_detail(19, None), None);
        assert_eq!(
            mutable_segments_detail(20, None).as_deref(),
            Some("Each is rebuilt from the table when a query first reads it.")
        );
    }

    /// `EXPLAIN ANALYZE` warns from one mutable segment.
    #[test]
    fn analyze_segment_threshold() {
        assert_eq!(mutable_segments_detail(0, cost(100, 500)), None);
        assert!(mutable_segments_detail(1, cost(100, 500)).is_some());
    }

    /// `EXPLAIN ANALYZE` warns once opening and rebuilding take 100 ms.
    #[test]
    fn analyze_time_threshold() {
        assert_eq!(mutable_segments_detail(1, cost(99, 100)), None);
        assert!(mutable_segments_detail(1, cost(100, 100)).is_some());
    }

    /// `EXPLAIN ANALYZE` warns once opening and rebuilding take a fifth of the scan.
    #[test]
    fn analyze_share_threshold() {
        assert_eq!(mutable_segments_detail(1, cost(100, 501)), None);
        assert!(mutable_segments_detail(1, cost(100, 500)).is_some());
    }

    /// The detail gives both times; a scan clock that started after the reader opened counts the
    /// opening as the whole scan.
    #[test]
    fn analyze_detail_reports_times() {
        assert_eq!(
            mutable_segments_detail(37, cost(4400, 4900)).as_deref(),
            Some(
                "Each is rebuilt from the table when a query first reads it; this query spent \
                 4.4 s of 4.9 s on that."
            )
        );
        assert_eq!(
            mutable_segments_detail(1, cost(300, 0)).as_deref(),
            Some(
                "Each is rebuilt from the table when a query first reads it; this query spent \
                 0.3 s of 0.3 s on that."
            )
        );
    }
}

#[cfg(any(test, feature = "pg_test"))]
pub mod tests {
    use super::*;

    // In a sequential scan the scan error is raised before the spill diagnostic.
    // Exercise the spill diagnostic independently to verify its severity too.
    pub fn planner_warning_spill_error() {
        pgrx::Spi::run("SET paradedb.planner_warnings = 'error'").unwrap();
        warn_filter_spilled();
    }
}
