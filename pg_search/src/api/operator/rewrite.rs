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

use super::{
    PdbQueryRhs, RHSValue, build_pdb_query_funcexpr, build_text_funcexpr, get_expr_result_type,
    is_text_like, pdb_query_typoid, searchqueryinput_typoid, validate_lhs_type_as_text_compatible,
};
use crate::api::FieldName;
use crate::api::builder_fns::{
    match_conjunction, match_conjunction_array, match_disjunction, match_disjunction_array, parse,
    parse_with_field, phrase_array, phrase_string, proximity, term_set_str, term_str,
};
use crate::query::SearchQueryInput;
use crate::query::pdb_query::{pdb, to_search_query_input};
use pgrx::{IntoDatum, PgList, direct_function_call, pg_sys};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SearchOperator {
    Conjunction,
    Disjunction,
    Term,
    Phrase,
    Parse,
}

impl SearchOperator {
    fn name(self) -> &'static str {
        match self {
            Self::Conjunction => "&&&",
            Self::Disjunction => "|||",
            Self::Term => "===",
            Self::Phrase => "###",
            Self::Parse => "@@@",
        }
    }

    fn text_query(self, text: String) -> pdb::Query {
        match self {
            Self::Conjunction => match_conjunction(text),
            Self::Disjunction => match_disjunction(text),
            Self::Term => term_str(text),
            Self::Phrase => phrase_string(text),
            Self::Parse => parse_with_field(text, None, None),
        }
    }

    fn array_query(self, array: Vec<String>) -> pdb::Query {
        match self {
            Self::Conjunction => match_conjunction_array(array),
            Self::Disjunction => match_disjunction_array(array),
            Self::Term => term_set_str(array),
            Self::Phrase => phrase_array(array),
            Self::Parse => self.invalid_rhs(),
        }
    }

    pub(crate) fn classify_query(self, query: pdb::Query) -> pdb::Query {
        match query {
            pdb::Query::ScoreAdjusted { query, score } => pdb::Query::ScoreAdjusted {
                query: Box::new(self.classify_query(*query)),
                score,
            },
            pdb::Query::Boolean {
                must,
                should,
                must_not,
                minimum_should_match,
            } => {
                let classify = |queries: Vec<pdb::Query>| {
                    queries
                        .into_iter()
                        .map(|query| self.classify_query(query))
                        .collect()
                };
                pdb::Query::Boolean {
                    must: classify(must),
                    should: classify(should),
                    must_not: classify(must_not),
                    minimum_should_match,
                }
            }
            pdb::Query::UnclassifiedString {
                string,
                fuzzy_data,
                slop_data,
                synonyms,
            } => {
                let mut query = self.text_query(string);
                if let Some(rules) = synonyms {
                    let (pdb::Query::Match { synonyms, .. }
                    | pdb::Query::TokenizedPhrase { synonyms, .. }
                    | pdb::Query::ParseWithField { synonyms, .. }) = &mut query
                    else {
                        panic!(
                            "`pdb.expand` expands the `|||`, `&&&`, `###` and `@@@` operators, not `{}`",
                            self.name()
                        );
                    };
                    *synonyms = Some(rules);
                }
                if self != Self::Phrase {
                    query.apply_fuzzy_data(fuzzy_data);
                }
                query.apply_slop_data(slop_data);
                query
            }
            pdb::Query::UnclassifiedArray {
                array,
                fuzzy_data,
                slop_data,
            } => {
                let mut query = self.array_query(array);
                if self != Self::Phrase {
                    query.apply_fuzzy_data(fuzzy_data);
                }
                query.apply_slop_data(slop_data);
                query
            }
            query => query,
        }
    }

    /// The acceptance rule for a `pdb.query` RHS: unclassified and score adjusted input
    /// classifies, anything already classified is rejected. Both the const-fold path and the
    /// runtime `*_search_query_input` functions call this, so a prepared statement behaves the
    /// same under generic and custom plans.
    pub(super) fn classify_rhs(self, query: pdb::Query) -> pdb::Query {
        // A cast to `pdb.boost` or `pdb.const` doesn't make a compound query a text value.
        fn is_compound(query: &pdb::Query) -> bool {
            match query {
                pdb::Query::ScoreAdjusted { query, .. } => is_compound(query),
                pdb::Query::Boolean { .. } => true,
                _ => false,
            }
        }

        match query {
            query @ (pdb::Query::UnclassifiedString { .. }
            | pdb::Query::UnclassifiedArray { .. }
            | pdb::Query::ScoreAdjusted { .. })
                if !is_compound(&query) =>
            {
                self.classify_query(query)
            }
            _ => self.invalid_rhs(),
        }
    }

    unsafe fn require_field(self, lhs: *mut pg_sys::Node, field: Option<FieldName>) -> FieldName {
        validate_lhs_type_as_text_compatible(lhs, self.name());
        field.unwrap_or_else(|| {
            panic!(
                "The left hand side of the `{}(field, TEXT)` operator must be a field.",
                self.name()
            )
        })
    }

    fn invalid_rhs(self) -> ! {
        match self {
            Self::Parse => {
                pgrx::error!(
                    "The right-hand side of the `@@@` operator must be a text value, pdb.query, or a complete proximity clause"
                )
            }
            Self::Term => panic!(
                "The right-hand side of the `===(field, TEXT)` operator must be a text or text array value."
            ),
            _ => panic!(
                "The right-hand side of the `{}(field, TEXT)` operator must be a text value.",
                self.name()
            ),
        }
    }

    pub(super) unsafe fn rewrite_const(
        self,
        lhs: *mut pg_sys::Node,
        field: Option<FieldName>,
        rhs: RHSValue,
    ) -> SearchQueryInput {
        let field = if self == Self::Parse {
            if field.is_none() {
                let query = match rhs {
                    RHSValue::Text(text) => return parse(text, None, None),
                    RHSValue::PdbQuery(query) => query,
                    RHSValue::ProximityClause(prox) if prox.is_query() => proximity(prox),
                    RHSValue::ProximityClause(_) | RHSValue::TextArray(_) => self.invalid_rhs(),
                };
                return SearchQueryInput::from_unfielded(query);
            }
            field.expect("whole-row queries should have returned above")
        } else {
            self.require_field(lhs, field)
        };
        let query = match rhs {
            RHSValue::Text(text) => self.text_query(text),
            RHSValue::TextArray(array) => self.array_query(array),
            RHSValue::PdbQuery(query) if self == Self::Parse => self.classify_query(query),
            RHSValue::PdbQuery(query) => self.classify_rhs(query),
            RHSValue::ProximityClause(prox) if self == Self::Parse => proximity(prox),
            _ => self.invalid_rhs(),
        };
        to_search_query_input(field, query)
    }

    pub(super) unsafe fn rewrite_exec(
        self,
        field: Option<FieldName>,
        lhs: *mut pg_sys::Node,
        rhs: *mut pg_sys::Node,
    ) -> *mut pg_sys::FuncExpr {
        if self == Self::Parse {
            let expr_type = get_expr_result_type(rhs);
            let is_pdb_query = expr_type == pdb_query_typoid();
            if !(is_text_like(expr_type) || is_pdb_query) {
                panic!("The right-hand side of the `@@@` operator must be a text value");
            }
            let signature = if is_pdb_query {
                if field.is_some() {
                    c"paradedb.to_search_query_input(paradedb.fieldname, pdb.query)"
                } else {
                    c"paradedb.to_search_query_input(pdb.query)"
                }
            } else if field.is_some() {
                c"paradedb.parse_with_field(paradedb.fieldname, text, bool, bool)"
            } else {
                c"paradedb.parse(text, bool, bool)"
            };
            let funcid = direct_function_call::<pg_sys::Oid>(
                pg_sys::regprocedurein,
                &[signature.into_datum()],
            )
            .unwrap_or_else(|| panic!("`{}` should exist", signature.to_str().unwrap()));

            let mut args = PgList::<pg_sys::Node>::new();
            if let Some(field) = field {
                args.push(field.into_const().cast());
            }
            args.push(rhs);
            if !is_pdb_query {
                args.push(pg_sys::makeBoolConst(false, true));
                args.push(pg_sys::makeBoolConst(false, true));
            }

            return pg_sys::makeFuncExpr(
                funcid,
                searchqueryinput_typoid(),
                args.into_pg(),
                pg_sys::Oid::INVALID,
                pg_sys::Oid::INVALID,
                pg_sys::CoercionForm::COERCE_EXPLICIT_CALL,
            );
        }
        let field = self.require_field(lhs, field);
        // The runtime classification function mirrors this operator's const-fold path and
        // takes over when the RHS is a `pdb.query` that planning cannot fold. Its signature has no
        // schema, because `lookup_internal_function` finds the schema.
        let (query_fn, text_fn, array_fn) = match self {
            Self::Conjunction => (
                "match_conjunction_search_query_input(paradedb.fieldname, pdb.query)",
                c"paradedb.match_conjunction(paradedb.fieldname, text)",
                c"paradedb.match_conjunction(paradedb.fieldname, text[])",
            ),
            Self::Disjunction => (
                "match_disjunction_search_query_input(paradedb.fieldname, pdb.query)",
                c"paradedb.match_disjunction(paradedb.fieldname, text)",
                c"paradedb.match_disjunction(paradedb.fieldname, text[])",
            ),
            Self::Term => (
                "term_search_query_input(paradedb.fieldname, pdb.query)",
                c"paradedb.term(paradedb.fieldname, text)",
                c"paradedb.term_set(paradedb.fieldname, text[])",
            ),
            Self::Phrase => (
                "phrase_search_query_input(paradedb.fieldname, pdb.query)",
                c"paradedb.phrase(paradedb.fieldname, text)",
                c"paradedb.phrase_array(paradedb.fieldname, text[])",
            ),
            Self::Parse => unreachable!("`@@@` returned above"),
        };
        let rhs_type = get_expr_result_type(rhs);
        // Text is by far the most common RHS, so skip the pdb.* type lookups for it.
        if !is_text_like(rhs_type)
            && let Some(rhs_kind) = PdbQueryRhs::from_oid(rhs_type)
        {
            return build_pdb_query_funcexpr(field, rhs, rhs_kind, query_fn);
        }
        build_text_funcexpr(field, rhs, self.name(), text_fn, array_fn)
    }
}
