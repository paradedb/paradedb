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
#![allow(
    clippy::missing_safety_doc,
    clippy::not_unsafe_ptr_arg_deref,
    unsafe_op_in_unsafe_fn
)]

//! "Solving" a search query means replacing the parts only PostgreSQL can evaluate with their
//! values, before the scan runs. Two kinds of node need it:
//!
//! - `PostgresExpression`: a sub-query or function call whose result is a `SearchQueryInput`.
//! - `HeapFilter` predicates that still contain `Param` nodes, such as `lib = $2` in a generic
//!   plan.
//!
//! Solving evaluates each one with `ExecEvalExpr` and writes the result back into the query.
//!
//! # Which ExprContext
//!
//! | Context | Created | Per-tuple memory reset | Use it for |
//! |---|---|---|---|
//! | `ps_ExprContext` | PostgreSQL, in `ExecInitCustomScan` | by the scan, per row | evaluating heap filters, snippets, projection |
//! | runtime context (`BaseScanState::runtime_context`, `AggregateScanState::runtime_context`, `DataFusionAggState::runtime_context`) | [`SolvePostgresExpressions::init_expr_context`], only when the base query has something to solve | once, at the start of each solve | the solved query |
//!
//! Both live in the EState's per-query memory and are freed with it.
//!
//! # Rules
//!
//! 1. Solve only in the runtime context. Never in `ps_ExprContext`, and never in a standalone
//!    `ExprContextGuard`, which has no `ecxt_param_list_info` and so cannot evaluate `$n`.
//!    Evaluate heap filters, snippets and projections in `ps_ExprContext`.
//! 2. One reset per solve pass. `SearchQueryInput::solve_postgres_expressions` resets, then solves
//!    one query. To solve several queries into one context (the aggregate's query and its
//!    `FILTER`s, a join's sources), reset once and use `solve_postgres_expressions_no_reset` for
//!    each.
//! 3. Nothing else resets the runtime context between solves.
//! 4. Before solving again (rescan), drop everything that still points into the old solved
//!    query: the reader and its scorers. The new solve starts with a reset that frees it.
//! 5. Solve on the Postgres main thread before entering `PgTokioRuntime::block_on`. Evaluating
//!    an `InitPlan` inside `block_on` runs under `HeldInterrupts` (forcing PostgreSQL's
//!    `InitializeParallelDSM` into its private-memory fallback with `es_query_dsa == NULL`) and
//!    panics if the `InitPlan` itself enters `block_on`.
//!
//! # Why a second context
//!
//! The solved query is read until the next solve: a Base Scan builds each segment's scorer, and
//! its heap filter, lazily after earlier rows have been returned, and `EXPLAIN ANALYZE` prints the
//! query after the last row. `ps_ExprContext`'s per-tuple memory is reset per row (the executor
//! convention in `src/backend/executor/README`), so a query solved there is freed mid-scan.
//! IndexScan has the same problem with `WHERE col = $1` and keeps `iss_RuntimeContext` for it
//! (`nodeIndexscan.c`), reset once per rescan; the runtime context is the same idea.
//!
//! # Scans outside this trait
//!
//! JoinScan solves `JoinCSClause` in `ps_ExprContext`, which it never resets per row because
//! DataFusion produces its rows (and still solves before entering `PgTokioRuntime::block_on`).

use crate::api::operator::searchqueryinput_typoid;
use crate::nodecast;
use crate::query::tid_bitmap_stream::BitmapCell;
use crate::query::{PostgresExpression, SearchQueryInput};
use pgrx::{PgMemoryContexts, pg_sys};
use std::ptr::NonNull;

impl SearchQueryInput {
    /// The cursor-source cell attached to this query's HeapFilters, if any.
    pub fn bitmap_cell(&self) -> Option<BitmapCell> {
        let mut found = None;
        self.visit_ref(&mut |sqi| {
            if let SearchQueryInput::HeapFilter {
                bitmap_cell: Some(cell),
                ..
            } = sqi
                && found.is_none()
            {
                found = Some(cell.clone());
            }
        });
        found
    }

