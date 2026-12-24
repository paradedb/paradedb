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

//! The range table entries a query applies a ParadeDB search operator to, as written.
//!
//! The planner can simplify such a predicate away before any scan sees the quals:
//! `A OR (A AND body @@@ 'q')` is just `A` to `process_duplicate_ors`, and the quals a scan is
//! then offered carry no trace of the operator. The record taken from the unsimplified `Query`
//! at planner-hook time is what still tells a scan that the query asked for it.
//!
//! The planner copies range table entries when it pulls a subquery up or plans one on its own,
//! so neither a pointer nor `(relid, alias)` identifies an entry across planning: the same table
//! under its default alias in a sibling subquery would match too. The parser locations of the
//! `Var`s that reference an entry survive every copy, so they are the identity used here.
//!
//! Only a direct reference to a table counts. An operator applied to a subquery's, a CTE's or a
//! join's column is left to the planner, which evaluates it on that reference.

use std::cell::RefCell;
use std::ffi::CStr;
use std::rc::Rc;

use pgrx::{PgList, pg_sys};

use crate::api::operator::{SearchPredicate, is_paradedb_search_operator};
use crate::nodecast;
use crate::postgres::node::{NodeExt, WalkControl};

/// Where in the query a search operator was applied to a relation.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SearchedIn {
    /// `WHERE`, `JOIN ... ON`, or aggregate-free `HAVING` (and possibly `FILTER` too).
    Scan,
    /// Only inside `FILTER (WHERE ...)` on an aggregate or window function.
    FilterOnly,
}

/// A range table entry the query applies a search operator to.
struct SearchedRelation {
    relid: pg_sys::Oid,
    /// The alias keeps the two sides of a self-join apart.
    alias: Vec<u8>,
    /// Where the query applied a search operator to the entry.
    searched_in: SearchedIn,
    /// Parser locations of the `Var`s that reference the entry.
    var_locations: Vec<i32>,
}

/// Nesting deeper than this is not a query anyone writes; it guards the walk against a cycle.
const MAX_QUERY_DEPTH: usize = 64;

thread_local! {
    static RECORD: RefCell<Option<Rc<[SearchedRelation]>>> = const { RefCell::new(None) };
}

/// Runs `plan` with the record for `parse` in place, for [`applies_to`] to consult.
pub unsafe fn record_during<T>(parse: *mut pg_sys::Query, plan: impl FnOnce() -> T) -> T {
    let relations = searched_relations_in(parse);
    let record = (!relations.is_empty()).then(|| Rc::from(relations));
    let previous = RECORD.replace(record);
    // We do not use `impl_safe_drop!` because nested planning must restore the outer record on error.
    let _scope = std::mem::DropGuard::new(previous, |previous| RECORD.set(previous));
    plan()
}

/// Whether the query being planned applies a search operator to the relation scanned as `rti`,
/// or to a parent it was expanded from.
pub unsafe fn applies_to(root: *mut pg_sys::PlannerInfo, rti: pg_sys::Index) -> bool {
    applies_to_matching(root, rti, |_| true)
}

/// Whether the query being planned applies a search operator in a scan or join qualification
/// (`WHERE`, `JOIN ... ON`, or aggregate-free `HAVING`) to the relation scanned as `rti`,
/// or to a parent it was expanded from.
pub unsafe fn applies_to_scan(root: *mut pg_sys::PlannerInfo, rti: pg_sys::Index) -> bool {
    applies_to_matching(root, rti, |searched| {
        searched.searched_in == SearchedIn::Scan
    })
}

unsafe fn applies_to_matching(
    root: *mut pg_sys::PlannerInfo,
    rti: pg_sys::Index,
    matches_scope: impl Fn(&SearchedRelation) -> bool,
) -> bool {
    let Some(record) = RECORD.with_borrow(Clone::clone) else {
        return false;
    };
    // Postgres builds child `Var`s without parser locations. The parent has the original locations.
    let Some((rti, rte)) = top_parent(root, rti) else {
        return false;
    };
    let rel = *(*root).simple_rel_array.add(rti as usize);
    if rel.is_null() {
        return false;
    }
    let alias = rte_alias_bytes(&*rte);
    let candidates: Vec<&SearchedRelation> = record
        .iter()
        .filter(|searched| {
            searched.relid == (*rte).relid && searched.alias == alias && matches_scope(searched)
        })
        .collect();
    if candidates.is_empty() {
        return false;
    }
    let references_entry = |node: *mut pg_sys::Node| {
        node.any(|node| {
            nodecast!(Var, node).is_some_and(|var| {
                (*var).varno as pg_sys::Index == rti
                    && (*var).location >= 0
                    && candidates
                        .iter()
                        .any(|searched| searched.var_locations.contains(&(*var).location))
            })
        })
    };
    (!(*rel).reltarget.is_null() && references_entry((*(*rel).reltarget).exprs.cast()))
        || PgList::<pg_sys::RestrictInfo>::from_pg((*rel).baserestrictinfo)
            .iter_ptr()
            .chain(PgList::<pg_sys::RestrictInfo>::from_pg((*rel).joininfo).iter_ptr())
            .any(|ri| references_entry((*ri).clause.cast()))
}

