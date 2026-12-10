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
use pgrx::{AnyElement, extension_sql, pg_extern};

/// Runtime classification for `&&&` expressions that cannot be folded during planning.
#[pg_extern(schema = "pdb", immutable, parallel_safe)]
pub fn match_conjunction_search_query_input(
    field: FieldName,
    query: pdb::Query,
) -> SearchQueryInput {
    to_search_query_input(field, SearchOperator::Conjunction.classify_rhs(query))
}

#[pg_extern(schema = "pdb", immutable, parallel_safe, cost = 1000000000)]
fn search_with_match_conjunction(_field: AnyElement, terms_to_tokenize: &str) -> bool {
    panic!(
        "query is incompatible with pg_search's `&&&(field, TEXT)` operator: `{terms_to_tokenize}`"
    )
}

#[pg_extern(schema = "pdb", immutable, parallel_safe, cost = 1000000000)]
fn search_with_match_conjunction_array(_field: AnyElement, exact_tokens: Vec<String>) -> bool {
    panic!(
        "query is incompatible with pg_search's `&&&(field, TEXT[])` operator: `{exact_tokens:?}`"
    )
}

#[pg_extern(schema = "pdb", immutable, parallel_safe, cost = 1000000000)]
fn search_with_match_conjunction_pdb_query(
    _field: AnyElement,
    terms_to_tokenize: pdb::Query,
) -> bool {
    panic!(
        "query is incompatible with pg_search's `&&&(field, pdb.query)` operator: `{terms_to_tokenize:?}`"
    )
}

#[pg_extern(schema = "pdb", immutable, parallel_safe, cost = 1000000000)]
fn search_with_match_conjunction_boost(_field: AnyElement, terms_to_tokenize: BoostType) -> bool {
    panic!(
        "query is incompatible with pg_search's `&&&(field, boost)` operator: `{terms_to_tokenize:?}`"
    )
}

#[pg_extern(schema = "pdb", immutable, parallel_safe, cost = 1000000000)]
fn search_with_match_conjunction_fuzzy(_field: AnyElement, terms_to_tokenize: FuzzyType) -> bool {
    panic!(
        "query is incompatible with pg_search's `&&&(field, fuzzy)` operator: `{terms_to_tokenize:?}`"
    )
}

operator_support!(fn search_with_match_conjunction_support, Conjunction);

extension_sql!(
    r#"
        CREATE OPERATOR pg_catalog.&&& (PROCEDURE = pdb.search_with_match_conjunction, LEFTARG = anyelement, RIGHTARG = text);
        CREATE OPERATOR pg_catalog.&&& (PROCEDURE = pdb.search_with_match_conjunction_array, LEFTARG = anyelement, RIGHTARG = text[]);
        CREATE OPERATOR pg_catalog.&&& (PROCEDURE = pdb.search_with_match_conjunction_pdb_query, LEFTARG = anyelement, RIGHTARG = pdb.query);
        CREATE OPERATOR pg_catalog.&&& (PROCEDURE = pdb.search_with_match_conjunction_boost, LEFTARG = anyelement, RIGHTARG = pdb.boost);
        CREATE OPERATOR pg_catalog.&&& (PROCEDURE = pdb.search_with_match_conjunction_fuzzy, LEFTARG = anyelement, RIGHTARG = pdb.fuzzy);
        ALTER FUNCTION pdb.search_with_match_conjunction SUPPORT pdb.search_with_match_conjunction_support;
        ALTER FUNCTION pdb.search_with_match_conjunction_array SUPPORT pdb.search_with_match_conjunction_support;
        ALTER FUNCTION pdb.search_with_match_conjunction_pdb_query SUPPORT pdb.search_with_match_conjunction_support;
        ALTER FUNCTION pdb.search_with_match_conjunction_boost SUPPORT pdb.search_with_match_conjunction_support;
        ALTER FUNCTION pdb.search_with_match_conjunction_fuzzy SUPPORT pdb.search_with_match_conjunction_support;
    "#,
    name = "search_with_match_conjunction_support_fn",
    requires = [
        search_with_match_conjunction,
        search_with_match_conjunction_array,
        search_with_match_conjunction_pdb_query,
        search_with_match_conjunction_boost,
        search_with_match_conjunction_fuzzy,
        search_with_match_conjunction_support
    ]
);
