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
#![allow(clippy::not_unsafe_ptr_arg_deref, unsafe_op_in_unsafe_fn)]

use crate::api::operator::is_paradedb_search_operator;
use crate::nodecast;
use crate::postgres::utils::is_unnest_func;
use pgrx::{PgList, pg_guard, pg_sys};
use std::collections::HashSet;

/// A Var reference with its range table index and attribute number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct VarRef {
    /// Range table index (varno)
    pub rti: pg_sys::Index,
    /// Attribute number (varattno), 1-indexed
    pub attno: pg_sys::AttrNumber,
}

pub enum WalkControl {
    Continue,
    SkipChildren,
    Break,
}

pub enum MutateControl {
    Continue,
    Replace(*mut pg_sys::Node),
    VisitChild(*mut pg_sys::Node),
}

/// Expression-tree traversal in PostgreSQL's child order, including the root.
/// Null pointers are empty trees. A walk follows the clause of a `RestrictInfo`.
/// Query contents and other planner nodes need their own traversal.
///
/// The receiver must be null or a valid PostgreSQL expression tree. Other pointers must
/// be valid for their declared types. Visitors may change fields, but must keep the tree
/// valid and must not free nodes during traversal.
pub trait NodeExt: Copy {
    /// Returns true if a visitor stopped traversal with `WalkControl::Break`.
    fn walk<F: FnMut(*mut pg_sys::Node) -> WalkControl>(self, visitor: F) -> bool;

    /// # Safety
    /// The visitor must keep the input tree intact. Each replacement must match the type
    /// and lifetime required by its parent.
    unsafe fn mutate(
        self,
        visitor: impl FnMut(*mut pg_sys::Node) -> MutateControl,
    ) -> *mut pg_sys::Node;

    fn any(self, mut predicate: impl FnMut(*mut pg_sys::Node) -> bool) -> bool {
        self.walk(|node| {
            if predicate(node) {
                WalkControl::Break
            } else {
                WalkControl::Continue
            }
        })
    }

    fn visit(self, mut visitor: impl FnMut(*mut pg_sys::Node)) {
        self.walk(|node| {
            visitor(node);
            WalkControl::Continue
        });
    }

    fn find_node<T: pg_sys::PgNode>(self) -> Option<*mut T> {
        let mut found = None;
        self.any(|node| {
            if T::CAST_TAGS.contains(&unsafe { (*node).type_ }) {
                found = Some(node.cast());
                true
            } else {
                false
            }
        });
        found
    }

    fn find_single_node<T: pg_sys::PgNode>(self) -> Option<*mut T> {
        let mut found = None;
        let multiple = self.walk(|node| {
            if T::CAST_TAGS.contains(&unsafe { (*node).type_ }) {
                if found.is_some() {
                    return WalkControl::Break;
                }
                found = Some(node.cast());
            }
            WalkControl::Continue
        });
        if multiple { None } else { found }
    }

    fn collect_nodes<T: pg_sys::PgNode>(self) -> Vec<*mut T> {
        let mut nodes = Vec::new();
        self.visit(|node| {
            if T::CAST_TAGS.contains(&unsafe { (*node).type_ }) {
                nodes.push(node.cast());
            }
        });
        nodes
    }

    fn collect_rtis(self) -> HashSet<pg_sys::Index> {
        let mut rtis = HashSet::new();
        self.visit(|node| {
            if let Some(var) = unsafe { nodecast!(Var, node) } {
                let varno = unsafe { (*var).varno } as pg_sys::Index;
                if varno > 0 && varno < pg_sys::INNER_VAR as pg_sys::Index {
                    rtis.insert(varno);
                }
            }
        });
        rtis
    }

    /// Collects positive attribute numbers; `include_special_vars` bypasses the varno filter.
    fn collect_var_refs(self, include_special_vars: bool) -> Vec<VarRef> {
        let mut vars = Vec::new();
        self.visit(|node| {
            if let Some(var) = unsafe { nodecast!(Var, node) } {
                let var = unsafe { &*var };
                let varno = var.varno as pg_sys::Index;
                if var.varattno > 0
                    && (include_special_vars
                        || (varno > 0 && varno < pg_sys::INNER_VAR as pg_sys::Index))
                {
                    vars.push(VarRef {
                        rti: varno,
                        attno: var.varattno,
                    });
                }
            }
        });
        vars
    }

