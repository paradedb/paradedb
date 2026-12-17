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

//! Shared projection utilities for custom scans.
//!
//! This module contains functions for handling wrapped `BaseScan` expressions where
//! placeholder functions are nested inside other functions
//! (e.g., `pdb.score()`, `pdb.snippet()`, or `jsonb_pretty(pdb.agg(...) OVER ())`).
#![allow(clippy::unnecessary_cast)]
#![allow(
    clippy::missing_safety_doc,
    clippy::not_unsafe_ptr_arg_deref,
    unsafe_op_in_unsafe_fn
)]

use crate::api::FieldName;
use crate::api::HashMap;
use crate::api::Varno;
use crate::api::operator::ReturnedNodePointer;
use crate::nodecast;
use crate::postgres::customscan::basescan::projections::snippet::{
    SnippetType, extract_snippet, extract_snippet_positions, extract_snippets,
};
use crate::postgres::customscan::range_table::{
    is_inheritance_parent, rte_is_parent, rte_is_partitioned,
};
use crate::postgres::node::{MutateControl, NodeExt, WalkControl};
use crate::postgres::var::VarContext;
use crate::postgres::var::find_one_fieldname;
use crate::postgres::var::find_one_var;
use pgrx::{Internal, PgList, pg_extern, pg_sys};
use tantivy::snippet::SnippetGenerator;

// Anchored in `_SUBCRATE_PGRX_ANCHORS` in `pg_search/src/lib.rs` so the `cdylib` linker retains
// this C-ABI symbol.
#[pg_extern(schema = "pdb", immutable, parallel_safe)]
pub unsafe fn placeholder_support(arg: Internal) -> ReturnedNodePointer {
    // We "simplify" calls to `pdb.score(<anyelement>)` by wrapping (a copy of) its `FuncExpr`
    // node in a `PlaceHolderVar`. This ensures that Postgres won't lose the scores when they're
    // emitted by our custom scan from underneath:
    // - JOIN nodes (Hash Join, Merge Join, etc.)
    // - Gather nodes (parallel aggregation)
    //
    // Without PlaceHolderVar, PostgreSQL may decide to re-evaluate the score function at a higher
    // level (e.g., in the Aggregate node above a Gather), which fails because scores can only be
    // computed within our Custom Scan execution context.
    if let Some(srs) = nodecast!(
        SupportRequestSimplify,
        arg.unwrap().unwrap().cast_mut_ptr::<pg_sys::Node>()
    ) {
        if (*srs).root.is_null() {
            return ReturnedNodePointer::unsupported();
        }

        let root = (*srs).root;
        let has_aggs = !(*root).parse.is_null() && (*(*root).parse).hasAggs;

        // We walk the jointree instead of checking hasJoinRTEs because
        // anti/semi-joins (from NOT EXISTS/EXISTS sublinks pulled up by
        // pull_up_sublinks) create JoinExpr nodes without setting hasJoinRTEs.
        let has_joins = !(*root).parse.is_null()
            && (*(*root).parse).jointree.any(|node| {
                (*node).type_ == pg_sys::NodeTag::T_JoinExpr
                    // Comma joins have multiple fromlist entries without a JoinExpr.
                    || nodecast!(FromExpr, node).is_some_and(|from_expr| {
                        PgList::<pg_sys::Node>::from_pg((*from_expr).fromlist).len() > 1
                    })
            });

        let mut vars = (*srs).fcall.collect_nodes::<pg_sys::Var>();

        // PostgreSQL computes the select list of an inheritance parent above the `Append`.
        // The PlaceHolderVar makes it compute the call in the scan of each table instead.
        let reads_inheritance_parent =
            vars.len() == 1 && var_reads_inheritance_parent(root, vars[0]);

        if !has_joins && !has_aggs && !reads_inheritance_parent {
            // No joins, no aggregates and no inheritance parent - PlaceHolderVar provides no benefit
            return ReturnedNodePointer::unsupported();
        }

        assert!(vars.len() == 1, "function is improperly defined or called");
        let var = vars.pop().unwrap();

        let phrels = pg_sys::bms_make_singleton((*var).varno as _);
        let phv = pg_sys::submodules::ffi::pg_guard_ffi_boundary(|| {
            #[allow(improper_ctypes)]
            #[rustfmt::skip]
            unsafe extern "C-unwind" {
                fn make_placeholder_expr(root: *mut pg_sys::PlannerInfo, expr: *mut pg_sys::Expr, phrels: pg_sys::Relids) -> *mut pg_sys::PlaceHolderVar;
            }

            make_placeholder_expr(
                (*srs).root,
                pg_sys::copyObjectImpl((*srs).fcall.cast()).cast(),
                phrels,
            )
        });

        // copy these properties up from the Var to its placeholder
        (*phv).phlevelsup = (*var).varlevelsup;
        #[cfg(not(feature = "pg15"))]
        {
            (*phv).phnullingrels = (*var).varnullingrels;
        }

        return ReturnedNodePointer::from_node(phv.cast());
    }

    ReturnedNodePointer::unsupported()
}

