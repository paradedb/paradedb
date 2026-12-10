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
use pgrx::spi::quote_identifier;

use crate::api::HashMap;

pub const JOIN_SCAN_NAME: &std::ffi::CStr = c"ParadeDB Join Scan";
pub const AGGREGATE_SCAN_NAME: &std::ffi::CStr = c"ParadeDB Aggregate Scan";

/// A planner warning's primary message and HINT.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct WarningText {
    pub message: String,
    pub hint: Option<String>,
}

impl WarningText {
    /// Adds the HINT that asks for a feature request, unless the text has a HINT.
    pub fn or_feature_request(self) -> Self {
        Self {
            message: self.message,
            hint: self.hint.or_else(|| Some(feature_request("this query"))),
        }
    }
}

impl From<String> for WarningText {
    fn from(message: String) -> Self {
        Self {
            message,
            hint: None,
        }
    }
}

impl From<&str> for WarningText {
    fn from(message: &str) -> Self {
        Self::from(message.to_string())
    }
}

/// The sentence that asks for a feature ParadeDB does not support, ending a HINT.
pub fn feature_request(features: &str) -> String {
    format!(
        "To request support for {features}, open a GitHub issue with your SQL and index definition at https://github.com/paradedb/paradedb/issues/new?template=feature_request.yml"
    )
}

/// The aliases of the tables that a warning is about. Only a plan for exactly these tables clears
/// the warning.
pub type WarningContext = BTreeSet<String>;

#[derive(Default)]
pub struct WarningData {
    pub contexts: BTreeSet<WarningContext>,
    pub details: BTreeSet<String>,
    pub has_contexts: bool,
}

#[derive(Default)]
struct PlannerWarningState {
    /// Maps Category -> Generic warning text -> WarningData
    warnings: HashMap<String, HashMap<WarningText, WarningData>>,
    /// Contexts (e.g., table aliases) that have successfully been planned in the current query planning phase.
    /// If a context is in this set, we suppress any future warnings for it across all categories.
    successful_contexts: BTreeSet<WarningContext>,
    /// Texts built by [`shared_warning_text`].
    texts: HashMap<(pg_sys::Oid, String), WarningText>,
    statement: Option<StatementKey>,
}

/// A statement's text and its position in the source text. The plan cache copies plans, so an
/// executing plan is matched to the planned statement by its text, not by its address.
#[derive(PartialEq, Eq)]
struct StatementKey {
    text: Vec<u8>,
    location: i32,
    len: i32,
}

impl StatementKey {
    /// `location` is -1 when unknown, and a `len` of 0 means the rest of the source text.
    unsafe fn new(source_text: *const core::ffi::c_char, location: i32, len: i32) -> Option<Self> {
        if source_text.is_null() {
            return None;
        }
        let source_text = std::ffi::CStr::from_ptr(source_text).to_bytes();
        let start = usize::try_from(location)
            .unwrap_or(0)
            .min(source_text.len());
        let end = match usize::try_from(len) {
            Ok(len) if len > 0 && location >= 0 => start.saturating_add(len).min(source_text.len()),
            _ => source_text.len(),
        };
        Some(Self {
            text: source_text[start..end].to_vec(),
            location,
            len,
        })
    }
}

thread_local! {
    /// Global state for planner warnings and successes to deduplicate them across the query planning phase.
    static PLANNER_STATE: RefCell<PlannerWarningState> = RefCell::new(PlannerWarningState::default());
}

/// Trait to convert various types into a list of warning contexts.
pub trait ToWarningContexts {
    fn to_warning_contexts(self) -> Vec<WarningContext>;
}

impl ToWarningContexts for () {
    fn to_warning_contexts(self) -> Vec<WarningContext> {
        Vec::new()
    }
}

impl ToWarningContexts for &Vec<String> {
    fn to_warning_contexts(self) -> Vec<WarningContext> {
        self.as_slice().to_warning_contexts()
    }
}

impl ToWarningContexts for &[String] {
    fn to_warning_contexts(self) -> Vec<WarningContext> {
        self.to_vec().to_warning_contexts()
    }
}

impl ToWarningContexts for &str {
    fn to_warning_contexts(self) -> Vec<WarningContext> {
        self.to_string().to_warning_contexts()
    }
}

