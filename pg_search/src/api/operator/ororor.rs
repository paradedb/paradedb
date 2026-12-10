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
use crate::api::FieldName;
use crate::api::operator::ReturnedNodePointer;
use crate::api::operator::SearchOperator;
use crate::api::operator::boost::BoostType;
use crate::api::operator::fuzzy::FuzzyType;
use crate::query::SearchQueryInput;
use crate::query::pdb_query::{pdb, to_search_query_input};
use pgrx::{AnyElement, extension_sql, opname, pg_extern, pg_operator};

/// Runtime classification for `|||` expressions that cannot be folded during planning.
#[pg_extern(schema = "pdb", immutable, parallel_safe)]
pub fn match_disjunction_search_query_input(
    field: FieldName,
    query: pdb::Query,
) -> SearchQueryInput {
    to_search_query_input(field, SearchOperator::Disjunction.classify_rhs(query))
}

#[pg_operator(immutable, parallel_safe, cost = 1000000000)]
#[opname(pg_catalog.|||)]
fn search_with_match_disjunction(_field: AnyElement, terms_to_tokenize: &str) -> bool {
    panic!(
        "query is incompatible with pg_search's `|||(field, TEXT)` operator: `{terms_to_tokenize}`"
    )
}

#[pg_operator(immutable, parallel_safe, cost = 1000000000)]
#[opname(pg_catalog.|||)]
fn search_with_match_disjunction_array(_field: AnyElement, exact_tokens: Vec<String>) -> bool {
    panic!(
        "query is incompatible with pg_search's `|||(field, TEXT[])` operator: `{exact_tokens:?}`"
    )
}

#[pg_operator(immutable, parallel_safe, cost = 1000000000)]
#[opname(pg_catalog.|||)]
fn search_with_match_disjunction_pdb_query(
    _field: AnyElement,
    terms_to_tokenize: pdb::Query,
) -> bool {
    panic!(
        "query is incompatible with pg_search's `|||(field, pdb.query)` operator: `{terms_to_tokenize:?}`"
    )
}
#[pg_operator(immutable, parallel_safe, cost = 1000000000)]
#[opname(pg_catalog.|||)]
fn search_with_match_disjunction_boost(_field: AnyElement, terms_to_tokenize: BoostType) -> bool {
    panic!(
        "query is incompatible with pg_search's `|||(field, boost)` operator: `{terms_to_tokenize:?}`"
    )
}
#[pg_operator(immutable, parallel_safe, cost = 1000000000)]
#[opname(pg_catalog.|||)]
fn search_with_match_disjunction_fuzzy(_field: AnyElement, terms_to_tokenize: FuzzyType) -> bool {
    panic!(
        "query is incompatible with pg_search's `|||(field, fuzzy)` operator: `{terms_to_tokenize:?}`"
    )
}

operator_support!(fn search_with_match_disjunction_support, Disjunction);

extension_sql!(
    r#"
        ALTER FUNCTION paradedb.search_with_match_disjunction SUPPORT paradedb.search_with_match_disjunction_support;
        ALTER FUNCTION paradedb.search_with_match_disjunction_array SUPPORT paradedb.search_with_match_disjunction_support;
        ALTER FUNCTION paradedb.search_with_match_disjunction_pdb_query SUPPORT paradedb.search_with_match_disjunction_support;
        ALTER FUNCTION paradedb.search_with_match_disjunction_boost SUPPORT paradedb.search_with_match_disjunction_support;
        ALTER FUNCTION paradedb.search_with_match_disjunction_fuzzy SUPPORT paradedb.search_with_match_disjunction_support;
    "#,
    name = "search_with_match_disjunction_support_fn",
    requires = [
        search_with_match_disjunction,
        search_with_match_disjunction_array,
        search_with_match_disjunction_pdb_query,
        search_with_match_disjunction_boost,
        search_with_match_disjunction_fuzzy,
        search_with_match_disjunction_support
    ]
);