    fn collect_subplan_ids(self, ids: &mut crate::api::HashSet<i32>) {
        self.visit(|node| {
            if let Some(subplan) = unsafe { nodecast!(SubPlan, node) } {
                ids.insert(unsafe { (*subplan).plan_id });
            }
        });
    }

    fn contains_type(self, tag: pg_sys::NodeTag) -> bool {
        self.any(|node| unsafe { (*node).type_ } == tag)
    }

    fn contains_var(self) -> bool {
        self.contains_type(pg_sys::NodeTag::T_Var)
    }

    /// Returns true if the expression contains a base-relation system column (`varattno < 0`)
    /// or whole-row reference (`varattno == 0`).
    fn contains_system_or_whole_row_var(self) -> bool {
        self.any(|node| {
            unsafe { nodecast!(Var, node) }.is_some_and(|var| {
                let var = unsafe { &*var };
                let varno = var.varno as pg_sys::Index;
                var.varattno <= 0 && varno > 0 && varno < pg_sys::INNER_VAR as pg_sys::Index
            })
        })
    }

    fn contains_param(self) -> bool {
        self.contains_type(pg_sys::NodeTag::T_Param)
    }

    fn contains_aggref(self) -> bool {
        self.contains_type(pg_sys::NodeTag::T_Aggref)
    }

    fn contains_window_func(self) -> bool {
        self.contains_type(pg_sys::NodeTag::T_WindowFunc)
    }

    fn contains_param_kind(self, kind: pg_sys::ParamKind::Type) -> bool {
        self.any(|node| {
            unsafe { nodecast!(Param, node) }
                .is_some_and(|param| unsafe { (*param).paramkind } == kind)
        })
    }

    fn contains_exec_param(self) -> bool {
        self.contains_param_kind(pg_sys::ParamKind::PARAM_EXEC)
    }

    /// Prepared-statement parameters are bound when a generic plan executes.
    fn contains_extern_param(self) -> bool {
        self.contains_param_kind(pg_sys::ParamKind::PARAM_EXTERN)
    }

    /// Correlated PARAM_EXEC values are not supplied by an init plan.
    ///
    /// # Safety
    /// The receiver must be null or a live PostgreSQL expression tree. A non-null
    /// `root` must point to a live planner with valid init plans. A null root panics.
    unsafe fn contains_correlated_param(self, root: *mut pg_sys::PlannerInfo) -> bool {
        assert!(!root.is_null(), "planner root must not be null");
        let root = unsafe { &*root };
        self.any(|node| {
            unsafe { nodecast!(Param, node) }.is_some_and(|param| {
                let param = unsafe { &*param };
                param.paramkind == pg_sys::ParamKind::PARAM_EXEC
                    && !unsafe { PgList::<pg_sys::SubPlan>::from_pg(root.init_plans) }
                        .iter_ptr()
                        .any(|subplan| unsafe {
                            pg_sys::list_member_int((*subplan).setParam, param.paramid)
                        })
            })
        })
    }

    fn contains_relation_reference(self, target_rti: pg_sys::Index) -> bool {
        self.any(|node| {
            unsafe { nodecast!(Var, node) }
                .is_some_and(|var| unsafe { (*var).varno } as pg_sys::Index == target_rti)
        })
    }

    fn contains_functions(self, funcids: &[pg_sys::Oid]) -> bool {
        self.any(|node| {
            unsafe { nodecast!(FuncExpr, node) }
                .is_some_and(|expr| funcids.contains(&unsafe { (*expr).funcid }))
        })
    }

    fn contains_operators(self, opnos: &[pg_sys::Oid]) -> bool {
        self.any(|node| {
            unsafe { nodecast!(OpExpr, node) }
                .is_some_and(|expr| opnos.contains(&unsafe { (*expr).opno }))
        })
    }

