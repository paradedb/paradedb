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

use crate::postgres::catalog::is_ltree_oid;
use crate::postgres::customscan::CreateUpperPathsHookArgs;
use crate::postgres::customscan::aggregatescan::{
    CustomScanBuildError, GroupingPushdownDeclineReason,
};
use crate::postgres::customscan::pullup::{Access, ResTarget, ResolvedFastField, SourceContext};
use crate::postgres::node::{NodeExt, WalkControl};
use crate::postgres::types::TantivyValue;
use crate::postgres::utils::{is_unnest_func, strip_relabel, strip_unnest_and_relabel};
use crate::postgres::var::{VarContext, find_one_resolved_var_and_fieldname};
use crate::schema::{FieldSource, SearchFieldType};
use pgrx::{PgList, PgOid, pg_sys};

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct GroupingColumn {
    pub field_name: String,
    pub original_type_oid: pg_sys::Oid,
    /// True when the NULL bucket of this column is keyed by a string sentinel (text, bool and
    /// JSON fields), as opposed to a number such as `i64::MAX`.
    #[serde(default)]
    pub string_null_sentinel: bool,
}

#[derive(Default, Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct GroupByClause {
    grouping_columns: Vec<GroupingColumn>,
    /// Planning-time `PathKey` for each grouping column whose Tantivy key order
    /// matches PostgreSQL's ordering for that `PathKey` (`None` when the column
    /// was resolved through a runtime `CoerceViaIO` cast or `UNNEST`).
    /// Aligned 1-to-1 with `grouping_columns`.
    #[serde(skip)]
    sortable_pathkeys: Vec<Option<*mut pg_sys::PathKey>>,
}

impl GroupByClause {
    pub fn grouping_columns(&self) -> Vec<GroupingColumn> {
        self.grouping_columns.clone()
    }

    pub(super) fn sortable_columns(
        &self,
    ) -> impl Iterator<Item = (&GroupingColumn, Option<*mut pg_sys::PathKey>)> {
        debug_assert_eq!(
            self.grouping_columns.len(),
            self.sortable_pathkeys.len(),
            "sortable_columns should only be called during planning"
        );
        self.grouping_columns
            .iter()
            .zip(self.sortable_pathkeys.iter().copied())
    }

    pub fn explain_output(&self) -> Box<dyn Iterator<Item = (String, String)>> {
        if self.grouping_columns.is_empty() {
            return Box::new(std::iter::empty());
        }

        let joined = self
            .grouping_columns
            .iter()
            .map(|column| column.field_name.as_str())
            .collect::<Vec<_>>()
            .join(", ");

        Box::new(std::iter::once((String::from("Group By"), joined)))
    }
}

/// Classification of the wrappers between a grouping expression and its stripped inner node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValidatedGroupingCast {
    /// Only order-preserving wrappers (`RelabelType`, `PlaceHolderVar`, or `unnest()`).
    Identity,
    /// Includes a runtime-decoded `CoerceViaIO` cast (e.g. `int4::text`): grouping equality
    /// matches the base fast field, but its sort order may differ from the cast type's order.
    RuntimeIoCast,
}

/// Result of resolving casts on a grouping expression.
pub(super) enum GroupingCastResolution {
    /// Matched an indexed expression that stores the cast result directly.
    IndexedExpr(ResolvedFastField),
    /// No cast changes the value or sort order.
    Identity,
    /// Runtime-decoded `CoerceViaIO` cast whose Tantivy fast field stores the pre-cast type.
    RuntimeIoCast,
}

/// Returns true when the Tantivy result decoder can evaluate this I/O cast of a group key.
fn can_decode_group_key_cast(original_typoid: pg_sys::Oid, expected_typoid: pg_sys::Oid) -> bool {
    expected_typoid == pg_sys::TEXTOID
        && (matches!(
            original_typoid,
            pg_sys::INT2OID | pg_sys::INT4OID | pg_sys::INT8OID | pg_sys::UUIDOID
        ) || is_ltree_oid(original_typoid))
}