/// True if `var` reads the parent of an inheritance tree that the query names without `ONLY`.
unsafe fn var_reads_inheritance_parent(
    root: *mut pg_sys::PlannerInfo,
    var: *mut pg_sys::Var,
) -> bool {
    let parse = (*root).parse;
    if (*var).varlevelsup != 0 || (*var).varno <= 0 || parse.is_null() {
        return false;
    }

    let rtable = (*parse).rtable;
    if (*var).varno as usize > PgList::<pg_sys::RangeTblEntry>::from_pg(rtable).len() {
        return false;
    }
    let rte = pgrx::rt_fetch!((*var).varno as pg_sys::Index, rtable).get();
    is_inheritance_parent(rte)
}

/// find all [`pg_sys::FuncExpr`] nodes matching a set of known function Oids that also contain
/// a [`pg_sys::Var`] as an argument that the specified `rti` level.
///
/// Returns a [`Vec`] of the matching `FuncExpr`s and the argument `Var` that finally matched.  If
/// the function has multiple arguments that match, it's returned multiple times.
pub unsafe fn pullout_funcexprs(
    node: *mut pg_sys::Node,
    funcids: &[pg_sys::Oid],
    rti: i32,
    root: *mut pg_sys::PlannerInfo,
) -> Vec<(*mut pg_sys::FuncExpr, *mut pg_sys::Var, FieldName)> {
    let mut matches = Vec::new();
    node.walk(|node| {
        if let Some(funcexpr) = nodecast!(FuncExpr, node)
            && funcids.contains(&(*funcexpr).funcid)
        {
            let args = PgList::<pg_sys::Node>::from_pg((*funcexpr).args);
            for arg in args.iter_ptr() {
                if let (Some(var), Some(fieldname)) = (
                    find_one_var(VarContext::Planner(root), arg),
                    find_one_fieldname(VarContext::Planner(root), arg),
                ) {
                    let same_layer = (*var).varno as i32 == rti
                        || (rte_is_partitioned(root, (*var).varno as pg_sys::Index)
                            && rte_is_parent(
                                root,
                                rti as pg_sys::Index,
                                (*var).varno as pg_sys::Index,
                            ));
                    if same_layer {
                        matches.push((funcexpr, var, fieldname));
                    }
                }
            }
            return WalkControl::SkipChildren;
        }
        WalkControl::Continue
    });
    matches
}

/// Index of a column in the slot of a [`PlaceholderProjection`].
pub type PlaceholderColumn = usize;

/// The types of the placeholder values (score, snippets, aggregates) that a scan gives to its
/// projection for each row.
///
/// The values live in a virtual slot, and the target list reads them through `OUTER_VAR`s.
/// A `Const` can't carry them: `ExecBuildProjectionInfo` copies its value, so the scan would
/// have to build the projection again for each row. Each build initializes every `SubPlan` of
/// the target list again, in per-tuple memory, and the plan state keeps a pointer to it.
#[derive(Default)]
pub struct PlaceholderColumns(Vec<pg_sys::Oid>);

impl PlaceholderColumns {
    /// Adds a column, and returns it together with a `Var` that reads it.
    pub unsafe fn add(
        &mut self,
        typoid: pg_sys::Oid,
        collation: pg_sys::Oid,
    ) -> (PlaceholderColumn, *mut pg_sys::Var) {
        self.0.push(typoid);
        let var = pg_sys::makeVar(
            pg_sys::OUTER_VAR,
            self.0.len() as pg_sys::AttrNumber,
            typoid,
            -1,
            collation,
            0,
        );
        (self.0.len() - 1, var)
    }