    fn contains_paradedb_operator(self) -> bool {
        self.any(|node| {
            unsafe { nodecast!(OpExpr, node) }
                .is_some_and(|expr| is_paradedb_search_operator(unsafe { (*expr).opno }))
        })
    }

    fn contains_unnest(self) -> bool {
        self.any(|node| {
            unsafe { nodecast!(FuncExpr, node) }
                .is_some_and(|expr| is_unnest_func(unsafe { (*expr).funcid }))
        })
    }

    fn is_complex(self) -> bool;
}

impl<T: pg_sys::PgNode> NodeExt for *mut T {
    fn is_complex(self) -> bool {
        // Only immutable expressions may be evaluated while building a cached plan.
        // STABLE functions can change between executions (for example now() or
        // current_setting()), so they need the same runtime path as parameters.
        self.any(|node| unsafe {
            nodecast!(Var, node).is_some() || nodecast!(Param, node).is_some()
        }) || unsafe { pg_sys::contain_mutable_functions(self.cast()) }
    }

    fn walk<F: FnMut(*mut pg_sys::Node) -> WalkControl>(self, mut visitor: F) -> bool {
        #[pg_guard]
        unsafe extern "C-unwind" fn push_child(
            node: *mut pg_sys::Node,
            context: *mut core::ffi::c_void,
        ) -> bool {
            if !node.is_null() {
                (*context.cast::<Vec<*mut pg_sys::Node>>()).push(node);
            }
            false
        }

        if self.is_null() {
            return false;
        }
        // The planner hook sees nested Boolean expressions before Postgres flattens them.
        let mut pending = Vec::<*mut pg_sys::Node>::new();
        let mut node = self.cast();
        loop {
            match visitor(node) {
                WalkControl::Break => return true,
                WalkControl::SkipChildren => {}
                WalkControl::Continue => unsafe {
                    if let Some(restrict) = nodecast!(RestrictInfo, node) {
                        let clause = (*restrict).clause;
                        if !clause.is_null() {
                            node = clause.cast();
                            continue;
                        }
                    } else {
                        let start = pending.len();
                        pg_sys::expression_tree_walker(
                            node,
                            Some(push_child),
                            std::ptr::from_mut(&mut pending).cast(),
                        );
                        pending[start..].reverse();
                    }
                },
            }
            let Some(next) = pending.pop() else {
                return false;
            };
            node = next;
        }
    }

    unsafe fn mutate(
        self,
        mut visitor: impl FnMut(*mut pg_sys::Node) -> MutateControl,
    ) -> *mut pg_sys::Node {
        type Node = *mut pg_sys::Node;
        enum Step {
            Visit(Node),
            Copy { node: Node, first_child: usize },
        }

        #[pg_guard]
        unsafe extern "C-unwind" fn collect_child(
            node: Node,
            context: *mut core::ffi::c_void,
        ) -> Node {
            if !node.is_null() {
                (*context.cast::<Vec<Step>>()).push(Step::Visit(node));
            }
            node
        }

        #[pg_guard]
        unsafe extern "C-unwind" fn use_child(node: Node, context: *mut core::ffi::c_void) -> Node {
            if node.is_null() {
                return node;
            }
            let children = &mut *context.cast::<std::slice::Iter<Node>>();
            *children.next().expect("missing expression child")
        }

        let mut scratch = None;
        let mut pending = vec![Step::Visit(self.cast())];
        let mut results = Vec::<Node>::new();
        while let Some(step) = pending.pop() {
            match step {
                Step::Visit(node) if node.is_null() => results.push(node),
                Step::Visit(node) => match visitor(node) {
                    MutateControl::Replace(replacement) => results.push(replacement),
                    MutateControl::VisitChild(child) => pending.push(Step::Visit(child)),
                    MutateControl::Continue => {
                        pending.push(Step::Copy {
                            node,
                            first_child: results.len(),
                        });
                        if matches!(
                            (*node).type_,
                            pg_sys::NodeTag::T_Var
                                | pg_sys::NodeTag::T_Const
                                | pg_sys::NodeTag::T_Param
                        ) {
                            continue;
                        }
                        // The Postgres walker skips `CaseWhen` nodes. The mutator visits them.
                        let start = pending.len();
                        let scratch = scratch.get_or_insert_with(|| {
                            pgrx::PgMemoryContexts::new("pg_search expression children")
                        });
                        scratch.switch_to(|_| {
                            pg_sys::expression_tree_mutator(
                                node,
                                Some(collect_child),
                                std::ptr::from_mut(&mut pending).cast(),
                            );
                        });
                        scratch.reset();
                        pending[start..].reverse();
                    }
                },
                Step::Copy { node, first_child } => {
                    let mut children = results[first_child..].iter();
                    let copy = pg_sys::expression_tree_mutator(
                        node,
                        Some(use_child),
                        std::ptr::from_mut(&mut children).cast(),
                    );
                    debug_assert!(children.as_slice().is_empty());
                    results.truncate(first_child);
                    results.push(copy);
                }
            }
        }
        results.pop().expect("missing expression root")
    }
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use super::*;
    use pgrx::PgList;
    use pgrx::prelude::*;