    /// Install the late-bound cursor-source cell on every HeapFilter that was
    /// assigned a consumer id at plan time.
    pub fn attach_bitmap_cell(&mut self, cell: &BitmapCell) {
        self.visit(&mut |sqi| {
            if let SearchQueryInput::HeapFilter {
                bitmap_consumer_id: Some(_),
                bitmap_cell,
                ..
            } = sqi
            {
                *bitmap_cell = Some(cell.clone());
            }
        });
    }

    /// Number of claim-table consumers: covered HeapFilters carry ids 0..n.
    pub fn bitmap_consumer_count(&self) -> u32 {
        let mut max_id = None;
        self.visit_ref(&mut |sqi| {
            if let SearchQueryInput::HeapFilter {
                bitmap_consumer_id: Some(id),
                ..
            } = sqi
            {
                max_id = Some(max_id.map_or(*id, |m: u32| m.max(*id)));
            }
        });
        max_id.map_or(0, |m| m + 1)
    }

    /// A copy with every HeapFilter wrapper replaced by its indexed child, for
    /// estimation paths that cannot evaluate heap filters (no ExprContext).
    pub fn without_heap_filters(&self) -> SearchQueryInput {
        let mut clone = self.clone();
        // `visit` is pre-order: the callback runs, then the walk descends into the
        // mutated node. Unwrapping until the node is no longer a HeapFilter strips
        // arbitrary nesting in a single pass.
        clone.visit(&mut |sqi| {
            while let SearchQueryInput::HeapFilter { indexed_query, .. } = sqi {
                *sqi = std::mem::replace(indexed_query.as_mut(), SearchQueryInput::Uninitialized);
            }
        });
        debug_assert!(!clone.has_heap_filters());
        clone
    }

    pub fn has_heap_filters(&self) -> bool {
        let mut found = false;
        self.visit_ref(&mut |sqi| {
            if let SearchQueryInput::HeapFilter { .. } = sqi {
                found = true;
            }
        });
        found
    }

    /// Collects human-readable descriptions of uncovered heap filter predicates
    /// (`uses_tid_bitmap == false`) in this query tree into `out`.
    /// Covered heap filters (`uses_tid_bitmap == true`, handled by Bitmap Intersection) are excluded.
    pub fn collect_uncovered_heap_filters_into(
        &self,
        out: &mut std::collections::BTreeSet<String>,
    ) {
        self.visit_ref(&mut |sqi| {
            if let SearchQueryInput::HeapFilter {
                always_filters,
                uses_tid_bitmap: false,
                ..
            } = sqi
            {
                for filter in always_filters {
                    out.insert(filter.heap_filter.clone());
                }
            }
        });
    }

    pub fn has_score_filter(&self) -> bool {
        let mut found = false;
        self.visit_ref(&mut |sqi| {
            if let SearchQueryInput::ScoreFilter { .. } = sqi {
                found = true;
            }
        });
        found
    }

    pub fn has_postgres_expressions(&self) -> bool {
        let mut found = false;
        self.visit_ref(&mut |sqi| {
            if let SearchQueryInput::PostgresExpression { .. } = sqi {
                found = true;
            }
        });
        found
    }

    pub fn has_parameters(&self) -> bool {
        let mut found = false;
        self.visit_ref(&mut |sqi| {
            if let SearchQueryInput::HeapFilter {
                always_filters,
                recheck_filters,
                ..
            } = sqi
                && always_filters
                    .iter()
                    .chain(recheck_filters.iter())
                    .any(|f| f.has_parameters())
            {
                found = true;
            }
        });
        found
    }

    /// Appends raw `Expr*` pointers for every PostgreSQL expression referenced by `HeapFilter` or
    /// `PostgresExpression` variants in this query tree.
    pub fn collect_expression_nodes_into(&self, nodes: &mut Vec<*mut pg_sys::Node>) {
        self.visit_ref(&mut |sqi| match sqi {
            SearchQueryInput::HeapFilter {
                always_filters,
                recheck_filters,
                ..
            } => {
                for filter in always_filters.iter().chain(recheck_filters.iter()) {
                    let node = unsafe { filter.get_expression_node() };
                    if !node.is_null() {
                        nodes.push(node);
                    }
                }
            }
            SearchQueryInput::PostgresExpression { expr } => {
                let node = expr.node();
                if !node.is_null() {
                    nodes.push(node);
                }
            }
            _ => {}
        });
    }