/// Reject stripped casts that the backend's result decoder cannot evaluate.
pub unsafe fn validate_grouping_casts(
    expr: *mut pg_sys::Node,
    stripped: *mut pg_sys::Node,
    supports_io_cast: impl Fn(pg_sys::Oid, pg_sys::Oid) -> bool,
) -> Result<ValidatedGroupingCast, String> {
    let expected_type = unsafe { pg_sys::exprType(expr) };
    let mut saw_io_cast = false;
    let needs_evaluation = expr.walk(|node| unsafe {
        if node == stripped {
            return WalkControl::SkipChildren;
        }
        match (*node).type_ {
            pg_sys::NodeTag::T_RelabelType | pg_sys::NodeTag::T_PlaceHolderVar => {
                WalkControl::Continue
            }
            pg_sys::NodeTag::T_FuncExpr
                if is_unnest_func((*node.cast::<pg_sys::FuncExpr>()).funcid) =>
            {
                WalkControl::Continue
            }
            pg_sys::NodeTag::T_CoerceViaIO => {
                let cast = &*node.cast::<pg_sys::CoerceViaIO>();
                if cast.resulttype == expected_type
                    && supports_io_cast(pg_sys::exprType(cast.arg.cast()), expected_type)
                {
                    saw_io_cast = true;
                    WalkControl::Continue
                } else {
                    WalkControl::Break
                }
            }
            _ => WalkControl::Break,
        }
    });
    if needs_evaluation {
        return Err("grouping cast requires PostgreSQL evaluation".into());
    }
    Ok(if saw_io_cast {
        ValidatedGroupingCast::RuntimeIoCast
    } else {
        ValidatedGroupingCast::Identity
    })
}

/// Validate a Tantivy grouping cast, using an indexed expression when required.
pub(super) fn resolve_grouping_cast(
    expr: *mut pg_sys::Node,
    stripped: *mut pg_sys::Node,
    context: &SourceContext,
    access: Access,
) -> Result<GroupingCastResolution, String> {
    // The scan places `unnest()` in `custom_scan_tlist` at the element type and PostgreSQL
    // evaluates any cast above it via `ExecProject`, so the decoder must not apply that cast too.
    let supports_io_cast = |source, target| {
        !matches!(access, Access::List) && can_decode_group_key_cast(source, target)
    };
    let cast_validation = unsafe { validate_grouping_casts(expr, stripped, supports_io_cast) };
    if cast_validation.is_err()
        && let Some(indexed_field) = context.resolve_fast_field(ResTarget::Expr(expr), access)
    {
        return Ok(GroupingCastResolution::IndexedExpr(indexed_field));
    }
    match cast_validation? {
        ValidatedGroupingCast::Identity => Ok(GroupingCastResolution::Identity),
        ValidatedGroupingCast::RuntimeIoCast => Ok(GroupingCastResolution::RuntimeIoCast),
    }
}

/// Planner-only grouping extraction result pairing serialized [`GroupByClause`] metadata
/// with the PostgreSQL expression node for each grouping key (placed in `custom_scan_tlist`).
pub(super) struct ExtractedGroupBy {
    pub clause: GroupByClause,
    pub exprs: Vec<*mut pg_sys::Node>,
}