    unsafe fn expression_tree() -> (*mut pg_sys::Expr, [*mut pg_sys::Var; 3]) {
        let vars = [1, 2, 3]
            .map(|attno| pg_sys::makeVar(1, attno, pg_sys::BOOLOID, -1, pg_sys::InvalidOid, 0));
        let mut inner = PgList::<pg_sys::Node>::new();
        inner.push(vars[0].cast());
        inner.push(vars[1].cast());
        let inner = pg_sys::makeBoolExpr(pg_sys::BoolExprType::OR_EXPR, inner.into_pg(), -1);
        let mut outer = PgList::<pg_sys::Node>::new();
        outer.push(inner.cast());
        outer.push(vars[2].cast());
        outer.push(vars[0].cast());
        (
            pg_sys::makeBoolExpr(pg_sys::BoolExprType::AND_EXPR, outer.into_pg(), -1),
            vars,
        )
    }

    #[pg_test]
    fn node_walk_includes_root_and_preserves_order_and_duplicates() {
        unsafe {
            let (tree, vars) = expression_tree();
            assert_eq!(tree.find_node::<pg_sys::BoolExpr>(), Some(tree.cast()));
            assert_eq!(tree.find_node::<pg_sys::Var>(), Some(vars[0]));
            assert_eq!(
                tree.collect_nodes::<pg_sys::Var>(),
                vec![vars[0], vars[1], vars[2], vars[0]]
            );
            assert_eq!(vars[0].collect_nodes::<pg_sys::Var>(), vec![vars[0]]);
            assert_eq!(tree.find_single_node::<pg_sys::Var>(), None);
            assert_eq!(vars[0].find_single_node::<pg_sys::Var>(), Some(vars[0]));
            assert!(!std::ptr::null_mut::<pg_sys::Node>().any(|_| panic!("visited null")));
        }
    }

    #[pg_test]
    fn node_mutate_rewrites_each_occurrence_in_a_deep_expression() {
        const DEPTH: usize = 4096;
        unsafe {
            let var = pg_sys::makeVar(1, 1, pg_sys::BOOLOID, -1, pg_sys::InvalidOid, 0);
            let mut tree = var.cast::<pg_sys::Node>();
            for _ in 0..DEPTH {
                let mut args = PgList::new();
                args.push(tree);
                args.push(var.cast());
                tree =
                    pg_sys::makeBoolExpr(pg_sys::BoolExprType::OR_EXPR, args.into_pg(), -1).cast();
            }
            let mut attno = 0;
            let copy = tree.mutate(|node| {
                if node == var.cast() {
                    attno += 1;
                    let replacement =
                        pg_sys::makeVar(1, attno, pg_sys::BOOLOID, -1, pg_sys::InvalidOid, 0);
                    return MutateControl::Replace(replacement.cast());
                }
                MutateControl::Continue
            });
            let columns: Vec<_> = copy
                .collect_nodes::<pg_sys::Var>()
                .into_iter()
                .map(|var| (*var).varattno)
                .collect();
            assert_eq!(columns, (1..=(DEPTH + 1) as i16).collect::<Vec<_>>());
            assert_eq!(tree.collect_nodes::<pg_sys::Var>(), vec![var; DEPTH + 1]);
        }
    }