    /// Collects raw `Expr*` pointers for every PostgreSQL expression referenced
    /// by heap filters or PostgresExpression variants in this query tree.
    ///
    /// Used to populate `CustomScan.custom_exprs` so `finalize_plan`'s
    /// param-dependency walker sees InitPlan references (issue #5727).
    pub fn collect_expression_nodes(&self) -> Vec<*mut pg_sys::Node> {
        let mut nodes = Vec::new();
        self.collect_expression_nodes_into(&mut nodes);
        nodes
    }

    /// A planning-only copy with each `PostgresExpression` folded through
    /// `estimate_expression_value`, which also reduces STABLE functions and bound Params, as
    /// the core selectivity estimators do. `None` when any expression stays non-constant
    /// (unbound Param, correlated Var) or the query carries heap filters, which need an
    /// `ExprContext` the estimation reader does not have.
    ///
    /// # Safety
    /// `root` must point to a valid `PlannerInfo` for the duration of the call.
    pub unsafe fn fold_for_estimation(
        &self,
        root: *mut pg_sys::PlannerInfo,
    ) -> Option<SearchQueryInput> {
        if root.is_null() || self.has_heap_filters() {
            return None;
        }
        let sqi_typoid = searchqueryinput_typoid();
        let mut folded = self.clone();
        let mut all_folded = true;
        folded.visit(&mut |sqi| {
            let SearchQueryInput::PostgresExpression { expr } = sqi else {
                return;
            };
            let estimated = unsafe { pg_sys::estimate_expression_value(root, expr.node()) };
            let Some(c) = (unsafe { nodecast!(Const, estimated) }) else {
                all_folded = false;
                return;
            };
            assert_eq!(unsafe { (*c).consttype }, sqi_typoid);
            let value = unsafe { SearchQueryInput::from_datum((*c).constvalue, (*c).constisnull) };
            // A NULL estimate means the predicate is NULL, so fold it to `Null`
            // (see `solve_postgres_expressions`).
            *sqi = value.unwrap_or(SearchQueryInput::Null);
        });
        all_folded.then_some(folded)
    }

    pub fn init_postgres_expressions(&mut self, planstate: *mut pg_sys::PlanState) -> usize {
        let mut cnt = 0;
        self.visit(&mut |sqi| {
            if let SearchQueryInput::PostgresExpression { expr } = sqi {
                expr.init(planstate);
                cnt += 1;
            }
        });
        cnt
    }

    pub fn solve_postgres_expressions(&mut self, expr_context: *mut pg_sys::ExprContext) {
        assert!(
            !expr_context.is_null(),
            "expr_context was never initialized"
        );
        unsafe { pg_sys::MemoryContextReset((*expr_context).ecxt_per_tuple_memory) };
        self.solve_postgres_expressions_no_reset(expr_context);
    }