impl ExtractedGroupBy {
    pub(super) fn from_pg(
        args: &CreateUpperPathsHookArgs,
        context: &SourceContext,
    ) -> Result<Self, CustomScanBuildError> {
        let mut grouping_columns = Vec::new();
        let mut sortable_pathkeys = Vec::new();
        let mut group_exprs = Vec::new();

        // Use PostgreSQL's processed pathkeys, not `parse.groupClause`: redundant
        // GROUP BY columns may be removed, and AggregateScan eligibility validates
        // this same representation before allowing pushdown.
        for pathkey_ptr in args.group_by_pathkeys() {
            let pathkey = unsafe { &*pathkey_ptr };
            let equivclass = unsafe { &*pathkey.pk_eclass };
            let members =
                unsafe { PgList::<pg_sys::EquivalenceMember>::from_pg(equivclass.ec_members) };

            let mut found_valid_column = false;
            // Track the most recent error reason across equivalence members.
            // If no valid column is found, we report this to the caller.
            let mut last_error: Option<CustomScanBuildError> = None;

            for member in members.iter_ptr() {
                let member = unsafe { &*member };
                let (expr, is_unnest) =
                    strip_unnest_and_relabel(member.em_expr as *mut pg_sys::Node);
                let access = if is_unnest {
                    Access::List
                } else {
                    Access::Scalar
                };

                let (resolved, key_order_matches_pg) =
                    match resolve_grouping_cast(member.em_expr.cast(), expr, context, access) {
                        Ok(GroupingCastResolution::IndexedExpr(resolved)) => (resolved, !is_unnest),
                        Ok(
                            resolution @ (GroupingCastResolution::Identity
                            | GroupingCastResolution::RuntimeIoCast),
                        ) => {
                            let var_context = VarContext::from_planner(args.root);
                            let (resolved, field_name) = unsafe {
                                find_one_resolved_var_and_fieldname(
                                    var_context,
                                    context,
                                    expr,
                                    access,
                                )
                            };
                            let Some(resolved) = resolved else {
                                last_error = Some(match field_name {
                                    Some(name) => unresolved_reason(context, &name, is_unnest)?,
                                    None => {
                                        "could not resolve grouping column from expression".into()
                                    }
                                });
                                continue;
                            };
                            let order_matches = !is_unnest
                                && matches!(resolution, GroupingCastResolution::Identity);
                            (resolved, order_matches)
                        }
                        Err(error) => {
                            last_error = Some(error.into());
                            continue;
                        }
                    };

                let field_type = resolved
                    .field
                    .field_type()
                    .expect("All returned fast fields at this point should have a field type");
                if field_type.is_numeric() {
                    return Err(format!(
                        "grouping field {} is numeric, which is not supported",
                        resolved.field.name(),
                    )
                    .into());
                }
                if field_type.is_uuid_bytes() {
                    return Err(uuid_grouping_unsupported(&resolved.field.name()).into());
                }
                if !resolved.field.is_array() && is_unnest {
                    unreachable!(
                        "Postgres should not allow UNNEST() on a non-array column: {}",
                        resolved.field.name()
                    );
                }

                // Strip outer RelabelType (e.g., EquivalenceClass wraps VARCHAR columns in a
                // RelabelType to TEXT) so `custom_scan_tlist` holds the base `Var` or grouping
                // expression and `set_customscan_references` can match both plain `Var`s and
                // relabeled expressions in `plan.targetlist`.
                let key_expr = unsafe { strip_relabel(member.em_expr.cast()) };
                let key_type = unsafe { pg_sys::exprType(key_expr) };
                if !TantivyValue::supports_oid(PgOid::from(key_type)) {
                    last_error = Some(CustomScanBuildError::Incompatible(format!(
                        "grouping column {} has unsupported type",
                        resolved.field.name(),
                    )));
                    continue;
                }

                // Target-list expressions over the grouping key (casts, operators, wrappers)
                // are evaluated by PostgreSQL's `ExecProject` above `ss_ScanTupleSlot`.
                // Casts inside the `GROUP BY` clause itself are validated above via
                // `resolve_grouping_cast` and decoded in `group_key_to_datum`.
                let original_type_oid = field_type.typeoid().value();
                let string_null_sentinel = matches!(
                    field_type,
                    SearchFieldType::Text(_)
                        | SearchFieldType::Tokenized(..)
                        | SearchFieldType::Bool(_)
                        | SearchFieldType::Json(_)
                );
                grouping_columns.push(GroupingColumn {
                    field_name: resolved.field.name(),
                    original_type_oid,
                    string_null_sentinel,
                });
                sortable_pathkeys.push(key_order_matches_pg.then_some(pathkey_ptr));
                group_exprs.push(key_expr);
                found_valid_column = true;
                break; // Found a valid grouping column for this pathkey
            }

            if !found_valid_column {
                if let Some(err) = last_error {
                    return Err(err);
                } else {
                    return Err("grouping column could not be found".into());
                }
            }
        }

        // PostgreSQL groups on no key when the WHERE clause pins every key to a
        // constant. The query then has one group or none, which this backend
        // cannot tell apart.
        let parse = args.root().parse;
        if grouping_columns.is_empty() && unsafe { !(*parse).groupClause.is_null() } {
            return Err(GroupingPushdownDeclineReason::MissingPathKeys
                .detail()
                .into());
        }

        Ok(Self {
            clause: GroupByClause {
                grouping_columns,
                sortable_pathkeys,
            },
            exprs: group_exprs,
        })
    }
}

fn uuid_grouping_unsupported(name: &str) -> String {
    format!("grouping field {name} is a uuid stored as bytes, which this aggregate cannot group")
}