/// True if `node` contains a search predicate. At plan time the operator may already be in its
/// function form, which the support function rewrites it into for heap evaluation.
pub unsafe fn contains_search_predicate(node: *mut pg_sys::Node) -> bool {
    node.any(|node| {
        SearchPredicate::from_node(node).is_some() || search_predicate_operand(node).is_some()
    })
}

/// The alias a range table entry goes by in the query.
pub fn rte_alias(rte: &pg_sys::RangeTblEntry) -> String {
    String::from_utf8_lossy(rte_alias_bytes(rte)).into_owned()
}

fn rte_alias_bytes(rte: &pg_sys::RangeTblEntry) -> &[u8] {
    if rte.eref.is_null() || unsafe { (*rte.eref).aliasname.is_null() } {
        return &[];
    }
    unsafe { CStr::from_ptr((*rte.eref).aliasname) }.to_bytes()
}

/// The table that `rti` was expanded from, or `None` when `rti` isn't a child.
pub unsafe fn parent_table(
    root: *mut pg_sys::PlannerInfo,
    rti: pg_sys::Index,
) -> Option<pg_sys::Oid> {
    if rti == 0 || rti as i32 >= (*root).simple_rel_array_size || (*root).append_rel_array.is_null()
    {
        return None;
    }
    let appinfo = *(*root).append_rel_array.add(rti as usize);
    if appinfo.is_null() {
        return None;
    }
    let rte = *(*root)
        .simple_rte_array
        .add((*appinfo).parent_relid as usize);
    (!rte.is_null() && (*rte).rtekind == pg_sys::RTEKind::RTE_RELATION).then(|| (*rte).relid)
}

/// The entry `rti` scans, or the top parent it was expanded from, when that is a relation.
pub(crate) unsafe fn top_parent(
    root: *mut pg_sys::PlannerInfo,
    rti: pg_sys::Index,
) -> Option<(pg_sys::Index, *mut pg_sys::RangeTblEntry)> {
    let rti = ancestor_rti(root, rti, None)?;
    let rte = *(*root).simple_rte_array.add(rti as usize);
    (!rte.is_null() && (*rte).rtekind == pg_sys::RTEKind::RTE_RELATION).then_some((rti, rte))
}

unsafe fn ancestor_rti(
    root: *mut pg_sys::PlannerInfo,
    mut rti: pg_sys::Index,
    ancestor: Option<pg_sys::Index>,
) -> Option<pg_sys::Index> {
    loop {
        if rti == 0 || rti as i32 >= (*root).simple_rel_array_size {
            return None;
        }
        let appinfos = (*root).append_rel_array;
        let appinfo = if appinfos.is_null() {
            std::ptr::null_mut()
        } else {
            *appinfos.add(rti as usize)
        };
        if ancestor == Some(rti) || (ancestor.is_none() && appinfo.is_null()) {
            return Some(rti);
        }
        if appinfo.is_null() {
            return None;
        }
        rti = (*appinfo).parent_relid;
    }
}

/// Translate an ancestor's expression into the child's heap attribute numbering.
pub(crate) unsafe fn translate_ancestor_expression(
    root: *mut pg_sys::PlannerInfo,
    node: *mut pg_sys::Node,
    parent_rti: pg_sys::Index,
    child_rti: pg_sys::Index,
) -> Option<*mut pg_sys::Node> {
    ancestor_rti(root, child_rti, Some(parent_rti))?;
    if parent_rti == child_rti {
        return Some(node);
    }
    let child = *(*root).simple_rel_array.add(child_rti as usize);
    let parent = *(*root).simple_rel_array.add(parent_rti as usize);
    if child.is_null() || parent.is_null() {
        return None;
    }
    #[cfg(feature = "pg15")]
    let translated =
        pg_sys::adjust_appendrel_attrs_multilevel(root, node, (*child).relids, (*parent).relids);
    #[cfg(not(feature = "pg15"))]
    let translated = pg_sys::adjust_appendrel_attrs_multilevel(root, node, child, parent);
    Some(translated)
}