    /// Builds the projection of `targetlist`, which reads these columns through the `Var`s that
    /// [`Self::add`] returned.
    ///
    /// # Safety
    /// `targetlist` and the current memory context must live as long as `planstate`.
    pub unsafe fn build_projection(
        &self,
        targetlist: *mut pg_sys::List,
        planstate: *mut pg_sys::PlanState,
        scan_tupdesc: pg_sys::TupleDesc,
    ) -> PlaceholderProjection {
        let tupdesc = pg_sys::CreateTemplateTupleDesc(self.0.len() as _);
        for (i, typoid) in self.0.iter().enumerate() {
            pg_sys::TupleDescInitEntry(
                tupdesc,
                (i + 1) as pg_sys::AttrNumber,
                std::ptr::null(),
                *typoid,
                -1,
                0,
            );
        }
        let slot =
            pg_sys::ExecInitExtraTupleSlot((*planstate).state, tupdesc, &pg_sys::TTSOpsVirtual);
        // The slot always holds a valid virtual tuple, so `PlaceholderProjection::set` can write
        // into its arrays directly.
        pg_sys::ExecStoreAllNullTuple(slot);

        let proj_info = pg_sys::ExecBuildProjectionInfo(
            targetlist,
            (*planstate).ps_ExprContext,
            (*planstate).ps_ResultTupleSlot,
            planstate,
            scan_tupdesc,
        );
        PlaceholderProjection { proj_info, slot }
    }
}

/// A projection that reads its placeholder values from a virtual slot. It's built one time for
/// the scan, see [`PlaceholderColumns`].
#[derive(Clone, Copy)]
pub struct PlaceholderProjection {
    proj_info: *mut pg_sys::ProjectionInfo,
    slot: *mut pg_sys::TupleTableSlot,
}

impl PlaceholderProjection {
    /// Sets the value of `column` for the next [`Self::project`]. `None` is `NULL`.
    #[inline(always)]
    pub unsafe fn set(&self, column: PlaceholderColumn, datum: Option<pg_sys::Datum>) {
        *(*self.slot).tts_values.add(column) = datum.unwrap_or_else(pg_sys::Datum::null);
        *(*self.slot).tts_isnull.add(column) = datum.is_none();
    }

    #[inline(always)]
    pub unsafe fn project(
        &self,
        scan_slot: *mut pg_sys::TupleTableSlot,
    ) -> *mut pg_sys::TupleTableSlot {
        let econtext = (*self.proj_info).pi_exprContext;
        (*econtext).ecxt_scantuple = scan_slot;
        (*econtext).ecxt_outertuple = self.slot;
        pg_sys::ExecProject(self.proj_info)
    }
}

#[allow(clippy::too_many_arguments)]
#[allow(clippy::type_complexity)]
pub unsafe fn inject_placeholders(
    targetlist: *mut pg_sys::List,
    rti: pg_sys::Index,
    score_funcoids: [pg_sys::Oid; 2],
    explain_score_funcoid: pg_sys::Oid,
    snippet_funcoids: [pg_sys::Oid; 2],
    snippets_funcoids: [pg_sys::Oid; 2],
    snippet_positions_funcoids: [pg_sys::Oid; 2],
    attname_lookup: &HashMap<(Varno, pg_sys::AttrNumber), FieldName>,
    snippet_generators: &HashMap<SnippetType, Option<SnippetGenerator>>,
    columns: &mut PlaceholderColumns,
) -> (
    *mut pg_sys::List,
    PlaceholderColumn,
    PlaceholderColumn,
    HashMap<SnippetType, Vec<PlaceholderColumn>>,
) {
    let (score_placeholder, score_var) = columns.add(pg_sys::FLOAT4OID, pg_sys::Oid::INVALID);
    let (score_explanation_placeholder, score_explanation_var) =
        columns.add(pg_sys::JSONBOID, pg_sys::Oid::INVALID);
    let mut snippet_placeholders = HashMap::<SnippetType, Vec<PlaceholderColumn>>::default();
    let targetlist = targetlist.mutate(|node| {
        let Some(funcexpr) = nodecast!(FuncExpr, node) else {
            return MutateControl::Continue;
        };
        if score_funcoids.contains(&(*funcexpr).funcid) {
            return MutateControl::Replace(score_var.cast());
        }
        if (*funcexpr).funcid == explain_score_funcoid {
            return MutateControl::Replace(score_explanation_var.cast());
        }

        let mut snippet = extract_snippet(funcexpr, rti, snippet_funcoids, attname_lookup);
        if let Some(kind) = extract_snippets(funcexpr, rti, snippets_funcoids, attname_lookup) {
            snippet = Some(kind);
        }
        if let Some(kind) =
            extract_snippet_positions(funcexpr, rti, snippet_positions_funcoids, attname_lookup)
        {
            snippet = Some(kind);
        }
        if let Some(kind) = snippet
            && snippet_generators.contains_key(&kind)
        {
            let (column, var) = columns.add(kind.nodeoid(), pg_sys::DEFAULT_COLLATION_OID);
            snippet_placeholders.entry(kind).or_default().push(column);
            return MutateControl::Replace(var.cast());
        }
        MutateControl::Continue
    });
    (
        targetlist.cast(),
        score_placeholder,
        score_explanation_placeholder,
        snippet_placeholders,
    )
}