    #[pg_test]
    fn node_mutate_visits_case_arms_and_preserves_optional_fields() {
        unsafe {
            let var = pg_sys::makeVar(1, 1, pg_sys::BOOLOID, -1, pg_sys::InvalidOid, 0);
            let mut arm = PgBox::from_pg(pgrx::makeNode!(pg_sys::CaseWhen).get());
            arm.expr = var.cast();
            arm.result = var.cast();
            let mut arms = PgList::new();
            arms.push(arm.into_pg());
            let mut case = PgBox::from_pg(pgrx::makeNode!(pg_sys::CaseExpr).get());
            case.args = arms.into_pg();
            case.defresult = var.cast();

            let replacement = pg_sys::makeBoolConst(true, false);
            let mut visited = Vec::new();
            let copy = case
                .as_ptr()
                .mutate(|node| {
                    visited.push((*node).type_);
                    if node == var.cast() {
                        MutateControl::Replace(replacement)
                    } else {
                        MutateControl::Continue
                    }
                })
                .cast::<pg_sys::CaseExpr>();
            use pg_sys::NodeTag::{T_CaseExpr, T_CaseWhen, T_List, T_Var};
            assert_eq!(
                visited,
                [T_CaseExpr, T_List, T_CaseWhen, T_Var, T_Var, T_Var]
            );
            assert!((*copy).arg.is_null());
            let arms = PgList::<pg_sys::CaseWhen>::from_pg((*copy).args);
            let arm = arms.get_ptr(0).unwrap();
            assert_eq!((*arm).expr, replacement.cast());
            assert_eq!((*arm).result, replacement.cast());
            assert_eq!((*copy).defresult, replacement.cast());
        }
    }

    #[pg_test]
    fn node_walk_stops_at_first_match() {
        unsafe {
            let (tree, vars) = expression_tree();
            let mut visited = Vec::new();
            assert!(tree.any(|node| {
                visited.push(node);
                node == tree.cast()
            }));
            assert_eq!(visited, vec![tree.cast()]);

            visited.clear();
            assert!(tree.any(|node| {
                if let Some(var) = nodecast!(Var, node) {
                    visited.push(node);
                    return var == vars[1];
                }
                false
            }));
            assert_eq!(visited, vec![vars[0].cast(), vars[1].cast()]);
        }
    }

    #[pg_test]
    fn node_walk_skips_children_and_continues_with_siblings() {
        unsafe {
            let (tree, vars) = expression_tree();
            let restrict = pgrx::makeNode!(pg_sys::RestrictInfo).get();
            (*restrict).clause = tree;
            let mut visited = Vec::new();
            assert!(!restrict.walk(|node| {
                if let Some(expr) = nodecast!(BoolExpr, node)
                    && (*expr).boolop == pg_sys::BoolExprType::OR_EXPR
                {
                    return WalkControl::SkipChildren;
                }
                if let Some(var) = nodecast!(Var, node) {
                    visited.push(var);
                }
                WalkControl::Continue
            }));
            assert_eq!(visited, vec![vars[2], vars[0]]);
        }
    }

    #[pg_test]
    fn node_walk_supports_captured_state_and_in_place_mutation() {
        unsafe {
            let (tree, vars) = expression_tree();
            let mut visits = 0;
            tree.visit(|node| {
                if let Some(var) = nodecast!(Var, node) {
                    (*var).varno = 7;
                    visits += 1;
                }
            });
            assert_eq!(visits, 4);
            assert!(vars.iter().all(|var| (**var).varno == 7));
        }
    }

    #[pg_test(error = "node walk visitor failure")]
    fn node_walk_propagates_visitor_errors() {
        unsafe {
            let (tree, _) = expression_tree();
            tree.visit(|node| {
                if nodecast!(Var, node).is_some() {
                    panic!("node walk visitor failure");
                }
            });
        }
    }

