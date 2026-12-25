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

use crate::api::operator::{SearchPredicate, is_anyelement_search_opoid, searchqueryinput_typoid};
use crate::gucs;
use crate::nodecast;
use crate::postgres::customscan::builders::custom_path::RestrictInfoType;
use crate::postgres::customscan::opexpr::OpExpr;
use crate::postgres::customscan::pushdown::{
    PushdownField, commute_range_contains, try_build_pushdown_qual,
};
use crate::postgres::customscan::{operator_oid, score_funcoids};
use crate::postgres::deparse::deparse_expr;
use crate::postgres::index::{any_leaf_partition_index, is_partitioned_index};
use crate::postgres::node::{NodeExt, WalkControl};
use crate::postgres::pdb_owned_value::PdbOwnedValue;
use crate::postgres::rel::PgSearchRelation;
use crate::postgres::search_operator_relations::{top_parent, translate_ancestor_expression};
use crate::postgres::utils::strip_relabel;
use crate::postgres::var::{VarContext, json_path_fieldname};
use crate::query::SearchQueryInput;
use crate::query::heap_field_filter::HeapFieldFilter;
use crate::query::pdb_query::pdb;
use crate::schema::SearchIndexSchemaQueryExt;
use pg_sys::BoolExprType;
use pg_sys::NullTestType::IS_NOT_NULL;
use pg_sys::{AttrNumber, Index, PlannerInfo, RestrictInfo};
use pgrx::pg_sys::panic::ErrorReport;
use pgrx::{FromDatum, IntoDatum, PgList, PgLogLevel, PgSqlErrorCode, function_name, pg_sys};
use std::ops::Bound;

/// Matches an ordinary `IS NOT NULL` restriction on the searched vector column.
///
/// # Safety
/// `ri` and `root` must point to live planner state for the same query.
pub unsafe fn is_vector_not_null(
    ri: *mut RestrictInfo,
    root: *mut PlannerInfo,
    rti: Index,
    vector_attno: AttrNumber,
) -> bool {
    let Some(test) = nodecast!(NullTest, (*ri).clause) else {
        return false;
    };
    let Some(var) = nodecast!(Var, (*test).arg) else {
        return false;
    };
    // Policy quals can guard other heap filters.
    (*ri).security_level >= (*root).qual_security_level
        && (*test).nulltesttype == IS_NOT_NULL
        && !(*test).argisrow
        && (*var).varno as Index == rti
        && (*var).varlevelsup == 0
        && (*var).varattno == vector_attno
}

#[derive(Debug, Clone)]
pub enum Qual {
    All,
    ExternalVar,
    ExternalExpr,
    OpExpr {
        lhs: *mut pg_sys::Node,
        opno: pg_sys::Oid,
        val: *mut pg_sys::Const,
        /// For ScalarArrayOpExpr (e.g., `field @@@ ANY(array)`):
        /// - Some(true) = OR semantics (ANY)
        /// - Some(false) = AND semantics (ALL)
        /// - None = regular OpExpr, not a ScalarArrayOpExpr
        scalar_array_use_or: Option<bool>,
    },
    /// Represents an expression which can be evaluated after planning in BeginCustomScan.
    ///
    /// This happens when the expression involves parameters (e.g. `$1`), other columns, or
    /// volatile functions which are "uncorrelated": i.e., which do not come from an outer
    /// relation.
    ///
    /// It is converted to `SearchQueryInput::PostgresExpression` and then solved by
    /// `solve_postgres_expressions` before the search query is executed.
    Expr {
        node: *mut pg_sys::Node,
        expr_desc: String,
    },
    /// Represents an expression that can be evaluated at planning time.
    /// This typically happens when the expression is effectively constant (no vars/params).
    /// It is evaluated immediately during conversion to `SearchQueryInput` via
    /// `SearchQueryInput::from`.
    PushdownExpr {
        funcexpr: *mut pg_sys::FuncExpr,
    },
    /// Represents a SQL equality comparison: `bool_field = TRUE`
    /// - NULL values are excluded (NULL is not equal to TRUE)
    /// - Used for direct field reference equality comparisons
    /// - Negation transforms to PushdownVarEqFalse without including NULLs
    PushdownVarEqTrue {
        field: PushdownField,
    },
    /// Represents a SQL equality comparison: `bool_field = FALSE`
    /// - NULL values are excluded (NULL is not equal to FALSE)
    /// - Used for direct field reference equality comparisons
    /// - Negation transforms to PushdownVarEqTrue without including NULLs
    PushdownVarEqFalse {
        field: PushdownField,
    },
    /// Represents a SQL IS operator: `bool_field IS TRUE`
    /// - NULL values are excluded (NULL is not TRUE)
    /// - Different from equality in negation semantics:
    ///   IS NOT TRUE includes both FALSE and NULL values
    PushdownVarIsTrue {
        field: PushdownField,
    },
    /// Represents a SQL IS operator: `bool_field IS FALSE`
    /// - NULL values are excluded (NULL is not FALSE)
    /// - Different from equality in negation semantics:
    ///   IS NOT FALSE includes both TRUE and NULL values
    PushdownVarIsFalse {
        field: PushdownField,
    },
    PushdownIsNotNull {
        field: PushdownField,
    },
    /// Represents `ltree_column <@ 'ancestor.path'::ltree`.
    ///
    /// PostgreSQL semantics:
    ///   lhs <@ rhs  means lhs is a descendant of rhs, or equal to rhs.
    ///
    /// ParadeDB stores ltree fields as Tantivy Facet fields, so this is lowered
    /// into a fielded ParseWithField query. `parse_with_field()` has a special
    /// FieldType::Facet branch that converts dotted ltree text into a Tantivy
    /// Facet term, e.g. "Top.Science" -> /Top/Science.
    PushdownLtreeDescendant {
        field: PushdownField,
        ancestor: String,
    },
    /// Represents `column <@ range` or `column <@ multirange`. `predicate` makes the query.
    ///
    /// These operators have no negator, so `NOT` needs `field` to exclude NULLs.
    PushdownRangeContainment {
        field: PushdownField,
        predicate: Box<Qual>,
    },
    ScoreExpr {
        opoid: pg_sys::Oid,
        value: *mut pg_sys::Node,
    },
    /// Heap-based expression evaluation for non-indexed predicates
    /// Contains an underlying search query that must be executed first
    HeapExpr {
        /// The PostgreSQL expression node to evaluate
        expr_node: *mut pg_sys::Node,
        /// Description of the expression for debugging
        expr_desc: String,
        /// The search query to execute before applying the heap filter
        /// Can be All (scan whole relation) or a more specific query
        search_query_input: Box<SearchQueryInput>,
    },
    And(Vec<Qual>),
    Or(Vec<Qual>),
    Not(Box<Qual>),
    /// A clause PostgreSQL attached from a row-level security policy: its
    /// `RestrictInfo.security_level` is below `PlannerInfo.qual_security_level`. It
    /// restricts which rows the user may see, so it is lowered at a constant score of `0.0`.
    Security(Box<Qual>),
}

impl Qual {
    pub fn contains_all(&self) -> bool {
        match self {
            Qual::All => true,
            Qual::ExternalVar => false,
            Qual::ExternalExpr => false,
            Qual::OpExpr { .. } => false,
            Qual::Expr { .. } => false,
            Qual::PushdownExpr { .. } => false,
            Qual::PushdownVarEqTrue { .. } => false,
            Qual::PushdownVarEqFalse { .. } => false,
            Qual::PushdownVarIsTrue { .. } => false,
            Qual::PushdownVarIsFalse { .. } => false,
            Qual::PushdownIsNotNull { .. } => false,
            Qual::PushdownLtreeDescendant { .. } => false,
            Qual::PushdownRangeContainment { predicate, .. } => predicate.contains_all(),
            Qual::ScoreExpr { .. } => false,
            Qual::HeapExpr {
                search_query_input, ..
            } => matches!(**search_query_input, SearchQueryInput::All),
            Qual::And(quals) => quals.iter().any(|q| q.contains_all()),
            Qual::Or(quals) => quals.iter().any(|q| q.contains_all()),
            Qual::Not(qual) => qual.contains_all(),
            Qual::Security(qual) => qual.contains_all(),
        }
    }

    pub fn contains_external_var(&self) -> bool {
        match self {
            Qual::All => false,
            Qual::ExternalVar => true,
            Qual::ExternalExpr => true,
            Qual::OpExpr { .. } => false,
            Qual::Expr { .. } => false,
            Qual::PushdownExpr { .. } => false,
            Qual::PushdownVarEqTrue { .. } => false,
            Qual::PushdownVarEqFalse { .. } => false,
            Qual::PushdownVarIsTrue { .. } => false,
            Qual::PushdownVarIsFalse { .. } => false,
            Qual::PushdownIsNotNull { .. } => false,
            Qual::PushdownLtreeDescendant { .. } => false,
            Qual::PushdownRangeContainment { predicate, .. } => predicate.contains_external_var(),
            Qual::ScoreExpr { .. } => false,
            Qual::HeapExpr { .. } => false,
            Qual::And(quals) => quals.iter().any(|q| q.contains_external_var()),
            Qual::Or(quals) => quals.iter().any(|q| q.contains_external_var()),
            Qual::Not(qual) => qual.contains_external_var(),
            Qual::Security(qual) => qual.contains_external_var(),
        }
    }

    pub unsafe fn contains_correlated_param(&self, root: *mut pg_sys::PlannerInfo) -> bool {
        match self {
            Qual::All => false,
            Qual::ExternalVar => false,
            Qual::ExternalExpr => false,
            Qual::OpExpr { .. } => false,
            Qual::Expr { node, .. } => (*node).contains_correlated_param(root),
            Qual::PushdownExpr { .. } => false,
            Qual::PushdownVarEqTrue { .. } => false,
            Qual::PushdownVarEqFalse { .. } => false,
            Qual::PushdownVarIsTrue { .. } => false,
            Qual::PushdownVarIsFalse { .. } => false,
            Qual::PushdownIsNotNull { .. } => false,
            Qual::PushdownLtreeDescendant { .. } => false,
            Qual::PushdownRangeContainment { predicate, .. } => {
                predicate.contains_correlated_param(root)
            }
            Qual::ScoreExpr { .. } => false,
            Qual::HeapExpr { expr_node, .. } => (*expr_node).contains_correlated_param(root),
            Qual::And(quals) => quals.iter().any(|q| q.contains_correlated_param(root)),
            Qual::Or(quals) => quals.iter().any(|q| q.contains_correlated_param(root)),
            Qual::Not(qual) => qual.contains_correlated_param(root),
            Qual::Security(qual) => qual.contains_correlated_param(root),
        }
    }

    pub fn contains_exprs(&self) -> bool {
        match self {
            Qual::All => false,
            Qual::ExternalVar => false,
            Qual::ExternalExpr => false,
            Qual::OpExpr { .. } => false,
            Qual::Expr { .. } => true,
            Qual::PushdownExpr { .. } => false,
            Qual::PushdownVarEqTrue { .. } => true,
            Qual::PushdownVarEqFalse { .. } => true,
            Qual::PushdownVarIsTrue { .. } => true,
            Qual::PushdownVarIsFalse { .. } => true,
            Qual::PushdownIsNotNull { .. } => false,
            Qual::PushdownLtreeDescendant { .. } => false,
            Qual::PushdownRangeContainment { predicate, .. } => predicate.contains_exprs(),
            Qual::ScoreExpr { .. } => false,
            Qual::HeapExpr { .. } => true,
            Qual::And(quals) => quals.iter().any(|q| q.contains_exprs()),
            Qual::Or(quals) => quals.iter().any(|q| q.contains_exprs()),
            Qual::Not(qual) => qual.contains_exprs(),
            Qual::Security(qual) => qual.contains_exprs(),
        }
    }

    pub fn contains_score_exprs(&self) -> bool {
        match self {
            Qual::All => false,
            Qual::ExternalVar => false,
            Qual::ExternalExpr => false,
            Qual::OpExpr { .. } => false,
            Qual::Expr { .. } => false,
            Qual::PushdownExpr { .. } => false,
            Qual::PushdownVarEqTrue { .. } => false,
            Qual::PushdownVarEqFalse { .. } => false,
            Qual::PushdownVarIsTrue { .. } => false,
            Qual::PushdownVarIsFalse { .. } => false,
            Qual::PushdownIsNotNull { .. } => false,
            Qual::PushdownLtreeDescendant { .. } => false,
            Qual::PushdownRangeContainment { predicate, .. } => predicate.contains_score_exprs(),
            Qual::ScoreExpr { .. } => true,
            Qual::HeapExpr { .. } => false,
            Qual::And(quals) => quals.iter().any(|q| q.contains_score_exprs()),
            Qual::Or(quals) => quals.iter().any(|q| q.contains_score_exprs()),
            Qual::Not(qual) => qual.contains_score_exprs(),
            Qual::Security(qual) => qual.contains_score_exprs(),
        }
    }

