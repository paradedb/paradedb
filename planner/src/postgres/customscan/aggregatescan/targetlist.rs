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

use crate::customscan::aggregatescan::{GroupByClause, GroupingColumn};
use crate::postgres::customscan::CreateUpperPathsHookArgs;
use crate::postgres::customscan::aggregatescan::CustomScanBuildError;
use crate::postgres::customscan::aggregatescan::aggregate_type::AggregateType;
use crate::postgres::customscan::aggregatescan::groupby::ExtractedGroupBy;
use crate::postgres::customscan::pullup::{ResTarget, SourceContext};
use crate::postgres::customscan::qual_inspect::QualExtractState;
use crate::postgres::node::{NodeExt, WalkControl};
use crate::postgres::var::{VarContext, find_one_fieldname};
use crate::query::QueryError;
use pgrx::PgList;
use pgrx::pg_sys;

#[derive(Default, Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct TargetList {
    aggregates: Vec<AggregateType>,
    groupby: GroupByClause,
    uses_our_operator: bool,
}

impl TargetList {
    /// Create a new TargetList with a single aggregate
    pub fn new(aggregate: AggregateType) -> Self {
        TargetList {
            aggregates: vec![aggregate],
            groupby: Default::default(),
            uses_our_operator: false,
        }
    }

    pub fn aggregates(&self) -> impl Iterator<Item = &AggregateType> {
        self.aggregates.iter()
    }

    pub fn aggregates_mut(&mut self) -> impl Iterator<Item = &mut AggregateType> {
        self.aggregates.iter_mut()
    }

    pub fn groupby(&self) -> &GroupByClause {
        &self.groupby
    }

    pub fn grouping_columns(&self) -> Vec<GroupingColumn> {
        self.groupby.grouping_columns()
    }

    pub fn uses_our_operator(&self) -> bool {
        self.uses_our_operator
    }

    /// Get the result type OID for the first aggregate
    pub fn singleton_result_type_oid(&self) -> pg_sys::Oid {
        let agg_count = self.aggregates().count();
        if agg_count > 1 {
            panic!(
                "first_result_type_oid should only be called on a TargetList with a single aggregate"
            );
        }
        self.aggregates()
            .next()
            .map(|agg| agg.result_type_oid())
            .unwrap_or(pg_sys::INT8OID)
    }
}

/// Planner-only extraction result for Tantivy `AggregateScan`.
///
/// Pairs the serialized [`TargetList`] with the raw PostgreSQL expression nodes
/// (`[group_exprs..., deduplicated aggrefs...]`) placed in `CustomScan.custom_scan_tlist`
/// so PostgreSQL's `set_customscan_references` and `ExecProject` handle all target-list
/// projections natively.
pub(super) struct ExtractedTantivyTarget {
    targetlist: TargetList,
    group_exprs: Vec<*mut pg_sys::Node>,
    aggrefs: Vec<*mut pg_sys::Aggref>,
}

impl ExtractedTantivyTarget {
    pub(super) fn targetlist(&self) -> &TargetList {
        &self.targetlist
    }

    pub(super) fn aggrefs(&self) -> &[*mut pg_sys::Aggref] {
        &self.aggrefs
    }

    /// Consume the extraction result into the serialized [`TargetList`] and the raw
    /// `TargetEntry` list for `CustomScan.custom_scan_tlist` (`[group_exprs..., aggrefs...]`).
    pub(super) unsafe fn into_parts(self) -> (TargetList, PgList<pg_sys::TargetEntry>) {
        let mut scan_tlist = PgList::new();
        let exprs = self
            .group_exprs
            .iter()
            .copied()
            .chain(self.aggrefs.iter().map(|aggref| aggref.cast()));
        for (offset, expr) in exprs.enumerate() {
            scan_tlist.push(pg_sys::makeTargetEntry(
                expr.cast(),
                offset as pg_sys::AttrNumber + 1,
                std::ptr::null_mut(),
                false,
            ));
        }
        (self.targetlist, scan_tlist)
    }