impl ToWarningContexts for String {
    fn to_warning_contexts(self) -> Vec<WarningContext> {
        vec![WarningContext::from([self])]
    }
}

impl ToWarningContexts for Vec<String> {
    fn to_warning_contexts(self) -> Vec<WarningContext> {
        self.into_iter()
            .flat_map(ToWarningContexts::to_warning_contexts)
            .collect()
    }
}

impl ToWarningContexts for WarningContext {
    fn to_warning_contexts(self) -> Vec<WarningContext> {
        vec![self]
    }
}

/// Add a warning to be emitted at the end of the planning phase.
///
/// # Arguments
/// * `category` - The category of the warning (e.g., Join, Top K)
/// * `message` - The generic warning message (e.g., "JoinScan not used: query must have a LIMIT clause"),
///   with an optional HINT
/// * `contexts` - Contexts (e.g., table aliases) to associate with this warning.
///   Supported types:
///   - `()`: No context (global warning)
///   - `&str`: Single context
///   - `&Vec<String>`: List of contexts, one for each table
///   - `WarningContext`: Single context with the tables of a join
pub fn add_planner_warning<S1: Into<String>, C: ToWarningContexts>(
    category: S1,
    message: impl Into<WarningText>,
    contexts: C,
) {
    add_detailed_planner_warning(category, message, contexts, Vec::<String>::new())
}

/// Add a detailed warning to be emitted at the end of the planning phase.
///
/// # Arguments
/// * `category` - The category of the warning (e.g., Join, Top K)
/// * `message` - The generic warning message (e.g., "JoinScan not used: query must have a LIMIT clause"),
///   with an optional HINT
/// * `contexts` - Contexts (e.g., table aliases) to associate with this warning.
/// * `details` - Additional details (e.g. types) to union for this warning.
pub fn add_detailed_planner_warning<
    S1: Into<String>,
    C: ToWarningContexts,
    D: IntoIterator<Item = String>,
>(
    category: S1,
    message: impl Into<WarningText>,
    contexts: C,
    details: D,
) {
    let ctxs = contexts.to_warning_contexts();
    let category_str = category.into();
    let message_text = message.into();
    let had_contexts = !ctxs.is_empty();

    let details_vec: Vec<String> = details.into_iter().collect();

    PLANNER_STATE.with(|state| {
        let mut state = state.borrow_mut();

        // Filter out contexts that have already been successfully planned
        let filtered_ctxs: Vec<WarningContext> = ctxs
            .into_iter()
            .filter(|c| !state.successful_contexts.contains(c))
            .collect();

        // If we originally had contexts, but all of them were filtered out because they were successful,
        // we should completely suppress this warning.
        if had_contexts && filtered_ctxs.is_empty() {
            return;
        }

        let category_entry = state.warnings.entry(category_str).or_default();
        let entry = category_entry.entry(message_text).or_default();
        if !filtered_ctxs.is_empty() {
            entry.has_contexts = true;
        }
        entry.contexts.extend(filtered_ctxs);
        entry.details.extend(details_vec);
    });
}

/// The text that `build` gives for `key`, built once in a planning phase. Each partition of a
/// table repeats the same warning, and building its text can read the catalog.
pub fn shared_warning_text(
    key: (pg_sys::Oid, String),
    build: impl FnOnce() -> WarningText,
) -> WarningText {
    if let Some(text) = PLANNER_STATE.with(|state| state.borrow().texts.get(&key).cloned()) {
        return text;
    }
    let text = build();
    PLANNER_STATE.with(|state| state.borrow_mut().texts.insert(key, text.clone()));
    text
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
    let _outer = OuterPlanning {
        warnings: PLANNER_STATE.with(|state| std::mem::take(&mut *state.borrow_mut())),
        cycle: PLANNING_CYCLE_ID.with(|id| id.get()),
    };
    nested()
}

/// The warnings of the outer query, restored when the nested query ends or fails.
struct OuterPlanning {
    warnings: PlannerWarningState,
    cycle: u64,
}

// We intentionally do NOT use `impl_safe_drop!` here because the outer warnings must also be
// restored while an error unwinds, and this body does not call into Postgres.
impl Drop for OuterPlanning {
    fn drop(&mut self) {
        PLANNING_CYCLE_ID.with(|id| id.set(self.cycle));
        PLANNER_STATE.with(|state| {
            if let Ok(mut state) = state.try_borrow_mut() {
                *state = std::mem::take(&mut self.warnings);
            }
        });
    }
}