    pub fn collect_exprs<'a>(&'a mut self, exprs: &mut Vec<&'a mut Qual>) {
        match self {
            Qual::Expr { .. } => exprs.push(self),
            Qual::HeapExpr { .. } => exprs.push(self),
            Qual::And(quals) => quals.iter_mut().for_each(|q| q.collect_exprs(exprs)),
            Qual::Or(quals) => quals.iter_mut().for_each(|q| q.collect_exprs(exprs)),
            Qual::Not(qual) => qual.collect_exprs(exprs),
            Qual::Security(qual) => qual.collect_exprs(exprs),
            Qual::PushdownRangeContainment { predicate, .. } => predicate.collect_exprs(exprs),
            _ => {}
        }
    }

    /// True if, as a top-level AND branch, [`optimize_quals_with_heap_expr`] merges this qual
    /// into the `indexed_query` of the innermost sibling heap filter.
    pub fn is_indexed_conjunct(&self) -> bool {
        if let Qual::Security(inner)
        | Qual::PushdownRangeContainment {
            predicate: inner, ..
        } = self
        {
            return inner.is_indexed_conjunct();
        }
        matches!(
            self,
            Qual::OpExpr { .. }
                | Qual::PushdownExpr { .. }
                | Qual::PushdownVarEqTrue { .. }
                | Qual::PushdownVarEqFalse { .. }
                | Qual::PushdownVarIsTrue { .. }
                | Qual::PushdownVarIsFalse { .. }
                | Qual::PushdownIsNotNull { .. }
                | Qual::Or(_)
        )
    }

    /// Replace each heap filter with `All`, so the qual matches a superset of its rows without
    /// evaluating any heap expression. Returns `None` if a heap filter is under a `Not`, where
    /// `All` would narrow the match instead.
    pub fn without_heap_exprs(self) -> Option<Qual> {
        match self {
            Qual::HeapExpr { .. } => Some(Qual::All),
            Qual::And(quals) => quals
                .into_iter()
                .map(Qual::without_heap_exprs)
                .collect::<Option<_>>()
                .map(Qual::And),
            Qual::Or(quals) => quals
                .into_iter()
                .map(Qual::without_heap_exprs)
                .collect::<Option<_>>()
                .map(Qual::Or),
            Qual::Not(inner) if inner.contains_heap_expr() => None,
            Qual::Security(inner) => inner
                .without_heap_exprs()
                .map(|inner| Qual::Security(Box::new(inner))),
            other => Some(other),
        }
    }

    /// The vector scan already skips rows with a NULL value in the searched column,
    /// so an explicit `embedding IS NOT NULL` check is redundant.
    pub fn elide_ann_null_tests(&mut self, null_tests: &[*mut pg_sys::Node]) {
        let is_redundant = |qual: &Self| matches!(qual, Self::HeapExpr { expr_node, .. } if null_tests.contains(expr_node));
        if let Self::And(conjuncts) = self {
            let original_len = conjuncts.len();
            conjuncts.retain(|qual| !is_redundant(qual));
            if conjuncts.len() < original_len && conjuncts.len() <= 1 {
                *self = conjuncts.pop().unwrap_or(Self::All);
            }
        } else if is_redundant(self) {
            *self = Self::All;
        }
    }

    /// Check if a Qual contains any HeapExpr (non-indexed predicates)
    pub fn contains_heap_expr(&self) -> bool {
        match self {
            Qual::HeapExpr { .. } => true,
            Qual::Not(inner) => inner.contains_heap_expr(),
            Qual::Security(inner) => inner.contains_heap_expr(),
            Qual::And(quals) | Qual::Or(quals) => quals.iter().any(|q| q.contains_heap_expr()),
            _ => false,
        }
    }
}

/// Wraps `qual` in [`Qual::Security`]. The arms of an OR clause are `RestrictInfo` nodes at
/// the same level, so they arrive already wrapped and are left as they are. A heap filter is
/// left as it is: the heap-filter machinery matches `Qual::HeapExpr` in place, and its indexed
/// part is already the zero-score `All`. A score condition is left as it is too, since the AND
/// lowering must see it at the top level.
fn mark_security(qual: Qual) -> Qual {
    match qual {
        Qual::And(quals) => Qual::And(quals.into_iter().map(mark_security).collect()),
        Qual::Or(quals) => Qual::Or(quals.into_iter().map(mark_security).collect()),
        Qual::Security(_) => qual,
        other if other.contains_heap_expr() || other.contains_score_exprs() => other,
        other => Qual::Security(Box::new(other)),
    }
}

fn generic_negation(input: SearchQueryInput) -> SearchQueryInput {
    SearchQueryInput::Boolean {
        must: vec![SearchQueryInput::All],
        should: Default::default(),
        must_not: vec![input],
        minimum_should_match: None,
    }
}

/// Caches the index relation opened while negating a `WithIndex` query tree so
/// schema lookups are not repeated for every negated leaf.
struct NegationContext {
    index_oid: Option<pg_sys::Oid>,
    index_relation: Option<PgSearchRelation>,
}

impl NegationContext {
    fn new() -> Self {
        Self {
            index_oid: None,
            index_relation: None,
        }
    }

    fn ensure_index(&mut self, oid: pg_sys::Oid) {
        if self.index_oid != Some(oid) || self.index_relation.is_none() {
            self.index_oid = Some(oid);
            let index =
                PgSearchRelation::with_lock(oid, pg_sys::AccessShareLock as pg_sys::LOCKMODE);
            // A query above an Append names the partitioned parent, which has no storage to
            // read a schema from (#4643). Its leaves share its definition, so one answers.
            self.index_relation = if is_partitioned_index(oid) {
                any_leaf_partition_index(&index)
            } else {
                Some(index)
            };
        }
    }
}

/// Negate a search predicate that is NULL where `null_guard` doesn't match.
fn guarded_negation(input: SearchQueryInput, null_guard: SearchQueryInput) -> SearchQueryInput {
    SearchQueryInput::Boolean {
        // The guard filters NULLs without changing relevance scores.
        must: vec![SearchQueryInput::ConstScore {
            query: Box::new(null_guard),
            score: 0.0,
        }],
        should: Default::default(),
        must_not: vec![input],
        minimum_should_match: None,
    }
}

/// Negate a search predicate, requiring its NULL guard when the schema supplies one.
fn negate_fielded_input(input: SearchQueryInput, ctx: &mut NegationContext) -> SearchQueryInput {
    match input {
        SearchQueryInput::WithIndex { oid, query } => {
            ctx.ensure_index(oid);
            SearchQueryInput::WithIndex {
                oid,
                query: Box::new(negate_fielded_input(*query, ctx)),
            }
        }
        input => {
            let null_guard = ctx
                .index_relation
                .as_ref()
                .and_then(|index| index.schema().ok()?.null_guard(&input));
            let Some(null_guard) = null_guard else {
                return generic_negation(input);
            };

            guarded_negation(input, null_guard)
        }
    }
}

fn negated_search_query_input(qual: &Qual) -> SearchQueryInput {
    negated_search_query_input_with_context(qual, &mut NegationContext::new())
}

fn negated_search_query_input_with_context(
    qual: &Qual,
    ctx: &mut NegationContext,
) -> SearchQueryInput {
    match qual {
        Qual::PushdownVarEqTrue { field } => SearchQueryInput::from(&Qual::PushdownVarEqFalse {
            field: field.clone(),
        }),
        Qual::PushdownVarEqFalse { field } => SearchQueryInput::from(&Qual::PushdownVarEqTrue {
            field: field.clone(),
        }),
        Qual::ExternalVar | Qual::ExternalExpr => SearchQueryInput::All,
        Qual::Not(inner) => SearchQueryInput::from(inner.as_ref()),
        Qual::And(quals)
            if !qual.contains_external_var()
                && !qual.contains_heap_expr()
                && !qual.contains_score_exprs() =>
        {
            SearchQueryInput::Boolean {
                must: Default::default(),
                should: quals
                    .iter()
                    .map(|q| negated_search_query_input_with_context(q, ctx))
                    .collect(),
                must_not: Default::default(),
                minimum_should_match: None,
            }
        }
        Qual::Or(quals)
            if !qual.contains_external_var()
                && !qual.contains_heap_expr()
                && !qual.contains_score_exprs() =>
        {
            SearchQueryInput::Boolean {
                must: quals
                    .iter()
                    .map(|q| negated_search_query_input_with_context(q, ctx))
                    .collect(),
                should: Default::default(),
                must_not: Default::default(),
                minimum_should_match: None,
            }
        }
        Qual::OpExpr { .. } => negate_fielded_input(SearchQueryInput::from(qual), ctx),
        // These have no `WithIndex`, so `negate_fielded_input` can't look up their NULL guard.
        // `Exists` needs a columnar field, and both pushdowns accept only columnar fields.
        Qual::PushdownLtreeDescendant { field, .. }
        | Qual::PushdownRangeContainment { field, .. } => guarded_negation(
            SearchQueryInput::from(qual),
            SearchQueryInput::from(&Qual::PushdownIsNotNull {
                field: field.clone(),
            }),
        ),
        _ => generic_negation(SearchQueryInput::from(qual)),
    }
}

