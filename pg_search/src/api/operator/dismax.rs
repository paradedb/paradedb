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
#![allow(unsafe_op_in_unsafe_fn)]

use super::{ReturnedNodePointer, SearchPredicate, find_var_relation, searchqueryinput_typoid};
use crate::nodecast;
use crate::postgres::catalog::lookup_procoid;
use crate::postgres::customscan::opexpr::OpExpr;
use crate::postgres::customscan::qual_inspect::{PlannerContext, report_unindexed_lhs};
use crate::postgres::node::NodeExt;
use crate::postgres::rel_get_paradedb_index;
use crate::query::SearchQueryInput;
use pgrx::pg_sys::{
    ArrayExpr, BOOLOID, BoolExprType, CoercionForm, INT4OID, Node, Oid, SupportRequestSimplify,
    Var, contain_volatile_functions, eval_const_expressions, get_array_type, get_tle_by_resno,
    makeFuncExpr, makeNullConst,
};
use pgrx::{Array, Internal, PgList, error, makeNode, pg_extern};
use planner::api::operator::is_anyelement_search_opoid;
use std::ffi::{CStr, CString};

const INVALID_DISJUNCTION: &str =
    "pdb.dismax requires a ParadeDB search predicate or an OR of search predicates";

#[pg_extern(schema = "pdb", immutable, parallel_safe)]
fn dismax_typmod_in(parts: Array<&CStr>) -> i32 {
    let tie = parts
        .get(0)
        .flatten()
        .and_then(|value| value.to_str().ok()?.parse::<f64>().ok())
        .filter(|value| parts.len() == 1 && (0.0..=1.0).contains(value))
        .unwrap_or_else(|| error!("pdb.dismax expects one tie breaker between 0 and 1"));
    // Nonnegative floats fit in a PostgreSQL typmod without losing score precision.
    (tie.abs() as f32).to_bits().cast_signed()
}

#[pg_extern(schema = "pdb", immutable, parallel_safe)]
fn dismax_typmod_out(typmod: i32) -> CString {
    CString::new(format!("({})", f32::from_bits(typmod.cast_unsigned()))).unwrap()
}

#[pg_extern(
    requires = [dismax_typmod_in, dismax_typmod_out, dismax_support],
    sql = r#"
CREATE TYPE pdb.dismax;
CREATE FUNCTION pdb.dismax_in(cstring) RETURNS pdb.dismax
    AS 'boolin' LANGUAGE internal IMMUTABLE STRICT PARALLEL SAFE;
CREATE FUNCTION pdb.dismax_out(pdb.dismax) RETURNS cstring
    AS 'boolout' LANGUAGE internal IMMUTABLE STRICT PARALLEL SAFE;
CREATE TYPE pdb.dismax (
    INPUT = pdb.dismax_in, OUTPUT = pdb.dismax_out, LIKE = boolean,
    TYPMOD_IN = pdb.dismax_typmod_in, TYPMOD_OUT = pdb.dismax_typmod_out
);
CREATE FUNCTION pdb.bool_to_dismax(boolean, integer) RETURNS pdb.dismax
    AS 'MODULE_PATHNAME', '@FUNCTION_NAME@' LANGUAGE c IMMUTABLE STRICT PARALLEL SAFE;
CREATE FUNCTION pdb.dismax_to_bool(pdb.dismax) RETURNS boolean
    AS 'MODULE_PATHNAME', '@FUNCTION_NAME@' LANGUAGE c IMMUTABLE STRICT PARALLEL SAFE
    SUPPORT pdb.dismax_support;
CREATE CAST (boolean AS pdb.dismax) WITH FUNCTION pdb.bool_to_dismax(boolean, integer);
CREATE CAST (pdb.dismax AS boolean) WITH FUNCTION pdb.dismax_to_bool(pdb.dismax) AS ASSIGNMENT;
"#
)]
fn dismax_unplanned() -> bool {
    error!("{INVALID_DISJUNCTION}")
}

#[pg_extern(schema = "pdb", immutable, parallel_safe)]
fn dismax_query(queries: Array<SearchQueryInput>, typmod: i32) -> Option<SearchQueryInput> {
    let tie_breaker = (typmod != -1).then(|| f32::from_bits(typmod.cast_unsigned()));
    if tie_breaker.is_some_and(|tie| !(0.0..=1.0).contains(&tie)) {
        error!("pdb.dismax tie breaker must be between 0 and 1");
    }

    let mut disjuncts = Vec::with_capacity(queries.len());
    for query in queries.iter() {
        let Some(query) = query else {
            disjuncts.push(SearchQueryInput::Null);
            continue;
        };
        let SearchQueryInput::WithIndex { query, .. } = query else {
            error!("{INVALID_DISJUNCTION}");
        };
        query.visit_ref(&mut |input| {
            if let SearchQueryInput::Boost { factor, .. }
            | SearchQueryInput::ConstScore { score: factor, .. } = input
                && (!factor.is_finite() || *factor < 0.0)
            {
                error!("pdb.dismax requires finite, nonnegative boosts and constant scores");
            }
        });
        disjuncts.push(*query);
    }
    disjuncts
        .iter()
        .any(|q| !matches!(q, SearchQueryInput::Null))
        .then_some(SearchQueryInput::DisjunctionMax {
            disjuncts,
            tie_breaker,
        })
}