    /// Same as `solve_postgres_expressions`, but does not reset
    /// `ecxt_per_tuple_memory` first. Callers solving several `SearchQueryInput`s
    /// against the same `ExprContext` in one pass (e.g. `JoinCSClause`, which visits
    /// multiple sources' queries) must reset the context once themselves before the
    /// first call, then use this variant for every subsequent one in the pass —
    /// otherwise each call's reset frees the rewritten expression tree solved by the
    /// call before it, and anything reading the earlier tree afterward (e.g. rebaking
    /// the logical plan) sees a dangling pointer.
    pub fn solve_postgres_expressions_no_reset(&mut self, expr_context: *mut pg_sys::ExprContext) {
        assert!(
            !expr_context.is_null(),
            "expr_context was never initialized"
        );
        unsafe {
            PgMemoryContexts::For((*expr_context).ecxt_per_tuple_memory).switch_to(|_| {
                let sqi_typoid = searchqueryinput_typoid();
                self.visit(&mut |sqi| match sqi {
                    SearchQueryInput::PostgresExpression { expr } => {
                        if let Some(resolved_sqi) = expr.solve(expr_context, sqi_typoid) {
                            *sqi = resolved_sqi;
                        } else {
                            // PostgresExpression evaluated to NULL (e.g., subquery returned no results).
                            // Keep NULL distinct from `Empty` so a negation can treat `NOT NULL` as
                            // NULL, which matches nothing, while `NOT Empty` matches every row.
                            pgrx::debug1!(
                                "PostgresExpression evaluated to NULL for expression: {}",
                                pgrx::node_to_string(expr.node()).unwrap_or("unknown")
                            );
                            *sqi = SearchQueryInput::Null;
                        }
                    }
                    SearchQueryInput::HeapFilter {
                        always_filters,
                        recheck_filters,
                        ..
                    } => {
                        for filter in always_filters.iter_mut().chain(recheck_filters.iter_mut()) {
                            filter.solve_parameters(expr_context);
                        }
                    }
                    _ => {}
                });
            })
        }
    }
}

impl PostgresExpression {
    fn init(&mut self, planstate: *mut pg_sys::PlanState) {
        unsafe {
            let expr_state = pg_sys::ExecInitExpr(self.node().cast(), planstate);
            self.set_expr_state(expr_state);
        }
    }

    fn solve(
        &self,
        expr_context: *mut pg_sys::ExprContext,
        sqi_typoid: pg_sys::Oid,
    ) -> Option<SearchQueryInput> {
        unsafe {
            assert!(pg_sys::exprType(self.node().cast()) == sqi_typoid);

            let mut is_null = false;
            let expr_state = self.expr_state();

            let result = pg_sys::ExecEvalExpr(expr_state, expr_context, &mut is_null);
            SearchQueryInput::from_datum(result, is_null)
        }
    }
}

pub trait SolvePostgresExpressions {
    fn init_postgres_expressions(&mut self, planstate: *mut pg_sys::PlanState);
    fn has_postgres_expressions(&mut self) -> bool;
    fn has_parameters(&mut self) -> bool;
    fn solve_postgres_expressions(&mut self, expr_context: *mut pg_sys::ExprContext);

    /// Returns the runtime context to solve this query in, or `None` when there is nothing to
    /// solve. Called from `begin_custom_scan`, before `init_search_query_input` has run, so
    /// `has_postgres_expressions` and `has_parameters` must answer from the base query.
    #[must_use = "retain the returned runtime context for solving expressions"]
    unsafe fn init_expr_context(
        &mut self,
        estate: *mut pg_sys::EState,
    ) -> Option<NonNull<pg_sys::ExprContext>> {
        if !(self.has_postgres_expressions() || self.has_parameters()) {
            return None;
        }

        Some(
            NonNull::new(pg_sys::CreateExprContext(estate))
                .expect("CreateExprContext returned null"),
        )
    }

    fn init_search_query_input(&mut self) {}

    /// Produce (and for workers, fill) the late-bound cursor-source cell for this
    /// scan's bitmap intersection. Scans that carry a `BitmapExec` override this.
    fn bitmap_source_cell(&mut self, _planstate: *mut pg_sys::PlanState) -> Option<BitmapCell> {
        None
    }

    /// Install `cell` on the HeapFilters that were assigned consumer ids at plan
    /// time.
    fn attach_bitmap_cell(&mut self, _cell: &BitmapCell) {}