impl From<&Qual> for SearchQueryInput {
    #[track_caller]
    fn from(value: &Qual) -> Self {
        match value {
            Qual::All => SearchQueryInput::All,
            Qual::ExternalVar => SearchQueryInput::All,
            Qual::ExternalExpr => SearchQueryInput::All,
            // Handle ScalarArrayOpExpr: PostgreSQL 18+ rewrites OR clauses like
            // `field @@@ 'a' OR field @@@ 'b'` into `field @@@ ANY(ARRAY['a','b'])`.
            // We decode the array and convert it to a Boolean query (should/must).
            Qual::OpExpr {
                val,
                opno,
                scalar_array_use_or,
                ..
            } => {
                let val = unsafe { &**val };
                if let Some(use_or) = *scalar_array_use_or {
                    let elements: Vec<SearchQueryInput> = unsafe {
                        pgrx::FromDatum::from_polymorphic_datum(
                            val.constvalue,
                            val.constisnull,
                            searchqueryinput_typoid(),
                        )
                    }
                    .expect("ScalarArrayOpExpr should not contain NULL");

                    if elements.is_empty() {
                        if use_or {
                            SearchQueryInput::Empty
                        } else {
                            SearchQueryInput::All
                        }
                    } else {
                        let (must, should) = if use_or {
                            (Vec::new(), elements)
                        } else {
                            (elements, Vec::new())
                        };

                        SearchQueryInput::Boolean {
                            must,
                            should,
                            must_not: vec![],
                            minimum_should_match: None,
                        }
                    }
                } else {
                    match unsafe { SearchQueryInput::from_datum(val.constvalue, val.constisnull) } {
                        Some(input) => input,
                        None => {
                            let op_name = crate::api::operator::operator_name_from_oid(*opno);
                            panic!(
                                "query is incompatible with pg_search's `{}` operator: \
                                the right-hand side could not be converted to a search query",
                                op_name
                            );
                        }
                    }
                }
            }
            // Convert to SearchQueryInput::PostgresExpression, which will be solved by
            // `solve_postgres_expressions`.
            Qual::Expr { node, expr_desc } => {
                SearchQueryInput::postgres_expression(*node, expr_desc.clone())
            }
            // Solve the expression immediately to produce a concrete SearchQueryInput
            Qual::PushdownExpr { funcexpr } => unsafe {
                let expr_state = pg_sys::ExecInitExpr((*funcexpr).cast(), std::ptr::null_mut());
                let expr_context = pg_sys::CreateStandaloneExprContext();
                let mut is_null = false;
                let datum = pg_sys::ExecEvalExpr(expr_state, expr_context, &mut is_null);
                pg_sys::FreeExprContext(expr_context, false);
                SearchQueryInput::from_datum(datum, is_null)
                    .expect("pushdown expression should not evaluate to NULL")
            },
            Qual::PushdownVarEqTrue { field } => SearchQueryInput::FieldedQuery {
                field: field.attname(),
                query: pdb::Query::Term {
                    value: PdbOwnedValue::Bool(true),
                },
            },
            Qual::PushdownVarEqFalse { field } => SearchQueryInput::FieldedQuery {
                field: field.attname(),
                query: pdb::Query::Term {
                    value: PdbOwnedValue::Bool(false),
                },
            },
            Qual::PushdownVarIsTrue { field } => SearchQueryInput::FieldedQuery {
                field: field.attname(),
                query: pdb::Query::Term {
                    value: PdbOwnedValue::Bool(true),
                },
            },
            Qual::PushdownVarIsFalse { field } => SearchQueryInput::FieldedQuery {
                field: field.attname(),
                query: pdb::Query::Term {
                    value: PdbOwnedValue::Bool(false),
                },
            },
            Qual::PushdownIsNotNull { field } => SearchQueryInput::FieldedQuery {
                field: field.attname(),
                query: pdb::Query::Exists,
            },
            Qual::PushdownLtreeDescendant { field, ancestor } => SearchQueryInput::FieldedQuery {
                field: field.attname(),
                query: pdb::Query::ParseWithField {
                    query_string: ancestor.clone(),
                    lenient: Some(false),
                    conjunction_mode: None,
                    fuzzy_data: None,
                    synonyms: None,
                },
            },
            Qual::PushdownRangeContainment { predicate, .. } => {
                SearchQueryInput::from(predicate.as_ref())
            }
            Qual::ScoreExpr { opoid, value } => unsafe {
                let score_value = {
                    let expr_state = pg_sys::ExecInitExpr((*value).cast(), std::ptr::null_mut());
                    let expr_context = pg_sys::CreateStandaloneExprContext();
                    let mut is_null = false;
                    let datum = pg_sys::ExecEvalExpr(expr_state, expr_context, &mut is_null);
                    pg_sys::FreeExprContext(expr_context, false);

                    match pg_sys::exprType(*value) {
                        pg_sys::FLOAT4OID => f32::from_datum(datum, is_null),
                        pg_sys::FLOAT8OID => f64::from_datum(datum, is_null).map(|f| f as f32),
                        _ => panic!("score expression should be float4 or float8"),
                    }
                }
                .expect("score expression should not evaluate to NULL");

                let mut bounds = None;
                for rhs_type in &["float4", "float8"] {
                    if opoid == &operator_oid(&format!("=(float4,{rhs_type})")) {
                        bounds = Some((Bound::Included(score_value), Bound::Included(score_value)));
                    } else if opoid == &operator_oid(&format!("<(float4,{rhs_type})")) {
                        bounds = Some((Bound::Unbounded, Bound::Excluded(score_value)));
                    } else if opoid == &operator_oid(&format!(">(float4,{rhs_type})")) {
                        bounds = Some((Bound::Excluded(score_value), Bound::Unbounded));
                    } else if opoid == &operator_oid(&format!("<=(float4,{rhs_type})")) {
                        bounds = Some((Bound::Unbounded, Bound::Included(score_value)));
                    } else if opoid == &operator_oid(&format!(">=(float4,{rhs_type})")) {
                        bounds = Some((Bound::Included(score_value), Bound::Unbounded));
                    } else if opoid == &operator_oid(&format!("<>(float4,{rhs_type})")) {
                        bounds = Some((Bound::Excluded(score_value), Bound::Excluded(score_value)));
                    }
                    if bounds.is_some() {
                        break;
                    }
                }
                if bounds.is_none() {
                    panic!("unsupported score operator: {opoid:?}");
                }
                let (lower, upper) = bounds.unwrap();

                SearchQueryInput::ScoreFilter {
                    bounds: vec![(lower, upper)],
                    query: Some(Box::new(SearchQueryInput::All)),
                }
            },
            Qual::HeapExpr {
                expr_node,
                expr_desc,
                search_query_input,
            } => {
                // Create HeapFieldFilter from the PostgreSQL expression
                let always_filters =
                    vec![unsafe { HeapFieldFilter::new(*expr_node, expr_desc.clone()) }];

                SearchQueryInput::HeapFilter {
                    indexed_query: search_query_input.clone(),
                    always_filters,
                    recheck_filters: vec![],
                    uses_tid_bitmap: false,
                    bitmap_consumer_id: None,
                    bitmap_cell: None,
                }
            }
            Qual::And(quals) => {
                let mut must = quals.iter().map(SearchQueryInput::from).collect::<Vec<_>>();
                let popscore = |vec: &mut Vec<SearchQueryInput>| -> Option<SearchQueryInput> {
                    for i in 0..vec.len() {
                        if matches!(vec[i], SearchQueryInput::ScoreFilter { .. }) {
                            return Some(vec.remove(i));
                        }
                    }
                    None
                };

                // pull out any ScoreFilters from the `must` clauses
                let mut must_scores = vec![];
                while let Some(score_filter) = popscore(&mut must) {
                    must_scores.push(score_filter);
                }

                // make the Boolean clause we intend to return (or wrap)
                let mut boolean = SearchQueryInput::Boolean {
                    must,
                    should: vec![],
                    must_not: vec![],
                    minimum_should_match: None,
                };

                // wrap the basic boolean query, iteratively, in each of the extracted ScoreFilters
                while let Some(SearchQueryInput::ScoreFilter { bounds, query: _ }) =
                    must_scores.pop()
                {
                    boolean = SearchQueryInput::ScoreFilter {
                        bounds,
                        query: Some(Box::new(boolean)),
                    }
                }

                boolean
            }

            Qual::Or(quals) => {
                let should = quals
                    .iter()
                    .map(SearchQueryInput::from)
                    // any dangling ScoreFilter clauses are non-sensical, so we'll just pretend they don't exist
                    .filter(|query| !matches!(query, SearchQueryInput::ScoreFilter { .. }))
                    .collect::<Vec<_>>();

                match should.len() {
                    0 => SearchQueryInput::Boolean {
                        must: Default::default(),
                        should: Default::default(),
                        must_not: Default::default(),
                        minimum_should_match: None,
                    },
                    _ => SearchQueryInput::Boolean {
                        must: Default::default(),
                        should,
                        must_not: Default::default(),
                        minimum_should_match: None,
                    },
                }
            }
            Qual::Not(qual) => negated_search_query_input(qual.as_ref()),
            Qual::Security(qual) => {
                assert!(
                    !qual.contains_heap_expr() && !qual.contains_score_exprs(),
                    "Qual::Security must not wrap a heap filter or a score condition"
                );
                SearchQueryInput::ConstScore {
                    query: Box::new(SearchQueryInput::from(qual.as_ref())),
                    score: 0.0,
                }
            }
        }
    }
}

pub use storage::postgres::deparse::PlannerContext;

#[derive(Default)]
pub struct QualExtractState<'a> {
    /// Null tests that may be represented as heap expressions pending the ANN path decision.
    pub ann_null_tests: &'a [*mut pg_sys::Node],

    /// Set whenever a predicate is evaluated via Tantivy in any form — an indexed
    /// pushdown, a search operator, or a heap-filtered expression that still rides
    /// along on the Tantivy scan. It is a diagnostic/logic marker and, on its own,
    /// does NOT justify choosing the Custom Scan.
    pub uses_tantivy_to_query: bool,

    /// Set when the query contains a predicate that genuinely belongs to the
    /// index: a search operator (`@@@`, `pdb.score()`, `pdb.snippet()`) or a plain
    /// PostgreSQL operator we lower into a real indexed query (e.g. `ltree <@ ltree`
    /// becoming a Tantivy facet subtree query). This is what enables the Custom
    /// Scan and bypasses the heap-only rejection; it must not be set for predicates
    /// that can only be evaluated as a heap filter (like `file_size > 500`).
    pub uses_our_operator: bool,

    /// Set when a predicate against this relation could not be pushed down to the
    /// index and must be evaluated as a PostgreSQL-side heap filter. Gated by the
    /// `enable_filter_pushdown` GUC and only worthwhile alongside `uses_our_operator`.
    pub uses_heap_expr: bool,
}

/// Check if a clause contains node types that extract_quals cannot handle
/// (e.g., SubPlan from RLS policies) and thus needs plan.qual evaluation.
pub fn is_subplan(node: *mut pg_sys::Node, root: *mut pg_sys::PlannerInfo) -> bool {
    if node.is_null() {
        return false;
    }

    // Check if the top-level clause (after unwrapping RestrictInfo) is itself
    // a PARAM_EXEC from an init_plan. This handles `(SELECT true)` style subqueries
    // which PostgreSQL pulls up as InitPlans, leaving a bare PARAM_EXEC in
    // baserestrictinfo. We only check at the top level — PARAM_EXEC nodes nested
    // inside expressions (e.g. created_at <= (SELECT ...)) are handled differently
    // and should NOT be treated as subplans.
    let inner = if unsafe { (*node).type_ } == pg_sys::NodeTag::T_RestrictInfo {
        let ri = node as *mut pg_sys::RestrictInfo;
        unsafe { (*ri).clause.cast::<pg_sys::Node>() }
    } else {
        node
    };

    if !inner.is_null() && unsafe { (*inner).type_ } == pg_sys::NodeTag::T_Param {
        let param = inner as *mut pg_sys::Param;
        if unsafe { (*param).paramkind } == pg_sys::ParamKind::PARAM_EXEC && !root.is_null() {
            return unsafe { PgList::<pg_sys::SubPlan>::from_pg((*root).init_plans) }
                .iter_ptr()
                .any(|subplan| unsafe {
                    pg_sys::list_member_int((*subplan).setParam, (*param).paramid)
                });
        }
    }

    inner.any(|node| unsafe {
        matches!(
            (*node).type_,
            pg_sys::NodeTag::T_SubPlan | pg_sys::NodeTag::T_AlternativeSubPlan
        )
    })
}

/// Whether a WHERE clause can be pushed into the scan without breaking RLS ordering.
pub enum SecurityPushdown {
    /// Securely promotable, or it would not become a heap filter.
    Safe,
    /// A non-leakproof heap filter that must not run before the relation's RLS policy /
    /// security-barrier quals, or it could leak hidden rows (e.g. through an error message).
    LeakyHeapFilter {
        /// It also uses `@@@`, so it can't be evaluated above the scan either.
        uses_our_operator: bool,
    },
}

/// Classify `ri`, a clause of `rel`'s `baserestrictinfo` or `joininfo`, per [`SecurityPushdown`].
pub unsafe fn classify_security_pushdown(
    context: &PlannerContext,
    rel: *mut pg_sys::RelOptInfo,
    rti: pg_sys::Index,
    ri: *mut pg_sys::RestrictInfo,
    ri_type: RestrictInfoType,
    indexrel: &PgSearchRelation,
    attempt_pushdown: bool,
) -> SecurityPushdown {
    if pg_sys::restriction_is_securely_promotable(ri, rel) {
        return SecurityPushdown::Safe;
    }

    let mut probe = QualExtractState::default();
    let _ = extract_quals(
        context,
        rti,
        ri.cast(),
        ri_type,
        indexrel,
        matches!(ri_type, RestrictInfoType::Join),
        &mut probe,
        attempt_pushdown,
    );
    if probe.uses_heap_expr {
        SecurityPushdown::LeakyHeapFilter {
            uses_our_operator: probe.uses_our_operator,
        }
    } else {
        SecurityPushdown::Safe
    }
}

/// `restriction_is_securely_promotable` for an expression over `rti` that is not a
/// `baserestrictinfo` clause, such as an aggregate `FILTER (WHERE ...)`.
pub unsafe fn expr_is_securely_promotable(
    root: *mut pg_sys::PlannerInfo,
    rti: pg_sys::Index,
    expr: *mut pg_sys::Node,
) -> bool {
    let rel_array = (*root).simple_rel_array;
    if rel_array.is_null() || rti as isize >= (*root).simple_rel_array_size as isize {
        return false;
    }
    let rel = *rel_array.offset(rti as isize);
    if rel.is_null() {
        return false;
    }
    (*root).qual_security_level <= (*rel).baserestrict_min_security
        || !pg_sys::contain_leaked_vars(expr)
}

/// True if any clause of `restrict_info` is a [`SecurityPushdown::LeakyHeapFilter`]. Scans
/// with no filter step above them must decline when it is.
pub unsafe fn has_leaky_heap_filter(
    root: *mut pg_sys::PlannerInfo,
    rel: *mut pg_sys::RelOptInfo,
    rti: pg_sys::Index,
    indexrel: &PgSearchRelation,
    restrict_info: &PgList<pg_sys::RestrictInfo>,
) -> bool {
    let context = PlannerContext::from_planner(root);
    restrict_info.iter_ptr().any(|ri| {
        matches!(
            classify_security_pushdown(
                &context,
                rel,
                rti,
                ri,
                RestrictInfoType::BaseRelation,
                indexrel,
                true,
            ),
            SecurityPushdown::LeakyHeapFilter { .. }
        )
    })
}