#[pg_extern(schema = "pdb", immutable, parallel_safe)]
unsafe fn dismax_support(arg: Internal) -> ReturnedNodePointer {
    let Some(request) = arg
        .unwrap()
        .and_then(|arg| nodecast!(SupportRequestSimplify, arg.cast_mut_ptr::<Node>()))
    else {
        return ReturnedNodePointer::unsupported();
    };
    if (*request).root.is_null() {
        return ReturnedNodePointer::unsupported();
    }
    let predicate = rewrite_dismax(&*request).unwrap_or_else(|| error!("{INVALID_DISJUNCTION}"));
    // Reuse the normal @@@ rewrite for index binding, heap fallback and prepared plans.
    ReturnedNodePointer::from_node(eval_const_expressions(
        (*request).root,
        predicate.into_opexpr().cast(),
    ))
}

unsafe fn rewrite_dismax(request: &SupportRequestSimplify) -> Option<SearchPredicate> {
    // WHERE coerces the marker back to boolean after the inner searches have been rewritten.
    let args = PgList::<Node>::from_pg((*request.fcall).args);
    let cast = nodecast!(FuncExpr, args.get_ptr(0)?)?;
    if (*cast).funcid != lookup_procoid(c"pdb", c"bool_to_dismax", &[BOOLOID, INT4OID])? {
        return None;
    }
    let args = PgList::<Node>::from_pg((*cast).args);
    let input = args.get_ptr(0)?;
    let typmod = nodecast!(Const, args.get_ptr(1)?)?;
    if (*typmod).constisnull {
        return None;
    }
    let clauses = if let Some(or) = nodecast!(BoolExpr, input) {
        if (*or).boolop != BoolExprType::OR_EXPR {
            return None;
        }
        PgList::<Node>::from_pg((*or).args)
    } else {
        let mut single = PgList::new();
        single.push(input);
        single
    };

    let query_type = searchqueryinput_typoid();
    let mut disjuncts = PgList::<Node>::new();
    let mut relation = None;
    let mut anchor = None;
    for clause in clauses.iter_ptr() {
        if nodecast!(Const, clause).is_some_and(|value| (*value).constisnull) {
            disjuncts.push(makeNullConst(query_type, -1, Oid::INVALID).cast());
            continue;
        }
        let Some(predicate) = SearchPredicate::from_node(clause) else {
            // A search on an unindexed expression survives simplification as the original operator.
            if let Some(op) = OpExpr::from_single(clause)
                && is_anyelement_search_opoid(op.opno())
                && let Some(var) = op.args().get_ptr(0)?.find_node::<Var>()
                && let Some((_, index)) =
                    rel_get_paradedb_index(find_var_relation(var, request.root).0)
            {
                report_unindexed_lhs(&PlannerContext::from_planner(request.root), &index, &op);
            }
            return None;
        };
        let var = predicate.lhs.find_node::<Var>()?;
        let (table, _, targets) = find_var_relation(var, request.root);
        // A subquery can project two aliases of the same table.
        let origin = if let Some(targets) = targets {
            let entry = get_tle_by_resno(targets.as_ptr(), (*var).varattno).as_ref()?;
            entry.expr.find_single_node::<Var>()?
        } else {
            var
        };
        let source = ((*var).varno, table, (*origin).varno);
        if (*var).varlevelsup != 0
            || table == Oid::INVALID
            || *relation.get_or_insert(source) != source
        {
            error!("pdb.dismax requires all predicates to use the same table alias");
        }
        if contain_volatile_functions(predicate.rhs) {
            error!("pdb.dismax does not support volatile search expressions");
        }
        anchor.get_or_insert(predicate);
        disjuncts.push(predicate.rhs);
    }

    let array_type = get_array_type(query_type);
    let array = makeNode!(ArrayExpr).get();
    (*array).array_typeid = array_type;
    (*array).element_typeid = query_type;
    (*array).elements = disjuncts.into_pg();
    (*array).location = (*cast).location;
    let mut args = PgList::<Node>::new();
    args.push(array.cast());
    args.push(typmod.cast());
    let mut predicate = anchor?;
    predicate.rhs = makeFuncExpr(
        lookup_procoid(c"pdb", c"dismax_query", &[array_type, INT4OID])
            .expect("pdb.dismax_query must exist"),
        query_type,
        args.into_pg(),
        Oid::INVALID,
        Oid::INVALID,
        CoercionForm::COERCE_EXPLICIT_CALL,
    )
    .cast();
    Some(predicate)
}