/// The left operand of `node` when `node` is a search predicate as a query writes it.
///
/// The operator is recognized by name through the syscache, which stays quiet when it does not
/// exist yet: the planner hook also sees the queries `CREATE EXTENSION` runs. Built-in operators
/// never qualify, so they skip the lookup. The function forms of the operator are planner
/// output and never appear in a query as written.
unsafe fn search_predicate_operand(node: *mut pg_sys::Node) -> Option<*mut pg_sys::Node> {
    let (opno, args) = match (*node).type_ {
        pg_sys::NodeTag::T_OpExpr => {
            let expr = node.cast::<pg_sys::OpExpr>();
            ((*expr).opno, (*expr).args)
        }
        pg_sys::NodeTag::T_ScalarArrayOpExpr => {
            let expr = node.cast::<pg_sys::ScalarArrayOpExpr>();
            ((*expr).opno, (*expr).args)
        }
        _ => return None,
    };
    if opno.to_u32() < pg_sys::FirstNormalObjectId || !is_paradedb_search_operator(opno) {
        return None;
    }
    PgList::<pg_sys::Node>::from_pg(args).get_ptr(0)
}

/// The first pass is a predicate walk that compares operator OIDs, and it ends things for most
/// queries. Only a query that applies a search operator pays for the second pass, which
/// collects the `Var`s of the searched entries.
unsafe fn searched_relations_in(parse: *mut pg_sys::Query) -> Vec<SearchedRelation> {
    let mut found = Vec::new();
    if query_applies_search_operator(parse, 0) {
        collect_searched_relations(parse, 0, &mut found);
    }
    found
}

/// Whether a predicate of `query`, or of a query nested in it, carries a search operator.
unsafe fn query_applies_search_operator(query: *mut pg_sys::Query, depth: usize) -> bool {
    if query.is_null() || depth >= MAX_QUERY_DEPTH {
        return false;
    }
    pg_sys::check_stack_depth();
    // A `SubLink` hands its `subselect`, a `Query`, to the walker. That is the only way a
    // `Query` shows up inside an expression.
    let predicates = |node: *mut pg_sys::Node| {
        node.any(|node| {
            if let Some(subquery) = nodecast!(Query, node) {
                return query_applies_search_operator(subquery, depth + 1);
            }
            search_predicate_operand(node).is_some()
        })
    };
    let target_list = |node: *mut pg_sys::Node| {
        node.any(|node| {
            if let Some(subquery) = nodecast!(Query, node) {
                return query_applies_search_operator(subquery, depth + 1);
            }
            if let Some(aggref) = nodecast!(Aggref, node) {
                return predicates((*aggref).aggfilter.cast());
            }
            if let Some(wf) = nodecast!(WindowFunc, node) {
                return predicates((*wf).aggfilter.cast());
            }
            false
        })
    };
    predicates((*query).jointree.cast())
        || predicates((*query).havingQual)
        || target_list((*query).targetList.cast())
        || PgList::<pg_sys::RangeTblEntry>::from_pg((*query).rtable)
            .iter_ptr()
            .any(|rte| {
                (*rte).rtekind == pg_sys::RTEKind::RTE_SUBQUERY
                    && query_applies_search_operator((*rte).subquery, depth + 1)
            })
        || PgList::<pg_sys::CommonTableExpr>::from_pg((*query).cteList)
            .iter_ptr()
            .any(|cte| query_applies_search_operator((*cte).ctequery.cast(), depth + 1))
}

/// What one query level knows about one of its range table entries.
#[derive(Default)]
struct Entry {
    searched_in: Option<SearchedIn>,
    var_locations: Vec<i32>,
}

impl Entry {
    fn mark_searched(&mut self, scope: SearchedIn) {
        if self.searched_in != Some(SearchedIn::Scan) {
            self.searched_in = Some(scope);
        }
    }
}

/// Context of an expression subtree during [`collect_searched_relations`].
#[derive(Clone, Copy, PartialEq, Eq)]
enum WalkContext {
    /// `SELECT` list expressions and aggregate/window arguments: a search operator here is a
    /// value, not a predicate.
    Value,
    /// `WHERE`, `JOIN ... ON`, and aggregate-free `HAVING`: predicates that filter the scan/join.
    ScanPredicate,
    /// `FILTER (WHERE ...)` on an aggregate or window function.
    FilterPredicate,
}

impl WalkContext {
    fn searched_in(self) -> Option<SearchedIn> {
        match self {
            Self::Value => None,
            Self::ScanPredicate => Some(SearchedIn::Scan),
            Self::FilterPredicate => Some(SearchedIn::FilterOnly),
        }
    }
}