    /// Restores the working query from its base and solves it. `runtime_context` is what
    /// `init_expr_context` returned; it is only read when there is something to solve. Calling
    /// this again is a rescan: rule 4 in the module doc applies first.
    fn prepare_query_for_execution(
        &mut self,
        planstate: *mut pg_sys::PlanState,
        runtime_context: Option<NonNull<pg_sys::ExprContext>>,
    ) {
        self.init_search_query_input();
        if self.has_postgres_expressions() || self.has_parameters() {
            let runtime_context = runtime_context
                .expect("a query with runtime expressions needs the context from init_expr_context")
                .as_ptr();
            self.init_postgres_expressions(planstate);
            self.solve_postgres_expressions(runtime_context);
        }
        // Attach after `init_search_query_input` re-clones the query from its base,
        // which wipes the serde-skipped cell.
        if let Some(cell) = self.bitmap_source_cell(planstate) {
            self.attach_bitmap_cell(&cell);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::heap_field_filter::HeapFieldFilter;
    use std::collections::BTreeSet;

    fn make_filter(desc: &str) -> HeapFieldFilter {
        unsafe { HeapFieldFilter::new(std::ptr::null_mut(), desc.to_string()) }
    }

    fn make_heap_filter(
        indexed_query: SearchQueryInput,
        always_filters: Vec<&str>,
        recheck_filters: Vec<&str>,
        uses_tid_bitmap: bool,
    ) -> SearchQueryInput {
        SearchQueryInput::HeapFilter {
            indexed_query: Box::new(indexed_query),
            always_filters: always_filters.into_iter().map(make_filter).collect(),
            recheck_filters: recheck_filters.into_iter().map(make_filter).collect(),
            uses_tid_bitmap,
            bitmap_consumer_id: uses_tid_bitmap.then_some(0),
            bitmap_cell: None,
        }
    }

    #[test]
    fn collects_uncovered_heap_filters_deduped_and_sorted() {
        let query = SearchQueryInput::Boolean {
            must: vec![
                make_heap_filter(
                    SearchQueryInput::All,
                    vec!["(z > 1)", "(a = 2)"],
                    vec![],
                    false,
                ),
                make_heap_filter(
                    SearchQueryInput::All,
                    vec!["(a = 2)", "(m < 5)"],
                    vec![],
                    false,
                ),
            ],
            should: vec![],
            must_not: vec![],
            minimum_should_match: None,
        };

        let mut filters = BTreeSet::new();
        query.collect_uncovered_heap_filters_into(&mut filters);

        assert_eq!(
            filters.into_iter().collect::<Vec<_>>(),
            vec!["(a = 2)", "(m < 5)", "(z > 1)"]
        );
    }

    #[test]
    fn excludes_bitmap_covered_heap_filters_including_lossy_always_filters() {
        let exact_covered = make_heap_filter(
            SearchQueryInput::All,
            vec![],
            vec!["(specialty = 'cardiology'::text)"],
            true,
        );
        let lossy_covered = make_heap_filter(
            exact_covered,
            vec!["starts_with(specialty, 'card'::text)"],
            vec![],
            true,
        );

        let mut filters = BTreeSet::new();
        lossy_covered.collect_uncovered_heap_filters_into(&mut filters);

        assert!(filters.is_empty());
    }

    #[test]
    fn collects_uncovered_nested_inside_covered_and_boolean_branches() {
        let inner_uncovered = make_heap_filter(
            SearchQueryInput::All,
            vec!["(cat_c = 'c1'::text)"],
            vec![],
            false,
        );
        let outer_covered =
            make_heap_filter(inner_uncovered, vec![], vec!["(cat_a = 'a1'::text)"], true);
        let query = SearchQueryInput::Boolean {
            must: vec![outer_covered],
            should: vec![SearchQueryInput::Boost {
                query: Box::new(make_heap_filter(
                    SearchQueryInput::All,
                    vec!["(flag = true)"],
                    vec![],
                    false,
                )),
                factor: 2.0,
            }],
            must_not: vec![SearchQueryInput::WithIndex {
                oid: 42.into(),
                query: Box::new(make_heap_filter(
                    SearchQueryInput::All,
                    vec!["(archived = true)"],
                    vec![],
                    false,
                )),
            }],
            minimum_should_match: None,
        };

        let mut filters = BTreeSet::new();
        query.collect_uncovered_heap_filters_into(&mut filters);

        assert_eq!(
            filters.into_iter().collect::<Vec<_>>(),
            vec!["(archived = true)", "(cat_c = 'c1'::text)", "(flag = true)",]
        );
    }
}
