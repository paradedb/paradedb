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

//! FilterQuery - a tantivy QueryBuilder for PostgreSQL filter aggregations.
//!
//! Uses a function pointer to defer PostgreSQL-dependent query building to runtime.
//! Without this indirection, `#[typetag::serde]` emits "life before main"
//! registration code that references `FilterQuery::build_query` directly, which
//! pulls Postgres backend symbols (`BufferBlocks`, `CurrentMemoryContext`, ...)
//! into the unit-test binary that `cargo test` builds. Those symbols only exist
//! inside a running `postgres` process, so dyld rejects the binary at startup.
//! Tracked in paradedb/paradedb#3715 (ours) and pgcentralfoundation/pgrx#2281 (upstream).

use crate::index::mvcc::MvccSatisfies;
use crate::index::reader::index::SearchIndexReader;
use crate::postgres::PgSearchRelation;
use crate::postgres::utils::ExprContextGuard;
use crate::query::SearchQueryInput;
use crate::schema::SearchIndexSchema;

use pgrx::pg_sys;
use serde::Deserialize;
use std::fmt::Debug;
use std::ptr::NonNull;
use std::sync::Arc;
use tantivy::TantivyError;
use tantivy::aggregation::agg_req::AggregationVariants;
use tantivy::aggregation::bucket::{FilterAggregation, QueryBuilder};
use tantivy::query::{EnableScoring, Query, QueryParser, Weight};
use tantivy::query_grammar::{self, UserInputAst, UserInputLeaf};
use tantivy::schema::Schema;
use tantivy::tokenizer::TokenizerManager;

/// Type alias for the filter query builder function.
/// Set at runtime to keep PostgreSQL symbols out of the typetag registration path
/// — see module docs.
// TODO(paradedb/paradedb#3715, pgcentralfoundation/pgrx#2281): remove the function-pointer
// indirection once typetag registration stops pulling PG symbols into the test binary.
type BuildFilterQueryFn = fn(&serde_json::Value, u32) -> anyhow::Result<Box<dyn Query>>;

/// Global function pointer for building filter queries. Initialized in `_PG_init`.
static BUILD_FILTER_QUERY_FN: std::sync::OnceLock<BuildFilterQueryFn> = std::sync::OnceLock::new();

/// Initialize the query builder. Call from `_PG_init`.
pub fn init_filter_query_builder() {
    BUILD_FILTER_QUERY_FN.get_or_init(|| build_query);
}

/// Create a FilterQuery from SearchQueryInput.
pub fn new_filter_query(
    query: &SearchQueryInput,
    indexrelid: pg_sys::Oid,
) -> anyhow::Result<FilterQuery> {
    Ok(FilterQuery {
        query: serde_json::to_value(query)?,
        indexrelid: indexrelid.to_u32(),
    })
}

fn references_uuid_bytes(ast: &UserInputAst, schema: &SearchIndexSchema) -> bool {
    match ast {
        UserInputAst::Clause(children) => children
            .iter()
            .any(|(_, child)| references_uuid_bytes(child, schema)),
        UserInputAst::Boost(child, _) => references_uuid_bytes(child, schema),
        UserInputAst::Leaf(leaf) => {
            let field = match leaf.as_ref() {
                UserInputLeaf::Literal(lit) => &lit.field_name,
                UserInputLeaf::Range { field, .. } | UserInputLeaf::Set { field, .. } => field,
                _ => return false,
            };
            field
                .as_ref()
                .and_then(|name| schema.search_field(name))
                .is_some_and(|field| field.is_uuid_bytes())
        }
    }
}