unsafe fn own_var(var: *mut pg_sys::Var, entry_count: usize) -> Option<usize> {
    let rti = usize::try_from((*var).varno).ok()?;
    ((*var).varlevelsup == 0 && rti > 0 && rti < entry_count).then_some(rti)
}

unsafe fn visit_expr(
    node: *mut pg_sys::Node,
    context: WalkContext,
    depth: usize,
    entry_count: usize,
    entries: &mut [Entry],
    found: &mut Vec<SearchedRelation>,
) {
    pg_sys::check_stack_depth();
    node.walk(|node| {
        if let Some(subquery) = nodecast!(Query, node) {
            collect_searched_relations(subquery, depth + 1, found);
            return WalkControl::SkipChildren;
        }
        if let Some(aggref) = nodecast!(Aggref, node) {
            visit_expr(
                (*aggref).aggdirectargs.cast(),
                WalkContext::Value,
                depth,
                entry_count,
                entries,
                found,
            );
            visit_expr(
                (*aggref).args.cast(),
                WalkContext::Value,
                depth,
                entry_count,
                entries,
                found,
            );
            visit_expr(
                (*aggref).aggfilter.cast(),
                WalkContext::FilterPredicate,
                depth,
                entry_count,
                entries,
                found,
            );
            return WalkControl::SkipChildren;
        }
        if let Some(wf) = nodecast!(WindowFunc, node) {
            visit_expr(
                (*wf).args.cast(),
                WalkContext::Value,
                depth,
                entry_count,
                entries,
                found,
            );
            visit_expr(
                (*wf).aggfilter.cast(),
                WalkContext::FilterPredicate,
                depth,
                entry_count,
                entries,
                found,
            );
            return WalkControl::SkipChildren;
        }
        if let Some(scope) = context.searched_in()
            && let Some(operand) = search_predicate_operand(node)
        {
            for var in operand.collect_nodes::<pg_sys::Var>() {
                if let Some(rti) = own_var(var, entry_count) {
                    entries[rti].mark_searched(scope);
                }
            }
        }
        if let Some(var) = nodecast!(Var, node)
            && let Some(rti) = own_var(var, entry_count)
            && (*var).location >= 0
            && !entries[rti].var_locations.contains(&(*var).location)
        {
            entries[rti].var_locations.push((*var).location);
        }
        WalkControl::Continue
    });
}

/// Collects the searched entries of `query` and of the queries nested in it. Each level only
/// looks at its own `Var`s: an outer reference from a nested query is a correlation, not a
/// predicate on the outer entry.
unsafe fn collect_searched_relations(
    query: *mut pg_sys::Query,
    depth: usize,
    found: &mut Vec<SearchedRelation>,
) {
    if query.is_null() || depth >= MAX_QUERY_DEPTH {
        return;
    }
    pg_sys::check_stack_depth();
    let rtable = PgList::<pg_sys::RangeTblEntry>::from_pg((*query).rtable);
    let mut entries: Vec<Entry> = (0..=rtable.len()).map(|_| Entry::default()).collect();
    let entry_count = entries.len();
    // WHERE and JOIN ... ON through the join tree, plus HAVING, which the planner moves to
    // WHERE when it carries no aggregate. Inside SELECT or HAVING, an `Aggref` or `WindowFunc`
    // `FILTER (WHERE ...)` clause is recorded as a filter predicate while its arguments and
    // top-level SELECT expressions are treated as values.
    visit_expr(
        (*query).jointree.cast(),
        WalkContext::ScanPredicate,
        depth,
        entry_count,
        &mut entries,
        found,
    );
    visit_expr(
        (*query).havingQual,
        WalkContext::ScanPredicate,
        depth,
        entry_count,
        &mut entries,
        found,
    );
    visit_expr(
        (*query).targetList.cast(),
        WalkContext::Value,
        depth,
        entry_count,
        &mut entries,
        found,
    );
    for (rti, rte) in rtable.iter_ptr().enumerate().map(|(i, rte)| (i + 1, rte)) {
        match (*rte).rtekind {
            pg_sys::RTEKind::RTE_RELATION => {
                if let Some(searched_in) = entries[rti].searched_in {
                    found.push(SearchedRelation {
                        relid: (*rte).relid,
                        alias: rte_alias_bytes(&*rte).to_vec(),
                        searched_in,
                        var_locations: std::mem::take(&mut entries[rti].var_locations),
                    });
                }
            }
            pg_sys::RTEKind::RTE_SUBQUERY => {
                collect_searched_relations((*rte).subquery, depth + 1, found);
            }
            _ => {}
        }
    }
    for cte in PgList::<pg_sys::CommonTableExpr>::from_pg((*query).cteList).iter_ptr() {
        collect_searched_relations((*cte).ctequery.cast(), depth + 1, found);
    }
}
