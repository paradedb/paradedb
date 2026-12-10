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

//! The phrase operator `###`.

use crate::api::FieldName;
use crate::api::operator::ReturnedNodePointer;
use crate::api::operator::SearchOperator;
use crate::api::operator::boost::BoostType;
use crate::api::operator::slop::SlopType;
use crate::query::SearchQueryInput;
use crate::query::pdb_query::{pdb, to_search_query_input};
use pgrx::{AnyElement, extension_sql, pg_extern};

/// Runtime classification for `###` expressions that cannot be folded during planning.
#[pg_extern(schema = "pdb", immutable, parallel_safe)]
pub fn phrase_search_query_input(field: FieldName, query: pdb::Query) -> SearchQueryInput {
    to_search_query_input(field, SearchOperator::Phrase.classify_rhs(query))
}

#[pg_extern(schema = "pdb", immutable, parallel_safe, cost = 1000000000)]
fn search_with_phrase(_field: AnyElement, terms_to_tokenize: &str) -> bool {
    panic!(
        "query is incompatible with pg_search's `###(field, TEXT)` operator: `{terms_to_tokenize}`"
    )
}

#[pg_extern(schema = "pdb", immutable, parallel_safe, cost = 1000000000)]
fn search_with_phrase_array(_field: AnyElement, tokens: Vec<String>) -> bool {
    panic!("query is incompatible with pg_search's `###(field, TEXT[])` operator: `{tokens:?}`")
}

#[pg_extern(schema = "pdb", immutable, parallel_safe, cost = 1000000000)]
fn search_with_phrase_pdb_query(_field: AnyElement, terms_to_tokenize: pdb::Query) -> bool {
    panic!(
        "query is incompatible with pg_search's `###(field, pdb.query)` operator: `{terms_to_tokenize:?}`"
    )
}

#[pg_extern(schema = "pdb", immutable, parallel_safe, cost = 1000000000)]
fn search_with_phrase_boost(_field: AnyElement, terms_to_tokenize: BoostType) -> bool {
    panic!(
        "query is incompatible with pg_search's `###(field, boost)` operator: `{terms_to_tokenize:?}`"
    )
}

#[pg_extern(
    schema = "pdb",
    immutable,
    parallel_safe,
    cost = 1000000000,
    requires = ["SlopType_final"]
)]
fn search_with_phrase_slop(_field: AnyElement, terms_to_tokenize: SlopType) -> bool {
    panic!(
        "query is incompatible with pg_search's `###(field, slop)` operator: `{terms_to_tokenize:?}`"
    )
}

operator_support!(fn search_with_phrase_support, Phrase);

extension_sql!(
    r#"
        CREATE OPERATOR pg_catalog.### (PROCEDURE = pdb.search_with_phrase, LEFTARG = anyelement, RIGHTARG = text);
        CREATE OPERATOR pg_catalog.### (PROCEDURE = pdb.search_with_phrase_array, LEFTARG = anyelement, RIGHTARG = text[]);
        CREATE OPERATOR pg_catalog.### (PROCEDURE = pdb.search_with_phrase_pdb_query, LEFTARG = anyelement, RIGHTARG = pdb.query);
        CREATE OPERATOR pg_catalog.### (PROCEDURE = pdb.search_with_phrase_boost, LEFTARG = anyelement, RIGHTARG = pdb.boost);
        CREATE OPERATOR pg_catalog.### (PROCEDURE = pdb.search_with_phrase_slop, LEFTARG = anyelement, RIGHTARG = pdb.slop);
        ALTER FUNCTION pdb.search_with_phrase SUPPORT pdb.search_with_phrase_support;
        ALTER FUNCTION pdb.search_with_phrase_array SUPPORT pdb.search_with_phrase_support;
        ALTER FUNCTION pdb.search_with_phrase_pdb_query SUPPORT pdb.search_with_phrase_support;
        ALTER FUNCTION pdb.search_with_phrase_boost SUPPORT pdb.search_with_phrase_support;
        ALTER FUNCTION pdb.search_with_phrase_slop SUPPORT pdb.search_with_phrase_support;
    "#,
    name = "search_with_phrase_support_fn",
    requires = [
        search_with_phrase,
        search_with_phrase_array,
        search_with_phrase_pdb_query,
        search_with_phrase_boost,
        search_with_phrase_slop,
        search_with_phrase_support
    ]
);