    #[pg_test]
    fn node_walk_contains_unnest_at_root_and_inside_target_entry() {
        unsafe {
            let mut func = PgBox::from_pg(pgrx::makeNode!(pg_sys::FuncExpr).get());
            func.funcid = pg_sys::F_UNNEST_ANYARRAY.into();
            let func = func.into_pg();
            let target = pg_sys::makeTargetEntry(func.cast(), 1, std::ptr::null_mut(), false);
            assert!(func.contains_unnest());
            assert!(target.contains_unnest());
            (*func).funcid = pg_sys::InvalidOid;
            assert!(!target.contains_unnest());
        }
    }

    #[pg_test]
    fn node_walk_distinguishes_prepared_initplan_and_correlated_params() {
        unsafe {
            let mut param = PgBox::from_pg(pgrx::makeNode!(pg_sys::Param).get());
            param.paramkind = pg_sys::ParamKind::PARAM_EXTERN;
            param.paramid = 7;
            let param = param.into_pg();
            let mut root = PgBox::from_pg(pgrx::makeNode!(pg_sys::PlannerInfo).get());
            assert!(param.contains_param());
            assert!(param.contains_extern_param());
            assert!(!param.contains_exec_param());
            assert!(!param.contains_correlated_param(root.as_ptr()));

            (*param).paramkind = pg_sys::ParamKind::PARAM_EXEC;
            assert!(param.contains_exec_param());
            assert!(!param.contains_extern_param());
            assert!(param.contains_correlated_param(root.as_ptr()));

            let mut subplan = PgBox::from_pg(pgrx::makeNode!(pg_sys::SubPlan).get());
            subplan.setParam = pg_sys::lappend_int(std::ptr::null_mut(), 7);
            let mut init_plans = PgList::new();
            init_plans.push(subplan.into_pg());
            root.init_plans = init_plans.into_pg();
            assert!(!param.contains_correlated_param(root.as_ptr()));
            (*param).paramid = 8;
            assert!(param.contains_correlated_param(root.as_ptr()));
        }
    }

    #[pg_test(error = "planner root must not be null")]
    fn node_walk_rejects_null_planner_root() {
        unsafe {
            std::ptr::null_mut::<pg_sys::Node>().contains_correlated_param(std::ptr::null_mut())
        };
    }

    #[pg_test]
    fn node_walk_complexity_detects_nested_non_immutable_functions() {
        unsafe {
            let mut func = PgBox::from_pg(pgrx::makeNode!(pg_sys::FuncExpr).get());
            func.funcid = pg_sys::F_CLOCK_TIMESTAMP.into();
            let func = func.into_pg();
            let target = pg_sys::makeTargetEntry(func.cast(), 1, std::ptr::null_mut(), false);
            assert!(func.is_complex());
            assert!(target.is_complex());
            (*func).funcid = pg_sys::F_NOW.into();
            assert!(func.is_complex());
            assert!(target.is_complex());
            (*func).funcid = pg_sys::F_PI.into();
            assert!(!target.is_complex());
            assert!(!std::ptr::null_mut::<pg_sys::Node>().is_complex());
            let (tree, _) = expression_tree();
            assert!(tree.is_complex());
            let param = PgBox::from_pg(pgrx::makeNode!(pg_sys::Param).get());
            assert!(param.as_ptr().is_complex());
        }
    }

    #[pg_test]
    fn node_walk_collects_relation_references_without_deduplicating_columns() {
        unsafe {
            let (tree, vars) = expression_tree();
            (*vars[1]).varno = pg_sys::INNER_VAR;
            (*vars[2]).varattno = pg_sys::SelfItemPointerAttributeNumber as pg_sys::AttrNumber;
            assert!(tree.contains_system_or_whole_row_var());
            assert!(tree.contains_relation_reference(1));
            assert!(!tree.contains_relation_reference(2));
            assert_eq!(tree.collect_rtis(), HashSet::from([1]));
            let column = VarRef { rti: 1, attno: 1 };
            assert_eq!(tree.collect_var_refs(false), vec![column, column]);
            assert_eq!(
                tree.collect_var_refs(true),
                vec![
                    column,
                    VarRef {
                        rti: pg_sys::INNER_VAR as pg_sys::Index,
                        attno: 2
                    },
                    column
                ]
            );
        }
    }
}