    pub(super) fn from_pg(
        args: &CreateUpperPathsHookArgs,
        context: &SourceContext,
    ) -> Result<Self, CustomScanBuildError> {
        let target_list =
            unsafe { PgList::<pg_sys::Expr>::from_pg((*args.output_rel().reltarget).exprs) };
        if target_list.is_empty() {
            return Err("Target list is empty".into());
        }

        let ExtractedGroupBy {
            clause: groupby_clause,
            exprs: group_exprs,
        } = ExtractedGroupBy::from_pg(args, context)?;
        let grouping_columns = groupby_clause.grouping_columns();

        let mut aggrefs: Vec<*mut pg_sys::Aggref> = Vec::new();
        let mut aggregates: Vec<AggregateType> = Vec::new();
        let mut uses_our_operator = false;

        let var_context = VarContext::from_planner(args.root() as *const _ as *mut _);

        for expr in target_list.iter_ptr() {
            let mut walk_err: Option<CustomScanBuildError> = None;
            expr.cast::<pg_sys::Node>().walk(|node| {
                // Any subexpression equal to a resolved grouping expression will be replaced
                // by an `INDEX_VAR` in `set_customscan_references`; do not descend into its
                // children (which may contain base `Var`s or `UNNEST()`).
                if group_exprs
                    .iter()
                    .any(|&ge| unsafe { pg_sys::equal(ge.cast(), node.cast()) })
                {
                    return WalkControl::SkipChildren;
                }

                match unsafe { (*node).type_ } {
                    pg_sys::NodeTag::T_Aggref => {
                        let aggref = node.cast::<pg_sys::Aggref>();
                        if !aggrefs
                            .iter()
                            .any(|&known| unsafe { pg_sys::equal(known.cast(), aggref.cast()) })
                        {
                            // TODO: Support DISTINCT
                            if unsafe { !(*aggref).aggdistinct.is_null() } {
                                walk_err = Some("DISTINCT is not supported".into());
                                return WalkControl::Break;
                            }

                            let mut qual_state = QualExtractState::default();
                            let mut aggregate = match unsafe {
                                AggregateType::try_from(aggref, args.root, &mut qual_state, context)
                            } {
                                Ok(agg) => agg,
                                Err(error) => {
                                    // These errors tell the user what to change.
                                    walk_err = Some(if error.is::<QueryError>() {
                                        CustomScanBuildError::Fixable(error.to_string())
                                    } else {
                                        error.to_string().into()
                                    });
                                    return WalkControl::Break;
                                }
                            };
                            uses_our_operator = uses_our_operator || qual_state.uses_our_operator;
                            aggregate.mark_group_key(&grouping_columns);

                            // If we identified a pdb.agg() custom aggregate, we MUST handle it
                            // via AggregateScan regardless of which operator is in the WHERE clause.
                            // The placeholder pdb.agg() state function will error if PostgreSQL's
                            // standard aggregate machinery tries to process it.
                            if matches!(aggregate, AggregateType::Custom { .. }) {
                                uses_our_operator = true;
                            }

                            if let Some(field_name) = aggregate.field_name() {
                                if let Some(hf) =
                                    context.resolve_heap_field(ResTarget::Field(&field_name))
                                {
                                    if !hf.field.is_fast() {
                                        let what =
                                            format!("aggregate input field \"{field_name}\"");
                                        walk_err = Some(CustomScanBuildError::NotColumnar(
                                            context.not_columnar(what, &field_name),
                                        ));
                                        return WalkControl::Break;
                                    }
                                } else {
                                    walk_err = Some(
                                        format!("Field '{}' not found in schema", field_name)
                                            .into(),
                                    );
                                    return WalkControl::Break;
                                }
                            }

                            aggrefs.push(aggref);
                            aggregates.push(aggregate);
                        }
                        WalkControl::SkipChildren
                    }
                    pg_sys::NodeTag::T_Var => {
                        let msg =
                            if let Some(name) = unsafe { find_one_fieldname(var_context, node) } {
                                format!("Field '{}' is not a grouping column", name.into_inner())
                            } else {
                                "Column reference is not a grouping column".to_string()
                            };
                        walk_err = Some(msg.into());
                        WalkControl::Break
                    }
                    pg_sys::NodeTag::T_WindowFunc => {
                        walk_err = Some(
                            "Window functions are not supported in Tantivy Aggregate Scan".into(),
                        );
                        WalkControl::Break
                    }
                    pg_sys::NodeTag::T_GroupingFunc => {
                        walk_err = Some(
                            "GROUPING() expressions are not supported in Tantivy Aggregate Scan"
                                .into(),
                        );
                        WalkControl::Break
                    }
                    pg_sys::NodeTag::T_FuncExpr
                        if unsafe { (*node.cast::<pg_sys::FuncExpr>()).funcretset } =>
                    {
                        walk_err =
                            Some("Set-returning functions in target list are not supported".into());
                        WalkControl::Break
                    }
                    pg_sys::NodeTag::T_OpExpr
                        if unsafe { (*node.cast::<pg_sys::OpExpr>()).opretset } =>
                    {
                        walk_err =
                            Some("Set-returning operators in target list are not supported".into());
                        WalkControl::Break
                    }
                    _ => WalkControl::Continue,
                }
            });

            if let Some(err) = walk_err {
                return Err(err);
            }
        }

        if group_exprs.is_empty() && aggrefs.is_empty() {
            return Err("Target list contains no grouping columns or aggregates".into());
        }

        Ok(Self {
            targetlist: TargetList {
                aggregates,
                groupby: groupby_clause,
                uses_our_operator,
            },
            group_exprs,
            aggrefs,
        })
    }
}