// Tantivy expects Base64 in a bytes filter. The ParadeDB parser accepts UUID literals.
pub fn rewrite_uuid_filters(
    agg: &mut serde_json::Value,
    index: &PgSearchRelation,
) -> anyhow::Result<()> {
    if let Some(serde_json::Value::String(query_string)) = agg.get_mut("filter")
        && query_string != "*"
        && let Ok(ast) = query_grammar::parse_query(query_string)
        && references_uuid_bytes(&ast, &index.schema()?)
    {
        let query = SearchQueryInput::Parse {
            query_string: std::mem::take(query_string),
            lenient: None,
            conjunction_mode: None,
        };
        let builder = new_filter_query(&query, index.oid())?;
        agg["filter"] =
            serde_json::to_value(FilterAggregation::new_with_builder(Box::new(builder)))?;
    }
    if let Some(children) = agg.get_mut("aggs").and_then(|v| v.as_object_mut()) {
        for child in children.values_mut() {
            rewrite_uuid_filters(child, index)?;
        }
    }
    Ok(())
}

/// A QueryBuilder wrapping SearchQueryInput as JSON to avoid link-time PostgreSQL dependencies.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct FilterQuery {
    /// The SearchQueryInput serialized as JSON.
    /// We store it as JSON to avoid importing SearchQueryInput which has PostgreSQL dependencies.
    query: serde_json::Value,
    /// Index OID stored as u32 to avoid pg_sys::Oid which would pull in PostgreSQL symbols.
    indexrelid: u32,
}

impl From<FilterQuery> for AggregationVariants {
    fn from(val: FilterQuery) -> Self {
        AggregationVariants::Filter(FilterAggregation::new_with_builder(Box::new(val)))
    }
}

#[typetag::serde]
impl QueryBuilder for FilterQuery {
    fn build_query(&self, _: &Schema, _: &TokenizerManager) -> tantivy::Result<Box<dyn Query>> {
        let build_fn = BUILD_FILTER_QUERY_FN
            .get()
            .expect("call init_filter_query_builder() in _PG_init");
        build_fn(&self.query, self.indexrelid)
            .map_err(|e| TantivyError::InvalidArgument(e.to_string()))
    }

    fn box_clone(&self) -> Box<dyn QueryBuilder> {
        Box::new(self.clone())
    }
}

fn build_query(query_json: &serde_json::Value, indexrelid: u32) -> anyhow::Result<Box<dyn Query>> {
    let query: SearchQueryInput = SearchQueryInput::deserialize(query_json)?;
    let indexrelid = pg_sys::Oid::from(indexrelid);
    let context = ExprContextGuard::new();

    let index = PgSearchRelation::with_lock(indexrelid, pg_sys::AccessShareLock as _);
    let index_created_by_version = index.created_by_version();
    let schema = index.schema()?;
    let reader = SearchIndexReader::open_with_context(
        &index,
        Arc::new(query.clone()),
        false,
        MvccSatisfies::Snapshot,
        NonNull::new(context.as_ptr()),
        None,
        query.needs_tokenizer(),
        None,
    )?;

    let tantivy_query = query.into_tantivy_query(
        &schema,
        index_created_by_version,
        &|| {
            QueryParser::for_index(
                reader.searcher().index(),
                schema.fields().map(|(f, _)| f).collect(),
            )
        },
        reader.searcher(),
        index.oid(),
        index.heap_relation().map(|r| r.oid()),
        NonNull::new(context.as_ptr()),
        None,
    )?;

    Ok(Box::new(QueryWithContext {
        query: tantivy_query,
        _context: Arc::new(crate::postgres::customscan::mpp::MainThread::new(context)),
    }))
}

/// Wraps a Query with its ExprContextGuard to extend the context's lifetime.
struct QueryWithContext {
    query: Box<dyn Query>,
    _context: Arc<crate::postgres::customscan::mpp::MainThread<ExprContextGuard>>,
}

impl Query for QueryWithContext {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        self.query.weight(scoring)
    }
}

impl Clone for QueryWithContext {
    fn clone(&self) -> Self {
        Self {
            query: self.query.box_clone(),
            _context: self._context.clone(),
        }
    }
}

impl Debug for QueryWithContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.query.fmt(f)
    }
}