/// Why `name` did not resolve as a grouping column. `Err` declines outright,
/// `Ok` is a reason to keep trying the other equivalence members.
fn unresolved_reason(
    source: &SourceContext,
    name: &str,
    is_unnest: bool,
) -> Result<CustomScanBuildError, CustomScanBuildError> {
    let Some(hf) = source.resolve_heap_field(ResTarget::Field(name)) else {
        let reason = format!("grouping column {name} is missing from index");
        return Ok(source.unreadable(ResTarget::Field(name), reason));
    };
    if hf.field.field_type().is_numeric() {
        return Err(format!("grouping field {name} is numeric, which is not supported").into());
    }
    if hf.field.is_uuid_bytes() {
        return Err(uuid_grouping_unsupported(name).into());
    }
    if !hf.field.is_fast() {
        let field = source.not_columnar(format!("grouping column \"{name}\""), name);
        return Ok(CustomScanBuildError::NotColumnar(field));
    }
    if hf.data.is_array && !is_unnest {
        return Err(CustomScanBuildError::Fixable(format!(
            "grouping field {name} is an array, which requires UNNEST() to be used in GROUP BY"
        )));
    }
    if matches!(
        hf.data.source,
        FieldSource::Expression { .. } | FieldSource::CompositeField { .. }
    ) {
        return Ok(format!(
            "grouping column {name} is indexed as a computed expression, which cannot be read back as the column"
        )
        .into());
    }
    Ok(format!("could not resolve grouping column {name}").into())
}

/// Returns true if the grouped output has a column that PostgreSQL does not
/// group on.
///
/// PostgreSQL does not group on a key that the WHERE clause pins to a constant
/// (`pathkey_is_redundant`), or on a key that the primary key or a unique
/// `NOT NULL` index decides (`remove_useless_groupby_columns`). The query can
/// also return a column that the primary key decides, and the planner takes
/// columns out of expressions that a node above computes. The Agg node reads
/// all of these from one row of the group. The Tantivy backend has no row to
/// read, so such a query goes to the DataFusion backend.
pub unsafe fn has_ungrouped_column(args: &CreateUpperPathsHookArgs) -> bool {
    let Some(keys) = group_keys(args) else {
        return false;
    };
    if keys.is_empty() {
        return true;
    }
    output_exprs(args)
        .into_iter()
        .any(|expr| has_ungrouped_var(expr, &keys))
}

/// Returns the GROUP BY keys, or `None` if the query has no GROUP BY.
unsafe fn group_keys(args: &CreateUpperPathsHookArgs) -> Option<Vec<*mut pg_sys::Node>> {
    let parse = (*args.root).parse;
    if parse.is_null() || (*parse).groupClause.is_null() {
        return None;
    }
    Some(
        args.group_by_pathkeys()
            .into_iter()
            .filter(|pathkey| !(**pathkey).pk_eclass.is_null())
            .flat_map(|pathkey| {
                PgList::<pg_sys::EquivalenceMember>::from_pg((*(*pathkey).pk_eclass).ec_members)
                    .iter_ptr()
                    .map(|member| strip_relabel((*member).em_expr.cast()))
                    .collect::<Vec<_>>()
            })
            .collect(),
    )
}

/// Returns the output expressions of the grouped relation.
unsafe fn output_exprs(args: &CreateUpperPathsHookArgs) -> Vec<*mut pg_sys::Node> {
    let reltarget = args.output_rel().reltarget;
    if reltarget.is_null() {
        return Vec::new();
    }
    PgList::<pg_sys::Node>::from_pg((*reltarget).exprs)
        .iter_ptr()
        .collect()
}

/// Returns true if `expr` reads a column outside of the GROUP BY keys and the
/// aggregates. A key can be a whole expression, so the walk stops at one.
unsafe fn has_ungrouped_var(expr: *mut pg_sys::Node, keys: &[*mut pg_sys::Node]) -> bool {
    expr.walk(|node| {
        let stripped = strip_relabel(node);
        if keys
            .iter()
            .any(|key| pg_sys::equal((*key).cast(), stripped.cast()))
        {
            return WalkControl::SkipChildren;
        }
        match (*node).type_ {
            pg_sys::NodeTag::T_Aggref => WalkControl::SkipChildren,
            pg_sys::NodeTag::T_Var => WalkControl::Break,
            _ => WalkControl::Continue,
        }
    })
}