thread_local! {
    static PLANNER_HOOK_DEPTH: Cell<u32> = const { Cell::new(0) };
}

/// Runs `plan` for the planner hook. The planner can plan a query in a function that it calls
/// while it plans another query, and that nested planning must not change the outer warnings.
pub fn in_planner_hook<T>(plan: impl FnOnce() -> T) -> T {
    let nested = PLANNER_HOOK_DEPTH.with(|depth| depth.replace(depth.get() + 1)) > 0;
    let _depth = PlannerHookDepth;
    if nested {
        with_nested_planning(plan)
    } else {
        plan()
    }
}

struct PlannerHookDepth;

// We intentionally do NOT use `impl_safe_drop!` here because the depth must also go down while an
// error unwinds, and this body does not call into Postgres.
impl Drop for PlannerHookDepth {
    fn drop(&mut self) {
        PLANNER_HOOK_DEPTH.with(|depth| depth.set(depth.get() - 1));
    }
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
        state.texts.clear();
        state.statement = None;
    });
}

const DISABLE_WARNING_SUFFIX: &str =
    "To disable this warning: SET paradedb.planner_warnings = 'off'";

/// Remembers the statement just planned, so a `pdb.agg()` error raised while it runs can repeat
/// why a join or aggregate scan was not used.
pub unsafe fn record_planned_statement(
    source_text: *const core::ffi::c_char,
    location: i32,
    len: i32,
) {
    if !has_scan_warning() {
        return;
    }
    let key = StatementKey::new(source_text, location, len);
    PLANNER_STATE.with(|state| state.borrow_mut().statement = key);
}

/// The join and aggregate scan warnings of the statement at `location` of `source_text`, or none
/// when another statement was planned after it.
pub unsafe fn scan_warnings_for_statement(
    source_text: *const core::ffi::c_char,
    location: i32,
    len: i32,
) -> Vec<String> {
    let Some(key) = StatementKey::new(source_text, location, len) else {
        return Vec::new();
    };
    PLANNER_STATE.with(|state| {
        let state = state.borrow();
        if state.statement.as_ref() != Some(&key) {
            return Vec::new();
        }
        let mut messages = scan_categories()
            .iter()
            .filter_map(|category| state.warnings.get(*category))
            .flat_map(|warnings| warnings.iter())
            .map(|(text, data)| {
                // Turning the warnings off does not fix the error that repeats them.
                let message = text
                    .message
                    .strip_suffix(DISABLE_WARNING_SUFFIX)
                    .map_or(text.message.as_str(), |message| {
                        message.trim_end().trim_end_matches('.')
                    });
                let message = format_warning(message, data);
                // The error has no HINT, so the warning's HINT goes into its message.
                match &text.hint {
                    Some(hint) => format!("{message}. {hint}"),
                    None => message,
                }
            })
            .collect::<Vec<_>>();
        messages.sort();
        messages
    })
}

/// Tracks whether the current thread is executing inside an `EXPLAIN` command, and whether
/// `ANALYZE` is enabled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExplainMode {
    /// Not inside an `EXPLAIN` command.
    None,
    /// Plan-only `EXPLAIN` emits warnings even in error mode.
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
            for (text, warning_data) in category_warnings.iter() {
                messages.push(WarningText {
                    message: format_warning(&text.message, warning_data),
                    hint: text.hint.clone(),
                });
            }
        }

        if messages.is_empty() {
            return;
        }

        messages.sort();

        if mode == crate::gucs::PlannerWarnings::Error && !in_plan_only_explain {
            if messages.len() == 1 {
                report_warning_text(&messages[0], pgrx::PgLogLevel::ERROR);
            } else {
                let combined = messages
                    .iter()
                    .map(|text| text.message.as_str())
                    .collect::<Vec<_>>()
                    .join("\n- ");
                let mut hints: Vec<&str> = Vec::new();
                for hint in messages.iter().filter_map(|text| text.hint.as_deref()) {
                    if !hints.contains(&hint) {
                        hints.push(hint);
                    }
                }
                let combined = WarningText {
                    message: format!("ParadeDB planner scan errors:\n- {combined}"),
                    hint: (!hints.is_empty()).then(|| hints.join("\n")),
                };
                report_warning_text(&combined, pgrx::PgLogLevel::ERROR);
            }
        } else {
            for text in &messages {
                report_warning_text(text, pgrx::PgLogLevel::WARNING);
            }
        }
    });
}