/// Whether `ri`, a clause on `rti`, came from the range table entry's `securityQuals`: a
/// row-level security policy. A clause PostgreSQL regenerated from an equivalence class
/// carries the class's lowest level, not the level of the clause it stands for: a policy's
/// `division = 1` and the statement's `client_id = 1` share one class through the constant
/// and both come back at the policy's level, so a class member's clause is a policy only if
/// every source in `ec_sources` on that member is. A partition child's copy keeps the
/// parent's level but no class link (`apply_child_basequals`), so the top parent's clause is
/// classified in its place.
unsafe fn is_security_clause(
    root: *mut pg_sys::PlannerInfo,
    rti: pg_sys::Index,
    ri: &pg_sys::RestrictInfo,
) -> bool {
    let user_level = unsafe { (*root).qual_security_level };
    if ri.security_level >= user_level {
        return false;
    }
    let ri = if ri.left_ec.is_null() {
        match unsafe { parent_clause(root, rti, ri) } {
            Some(parent_ri) => unsafe { &*parent_ri },
            None => return true,
        }
    } else {
        ri
    };
    if ri.left_ec.is_null() {
        return true;
    }
    let on_member = |em: *mut pg_sys::EquivalenceMember| {
        !em.is_null() && !unsafe { (*em).em_is_const } && (em == ri.left_em || em == ri.right_em)
    };
    unsafe { PgList::<pg_sys::RestrictInfo>::from_pg((*ri.left_ec).ec_sources) }
        .iter_ptr()
        .map(|source| unsafe { &*source })
        .filter(|source| on_member(source.left_em) || on_member(source.right_em))
        .all(|source| source.security_level < user_level)
}

/// The top parent relation's clause that `apply_child_basequals` copied down to `rti` as
/// `ri`: the one whose clause, translated to the child's columns, is equal to the child's.
unsafe fn parent_clause(
    root: *mut pg_sys::PlannerInfo,
    rti: pg_sys::Index,
    ri: &pg_sys::RestrictInfo,
) -> Option<*mut pg_sys::RestrictInfo> {
    let (parent_rti, _) = unsafe { top_parent(root, rti) }?;
    if parent_rti == rti {
        return None;
    }
    let rel = |rti: pg_sys::Index| unsafe { *(*root).simple_rel_array.add(rti as usize) };
    let parent = rel(parent_rti);
    if parent.is_null() {
        return None;
    }
    unsafe { PgList::<pg_sys::RestrictInfo>::from_pg((*parent).baserestrictinfo) }
        .iter_ptr()
        .find(|&parent_ri| unsafe {
            let clause = (*parent_ri).clause.cast();
            translate_ancestor_expression(root, clause, parent_rti, rti)
                .is_some_and(|translated| pg_sys::equal(translated.cast(), ri.clause.cast()))
        })
}