/// Reports `text` at `level` with the SQLSTATE `pgrx::warning!` or `pgrx::error!` uses, adding
/// its HINT when present.
pub fn report_warning_text(text: &WarningText, level: pgrx::PgLogLevel) {
    if !level.is_interesting() {
        return;
    }
    let code = if level == pgrx::PgLogLevel::ERROR {
        pgrx::PgSqlErrorCode::ERRCODE_INTERNAL_ERROR
    } else {
        pgrx::PgSqlErrorCode::ERRCODE_WARNING
    };
    let mut report =
        pgrx::pg_sys::panic::ErrorReport::new(code, text.message.clone(), pgrx::function_name!());
    if let Some(hint) = &text.hint {
        report = report.set_hint(hint.clone());
    }
    report.report(level);
}

fn format_warning(message: &str, warning_data: &WarningData) -> String {
    let mut output = message.to_string();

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

    let tables: BTreeSet<&String> = warning_data.contexts.iter().flatten().collect();
    if !tables.is_empty() {
        let label = if tables.len() > 1 { "tables" } else { "table" };
        let tables = tables
            .into_iter()
            .map(quote_identifier)
            .collect::<Vec<_>>()
            .join(", ");
        output = format!("{output} ({label}: {tables})");
    }
    output
}

/// The categories of the join and aggregate scans, whose warnings name why a query was not
/// planned with one of them.
fn scan_categories() -> [&'static str; 2] {
    [
        JOIN_SCAN_NAME.to_str().expect("scan NAME is valid UTF-8"),
        AGGREGATE_SCAN_NAME
            .to_str()
            .expect("scan NAME is valid UTF-8"),
    ]
}

fn has_scan_warning() -> bool {
    PLANNER_STATE.with(|state| {
        let state = state.borrow();
        scan_categories().iter().any(|category| {
            state
                .warnings
                .get(*category)
                .is_some_and(|messages| !messages.is_empty())
        })
    })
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
    has_scan_warning()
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
    if explain_mode() == ExplainMode::None
        || crate::gucs::planner_warnings() == crate::gucs::PlannerWarnings::Off
    {
        return;
    }
    if unsafe { pg_sys::ParallelWorkerNumber } != -1 {
        return;
    }
    let key = (
        PLANNING_CYCLE_ID.with(|id| id.get()),
        current_statement_id(),
    );
    if warned_at.with(|last| last.replace(key)) != key {
        pgrx::warning!("{message}. To disable this warning: SET paradedb.planner_warnings = 'off'");
    }
}

/// Emits a `WARNING` during `EXPLAIN` (once per query planning/execution cycle, on the leader
/// only) when `RankJoinRule` declines to rewrite a score-ordered top-K join into `RankJoinExec`.
pub fn warn_rank_join_not_used(reason: &str) {
    warn_in_explain_once_per_cycle(
        &WARNED_RANK_JOIN_AT,
        &format!("RankJoinExec not used: {reason}"),
    );
}

pub fn warn_heap_filter(table_name: &str, filters: &BTreeSet<String>) {
    if crate::gucs::planner_warnings() == crate::gucs::PlannerWarnings::Off {
        return;
    }

    record_heap_filter_warning(table_name, filters);
}

fn record_heap_filter_warning(table_name: &str, filters: &BTreeSet<String>) {
    if filters.is_empty() {
        return;
    }

    let label = if filters.len() == 1 {
        "predicate"
    } else {
        "predicates"
    };
    let joined = filters.iter().cloned().collect::<Vec<_>>().join(", ");

    add_planner_warning(
        "Heap Filter",
        format!(
            "Query on table \"{table_name}\" has {label} not covered by the index: {joined}. \
             Rows are read from the table rather than the index, which can degrade performance; \
             add the filtered columns to the ParadeDB index. \
             To disable this warning: SET paradedb.planner_warnings = 'off'"
        ),
        (),
    );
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