#[allow(clippy::too_many_arguments)]
pub fn extract_quals(
    context: &PlannerContext,
    rti: pg_sys::Index,
    node: *mut pg_sys::Node,
    ri_type: RestrictInfoType,
    indexrel: &PgSearchRelation,
    convert_external_to_special_qual: bool,
    state: &mut QualExtractState,
    attempt_pushdown: bool,
) -> Option<Qual> {
    if node.is_null() {
        return None;
    }

    unsafe { pg_sys::check_stack_depth() };

    if let Some(predicate) = unsafe { SearchPredicate::from_node(node) } {
        return unsafe {
            opexpr(
                context,
                rti,
                OpExpr::Single(predicate.into_opexpr()),
                ri_type,
                indexrel,
                convert_external_to_special_qual,
                state,
                attempt_pushdown,
            )
        };
    }

    let external_is_special =
        convert_external_to_special_qual || matches!(ri_type, RestrictInfoType::Join);

    match unsafe { (*node).type_ } {
        pg_sys::NodeTag::T_FuncExpr => {
            // Standalone FuncExprs in a WHERE clause must return boolean (e.g. ST_DWithin).
            // This is distinct from FuncExprs used inside comparisons (e.g. pdb.score(id) > 0.5),
            // which are handled within opexpr().
            if node.contains_relation_reference(rti) {
                if !gucs::enable_filter_pushdown() {
                    return None;
                }

                state.uses_heap_expr = true;
                state.uses_tantivy_to_query = true;
                Some(Qual::HeapExpr {
                    expr_node: node,
                    expr_desc: deparse_expr(Some(context), indexrel, node),
                    search_query_input: Box::new(SearchQueryInput::All),
                })
            } else {
                None
            }
        }

        pg_sys::NodeTag::T_List => {
            let mut quals = unsafe {
                list(
                    context,
                    rti,
                    node.cast(),
                    ri_type,
                    indexrel,
                    convert_external_to_special_qual,
                    state,
                    attempt_pushdown,
                )
            }?;
            if quals.len() == 1 {
                quals.pop()
            } else {
                Some(Qual::And(quals))
            }
        }

        pg_sys::NodeTag::T_RestrictInfo => {
            let ri = unsafe { nodecast!(RestrictInfo, node) }?;
            let ri = unsafe { &*ri };
            let clause = if !ri.orclause.is_null() {
                ri.orclause
            } else {
                ri.clause
            };
            let qual = extract_quals(
                context,
                rti,
                clause.cast(),
                ri_type,
                indexrel,
                convert_external_to_special_qual,
                state,
                attempt_pushdown,
            )?;
            let from_security_qual = context
                .planner_info()
                .is_some_and(|root| unsafe { is_security_clause(root, rti, ri) });
            Some(if from_security_qual {
                mark_security(qual)
            } else {
                qual
            })
        }

        pg_sys::NodeTag::T_OpExpr => unsafe {
            opexpr(
                context,
                rti,
                OpExpr::from_single(node)?,
                ri_type,
                indexrel,
                convert_external_to_special_qual,
                state,
                attempt_pushdown,
            )
        },

        pg_sys::NodeTag::T_ScalarArrayOpExpr => unsafe {
            opexpr(
                context,
                rti,
                OpExpr::from_array(node)?,
                ri_type,
                indexrel,
                convert_external_to_special_qual,
                state,
                attempt_pushdown,
            )
        },

        pg_sys::NodeTag::T_BoolExpr => {
            let boolexpr = unsafe { nodecast!(BoolExpr, node) }?;
            let boolexpr = unsafe { &*boolexpr };
            let mut quals = unsafe {
                list(
                    context,
                    rti,
                    boolexpr.args,
                    ri_type,
                    indexrel,
                    convert_external_to_special_qual,
                    state,
                    attempt_pushdown,
                )
            }?;

            match boolexpr.boolop {
                pg_sys::BoolExprType::AND_EXPR => Some(Qual::And(quals)),
                pg_sys::BoolExprType::OR_EXPR => Some(Qual::Or(quals)),
                pg_sys::BoolExprType::NOT_EXPR => match quals.pop()? {
                    // Negating the heap filter's match set would keep rows where the
                    // expression is NULL, so let Postgres evaluate the whole `NOT`).
                    Qual::HeapExpr { .. } => Some(Qual::HeapExpr {
                        expr_node: node,
                        expr_desc: deparse_expr(Some(context), indexrel, node),
                        search_query_input: Box::new(SearchQueryInput::All),
                    }),
                    inner => Some(Qual::Not(Box::new(inner))),
                },
                _ => panic!("unexpected `BoolExprType`: {}", boolexpr.boolop),
            }
        }

        pg_sys::NodeTag::T_Var => {
            // First, try to create a PushdownField to see if this is an indexed boolean field
            // Note: PushdownField::try_new requires PlannerInfo
            if let Some(root) = context.planner_info() {
                if let Some(field) = unsafe { PushdownField::try_new(root, node, indexrel) } {
                    // Check if this is a boolean field reference to our relation
                    if field.varno() != rti {
                        return if external_is_special {
                            Some(Qual::ExternalVar)
                        } else {
                            None
                        };
                    }

                    if let Some(search_field) =
                        indexrel.schema().ok()?.search_field(field.attname())
                        && search_field.is_fast()
                    {
                        // This is an indexed boolean field, create proper pushdown qual
                        // T_Var alone represents "field = true"
                        state.uses_tantivy_to_query = true;
                        return Some(Qual::PushdownVarEqTrue { field });
                    }
                }

                // If we reach here, the field is not indexed or not fast, so create HeapExpr
                // T_Var nodes represent boolean field references without explicit "= true" comparison
                // PostgreSQL parser generates T_Var for "WHERE bool_field" vs T_OpExpr for "WHERE bool_field = true"
                // We need to handle both cases since they're semantically equivalent
                let var_node = unsafe { nodecast!(Var, node) }?;
                if let Some(qual) = unsafe {
                    try_create_heap_expr_from_var(
                        root,
                        var_node,
                        rti,
                        indexrel,
                        &mut state.uses_tantivy_to_query,
                    )
                } {
                    Some(qual)
                } else if external_is_special {
                    if unsafe { (*var_node).varno } as pg_sys::Index != rti {
                        Some(Qual::ExternalVar)
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                // Query context: We can't do full pushdown analysis without PlannerInfo,
                // but we can still create HeapExpr if filter_pushdown is enabled
                if !gucs::enable_filter_pushdown() {
                    return None;
                }

                let var_node = unsafe { nodecast!(Var, node) }?;
                // Check if this var references our relation
                if unsafe { (*var_node).varno } as pg_sys::Index != rti {
                    return if external_is_special {
                        Some(Qual::ExternalVar)
                    } else {
                        None
                    };
                }

                // We're creating a HeapExpr here - this is a "guess" that it will be needed,
                // but it's safe because filter_pushdown is enabled, which means PostgreSQL's
                // executor will handle the filtering if this predicate can't be pushed down.
                state.uses_heap_expr = true;
                state.uses_tantivy_to_query = true;
                Some(Qual::HeapExpr {
                    expr_node: node,
                    expr_desc: deparse_expr(Some(context), indexrel, node),
                    search_query_input: Box::new(SearchQueryInput::All),
                })
            }
        }

        pg_sys::NodeTag::T_NullTest => {
            let nulltest = unsafe { nodecast!(NullTest, node) }?;
            // Generic plans keep optional-filter guards as parameter expressions,
            // which can include casts. Evaluate them at execution like OpExpr predicates.
            if state.ann_null_tests.contains(&node) || unsafe { (*nulltest).arg.contains_param() } {
                state.uses_heap_expr = true;
                state.uses_tantivy_to_query = true;
                return Some(Qual::HeapExpr {
                    expr_node: node,
                    expr_desc: deparse_expr(Some(context), indexrel, node),
                    search_query_input: Box::new(SearchQueryInput::All),
                });
            }
            // Note: PushdownField::try_new requires PlannerInfo
            if let Some(root) = context.planner_info() {
                if let Some(field) =
                    unsafe { PushdownField::try_new(root, (*nulltest).arg.cast(), indexrel) }
                    && let Some(search_field) =
                        indexrel.schema().ok()?.search_field(field.attname().root())
                    && search_field.is_fast()
                {
                    if field.varno() == rti {
                        if unsafe { (*nulltest).nulltesttype } == pg_sys::NullTestType::IS_NOT_NULL
                        {
                            return Some(Qual::PushdownIsNotNull { field });
                        } else {
                            return Some(Qual::Not(Box::new(Qual::PushdownIsNotNull { field })));
                        }
                    } else if external_is_special {
                        // From this relation's perspective, a NullTest referencing another relation
                        // in a join is an external variable; report as ExternalVar so the join level
                        // can process it rather than declining the scan.
                        return Some(Qual::ExternalVar);
                    } else {
                        return None;
                    }
                }
                // If we reach here, try creating HeapExpr
                if let Some(qual) = unsafe {
                    try_create_heap_expr_from_null_test(
                        nulltest,
                        rti,
                        root,
                        indexrel,
                        &mut state.uses_tantivy_to_query,
                    )
                } {
                    state.uses_heap_expr = true;
                    Some(qual)
                } else if external_is_special {
                    if !unsafe { (*nulltest).arg.contains_relation_reference(rti) } {
                        Some(Qual::ExternalVar)
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                // Query context: We can't do full pushdown analysis without PlannerInfo,
                // but we can still create HeapExpr if filter_pushdown is enabled
                if !gucs::enable_filter_pushdown() {
                    return None;
                }

                if !unsafe { (*nulltest).arg.contains_relation_reference(rti) } {
                    return if external_is_special {
                        Some(Qual::ExternalVar)
                    } else {
                        None
                    };
                }

                // We're creating a HeapExpr here - this is a "guess" that it will be needed,
                // but it's safe because filter_pushdown is enabled, which means PostgreSQL's
                // executor will handle the filtering if this predicate can't be pushed down.
                state.uses_heap_expr = true;
                state.uses_tantivy_to_query = true;
                Some(Qual::HeapExpr {
                    expr_node: node,
                    expr_desc: deparse_expr(Some(context), indexrel, node),
                    search_query_input: Box::new(SearchQueryInput::All),
                })
            }
        }

        pg_sys::NodeTag::T_BooleanTest => unsafe {
            booltest(context, node, rti, indexrel, external_is_special, state)
        },

        pg_sys::NodeTag::T_Const => {
            let const_node = unsafe { nodecast!(Const, node) }?;
            let const_node = unsafe { &*const_node };

            // Check if this is a boolean constant
            if const_node.consttype == pg_sys::BOOLOID {
                let bool_value = if !const_node.constisnull {
                    unsafe { bool::from_datum(const_node.constvalue, false) }.unwrap_or(false)
                } else {
                    // Convert NULL to false
                    false
                };

                state.uses_tantivy_to_query = true;
                if bool_value {
                    return Some(Qual::All);
                } else {
                    return Some(Qual::Not(Box::new(Qual::All)));
                }
            }

            None
        }

        // we don't understand this clause so we can't do anything
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn list(
    context: &PlannerContext,
    rti: pg_sys::Index,
    list: *mut pg_sys::List,
    ri_type: RestrictInfoType,
    indexrel: &PgSearchRelation,
    convert_external_to_special_qual: bool,
    state: &mut QualExtractState,
    attempt_pushdown: bool,
) -> Option<Vec<Qual>> {
    let args = PgList::<pg_sys::Node>::from_pg(list);
    let mut quals = Vec::new();
    for child in args.iter_ptr() {
        quals.push(extract_quals(
            context,
            rti,
            child,
            ri_type,
            indexrel,
            convert_external_to_special_qual,
            state,
            attempt_pushdown,
        )?)
    }

    Some(quals)
}

#[allow(clippy::too_many_arguments)]
unsafe fn opexpr(
    context: &PlannerContext,
    rti: pg_sys::Index,
    opexpr: OpExpr,
    ri_type: RestrictInfoType,
    indexrel: &PgSearchRelation,
    convert_external_to_special_qual: bool,
    state: &mut QualExtractState,
    attempt_pushdown: bool,
) -> Option<Qual> {
    let opexpr = commute_range_contains(opexpr);
    let args = opexpr.args();
    let mut lhs = args.get_ptr(0)?;
    let rhs = args.get_ptr(1)?;
    let is_our_operator = is_anyelement_search_opoid(opexpr.opno());

    if is_our_operator {
        state.uses_our_operator = true;
    }

    // relabel types are essentially a cast, but for types that are directly compatible without
    // the need for a cast function.  So if the lhs of the input node is a RelabelType, just
    // keep chasing its arg until we get a final node type
    lhs = strip_relabel(lhs);

    match (*lhs).type_ {
        pg_sys::NodeTag::T_Var => node_opexpr(
            context,
            rti,
            ri_type,
            indexrel,
            state,
            opexpr,
            lhs,
            rhs,
            convert_external_to_special_qual,
            attempt_pushdown,
        ),

        pg_sys::NodeTag::T_FuncExpr => {
            if crate::postgres::utils::is_search_operator(lhs, &score_funcoids()) {
                state.uses_our_operator = true;

                if rhs.is_complex() {
                    return None;
                }

                return Some(Qual::ScoreExpr {
                    opoid: opexpr.opno(),
                    value: rhs,
                });
            }

            node_opexpr(
                context,
                rti,
                ri_type,
                indexrel,
                state,
                opexpr,
                lhs,
                rhs,
                convert_external_to_special_qual,
                attempt_pushdown,
            )
        }

        pg_sys::NodeTag::T_PlaceHolderVar => {
            if crate::postgres::utils::is_search_operator(lhs, &score_funcoids()) {
                state.uses_our_operator = true;

                if rhs.is_complex() {
                    return None;
                }

                return Some(Qual::ScoreExpr {
                    opoid: opexpr.opno(),
                    value: rhs,
                });
            }

            if attempt_pushdown {
                try_pushdown(
                    context,
                    rti,
                    opexpr,
                    indexrel,
                    state,
                    convert_external_to_special_qual,
                )
            } else {
                None
            }
        }
        pg_sys::NodeTag::T_OpExpr => node_opexpr(
            context,
            rti,
            ri_type,
            indexrel,
            state,
            opexpr,
            lhs,
            rhs,
            convert_external_to_special_qual,
            attempt_pushdown,
        ),

        _ if is_our_operator => node_opexpr(
            context,
            rti,
            ri_type,
            indexrel,
            state,
            opexpr,
            lhs,
            rhs,
            convert_external_to_special_qual,
            attempt_pushdown,
        ),

        _ if attempt_pushdown => {
            // it doesn't use our operator.
            // we'll try to convert it into a pushdown
            try_pushdown(
                context,
                rti,
                opexpr,
                indexrel,
                state,
                convert_external_to_special_qual,
            )
        }

        _ => None,
    }
}

/// A search operator works on a field of the index, so an expression that the index does not
/// have can't be its left side.
unsafe fn report_unindexed_lhs(
    context: &PlannerContext,
    indexrel: &PgSearchRelation,
    opexpr: &OpExpr,
) -> ! {
    // The first argument of the operator still has the casts that the user wrote.
    let lhs = opexpr.args().get_ptr(0).unwrap_or(std::ptr::null_mut());
    ErrorReport::new(
        PgSqlErrorCode::ERRCODE_UNDEFINED_COLUMN,
        format!(
            "expression \"{}\" is not included in ParadeDB index \"{}\"",
            deparse_expr(Some(context), indexrel, lhs),
            indexrel.name()
        ),
        function_name!(),
    )
    .set_hint("Recreate the index including this expression to search it with a ParadeDB operator.")
    .report(PgLogLevel::ERROR);
    unreachable!("an ERROR report does not return")
}

#[allow(clippy::too_many_arguments)]
unsafe fn node_opexpr(
    context: &PlannerContext,
    rti: pg_sys::Index,
    ri_type: RestrictInfoType,
    indexrel: &PgSearchRelation,
    state: &mut QualExtractState,
    opexpr: OpExpr,
    lhs: *mut pg_sys::Node,
    mut rhs: *mut pg_sys::Node,
    convert_external_to_special_qual: bool,
    attempt_pushdown: bool,
) -> Option<Qual> {
    while let Some(relabel_target) = nodecast!(RelabelType, rhs) {
        rhs = (*relabel_target).arg.cast();
    }

    let rhs_as_const = nodecast!(Const, rhs);

    let is_our_operator = is_anyelement_search_opoid(opexpr.opno());

    // The support function leaves a search operator as written when its left side is not a field
    // of the index. Only the planner sees the result, since the planner hook runs before it.
    let rhs_type = pg_sys::exprType(rhs);
    let unindexed_lhs = is_our_operator
        && matches!(context, PlannerContext::Planner(_))
        && rhs_type != searchqueryinput_typoid()
        && !(opexpr.use_or().is_some()
            && pg_sys::get_element_type(rhs_type) == searchqueryinput_typoid());

    if rhs_as_const.is_none() {
        // the rhs expression is not a Const, so it's some kind of expression
        // that we'll need to execute during query execution, if we can

        if is_our_operator {
            if rhs.contains_var() {
                // it contains a Var, and that means some kind of sequential scan will be required
                // so indicate we can't handle this expression at all
                return None;
            } else {
                if unindexed_lhs {
                    report_unindexed_lhs(context, indexrel, &opexpr);
                }
                // it uses our operator, so we directly know how to handle it
                // this is the case of:  field @@@ paradedb.xxx(EXPR) where EXPR likely includes something
                // that's parameterized
                state.uses_tantivy_to_query = true;
                return Some(Qual::Expr {
                    node: rhs,
                    expr_desc: deparse_expr(Some(context), indexrel, rhs),
                });
            }
        } else {
            // it doesn't use our operator
            if rhs.contains_var() {
                // the rhs is (or contains) a Var. If it's part of a join condition,
                // select everything in this situation
                if convert_external_to_special_qual {
                    return Some(Qual::ExternalVar);
                } else {
                    return None;
                }
            } else if attempt_pushdown {
                // it doesn't use our operator.
                // we'll try to convert it into a pushdown
                return try_pushdown(
                    context,
                    rti,
                    opexpr,
                    indexrel,
                    state,
                    convert_external_to_special_qual,
                );
            } else {
                return None;
            }
        }
    }

    let rhs = rhs_as_const?;
    if is_our_operator {
        // the rhs expression is a Const, so we can use it directly
        if is_node_range_table_entry(lhs, rti) {
            if unindexed_lhs {
                report_unindexed_lhs(context, indexrel, &opexpr);
            }
            // the node comes from this range table entry, so we can use the full expression directly
            state.uses_tantivy_to_query = true;
            Some(Qual::OpExpr {
                lhs,
                opno: opexpr.opno(),
                val: rhs,
                scalar_array_use_or: opexpr.use_or(),
            })
        } else {
            // the node comes from a different range table
            if matches!(ri_type, RestrictInfoType::Join) {
                // and we're doing a join, so in this case we choose to just select everything
                Some(Qual::ExternalVar)
            } else {
                // the node comes from a different range table and we're not doing a join (how is that possible?!)
                // so we don't do anything
                None
            }
        }
    } else if attempt_pushdown {
        // it doesn't use our operator.
        // we'll try to convert it into a pushdown
        try_pushdown(
            context,
            rti,
            opexpr,
            indexrel,
            state,
            convert_external_to_special_qual,
        )
    } else {
        None
    }
}

/// Critical decision point: determines whether a predicate can be pushed down to the index
/// or must be evaluated via heap access.
///
/// This function attempts to convert PostgreSQL OpExpr nodes into indexed predicates.
/// If the predicate can be satisfied using indexed fields (fast fields, search fields),
/// it returns an indexed Qual (OpExpr, PushdownExpr, etc.).
/// If the predicate references non-indexed fields, it returns a HeapExpr that will
/// evaluate the predicate against heap tuples.
///
/// The decision made here directly impacts query performance:
/// - Indexed predicates: Fast evaluation using Tantivy's index structures
/// - HeapExpr predicates: Slower evaluation requiring heap tuple access
unsafe fn try_pushdown(
    context: &PlannerContext,
    rti: pg_sys::Index,
    opexpr: OpExpr,
    indexrel: &PgSearchRelation,
    state: &mut QualExtractState,
    convert_external_to_special_qual: bool,
) -> Option<Qual> {
    // Save the node pointer before the move so we can recreate the OpExpr later
    let opexpr_node = match &opexpr {
        OpExpr::Array(expr) => *expr as *mut pg_sys::Node,
        OpExpr::Single(expr) => *expr as *mut pg_sys::Node,
    };

    // Try to convert this OpExpr into an indexed predicate (fast field, search field, etc.)
    let pushdown_result = if context.planner_info().is_some() {
        try_build_pushdown_qual(context, rti, opexpr, indexrel)
    } else {
        // Planner hook validation runs in Query context, but simple indexed predicates can still
        // be recognized by resolving field names from the Query's range table.
        if context.query().is_some() {
            return try_build_pushdown_qual(context, rti, opexpr, indexrel);
        }
        None
    };

    if pushdown_result.is_none() {
        let references_relation = opexpr_node.contains_relation_reference(rti);
        let has_param = opexpr_node.contains_param();
        // DECISION POINT: Predicate cannot be pushed down to index
        // Check if this expression references our relation
        if references_relation {
            // Check if custom scan for non-indexed fields is enabled
            if !gucs::enable_filter_pushdown() {
                return None;
            }

            // We do use search (with heap filtering)
            state.uses_heap_expr = true;
            state.uses_tantivy_to_query = true;

            // Create HeapExpr: predicate will be evaluated via heap access
            // This is slower but necessary for non-indexed fields
            Some(Qual::HeapExpr {
                expr_node: opexpr_node,
                expr_desc: deparse_expr(Some(context), indexrel, opexpr_node),
                search_query_input: Box::new(SearchQueryInput::All),
            })
        } else if has_param {
            // Predicate doesn't reference our relation (e.g., $2 = 0 in prepared statements)
            // Check if it contains PARAM nodes - if so, create a HeapExpr that will be evaluated at execution
            // This prevents qual extraction from failing entirely when we have
            // expressions like: description @@@ $1 AND $2 = 0

            // Create HeapExpr for parameter expressions
            // These will be evaluated by PostgreSQL's executor at runtime
            state.uses_heap_expr = true;
            state.uses_tantivy_to_query = true;
            Some(Qual::HeapExpr {
                expr_node: opexpr_node,
                expr_desc: deparse_expr(Some(context), indexrel, opexpr_node),
                search_query_input: Box::new(SearchQueryInput::All),
            })
        } else if convert_external_to_special_qual {
            Some(Qual::ExternalExpr)
        } else {
            // Not a parameter expression and doesn't reference our relation
            // We can't handle this
            None
        }
    } else {
        // SUCCESS: Predicate can be pushed down to index for fast evaluation
        state.uses_tantivy_to_query = true;

        // Note: plain PostgreSQL operators we can lower into a Tantivy query (e.g.
        // `path <@ 'Top.Science'::ltree`, lowered to a facet subtree query) set
        // `uses_tantivy_to_query`, but NOT `uses_our_operator`. They are not
        // operators that only we can execute, so they should not force the Custom
        // Scan on their own -- that's left to the planner's cost decision. To force
        // pushdown of such an operator, use `pdb.all()` or enable
        // `paradedb.enable_custom_scan_without_operator`.

        pushdown_result
    }
}

unsafe fn is_node_range_table_entry(node: *mut pg_sys::Node, rti: pg_sys::Index) -> bool {
    let node = crate::postgres::utils::strip_tokenizer_cast(node);
    match (*node).type_ {
        pg_sys::NodeTag::T_Var => {
            let var = node.cast::<pg_sys::Var>();
            (*var).varno as pg_sys::Index == rti
        }
        pg_sys::NodeTag::T_RowExpr => {
            let row = node.cast::<pg_sys::RowExpr>();
            PgList::<pg_sys::Node>::from_pg((*row).args)
                .iter_ptr()
                .all(|arg| is_node_range_table_entry(arg, rti))
        }
        pg_sys::NodeTag::T_FuncExpr => {
            let funcexpr = node.cast::<pg_sys::FuncExpr>();
            PgList::<pg_sys::Node>::from_pg((*funcexpr).args)
                .iter_ptr()
                .all(|arg| is_node_range_table_entry(arg, rti))
        }
        pg_sys::NodeTag::T_OpExpr => {
            let opexpr = node.cast::<pg_sys::OpExpr>();
            PgList::<pg_sys::Node>::from_pg((*opexpr).args)
                .iter_ptr()
                .all(|arg| {
                    is_node_range_table_entry(arg, rti)
                        || matches!((*arg).type_, pg_sys::NodeTag::T_Const)
                })
        }
        _ => false,
    }
}

/// Flatten PostgreSQL's two representations of an implicit conjunction into
/// individual semantic predicates.
///
/// `preprocess_qual_conditions()` applies `make_ands_implicit()`, which can
/// leave a bare `T_List` where callers might otherwise expect a `BoolExpr(AND)`.
/// Relation classification and expression translation must operate on each
/// conjunct, never on the container. `OR` and `NOT` expressions deliberately
/// remain intact.
pub fn collect_implicit_and_conjuncts(
    node: *mut pg_sys::Node,
    conjuncts: &mut Vec<*mut pg_sys::Node>,
) {
    node.walk(|node| unsafe {
        if (*node).type_ == pg_sys::NodeTag::T_List
            || nodecast!(BoolExpr, node)
                .is_some_and(|expr| (*expr).boolop == BoolExprType::AND_EXPR)
        {
            WalkControl::Continue
        } else {
            conjuncts.push(node);
            WalkControl::SkipChildren
        }
    });
}

#[allow(clippy::too_many_arguments)]
/// Handles SQL boolean test operators: IS TRUE, IS FALSE, IS NOT TRUE, IS NOT FALSE
///
/// According to SQL standards:
/// - IS TRUE: Only returns TRUE (not NULL)
/// - IS FALSE: Only returns FALSE (not NULL)
/// - IS NOT TRUE: Returns FALSE and NULL
/// - IS NOT FALSE: Returns TRUE and NULL
///
/// This function interprets these operators to generate the appropriate Qual variants
/// that will correctly handle NULL values in the query.
unsafe fn booltest(
    context: &PlannerContext,
    node: *mut pg_sys::Node,
    rti: pg_sys::Index,
    indexrel: &PgSearchRelation,
    external_is_special: bool,
    state: &mut QualExtractState,
) -> Option<Qual> {
    let booltest = nodecast!(BooleanTest, node)?;
    let arg = (*booltest).arg;

    // We only support boolean test for simple field references (Var nodes)
    // For complex expressions, the optimizer will evaluate the condition later
    // Note: PushdownField::try_new requires PlannerInfo
    let root = context.planner_info()?;

    if let Some(field) = PushdownField::try_new(root, arg as *mut pg_sys::Node, indexrel) {
        if field.varno() == rti {
            // It's a simple field reference, handle as specific cases
            let qual = match (*booltest).booltesttype {
                pg_sys::BoolTestType::IS_TRUE => Some(Qual::PushdownVarIsTrue { field }),
                pg_sys::BoolTestType::IS_NOT_FALSE => {
                    Some(Qual::Not(Box::new(Qual::PushdownVarIsFalse { field })))
                }
                pg_sys::BoolTestType::IS_FALSE => Some(Qual::PushdownVarIsFalse { field }),
                pg_sys::BoolTestType::IS_NOT_TRUE => {
                    Some(Qual::Not(Box::new(Qual::PushdownVarIsTrue { field })))
                }
                _ => None,
            };
            if qual.is_some() {
                state.uses_tantivy_to_query = true;
            }
            return qual;
        } else if external_is_special {
            return Some(Qual::ExternalVar);
        } else {
            return None;
        }
    }

    // Fallback: If the field isn't indexed but references our relation,
    // evaluate the boolean test via heap access instead of abandoning the custom scan.
    if node.contains_relation_reference(rti) {
        if gucs::enable_filter_pushdown() {
            state.uses_heap_expr = true;
            state.uses_tantivy_to_query = true;
            return Some(Qual::HeapExpr {
                expr_node: node,
                expr_desc: deparse_expr(Some(context), indexrel, node),
                search_query_input: Box::new(SearchQueryInput::All),
            });
        }
    } else if external_is_special {
        return Some(Qual::ExternalVar);
    }
    None
}

/// Extract join-level search predicates that are relevant for snippet/score generation
/// This captures search predicates that reference specific fields but may not be
/// pushed down to the current scan due to join conditions.
/// Returns the entire simplified Boolean expression to preserve OR structures.
pub unsafe fn extract_join_predicates(
    context: &PlannerContext,
    current_rti: pg_sys::Index,
    indexrel: &PgSearchRelation,
    attempt_pushdown: bool,
) -> Option<SearchQueryInput> {
    // Only look at the current relation's join clauses
    // Note: This requires PlannerInfo for join clause extraction
    let root = context.planner_info()?;

    if (*root).simple_rel_array.is_null()
        || current_rti == 0
        || current_rti as usize >= (*root).simple_rel_array_size as usize
    {
        return None;
    }

    let relinfo = *(*root).simple_rel_array.add(current_rti as usize);
    if relinfo.is_null() {
        return None;
    }

    let joinlist = (*relinfo).joininfo;
    if joinlist.is_null() {
        return None;
    }

    // Check joininfo for join clauses involving our current relation
    let joininfo = PgList::<pg_sys::RestrictInfo>::from_pg(joinlist);

    for ri in joininfo.iter_ptr() {
        // Transform the join clause by replacing expressions from other relations with TRUE
        if let Some(simplified_node) =
            simplify_join_clause_for_relation((*ri).clause.cast(), current_rti)
        {
            let mut qual_extract_state = QualExtractState::default();
            // Extract search predicates from the simplified expression
            if let Some(qual) = extract_quals(
                context,
                current_rti,
                simplified_node.cast(),
                RestrictInfoType::BaseRelation,
                indexrel,
                true,
                &mut qual_extract_state,
                attempt_pushdown,
            ) && qual_extract_state.uses_our_operator
            {
                // Convert qual to SearchQueryInput and return the entire expression
                let search_input = SearchQueryInput::from(&qual);
                // Return the entire simplified expression for scoring
                // This preserves OR structures like (TRUE OR name:"Rowling")
                return Some(search_input);
            }
        }
    }

    None
}

/// Transform a join clause by replacing expressions from other relations with TRUE
/// Returns a new node representing the simplified expression
fn simplify_join_clause_for_relation(
    node: *mut pg_sys::Node,
    current_rti: pg_sys::Index,
) -> Option<*mut pg_sys::Node> {
    if node.is_null() {
        return None;
    }

    unsafe { pg_sys::check_stack_depth() };
    match unsafe { (*node).type_ } {
        pg_sys::NodeTag::T_OpExpr => unsafe { simplify_node_for_relation(node, current_rti) },

        pg_sys::NodeTag::T_BoolExpr => {
            let boolexpr = unsafe { nodecast!(BoolExpr, node) }?;
            let boolexpr = unsafe { &*boolexpr };
            let args = unsafe { PgList::<pg_sys::Node>::from_pg(boolexpr.args) };
            let mut simplified_args = Vec::new();

            // Recursively simplify each argument
            for arg in args.iter_ptr() {
                if let Some(simplified_arg) = simplify_join_clause_for_relation(arg, current_rti) {
                    simplified_args.push(simplified_arg);
                }
            }

            if simplified_args.is_empty() {
                return None;
            }

            match boolexpr.boolop {
                pg_sys::BoolExprType::AND_EXPR => {
                    // For AND: preserve the Boolean structure, keep TRUE values
                    // This maintains the original structure like: (TRUE AND a.age @@@ '>50')
                    match simplified_args.len() {
                        0 => None,
                        1 => Some(simplified_args[0]),
                        _ => unsafe {
                            create_bool_expr(pg_sys::BoolExprType::AND_EXPR, simplified_args)
                        },
                    }
                }
                pg_sys::BoolExprType::OR_EXPR => {
                    // For OR: preserve the Boolean structure, don't simplify even if TRUE is present
                    // This allows scoring to see search predicates like: (TRUE OR a.name @@@ 'Rowling')
                    match simplified_args.len() {
                        0 => None,
                        1 => Some(simplified_args[0]),
                        _ => unsafe {
                            create_bool_expr(pg_sys::BoolExprType::OR_EXPR, simplified_args)
                        },
                    }
                }
                pg_sys::BoolExprType::NOT_EXPR => {
                    // For NOT: apply to the single simplified argument
                    if simplified_args.len() == 1 {
                        let arg = simplified_args[0];
                        if unsafe { is_bool_const_true(arg) } {
                            unsafe { create_bool_const_false() }
                        } else {
                            unsafe {
                                create_bool_expr(pg_sys::BoolExprType::NOT_EXPR, simplified_args)
                            }
                        }
                    } else {
                        None
                    }
                }
                _ => None,
            }
        }

        pg_sys::NodeTag::T_RestrictInfo => {
            let ri = unsafe { nodecast!(RestrictInfo, node) }?;
            let ri = unsafe { &*ri };
            let clause = if !ri.orclause.is_null() {
                ri.orclause
            } else {
                ri.clause
            };
            simplify_join_clause_for_relation(clause.cast(), current_rti)
        }

        _ => unsafe { simplify_node_for_relation(node, current_rti) },
    }
}

unsafe fn simplify_node_for_relation(
    node: *mut pg_sys::Node,
    current_rti: pg_sys::Index,
) -> Option<*mut pg_sys::Node> {
    // Check if this operation involves our current relation
    if node.contains_relation_reference(current_rti) {
        // Keep the original expression if it involves our relation
        Some(node)
    } else if node.contains_var() {
        // Replace with TRUE if it only involves other relations
        create_bool_const_true()
    } else {
        // Keep non-relation expressions (constants, etc.)
        Some(node)
    }
}

/// Create a boolean constant TRUE node
unsafe fn create_bool_const_true() -> Option<*mut pg_sys::Node> {
    let const_node = pg_sys::makeConst(
        pg_sys::BOOLOID,
        -1,
        pg_sys::InvalidOid as pg_sys::Oid,
        1,
        true.into_datum().unwrap(),
        false,
        true,
    );
    Some(const_node.cast())
}

/// Create a boolean constant FALSE node
unsafe fn create_bool_const_false() -> Option<*mut pg_sys::Node> {
    let const_node = pg_sys::makeConst(
        pg_sys::BOOLOID,
        -1,
        pg_sys::InvalidOid as pg_sys::Oid,
        1,
        false.into_datum().unwrap(),
        false,
        true,
    );
    Some(const_node.cast())
}

/// Check if a node is a boolean constant TRUE
unsafe fn is_bool_const_true(node: *mut pg_sys::Node) -> bool {
    if let Some(const_node) = nodecast!(Const, node) {
        (*const_node).consttype == pg_sys::BOOLOID
            && !(*const_node).constisnull
            && bool::from_datum((*const_node).constvalue, false).unwrap_or(false)
    } else {
        false
    }
}

/// Create a boolean expression node with the given operator and arguments
unsafe fn create_bool_expr(
    boolop: BoolExprType::Type,
    args: Vec<*mut pg_sys::Node>,
) -> Option<*mut pg_sys::Node> {
    if args.is_empty() {
        return None;
    }

    // Create the first list item
    let mut args_list = std::ptr::null_mut();
    for &arg in &args {
        args_list = pg_sys::lappend(args_list, arg.cast::<core::ffi::c_void>());
    }

    // Allocate and initialize BoolExpr node
    let boolexpr =
        pg_sys::palloc0(std::mem::size_of::<pg_sys::BoolExpr>()).cast::<pg_sys::BoolExpr>();
    (*boolexpr).xpr.type_ = pg_sys::NodeTag::T_BoolExpr;
    (*boolexpr).boolop = boolop;
    (*boolexpr).args = args_list;
    (*boolexpr).location = -1;

    Some(boolexpr.cast())
}

/// Folds the indexed conjuncts of each AND branch into the `indexed_query` of its innermost
/// heap filter, and nests any further heap filters around it.
///
/// A heap filter left beside the indexed clauses is evaluated on its own. Tantivy's `count` fills
/// a block bitset from every clause of an intersection, so a heap filter over `All` runs its
/// expression against every document in the segment. Wrapped around the indexed query, it only
/// runs against the documents the index matched.
pub unsafe fn optimize_quals_with_heap_expr(qual: &mut Qual) {
    match qual {
        Qual::And(quals) => {
            // Process each qual in the AND
            for q in quals.iter_mut() {
                optimize_quals_with_heap_expr(q);
            }

            // Try to optimize AND branches by pushing indexed predicates into HeapExpr search_query_input
            optimize_and_branch_with_heap_expr(quals);
        }
        Qual::Or(quals) => {
            // Process each qual in the OR
            for q in quals.iter_mut() {
                optimize_quals_with_heap_expr(q);
            }
        }
        Qual::Not(qual) => {
            optimize_quals_with_heap_expr(qual);
        }
        Qual::ExternalVar | Qual::ExternalExpr => {
            // For ExternalVar and ExternalExpr, we cannot apply any optimization, as we don't know
            // what the underlying predicate is.
        }
        _ => {
            // Other qual types don't need optimization
        }
    }
}

/// Optimize AND branches by pushing indexed predicates into HeapExpr search_query_input
unsafe fn optimize_and_branch_with_heap_expr(quals: &mut Vec<Qual>) {
    let mut heap_expr_indices = Vec::new();
    let mut indexed_qual_indices = Vec::new();

    // Find HeapExpr and indexed quals
    for (i, qual) in quals.iter().enumerate() {
        match qual {
            Qual::HeapExpr {
                search_query_input, ..
            } => {
                if matches!(**search_query_input, SearchQueryInput::All) {
                    heap_expr_indices.push(i);
                }
            }
            _ if qual.is_indexed_conjunct() => indexed_qual_indices.push(i),
            _ => {}
        }
    }

    let Some(&outermost) = heap_expr_indices.last() else {
        return;
    };
    if indexed_qual_indices.is_empty() && heap_expr_indices.len() < 2 {
        return;
    }

    // The innermost heap filter wraps the indexed conjuncts and each later one wraps the heap
    // filter before it, so the index is read once and every filter only sees the rows the
    // filters before it accepted. The clauses arrive ordered by security level and then by
    // cost, so the cheapest filter is the one that runs on every index match.
    let mut wrapped = if indexed_qual_indices.is_empty() {
        SearchQueryInput::All
    } else {
        SearchQueryInput::Boolean {
            must: indexed_qual_indices
                .iter()
                .map(|&i| SearchQueryInput::from(&quals[i]))
                .collect(),
            should: vec![],
            must_not: vec![],
            minimum_should_match: None,
        }
    };
    for &heap_idx in &heap_expr_indices {
        if let Qual::HeapExpr {
            search_query_input, ..
        } = &mut quals[heap_idx]
        {
            **search_query_input = std::mem::replace(&mut wrapped, SearchQueryInput::Uninitialized);
        }
        if heap_idx != outermost {
            wrapped = SearchQueryInput::from(&quals[heap_idx]);
        }
    }

    let mut folded: Vec<usize> = indexed_qual_indices;
    folded.extend(
        heap_expr_indices
            .iter()
            .copied()
            .filter(|&i| i != outermost),
    );
    folded.sort_unstable();
    for idx in folded.into_iter().rev() {
        quals.remove(idx);
    }
}

/// Create a HeapExpr for a non-indexed field expression
/// This is a common pattern for expressions that reference fields in our relation
/// but cannot be pushed down to the index
unsafe fn create_heap_expr_for_field_ref(
    root: *mut pg_sys::PlannerInfo,
    expr_node: *mut pg_sys::Node,
    var_node: *mut pg_sys::Var,
    rti: pg_sys::Index,
    indexrel: &PgSearchRelation,
    uses_tantivy_to_query: &mut bool,
) -> Option<Qual> {
    if (*var_node).varno as pg_sys::Index == rti {
        // Check if custom scan for non-indexed fields is enabled
        if !gucs::enable_filter_pushdown() {
            return None;
        }
        *uses_tantivy_to_query = true;
        let context = PlannerContext::from_planner(root);
        Some(Qual::HeapExpr {
            expr_node,
            expr_desc: deparse_expr(Some(&context), indexrel, expr_node),
            search_query_input: Box::new(SearchQueryInput::All),
        })
    } else {
        None
    }
}

/// Try to create a HeapExpr from a Var node for non-indexed fields
unsafe fn try_create_heap_expr_from_var(
    root: *mut pg_sys::PlannerInfo,
    var_node: *mut pg_sys::Var,
    rti: pg_sys::Index,
    indexrel: &PgSearchRelation,
    uses_tantivy_to_query: &mut bool,
) -> Option<Qual> {
    // Check if root and parse are valid
    if root.is_null() || (*root).parse.is_null() {
        return None;
    }

    create_heap_expr_for_field_ref(
        root,
        var_node as *mut pg_sys::Node,
        var_node,
        rti,
        indexrel,
        uses_tantivy_to_query,
    )
}

/// Try to create a HeapExpr from a NullTest for non-indexed fields
unsafe fn try_create_heap_expr_from_null_test(
    nulltest: *mut pg_sys::NullTest,
    rti: pg_sys::Index,
    root: *mut pg_sys::PlannerInfo,
    indexrel: &PgSearchRelation,
    uses_tantivy_to_query: &mut bool,
) -> Option<Qual> {
    let arg = (*nulltest).arg.cast::<pg_sys::Node>();
    let var = if let Some(var) = nodecast!(Var, arg) {
        var
    } else {
        let path = json_path_fieldname(VarContext::from_planner(root), arg)?;
        let field = indexrel.schema().ok()?.search_field(path.root())?;
        if !field.has_dynamic_json_values() {
            return None;
        }
        arg.find_single_node::<pg_sys::Var>()?
    };
    create_heap_expr_for_field_ref(
        root,
        nulltest as *mut pg_sys::Node,
        var,
        rti,
        indexrel,
        uses_tantivy_to_query,
    )
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use crate::postgres::pdb_owned_value::PdbOwnedValue;

    use super::*;
    use pgrx::prelude::*;
    use proptest::prelude::*;

    #[pg_test]
    fn test_all_variant() {
        let got = SearchQueryInput::from(&Qual::All);
        let want = SearchQueryInput::All;
        assert_eq!(got, want);
    }

    #[pg_test]
    fn test_external_var_variant() {
        let got = SearchQueryInput::from(&Qual::ExternalVar);
        let want = SearchQueryInput::All;
        assert_eq!(got, want);
    }

    #[pg_test]
    fn test_pushdown_var_eq_true() {
        let qual = Qual::PushdownVarEqTrue {
            field: PushdownField::new("foo"),
        };
        let got = SearchQueryInput::from(&qual);
        let want = SearchQueryInput::FieldedQuery {
            field: "foo".into(),
            query: pdb::Query::Term {
                value: PdbOwnedValue::Bool(true),
            },
        };
        assert_eq!(got, want);
    }

    #[pg_test]
    fn test_pushdown_var_eq_false() {
        let qual = Qual::PushdownVarEqFalse {
            field: PushdownField::new("bar"),
        };
        let got = SearchQueryInput::from(&qual);
        let want = SearchQueryInput::FieldedQuery {
            field: "bar".into(),
            query: pdb::Query::Term {
                value: PdbOwnedValue::Bool(false),
            },
        };
        assert_eq!(got, want);
    }

    #[pg_test]
    fn test_pushdown_var_is_true() {
        let qual = Qual::PushdownVarIsTrue {
            field: PushdownField::new("baz"),
        };
        let got = SearchQueryInput::from(&qual);
        let want = SearchQueryInput::FieldedQuery {
            field: "baz".into(),
            query: pdb::Query::Term {
                value: PdbOwnedValue::Bool(true),
            },
        };
        assert_eq!(got, want);
    }

    #[pg_test]
    fn test_pushdown_var_is_false() {
        let qual = Qual::PushdownVarIsFalse {
            field: PushdownField::new("qux"),
        };
        let got = SearchQueryInput::from(&qual);
        let want = SearchQueryInput::FieldedQuery {
            field: "qux".into(),
            query: pdb::Query::Term {
                value: PdbOwnedValue::Bool(false),
            },
        };
        assert_eq!(got, want);
    }

    #[pg_test]
    fn test_pushdown_is_not_null() {
        let qual = Qual::PushdownIsNotNull {
            field: PushdownField::new("fld"),
        };
        let got = SearchQueryInput::from(&qual);
        let want = SearchQueryInput::FieldedQuery {
            field: "fld".into(),
            query: pdb::Query::Exists,
        };
        assert_eq!(got, want);
    }

    #[pg_test]
    fn test_security_qual_scores_zero() {
        let qual = Qual::Security(Box::new(Qual::And(vec![
            Qual::PushdownVarEqTrue {
                field: PushdownField::new("foo"),
            },
            Qual::Not(Box::new(Qual::PushdownIsNotNull {
                field: PushdownField::new("bar"),
            })),
        ])));
        let got = SearchQueryInput::from(&qual);
        let want = SearchQueryInput::ConstScore {
            query: Box::new(SearchQueryInput::Boolean {
                must: vec![
                    SearchQueryInput::FieldedQuery {
                        field: "foo".into(),
                        query: pdb::Query::Term {
                            value: PdbOwnedValue::Bool(true),
                        },
                    },
                    SearchQueryInput::Boolean {
                        must: vec![SearchQueryInput::All],
                        should: vec![],
                        must_not: vec![SearchQueryInput::FieldedQuery {
                            field: "bar".into(),
                            query: pdb::Query::Exists,
                        }],
                        minimum_should_match: None,
                    },
                ],
                should: vec![],
                must_not: vec![],
                minimum_should_match: None,
            }),
            score: 0.0,
        };
        assert_eq!(got, want);

        // A heap filter is never wrapped, so the heap-filter machinery still sees it in place.
        let marked = mark_security(Qual::And(vec![
            Qual::PushdownIsNotNull {
                field: PushdownField::new("baz"),
            },
            Qual::HeapExpr {
                expr_node: std::ptr::null_mut(),
                expr_desc: "leaky(x)".to_string(),
                search_query_input: Box::new(SearchQueryInput::All),
            },
        ]));
        assert!(matches!(
            &marked,
            Qual::And(quals)
                if matches!(quals[0], Qual::Security(_)) && matches!(quals[1], Qual::HeapExpr { .. })
        ));

        // The arms of an OR policy are marked when their own `RestrictInfo` is lowered, so the
        // OR itself marks nothing twice.
        let arms = Qual::Or(vec![
            Qual::Security(Box::new(Qual::PushdownVarEqTrue {
                field: PushdownField::new("foo"),
            })),
            Qual::Security(Box::new(Qual::PushdownIsNotNull {
                field: PushdownField::new("bar"),
            })),
        ]);
        assert!(matches!(
            mark_security(arms),
            Qual::Or(quals)
                if quals.iter().all(|arm| matches!(arm, Qual::Security(inner) if !matches!(**inner, Qual::Security(_))))
        ));
    }

    #[pg_test]
    fn test_negated_fielded_query_adds_exists_guard() {
        // `Exists` is only available on fast fields, so the existence guard that
        // preserves NULL semantics should only be added when the negated field
        // is fast. A non-fast field must fall back to the generic negation.
        Spi::run(
            r#"
            CREATE TABLE exists_guard_test (
                id SERIAL8 PRIMARY KEY,
                color TEXT,
                description TEXT
            );
            CREATE INDEX exists_guard_test_idx ON exists_guard_test
            USING paradedb (id, (color::pdb.literal), description);
            "#,
        )
        .unwrap();

        let index_oid =
            Spi::get_one::<pg_sys::Oid>("SELECT 'exists_guard_test_idx'::regclass::oid;")
                .expect("spi should succeed")
                .expect("index oid should exist");

        let negate_for = |field: &str, query: pdb::Query| -> SearchQueryInput {
            let const_value = SearchQueryInput::WithIndex {
                oid: index_oid,
                query: Box::new(SearchQueryInput::FieldedQuery {
                    field: field.into(),
                    query,
                }),
            }
            .into_datum()
            .unwrap();

            let qual = Qual::Not(Box::new(Qual::OpExpr {
                lhs: std::ptr::null_mut(),
                opno: pg_sys::Oid::INVALID,
                val: unsafe {
                    pg_sys::makeConst(
                        searchqueryinput_typoid(),
                        -1,
                        pg_sys::Oid::INVALID,
                        -1,
                        const_value,
                        false,
                        false,
                    )
                },
                scalar_array_use_or: None,
            }));

            SearchQueryInput::from(&qual)
        };

        let term_blue = || pdb::Query::Term {
            value: PdbOwnedValue::Str("blue".into()),
        };

        // Fast field: the existence guard is added so NULLs are excluded.
        let fast = negate_for("color", term_blue());
        let want_fast = SearchQueryInput::WithIndex {
            oid: index_oid,
            query: Box::new(SearchQueryInput::Boolean {
                must: vec![SearchQueryInput::ConstScore {
                    query: Box::new(SearchQueryInput::FieldedQuery {
                        field: "color".into(),
                        query: pdb::Query::Exists,
                    }),
                    score: 0.0,
                }],
                should: vec![],
                must_not: vec![SearchQueryInput::FieldedQuery {
                    field: "color".into(),
                    query: pdb::Query::Term {
                        value: PdbOwnedValue::Str("blue".into()),
                    },
                }],
                minimum_should_match: None,
            }),
        };
        assert_eq!(fast, want_fast);

        // Non-fast field: fall back to the generic negation (no existence guard).
        let non_fast = negate_for("description", term_blue());
        let want_non_fast = SearchQueryInput::WithIndex {
            oid: index_oid,
            query: Box::new(SearchQueryInput::Boolean {
                must: vec![SearchQueryInput::All],
                should: vec![],
                must_not: vec![SearchQueryInput::FieldedQuery {
                    field: "description".into(),
                    query: pdb::Query::Term {
                        value: PdbOwnedValue::Str("blue".into()),
                    },
                }],
                minimum_should_match: None,
            }),
        };
        assert_eq!(non_fast, want_non_fast);

        // Negating an `Exists` query (even on a fast field) must NOT add an
        // existence guard, otherwise the result is the unsatisfiable
        // `exists AND NOT exists`. It should be the generic negation, which
        // returns the rows where the field is missing.
        let negated_exists = negate_for("color", pdb::Query::Exists);
        let want_negated_exists = SearchQueryInput::WithIndex {
            oid: index_oid,
            query: Box::new(SearchQueryInput::Boolean {
                must: vec![SearchQueryInput::All],
                should: vec![],
                must_not: vec![SearchQueryInput::FieldedQuery {
                    field: "color".into(),
                    query: pdb::Query::Exists,
                }],
                minimum_should_match: None,
            }),
        };
        assert_eq!(negated_exists, want_negated_exists);
    }

    #[pg_test]
    fn test_negated_and_uses_de_morgan() {
        let qual = Qual::Not(Box::new(Qual::And(vec![
            Qual::PushdownVarEqTrue {
                field: PushdownField::new("a"),
            },
            Qual::PushdownVarIsTrue {
                field: PushdownField::new("b"),
            },
        ])));

        let got = SearchQueryInput::from(&qual);
        let want = SearchQueryInput::Boolean {
            must: vec![],
            should: vec![
                SearchQueryInput::FieldedQuery {
                    field: "a".into(),
                    query: pdb::Query::Term {
                        value: PdbOwnedValue::Bool(false),
                    },
                },
                SearchQueryInput::Boolean {
                    must: vec![SearchQueryInput::All],
                    should: vec![],
                    must_not: vec![SearchQueryInput::FieldedQuery {
                        field: "b".into(),
                        query: pdb::Query::Term {
                            value: PdbOwnedValue::Bool(true),
                        },
                    }],
                    minimum_should_match: None,
                },
            ],
            must_not: vec![],
            minimum_should_match: None,
        };
        assert_eq!(got, want);
    }

    #[pg_test]
    fn test_negated_ltree_descendant_adds_exists_null_guard() {
        let qual = Qual::Not(Box::new(Qual::PushdownLtreeDescendant {
            field: PushdownField::new("path"),
            ancestor: "Top.Science".into(),
        }));

        let got = SearchQueryInput::from(&qual);
        let want = SearchQueryInput::Boolean {
            must: vec![SearchQueryInput::ConstScore {
                query: Box::new(SearchQueryInput::FieldedQuery {
                    field: "path".into(),
                    query: pdb::Query::Exists,
                }),
                score: 0.0,
            }],
            should: vec![],
            must_not: vec![SearchQueryInput::FieldedQuery {
                field: "path".into(),
                query: pdb::Query::ParseWithField {
                    query_string: "Top.Science".into(),
                    lenient: Some(false),
                    conjunction_mode: None,
                    fuzzy_data: None,
                    synonyms: None,
                },
            }],
            minimum_should_match: None,
        };
        assert_eq!(got, want);
    }

    fn arb_leaf() -> impl Strategy<Value = Qual> {
        prop_oneof![
            Just(Qual::All),
            "[a-z]{1,3}".prop_map(|s| Qual::PushdownVarEqTrue {
                field: PushdownField::new(&s)
            }),
            "[a-z]{1,3}".prop_map(|s| Qual::PushdownVarEqFalse {
                field: PushdownField::new(&s)
            }),
            "[a-z]{1,3}".prop_map(|s| Qual::PushdownVarIsTrue {
                field: PushdownField::new(&s)
            }),
            "[a-z]{1,3}".prop_map(|s| Qual::PushdownVarIsFalse {
                field: PushdownField::new(&s)
            }),
            "[a-z]{1,3}".prop_map(|s| Qual::PushdownIsNotNull {
                field: PushdownField::new(&s)
            }),
        ]
    }

    fn arb_qual(depth: u32) -> impl Strategy<Value = Qual> {
        arb_leaf().prop_recursive(depth, 256, 3, |inner| {
            prop_oneof![
                inner.clone().prop_map(|q| Qual::Not(Box::new(q))),
                prop::collection::vec(inner.clone(), 1..4).prop_map(Qual::And),
                prop::collection::vec(inner, 1..4).prop_map(Qual::Or),
            ]
        })
    }

    fn is_logical_equivalent(a: &Qual, b: &SearchQueryInput) -> bool {
        match (a, b) {
            // Match Qual::All with ConstScore
            (Qual::All, SearchQueryInput::All) => true,

            // Match boolean field TRUE cases
            (
                Qual::PushdownVarEqTrue { field } | Qual::PushdownVarIsTrue { field },
                SearchQueryInput::FieldedQuery {
                    field: f,
                    query: pdb::Query::Term { value, .. },
                },
            ) => field.attname() == *f && matches!(value, PdbOwnedValue::Bool(true)),

            // Match boolean field FALSE cases
            (
                Qual::PushdownVarEqFalse { field } | Qual::PushdownVarIsFalse { field },
                SearchQueryInput::FieldedQuery {
                    field: f,
                    query: pdb::Query::Term { value, .. },
                },
            ) => field.attname() == *f && matches!(value, PdbOwnedValue::Bool(false)),

            // Match IS NOT NULL
            (
                Qual::PushdownIsNotNull { field },
                SearchQueryInput::FieldedQuery {
                    field: f,
                    query: pdb::Query::Exists,
                },
            ) => field.attname() == *f,

            // Match AND clauses
            (
                Qual::And(quals),
                SearchQueryInput::Boolean {
                    must,
                    should,
                    must_not,
                    ..
                },
            ) => should.is_empty() && must_not.is_empty() && quals.len() == must.len(),

            // Match OR clauses
            (
                Qual::Or(quals),
                SearchQueryInput::Boolean {
                    must,
                    should,
                    must_not,
                    ..
                },
            ) => must.is_empty() && must_not.is_empty() && quals.len() == should.len(),

            // Double negation: NOT(NOT(x)) is converted directly to the
            // conversion of x (the two negations cancel out).
            (Qual::Not(inner), converted) if matches!(inner.as_ref(), Qual::Not(_)) => {
                let Qual::Not(inner_inner) = inner.as_ref() else {
                    unreachable!()
                };
                is_logical_equivalent(inner_inner.as_ref(), converted)
            }

            // Match negation of AND via De Morgan: NOT(a AND b) => (NOT a) OR (NOT b),
            // represented as a Boolean with `should` clauses, one per negated child.
            (
                Qual::Not(inner),
                SearchQueryInput::Boolean {
                    must,
                    should,
                    must_not,
                    ..
                },
            ) if matches!(inner.as_ref(), Qual::And(_)) => {
                let Qual::And(quals) = inner.as_ref() else {
                    unreachable!()
                };
                must.is_empty()
                    && must_not.is_empty()
                    && should.len() == quals.len()
                    && quals.iter().zip(should.iter()).all(|(qual, sub)| {
                        is_logical_equivalent(&Qual::Not(Box::new(qual.clone())), sub)
                    })
            }

            // Match negation of OR via De Morgan: NOT(a OR b) => (NOT a) AND (NOT b),
            // represented as a Boolean with `must` clauses, one per negated child.
            (
                Qual::Not(inner),
                SearchQueryInput::Boolean {
                    must,
                    should,
                    must_not,
                    ..
                },
            ) if matches!(inner.as_ref(), Qual::Or(_)) => {
                let Qual::Or(quals) = inner.as_ref() else {
                    unreachable!()
                };
                should.is_empty()
                    && must_not.is_empty()
                    && must.len() == quals.len()
                    && quals.iter().zip(must.iter()).all(|(qual, sub)| {
                        is_logical_equivalent(&Qual::Not(Box::new(qual.clone())), sub)
                    })
            }

            // Match negation of PushdownVarEqTrue mapping to PushdownVarEqFalse
            (
                Qual::Not(inner),
                SearchQueryInput::FieldedQuery {
                    field: f,
                    query:
                        pdb::Query::Term {
                            value: PdbOwnedValue::Bool(false),
                            ..
                        },
                },
            ) if matches!(**inner, Qual::PushdownVarEqTrue { field: ref a } if a.attname() == *f) => {
                true
            }

            // Match negation of PushdownVarEqFalse mapping to PushdownVarEqTrue
            (
                Qual::Not(inner),
                SearchQueryInput::FieldedQuery {
                    field: f,
                    query:
                        pdb::Query::Term {
                            value: PdbOwnedValue::Bool(true),
                            ..
                        },
                },
            ) if matches!(**inner, Qual::PushdownVarEqFalse { field: ref a } if a.attname() == *f) => {
                true
            }

            // Generic negation: NOT(x) => Boolean { must: [All], must_not: [x] }
            (
                Qual::Not(_inner),
                SearchQueryInput::Boolean {
                    must,
                    should: _,
                    must_not,
                    ..
                },
            ) => must.len() == 1 && matches!(must[0], SearchQueryInput::All) && must_not.len() == 1,

            _ => false,
        }
    }

    proptest! {
        #[pg_test]
        fn test_qual_conversion_logical_equivalence(q in arb_qual(3)) {
            let query = SearchQueryInput::from(&q);
            prop_assert!(is_logical_equivalent(&q, &query), "Failed: Qual: {:?} SearchQueryInput: {:?}", q, query);
        }
    }
}
