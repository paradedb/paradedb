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

pub mod builder;
pub mod estimate;
pub mod estimate_tree;
pub mod heap_field_filter;
pub mod more_like_this;
pub use common::query::numeric;
pub mod pdb_query;
pub mod proximity;
pub mod range;
pub mod score;
pub mod segment_pruning;
pub mod tid_bitmap_stream;

use crate::query::tid_bitmap_stream::BitmapCell;
use builder::{QueryBuilder, QueryOnlyBuilder, QueryTreeBuilder};
use estimate_tree::QueryWithEstimates;
use heap_field_filter::HeapFieldFilter;

use crate::api::FieldName;
use crate::api::operator::searchqueryinput_typoid;
use crate::api::version::{Version, VersionInfo};
use crate::postgres::customscan::explain::{ExplainFormat, format_for_explain};
use crate::postgres::datetime::PostgresDateTime;
use crate::postgres::pdb_owned_value::PdbOwnedValue;
use crate::postgres::types::parse_json_dynamic_timestamp;
pub use crate::query::more_like_this::MoreLikeThisOptions;
use crate::query::more_like_this::MoreLikeThisQueryBuilder;
use crate::query::pdb_query::{expands_with_synonyms, pdb};
use crate::query::score::ScoreFilter;
use crate::schema::{
    FieldSource, JsonDynamicLeaf, SearchIndexSchema, SearchIndexSchemaQueryExt, unscored_guard,
};
use anyhow::Result;
use core::panic;
use pgrx::pg_sys::panic::ErrorReport;
use pgrx::{
    FromDatum, IntoDatum, PgBuiltInOids, PgLogLevel, PgOid, PgSqlErrorCode, PostgresType,
    function_name, pg_sys, varlena_to_byte_slice,
};
use serde::de::{MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt::{Debug, Formatter};
use std::ops::Bound;
use std::sync::Arc;
use tantivy::json_utils::{CoercedLeaf, coerce_leaf};
use tantivy::query::{
    AllQuery, BooleanQuery, BoostQuery, ConstScoreQuery, DisjunctionMaxQuery, EmptyQuery,
    Query as TantivyQuery, QueryParser, TermSetQuery,
};
use tantivy::schema::document::ReferenceValueLeaf;
use tantivy::{
    Searcher, Term,
    query_grammar::Occur,
    schema::{DATE_TIME_PRECISION_INDEXED, Field, FieldType},
};
use thiserror::Error;

fn is_false(value: &bool) -> bool {
    !*value
}

/// Raises an ERROR if a term set in the query has more terms than `paradedb.max_term_set_size`,
/// or a WARNING (once per statement) if it has more than half that many.
pub(crate) fn check_term_set_size(num_terms: usize) {
    use crate::postgres::planner_warnings::{LARGE_TERM_SET_HINT, warn_large_term_set};

    let max = crate::gucs::max_term_set_size();
    if num_terms > max {
        ErrorReport::new(
            PgSqlErrorCode::ERRCODE_PROGRAM_LIMIT_EXCEEDED,
            format!(
                "term set contains {num_terms} terms, which exceeds paradedb.max_term_set_size ({max})"
            ),
            function_name!(),
        )
        .set_hint(LARGE_TERM_SET_HINT)
        .report(PgLogLevel::ERROR);
    } else if num_terms > max / 2 {
        warn_large_term_set(num_terms, max);
    }
}

#[derive(Debug, PostgresType, Deserialize, Serialize, Clone, PartialEq, Default)]
#[serde(rename_all = "snake_case")]
pub enum SearchQueryInput {
    #[default]
    Uninitialized,
    All,
    Boolean {
        #[serde(default)]
        #[serde(skip_serializing_if = "Vec::is_empty")]
        must: Vec<SearchQueryInput>,

        #[serde(default)]
        #[serde(skip_serializing_if = "Vec::is_empty")]
        should: Vec<SearchQueryInput>,

        #[serde(default)]
        #[serde(skip_serializing_if = "Vec::is_empty")]
        must_not: Vec<SearchQueryInput>,

        #[serde(default)]
        #[serde(skip_serializing_if = "Option::is_none")]
        minimum_should_match: Option<i64>,
    },
    Boost {
        query: Box<SearchQueryInput>,
        factor: f32,
    },
    ConstScore {
        query: Box<SearchQueryInput>,
        score: f32,
    },
    ScoreFilter {
        bounds: Vec<(Bound<f32>, Bound<f32>)>,
        query: Option<Box<SearchQueryInput>>,
    },
    DisjunctionMax {
        disjuncts: Vec<SearchQueryInput>,
        tie_breaker: Option<f32>,
    },
    Empty,
    /// A deferred expression that evaluated to SQL NULL (unknown). A filter
    /// keeps a row only when its predicate is true, so NULL matches nothing,
    /// the same as `Empty`. The two differ under negation: `NOT NULL` is NULL,
    /// which also matches nothing, while `NOT Empty` matches every row. The
    /// query builder therefore turns a boolean with `Null` in `must_not` into a
    /// query that matches nothing.
    ///
    /// Only a direct `Null` child of `must_not` is handled this way. SQL query
    /// wrappers such as `boost` and `const_score` are STRICT, so a SQL NULL
    /// argument makes the entire wrapper NULL. The boolean builder instead
    /// omits optional SQL NULL arguments; it does not embed them as `Null`.
    Null,
    MoreLikeThis {
        #[serde(flatten)]
        options: MoreLikeThisOptions,
        document: Vec<(String, PdbOwnedValue)>,
    },
    Parse {
        query_string: String,
        lenient: Option<bool>,
        conjunction_mode: Option<bool>,
    },
    TermSet {
        /// Also reads the legacy `terms: [{"field": ..., "value": ...}, ...]` form.
        #[serde(alias = "terms", deserialize_with = "deserialize_termset")]
        termset: Arc<std::collections::BTreeMap<FieldName, Vec<PdbOwnedValue>>>,
    },
    WithIndex {
        oid: pg_sys::Oid,
        query: Box<SearchQueryInput>,
    },
    PostgresExpression {
        expr: PostgresExpression,
    },
    /// Mixed query with indexed search and heap field filters
    HeapFilter {
        indexed_query: Box<SearchQueryInput>,
        /// Predicates the bitmap-set bitmap cannot prove: either no external index
        /// covers them, or the covering index qual is lossy (e.g. `ST_DWithin` matched
        /// only through its bounding-box qual). Evaluated against the heap for every
        /// document that survives the bitmap probe -- and for every document when no
        /// bitmap was planned.
        always_filters: Vec<HeapFieldFilter>,
        /// Predicates proven by exact bitmap membership: their clause matched an
        /// external index exactly (`IndexClause.lossy == false`), so a document found
        /// in the bitmap on an exact, non-recheck page already satisfies them.
        /// Evaluated only when that proof breaks down: a lossy page, a recheck-flagged
        /// page, or no bitmap set attached.
        #[serde(default)]
        #[serde(skip_serializing_if = "Vec::is_empty")]
        recheck_filters: Vec<HeapFieldFilter>,
        /// Set at plan time when an external index's bitmap covers this filter's
        /// clauses; the cursor source itself is attached at execution time.
        #[serde(default)]
        #[serde(skip_serializing_if = "is_false")]
        uses_tid_bitmap: bool,
        /// Which claim-table consumer this node is, when covered. Serialized so
        /// parallel workers claim the same streams the build owner prepared.
        #[serde(default)]
        #[serde(skip_serializing_if = "Option::is_none")]
        bitmap_consumer_id: Option<u32>,
        #[serde(skip)]
        bitmap_cell: Option<BitmapCell>,
    },

    #[serde(serialize_with = "serialize_fielded_query")]
    #[serde(deserialize_with = "deserialize_fielded_query")]
    #[serde(untagged)]
    FieldedQuery {
        field: FieldName,
        query: pdb::Query,
    },
}

// Mutable and read-only visitors need separate signatures, but share one recursive enum walk so
// adding a query variant cannot silently update only one traversal.
macro_rules! visit_search_query_input {
    ($query:expr, $visitor:expr, $visit_method:ident, $option_access:ident) => {{
        $visitor($query);
        match $query {
            SearchQueryInput::Boolean {
                must,
                should,
                must_not,
                ..
            } => {
                for query in must_not {
                    query.$visit_method($visitor);
                }
                for query in should {
                    query.$visit_method($visitor);
                }
                for query in must {
                    query.$visit_method($visitor);
                }
            }
            SearchQueryInput::Boost { query, .. }
            | SearchQueryInput::ConstScore { query, .. }
            | SearchQueryInput::WithIndex { query, .. } => query.$visit_method($visitor),
            SearchQueryInput::ScoreFilter { query, .. } => query
                .$option_access()
                .expect("ScoreFilter's query should have been set")
                .$visit_method($visitor),
            SearchQueryInput::DisjunctionMax { disjuncts, .. } => {
                for query in disjuncts {
                    query.$visit_method($visitor);
                }
            }
            SearchQueryInput::HeapFilter { indexed_query, .. } => {
                indexed_query.$visit_method($visitor);
            }
            SearchQueryInput::Uninitialized
            | SearchQueryInput::All
            | SearchQueryInput::Empty
            | SearchQueryInput::Null
            | SearchQueryInput::MoreLikeThis { .. }
            | SearchQueryInput::Parse { .. }
            | SearchQueryInput::TermSet { .. }
            | SearchQueryInput::PostgresExpression { .. }
            | SearchQueryInput::FieldedQuery { .. } => {}
        }
    }};
}

fn serialize_fielded_query<S>(
    field: &FieldName,
    query: &pdb::Query,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    let mut query_json = serde_json::to_value(query).unwrap();

    if let Some(map) = query_json.as_object_mut() {
        let fielded_query_input_entry = map.values_mut().next().unwrap();
        fielded_query_input_entry
            .as_object_mut()
            .unwrap()
            .shift_insert(0, "field".into(), serde_json::to_value(field).unwrap());

        query_json.serialize(serializer)
    } else if let Some(variant_name) = query_json.as_str() {
        let mut map = serde_json::Map::new();
        map.insert("field".into(), serde_json::to_value(field).unwrap());

        let mut object = serde_json::Map::new();
        object.insert(variant_name.to_string(), serde_json::Value::Object(map));
        object.serialize(serializer)
    } else {
        Err(<S::Error as serde::ser::Error>::custom(
            "this does not appear to be a `pdb::Query` instance",
        ))
    }
}

fn deserialize_fielded_query<'de, D>(deserializer: D) -> Result<(FieldName, pdb::Query), D::Error>
where
    D: Deserializer<'de>,
{
    struct Visitor;
    impl<'de> serde::de::Visitor<'de> for Visitor {
        type Value = (FieldName, pdb::Query);

        fn expecting(&self, formatter: &mut Formatter) -> std::fmt::Result {
            formatter.write_str("a map")
        }

        fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
        where
            A: MapAccess<'de>,
        {
            let Some((key, mut value)) = map.next_entry::<String, serde_json::Value>()? else {
                return Err(<A::Error as serde::de::Error>::custom(
                    "this does not appear to be a `pdb::Query` instance",
                ));
            };

            if let Some(field_entry) = value.as_object_mut().unwrap().remove_entry("field") {
                // pull the field out of the object that also contains the FieldedQueryInput
                let field = field_entry.1;
                let field = serde_json::from_value::<FieldName>(field).unwrap();

                if value.as_object_mut().unwrap().is_empty() {
                    let field_query_input =
                        serde_json::from_value::<pdb::Query>(serde_json::Value::String(key))
                            .unwrap();
                    Ok((field, field_query_input))
                } else {
                    let mut reconstructed = serde_json::Map::new();
                    reconstructed.insert(key, value);

                    let field_query_input = serde_json::from_value::<pdb::Query>(
                        serde_json::Value::Object(reconstructed),
                    )
                    .unwrap();
                    Ok((field, field_query_input))
                }
            } else {
                Err(<A::Error as serde::de::Error>::custom(
                    "this does not appear to be a `pdb::Query` instance",
                ))
            }
        }
    }
    deserializer.deserialize_map(Visitor)
}

/// Cheap whitespace-based term-count estimate (avoids constructing a tokenizer/reader).
fn estimate_term_count(s: &str) -> usize {
    s.split_whitespace().count().max(1)
}

/// True when a query-parser string is a single *plain* term: non-empty and composed only
/// of term characters (alphanumeric or `_`). This allowlist conservatively rejects *every*
/// Tantivy query metacharacter -- boolean ops (`-` `!` `+`), field (`:`), grouping (`(`
/// `)`), boost (`^`), escape (`\`), and the wildcard/regex/range/fuzzy/phrase set -- any of
/// which can turn one whitespace token into a non-single-posting-list query (e.g. `-foo` is
/// a negation over the whole complement). Flagged strings fall back to the (correct,
/// slightly costlier) `DocSet::cost()` path.
fn is_plain_single_term(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_alphanumeric() || c == '_')
}

impl SearchQueryInput {
    /// Whole-row searches accept queries that do not require an implicit field.
    /// Keep these variants aligned with the field-independent arms of
    /// [`pdb::Query::into_tantivy_query`]: `All`, `Empty`, `Parse`, and
    /// `MoreLikeThisDocument`, plus `ScoreAdjusted` when its inner query is also
    /// field-independent.
    /// Unclassified strings without modifiers are parsed across the index.
    pub fn from_unfielded(query: pdb::Query) -> Self {
        match query {
            // pdb.all() scores matches as 1, unlike the internal zero-score match-all query.
            pdb::Query::All => Self::ConstScore {
                query: Box::new(Self::All),
                score: 1.0,
            },
            pdb::Query::Empty => Self::Empty,
            pdb::Query::Parse {
                query_string,
                lenient,
                conjunction_mode,
            } => Self::Parse {
                query_string,
                lenient,
                conjunction_mode,
            },
            pdb::Query::UnclassifiedString {
                string,
                fuzzy_data: None,
                slop_data: None,
                synonyms: None,
            } => Self::Parse {
                query_string: string,
                lenient: None,
                conjunction_mode: None,
            },
            pdb::Query::MoreLikeThisDocument { document, options } => {
                Self::MoreLikeThis { options, document }
            }
            pdb::Query::ScoreAdjusted { query, score } => {
                Self::score_adjusted(Self::from_unfielded(*query), score)
            }
            _ => {
                ErrorReport::new(
                    PgSqlErrorCode::ERRCODE_SYNTAX_ERROR,
                    "a field-specific search query requires an indexed field on the left-hand side, not a whole-row reference",
                    function_name!(),
                )
                .set_hint("Use an indexed column on the left-hand side.")
                .report(PgLogLevel::ERROR);
                unreachable!()
            }
        }
    }

    /// `pdb.boost` and `pdb.const` become [`Self::Boost`] and [`Self::ConstScore`] around the
    /// lowered query, so a score adjustment never sits inside a [`Self::FieldedQuery`].
    pub fn score_adjusted(query: Self, score: Option<pdb::ScoreAdjustStyle>) -> Self {
        let query = Box::new(query);
        match score.expect("score adjustment value should have been set") {
            pdb::ScoreAdjustStyle::Boost(factor) => Self::Boost { query, factor },
            pdb::ScoreAdjustStyle::Const(score) => Self::ConstScore { query, score },
        }
    }

    pub fn postgres_expression(node: *mut pg_sys::Node, expr_desc: String) -> Self {
        SearchQueryInput::PostgresExpression {
            expr: PostgresExpression {
                node: PostgresPointer(node.cast()),
                expr_state: PostgresPointer::default(),
                expr_desc,
            },
        }
    }

    pub fn supports_statistics_estimation(&self) -> bool {
        // Check the input too: parsed queries can compile to terms but must use the old estimator.
        match self {
            Self::All => true,
            Self::Boolean {
                must,
                should,
                must_not,
                ..
            } => must
                .iter()
                .chain(should)
                .chain(must_not)
                .all(Self::supports_statistics_estimation),
            Self::WithIndex { query, .. }
            | Self::ConstScore { query, .. }
            | Self::Boost { query, .. } => query.supports_statistics_estimation(),
            Self::FieldedQuery { query, .. } => {
                matches!(
                    query,
                    pdb::Query::All
                        | pdb::Query::Term { .. }
                        | pdb::Query::Range { .. }
                        | pdb::Query::StoredRange { .. }
                        | pdb::Query::Match {
                            distance: None | Some(0),
                            ..
                        }
                        | pdb::Query::MatchArray {
                            distance: None | Some(0),
                            ..
                        }
                        | pdb::Query::Phrase { .. }
                        | pdb::Query::PhraseArray { .. }
                        | pdb::Query::TokenizedPhrase { .. }
                )
            }
            _ => false,
        }
    }

    pub fn need_scores(&self) -> bool {
        match self {
            SearchQueryInput::Boolean {
                must,
                should,
                must_not,
                ..
            } => must
                .iter()
                .chain(should.iter())
                .chain(must_not.iter())
                .any(Self::need_scores),
            SearchQueryInput::Boost { query, .. } => Self::need_scores(query),
            SearchQueryInput::ConstScore { query, .. } => Self::need_scores(query),
            SearchQueryInput::DisjunctionMax { disjuncts, .. } => {
                disjuncts.iter().any(Self::need_scores)
            }
            SearchQueryInput::WithIndex { query, .. } => Self::need_scores(query),
            SearchQueryInput::HeapFilter { indexed_query, .. } => Self::need_scores(indexed_query),
            SearchQueryInput::MoreLikeThis { .. } => true,
            SearchQueryInput::FieldedQuery { query, .. } => query.need_scores(),
            SearchQueryInput::ScoreFilter { .. } => true,
            _ => false,
        }
    }

    /// Returns `true` if `self` produces a flat/constant BM25 score across all matching documents
    /// (e.g. `All`, `ConstScore`, `Range`, `TermSet`), making it unsuitable for BM25 Top-K pruning.
    pub fn is_constant_score(&self) -> bool {
        match self {
            SearchQueryInput::Uninitialized
            | SearchQueryInput::All
            | SearchQueryInput::Empty
            | SearchQueryInput::Null
            | SearchQueryInput::ConstScore { .. }
            | SearchQueryInput::TermSet { .. } => true,
            SearchQueryInput::WithIndex { query, .. }
            | SearchQueryInput::Boost { query, .. }
            | SearchQueryInput::HeapFilter {
                indexed_query: query,
                ..
            } => query.is_constant_score(),
            SearchQueryInput::ScoreFilter { query, .. } => {
                query.as_deref().is_none_or(Self::is_constant_score)
            }
            SearchQueryInput::Boolean { must, should, .. } => {
                (must.is_empty() && should.is_empty())
                    || must
                        .iter()
                        .chain(should.iter())
                        .all(Self::is_constant_score)
            }
            SearchQueryInput::DisjunctionMax { disjuncts, .. } => {
                disjuncts.is_empty() || disjuncts.iter().all(Self::is_constant_score)
            }
            SearchQueryInput::MoreLikeThis { .. }
            | SearchQueryInput::Parse { .. }
            | SearchQueryInput::PostgresExpression { .. } => false,
            SearchQueryInput::FieldedQuery { query, .. } => query.is_constant_score(),
        }
    }

    /// Whether the rank join can keep this as a `0.0`-score filter: a query that scores every
    /// row it matches the same, so dropping its score reorders nothing. That is a pushed SQL
    /// restriction (`=`, `= ANY`, a range, `IS NOT NULL`, `<>`), an explicit `@@@` of a
    /// constant-score shape (a range, a term set, `exists`), an AND or NOT of those, or a
    /// `0.0` constant over anything without a score condition, which is how a row-level
    /// security policy and a `::pdb.const(0)` arrive. An OR is admitted only when every branch
    /// already scores `0.0`: a row matching two branches of a scored OR outranks a row matching
    /// one, which the rank join cannot reproduce. A term counts only on a field
    /// `term_is_filter` accepts. A `PostgresExpression` is accepted for plain `EXPLAIN` (before
    /// `solve_postgres_expressions` resolves it at execution). A text search, a boost, and a
    /// non-zero constant score are refused.
    pub fn is_pushdown_filter(&self, term_is_filter: &dyn Fn(&FieldName) -> bool) -> bool {
        match self {
            SearchQueryInput::All
            | SearchQueryInput::Empty
            | SearchQueryInput::Null
            | SearchQueryInput::TermSet { .. }
            | SearchQueryInput::PostgresExpression { .. } => true,
            SearchQueryInput::ConstScore { .. } => self.is_zero_constant(),
            SearchQueryInput::WithIndex { query, .. } => query.is_pushdown_filter(term_is_filter),
            // An excluded clause adds no score, but deciding what it excludes may need one.
            SearchQueryInput::Boolean {
                must,
                should,
                must_not,
                ..
            } => {
                must.iter()
                    .chain(must_not)
                    .all(|q| q.is_pushdown_filter(term_is_filter))
                    && should.iter().all(Self::is_zero_constant)
            }
            SearchQueryInput::FieldedQuery { field, query } => {
                query.is_pushdown_filter(field, term_is_filter)
            }
            _ => false,
        }
    }

    /// Every row this query matches scores exactly `0.0` in every plan. A policy, a
    /// `::pdb.const(0)` and the match-all inside a negation arrive this way.
    fn is_zero_constant(&self) -> bool {
        match self {
            SearchQueryInput::ConstScore { query, score } => {
                *score == 0.0 && !query.has_score_filter()
            }
            SearchQueryInput::WithIndex { query, .. } => query.is_zero_constant(),
            _ => false,
        }
    }

    /// Estimates the characteristic BM25 score swing of `self` for `RankJoinRule` Gate 2,
    /// accounting for query-level `Boost`, `ConstScore`, `Boolean` (`must` / `should`), and
    /// `DisjunctionMax`.
    ///
    /// Constant-score predicates (`is_constant_score()`) add a fixed offset to every matching
    /// document and do not increase within-leaf score variation. Across `Boolean.should` (`OR`)
    /// branches, a matching document only needs to satisfy one disjunct (consistent with multi-term
    /// `ParseWithField` / `Match` queries, which return `1.0`), so `should` takes the maximum
    /// branch scale; across `Boolean.must` (`AND`) branches, clause scores are summed.
    pub fn estimate_max_score(&self) -> f64 {
        match self {
            SearchQueryInput::Uninitialized | SearchQueryInput::Empty | SearchQueryInput::Null => {
                0.0
            }
            SearchQueryInput::All | SearchQueryInput::TermSet { .. } => 1.0,
            SearchQueryInput::ConstScore { score, .. } => (*score as f64).max(0.0),
            SearchQueryInput::Boost { query, factor } => {
                (*factor as f64).max(0.0) * query.estimate_max_score()
            }
            SearchQueryInput::WithIndex { query, .. }
            | SearchQueryInput::HeapFilter {
                indexed_query: query,
                ..
            } => query.estimate_max_score(),
            SearchQueryInput::ScoreFilter { query, .. } => {
                query.as_deref().map_or(1.0, Self::estimate_max_score)
            }
            SearchQueryInput::Boolean { must, should, .. } => {
                let must_sum: f64 = must
                    .iter()
                    .filter(|q| !q.is_constant_score())
                    .map(Self::estimate_max_score)
                    .sum();
                let should_max: f64 = should
                    .iter()
                    .filter(|q| !q.is_constant_score())
                    .map(Self::estimate_max_score)
                    .fold(0.0_f64, f64::max);
                (must_sum + should_max).max(1.0)
            }
            SearchQueryInput::DisjunctionMax { disjuncts, .. } => disjuncts
                .iter()
                .map(Self::estimate_max_score)
                .fold(0.0_f64, f64::max)
                .max(1.0),
            SearchQueryInput::MoreLikeThis { .. }
            | SearchQueryInput::Parse { .. }
            | SearchQueryInput::PostgresExpression { .. } => 1.0,
            SearchQueryInput::FieldedQuery { query, .. } => query.estimate_max_score(),
        }
    }

    pub fn index_oid(&self) -> Option<pg_sys::Oid> {
        match self {
            SearchQueryInput::WithIndex { oid, .. } => Some(*oid),
            _ => None,
        }
    }

    pub fn is_match_all(&self) -> bool {
        match self {
            SearchQueryInput::All => true,
            SearchQueryInput::WithIndex { query, .. }
            | SearchQueryInput::Boost { query, .. }
            | SearchQueryInput::ConstScore { query, .. } => query.is_match_all(),
            SearchQueryInput::FieldedQuery { query, .. } => {
                matches!(query, crate::query::pdb_query::pdb::Query::All)
            }
            _ => false,
        }
    }

    pub fn is_exists(&self) -> bool {
        match self {
            SearchQueryInput::WithIndex { query, .. }
            | SearchQueryInput::Boost { query, .. }
            | SearchQueryInput::ConstScore { query, .. } => query.is_exists(),
            SearchQueryInput::FieldedQuery { query, .. } => {
                matches!(query, crate::query::pdb_query::pdb::Query::Exists)
            }
            SearchQueryInput::Boolean {
                must,
                should,
                must_not,
                ..
            } => {
                let clauses: Vec<_> = must
                    .iter()
                    .chain(should.iter())
                    .chain(must_not.iter())
                    .collect();
                clauses.len() == 1 && clauses[0].is_exists()
            }
            _ => false,
        }
    }

    pub fn is_full_scan_query(&self) -> bool {
        match self {
            // All by itself is a full scan
            SearchQueryInput::All => true,
            SearchQueryInput::FieldedQuery {
                query: pdb::Query::All,
                ..
            } => true,

            // Boolean queries - analyze based on Boolean semantics:
            // A document matches if it matches ALL Must AND NONE of MustNot AND at least one of (Must OR Should)
            SearchQueryInput::Boolean {
                must,
                should,
                must_not,
                ..
            } => {
                // For the query to be a full scan, ALL documents must match

                // Check if all Must clauses would match all documents
                let all_must_match_all =
                    must.is_empty() || must.iter().all(Self::is_full_scan_query);

                // Check if we have at least one clause that matches all documents
                // If we have Must clauses, the "at least one" is satisfied if all Must are full scans
                // If we have no Must clauses, we need at least one Should to be a full scan
                let has_matching_clause = if !must.is_empty() {
                    // If Must clauses exist and all match all docs, then we satisfy "at least one"
                    all_must_match_all
                } else {
                    // No Must clauses, so we need at least one Should to match all docs
                    should.iter().any(Self::is_full_scan_query)
                };

                // MustNot clauses must not exclude any documents
                // This means all MustNot clauses must be Empty (which matches nothing, so "not nothing" = everything)
                let must_not_excludes_nothing = must_not.is_empty()
                    || must_not
                        .iter()
                        .all(|q| matches!(q, SearchQueryInput::Empty));

                // Only a full scan if all conditions are met
                all_must_match_all && has_matching_clause && must_not_excludes_nothing
            }

            // DisjunctionMax - full scan if any disjunct is full scan (OR semantics)
            SearchQueryInput::DisjunctionMax { disjuncts, .. } => {
                disjuncts.iter().any(Self::is_full_scan_query)
            }

            // Wrapper queries - inherit from inner query
            SearchQueryInput::WithIndex { query, .. } => Self::is_full_scan_query(query),
            SearchQueryInput::Boost { query, .. } => Self::is_full_scan_query(query),
            SearchQueryInput::ConstScore { query, .. } => Self::is_full_scan_query(query),
            SearchQueryInput::ScoreFilter {
                query: Some(query), ..
            } => Self::is_full_scan_query(query),
            SearchQueryInput::HeapFilter { indexed_query, .. } => {
                Self::is_full_scan_query(indexed_query)
            }

            // A NULL predicate matches no row, so it can never be a full scan.
            SearchQueryInput::Null => false,

            // All other variants are not full scans
            _ => false,
        }
    }

    pub fn needs_tokenizer(&self) -> bool {
        match self {
            SearchQueryInput::Uninitialized
            | SearchQueryInput::All
            | SearchQueryInput::Empty
            | SearchQueryInput::Null
            | SearchQueryInput::TermSet { .. }
            | SearchQueryInput::PostgresExpression { .. } => false,

            SearchQueryInput::Parse { .. } | SearchQueryInput::MoreLikeThis { .. } => true,

            SearchQueryInput::FieldedQuery { query, .. } => query.needs_tokenizer(),
            SearchQueryInput::Boolean {
                must,
                should,
                must_not,
                ..
            } => must
                .iter()
                .chain(should.iter())
                .chain(must_not.iter())
                .any(Self::needs_tokenizer),
            SearchQueryInput::Boost { query, .. }
            | SearchQueryInput::ConstScore { query, .. }
            | SearchQueryInput::WithIndex { query, .. }
            | SearchQueryInput::HeapFilter {
                indexed_query: query,
                ..
            } => query.needs_tokenizer(),
            SearchQueryInput::DisjunctionMax { disjuncts, .. } => {
                disjuncts.iter().any(Self::needs_tokenizer)
            }
            SearchQueryInput::ScoreFilter {
                query: Some(query), ..
            } => query.needs_tokenizer(),
            SearchQueryInput::ScoreFilter { query: None, .. } => false,
        }
    }

    /// Returns `true` if constructing a Tantivy Scorer for this query would be expensive.
    /// Used by `estimate_selectivity` to short-circuit and return a heuristic instead.
    pub fn is_expensive_to_estimate(&self) -> bool {
        match self {
            SearchQueryInput::Boolean {
                must,
                should,
                must_not,
                ..
            } => must
                .iter()
                .chain(should.iter())
                .chain(must_not.iter())
                .any(Self::is_expensive_to_estimate),
            SearchQueryInput::Boost { query, .. } => Self::is_expensive_to_estimate(query),
            SearchQueryInput::ConstScore { query, .. } => Self::is_expensive_to_estimate(query),
            SearchQueryInput::DisjunctionMax { disjuncts, .. } => {
                disjuncts.iter().any(Self::is_expensive_to_estimate)
            }
            SearchQueryInput::WithIndex { query, .. } => Self::is_expensive_to_estimate(query),
            SearchQueryInput::HeapFilter { indexed_query, .. } => {
                Self::is_expensive_to_estimate(indexed_query)
            }
            SearchQueryInput::ScoreFilter {
                query: Some(query), ..
            } => Self::is_expensive_to_estimate(query),

            SearchQueryInput::MoreLikeThis { .. } => true,

            SearchQueryInput::FieldedQuery { query, .. } => query.is_expensive_to_estimate(),

            _ => false,
        }
    }

    /// Returns a heuristic selectivity for this query, avoiding expensive scorer construction.
    pub fn selectivity_heuristic(&self) -> f64 {
        self.estimated_selectivity()
            .unwrap_or(crate::UNKNOWN_SELECTIVITY)
    }

    /// The heuristic selectivity of a query whose scorer is expensive to build, or `None` when
    /// the index has to estimate it. An expensive clause in a `must_not` has no heuristic.
    pub fn expensive_selectivity_heuristic(&self) -> Option<f64> {
        self.is_expensive_to_estimate()
            .then(|| self.estimated_selectivity())
            .flatten()
    }

    /// The heuristic selectivity, or `None` where this shape has no heuristic to offer.
    ///
    /// Keeping "no estimate" distinct from a value is what lets a conjunction skip the clauses it
    /// cannot estimate. Folding [`crate::UNKNOWN_SELECTIVITY`] into the product instead would read
    /// as an extremely selective clause, so each un-estimatable conjunct would shrink the row count
    /// by five orders of magnitude.
    fn estimated_selectivity(&self) -> Option<f64> {
        use crate::MORE_LIKE_THIS_SELECTIVITY;

        match self {
            SearchQueryInput::Boolean {
                must,
                should,
                must_not,
                minimum_should_match,
            } => {
                // A `should` clause only narrows the result when one of them has to match.
                // Tantivy follows Elasticsearch: one is required while nothing else is, none are
                // once a `must` or `must_not` joins them, and `minimum_should_match` overrides
                // both. Beside a `must` without it, a `should` adds score and keeps no row out.
                let should_filters = match minimum_should_match {
                    Some(count) => *count >= 1,
                    None => must.is_empty() && must_not.is_empty(),
                };

                let must_sel = must
                    .iter()
                    .filter_map(Self::estimated_selectivity)
                    .reduce(|left, right| left * right);
                // Read the group as a union however many matches it asks for. Counting them would
                // read as fewer rows, and too few rows is what makes a scan look too cheap to
                // hand to workers.
                let should_sel = should_filters
                    .then(|| {
                        should
                            .iter()
                            .filter_map(Self::estimated_selectivity)
                            .reduce(f64::max)
                    })
                    .flatten();

                match (must_sel, should_sel) {
                    (Some(must_sel), Some(should_sel)) => Some(must_sel * should_sel),
                    (Some(sel), None) | (None, Some(sel)) => Some(sel),
                    (None, None) => None,
                }
            }

            SearchQueryInput::Boost { query, .. } => Self::estimated_selectivity(query),
            SearchQueryInput::ConstScore { query, .. } => Self::estimated_selectivity(query),
            SearchQueryInput::DisjunctionMax { disjuncts, .. } => disjuncts
                .iter()
                .filter_map(Self::estimated_selectivity)
                .reduce(f64::max),
            SearchQueryInput::WithIndex { query, .. } => Self::estimated_selectivity(query),
            SearchQueryInput::HeapFilter { indexed_query, .. } => {
                Self::estimated_selectivity(indexed_query)
            }
            SearchQueryInput::ScoreFilter {
                query: Some(query), ..
            } => Self::estimated_selectivity(query),

            SearchQueryInput::MoreLikeThis { .. } => Some(MORE_LIKE_THIS_SELECTIVITY),

            SearchQueryInput::FieldedQuery { query, .. } => query.estimated_selectivity(),

            _ => None,
        }
    }

    /// Whether a synonym rule turns the token of this one-token match or parsed term into a
    /// group of alternatives. `is_topk_prunable` sees only the query input, and not the rules.
    pub fn expands_with_synonyms(&self, schema: &SearchIndexSchema) -> bool {
        let (field, value, rules, parsed) = match self {
            SearchQueryInput::FieldedQuery {
                field,
                query:
                    pdb::Query::Match {
                        value,
                        tokenizer: None,
                        synonyms: Some(rules),
                        ..
                    },
            } => (field, value, rules, false),
            SearchQueryInput::FieldedQuery {
                field,
                query:
                    pdb::Query::ParseWithField {
                        query_string,
                        synonyms: Some(rules),
                        ..
                    },
            } => (field, query_string, rules, true),
            SearchQueryInput::WithIndex { query, .. } => {
                return query.expands_with_synonyms(schema);
            }
            _ => return false,
        };
        schema
            .search_field(field.root())
            .is_some_and(|search_field| {
                expands_with_synonyms(&search_field, schema, value, rules, parsed)
            })
    }

    /// Whether a score-DESC TopK over this query can be Block-WAND-pruned by the
    /// collector, making it sublinear and not worth parallelizing. Call only when the
    /// ORDER BY is score-DESC; everything that returns false has a non-trivial docset
    /// already weighted by Tantivy's `DocSet::cost()`.
    ///
    /// The reliably-cheap (Block-WAND-pruning) set is a single bare term. Transparent
    /// wrappers (FieldedQuery, WithIndex) pass through to the inner query; the score-
    /// modifying / filtering wrappers (Boost, ConstScore, ScoreFilter, HeapFilter) build
    /// their OWN non-pruning weight, so they fall through to false.
    pub fn is_topk_prunable(&self) -> bool {
        // A bare single term keeps a SHOULD union collapsing to a prunable TermWeight.
        fn is_bare_term(q: &SearchQueryInput) -> bool {
            matches!(
                q,
                SearchQueryInput::FieldedQuery {
                    query: pdb::Query::Term { .. },
                    ..
                }
            )
        }

        match self {
            // A FieldedQuery's prunability is its inner pdb::Query's shape: only a single
            // posting list (a bare term, a one-token match, a plain parser string) is
            // reliably Block-WAND-pruned. This is the one place the leaf rules live; bare
            // pdb::Query values are checked by wrapping them in a FieldedQuery.
            SearchQueryInput::FieldedQuery { query, .. } => match query {
                pdb::Query::Term { .. } => true,

                // A Match/MatchArray is a single posting list only when it collapses to one
                // token with none of the modifiers that expand it into an automaton/union:
                // fuzzy (`distance`), `prefix`, or a custom `tokenizer`.
                pdb::Query::Match {
                    value,
                    tokenizer,
                    distance,
                    prefix,
                    ..
                } => {
                    estimate_term_count(value) <= 1
                        && distance.is_none()
                        && *prefix != Some(true)
                        && tokenizer.is_none()
                }
                pdb::Query::MatchArray {
                    tokens,
                    distance,
                    prefix,
                    ..
                } => tokens.len() <= 1 && distance.is_none() && *prefix != Some(true),

                // A single *plain* parser term parses to a TermQuery; any metacharacter
                // (wildcard/regex/range/fuzzy/phrase) expands past one posting list. Fuzzy
                // ParseWithField expands via automaton.
                pdb::Query::Parse { query_string, .. }
                | pdb::Query::ParseWithField {
                    query_string,
                    fuzzy_data: None,
                    ..
                } => is_plain_single_term(query_string),
                pdb::Query::UnclassifiedString { string, .. } => is_plain_single_term(string),
                pdb::Query::UnclassifiedArray { array, .. } => array.len() <= 1,

                _ => false,
            },

            SearchQueryInput::WithIndex { query, .. } => query.is_topk_prunable(),

            // Pure SHOULD union that collapses to a single bare term.
            SearchQueryInput::Boolean {
                must,
                should,
                must_not,
                ..
            } => {
                must.is_empty()
                    && must_not.is_empty()
                    && should.len() <= 1
                    && should.iter().all(is_bare_term)
            }

            SearchQueryInput::Parse { query_string, .. } => is_plain_single_term(query_string),

            // Everything else -- All, Empty, TermSet, the Boost/ConstScore/ScoreFilter/
            // HeapFilter score-modifying wrappers, DisjunctionMax, MoreLikeThis, ... -- has
            // no reliably-pruning weight, so route to DocSet::cost().
            _ => false,
        }
    }

    /// Returns false when the query can search unspecified fields.
    pub fn extract_field_names(
        &self,
        schema: &SearchIndexSchema,
        field_names: &mut crate::api::HashSet<String>,
    ) -> bool {
        use tantivy::query_grammar::{
            UserInputAst, UserInputLeaf, parse_query, parse_query_lenient,
        };

        let mut complete = true;
        self.visit_ref(&mut |query| {
            let query_string = match query {
                Self::FieldedQuery { field, query } => match query {
                    pdb::Query::Parse { query_string, .. } => Some(query_string.clone()),
                    pdb::Query::ParseWithField { query_string, .. } => {
                        field_names.insert(field.root());
                        if schema.search_field(field).is_some_and(|field| {
                            matches!(field.field_entry().field_type(), FieldType::Facet(_))
                        }) {
                            None
                        } else {
                            Some(format!("{field}:({query_string})"))
                        }
                    }
                    pdb::Query::MoreLikeThis { fields, .. } => {
                        if let Some(fields) = fields {
                            field_names
                                .extend(fields.iter().map(|field| FieldName::from(field).root()));
                        } else {
                            complete = false;
                        }
                        None
                    }
                    pdb::Query::MoreLikeThisDocument { document, .. } => {
                        field_names.extend(
                            document
                                .iter()
                                .map(|(field, _)| FieldName::from(field).root()),
                        );
                        None
                    }
                    pdb::Query::All | pdb::Query::Empty => None,
                    _ => {
                        field_names.insert(field.root());
                        None
                    }
                },
                Self::Parse { query_string, .. } => Some(query_string.clone()),
                Self::TermSet { termset } => {
                    field_names.extend(termset.keys().map(|field| field.root()));
                    None
                }
                Self::MoreLikeThis { document, .. } => {
                    field_names.extend(
                        document
                            .iter()
                            .map(|(field, _)| FieldName::from(field).root()),
                    );
                    None
                }
                Self::PostgresExpression { .. } => {
                    complete = false;
                    None
                }
                Self::Uninitialized
                | Self::All
                | Self::Empty
                | Self::Null
                | Self::Boolean { .. }
                | Self::Boost { .. }
                | Self::ConstScore { .. }
                | Self::ScoreFilter { .. }
                | Self::DisjunctionMax { .. }
                | Self::WithIndex { .. }
                | Self::HeapFilter { .. } => None,
            };
            if let Some(query_string) = query_string {
                let mut nodes = vec![
                    parse_query(&query_string)
                        .unwrap_or_else(|_| parse_query_lenient(&query_string).0),
                ];
                while let Some(node) = nodes.pop() {
                    match node {
                        UserInputAst::Clause(children) => {
                            nodes.extend(children.into_iter().map(|(_, child)| child))
                        }
                        UserInputAst::Boost(inner, _) => nodes.push(*inner),
                        UserInputAst::Leaf(leaf) => {
                            let field = match *leaf {
                                UserInputLeaf::Literal(literal) => literal.field_name,
                                UserInputLeaf::Range { field, .. }
                                | UserInputLeaf::Set { field, .. }
                                | UserInputLeaf::Regex { field, .. } => field,
                                UserInputLeaf::Exists { field } => Some(field),
                                UserInputLeaf::All => continue,
                            };
                            if let Some(field) = field {
                                field_names.insert(FieldName::from(field).root());
                            } else {
                                complete = false;
                            }
                        }
                    }
                }
            }
        });
        complete
    }

    pub fn visit(&mut self, visitor: &mut impl FnMut(&mut SearchQueryInput)) {
        visit_search_query_input!(self, visitor, visit, as_mut);
    }

    /// Read-only query-tree traversal sharing [`Self::visit`]'s recursive enum walk.
    pub fn visit_ref(&self, visitor: &mut impl FnMut(&SearchQueryInput)) {
        visit_search_query_input!(self, visitor, visit_ref, as_ref);
    }

    /// The synonym indexes that the queries of this tree read.
    pub fn synonym_indexes(&self) -> Vec<pg_sys::Oid> {
        let mut indexes = Vec::new();
        self.visit_ref(&mut |input| {
            let SearchQueryInput::FieldedQuery { query, .. } = input else {
                return;
            };
            let mut query = query;
            while let pdb::Query::ScoreAdjusted { query: inner, .. } = query {
                query = inner;
            }
            if let pdb::Query::Match {
                synonyms: Some(pdb::SynonymRules::Index(index)),
                ..
            }
            | pdb::Query::TokenizedPhrase {
                synonyms: Some(pdb::SynonymRules::Index(index)),
                ..
            }
            | pdb::Query::ParseWithField {
                synonyms: Some(pdb::SynonymRules::Index(index)),
                ..
            } = query
                && !indexes.contains(index)
            {
                indexes.push(*index);
            }
        });
        indexes
    }

    /// Remove dynamic OIDs (`WithIndex` wrappers and synonym index references)
    /// so `SearchQueryInput` constants deparsed in `EXPLAIN` output stay
    /// deterministic across database instances.
    pub fn strip_explain_oids(&mut self) {
        self.visit(&mut |input| {
            while let SearchQueryInput::WithIndex { query, .. } = input {
                *input = std::mem::take(query);
            }
            if let SearchQueryInput::FieldedQuery { query, .. } = input {
                let mut query = query;
                while let pdb::Query::ScoreAdjusted { query: inner, .. } = query {
                    query = inner;
                }
                if let pdb::Query::Match { synonyms, .. }
                | pdb::Query::TokenizedPhrase { synonyms, .. }
                | pdb::Query::ParseWithField { synonyms, .. } = query
                {
                    *synonyms = None;
                }
            }
        });
    }

    pub fn canonical_query_string(&self) -> String {
        let mut cleaned_query = serde_json::to_value(self)
            .unwrap_or_else(|_| serde_json::Value::String("Error serializing query".to_string()));
        cleanup_variabilities_from_tantivy_query(&mut cleaned_query);
        serde_json::to_string(&cleaned_query).unwrap_or_else(|_| "Error".to_string())
    }
}

/// Remove the oid from the with_index object
/// This helps to reduce the variability of the explain output used in regression tests
pub fn cleanup_variabilities_from_tantivy_query(json_value: &mut serde_json::Value) {
    match json_value {
        serde_json::Value::Object(obj) => {
            // Check if this is a "with_index" object and remove its "oid" if present
            if obj.contains_key("with_index")
                && let Some(with_index) = obj.get_mut("with_index")
                && let Some(with_index_obj) = with_index.as_object_mut()
            {
                with_index_obj.remove("oid");
            }

            // Handle PostgresExpression: remove raw node (internal representation)
            // Keep the expr_desc field which contains the human-readable SQL expression
            if let Some(pg_expr_wrapper) = obj.get_mut("postgres_expression")
                && let Some(wrapper_obj) = pg_expr_wrapper.as_object_mut()
                && let Some(pg_expr) = wrapper_obj.get_mut("expr")
                && let Some(expr_obj) = pg_expr.as_object_mut()
            {
                expr_obj.remove("node");
            }

            // Recursively process all values in the object
            for (_, value) in obj.iter_mut() {
                cleanup_variabilities_from_tantivy_query(value);
            }
        }
        serde_json::Value::Array(arr) => {
            // Recursively process all elements in the array
            for item in arr.iter_mut() {
                cleanup_variabilities_from_tantivy_query(item);
            }
        }
        // Base cases: primitive values don't need processing
        _ => {}
    }
}

impl ExplainFormat for SearchQueryInput {
    fn explain_format(&self) -> String {
        format_for_explain(self)
    }
}

impl SearchQueryInput {
    pub unsafe fn from_datum(datum: pg_sys::Datum, is_null: bool) -> Option<SearchQueryInput> {
        if is_null {
            return None;
        }

        // First, detoast the datum if needed. This MUST happen before we try to read
        // any varlena fields, as toasted values have a different header structure.
        // PostgreSQL memory context handles cleanup of the detoasted copy.
        let detoasted = pg_sys::pg_detoast_datum(datum.cast_mut_ptr());

        // Now check if this is a SearchQueryInput array (ScalarArrayOpExpr case).
        // We can safely read the ArrayType fields now that we've detoasted.
        let array = detoasted.cast::<pg_sys::ArrayType>();
        let is_sqi_array = (*array).ndim >= 1
            && (*array).ndim <= pg_sys::MAXDIM as i32
            && (*array).elemtype == searchqueryinput_typoid();

        if is_sqi_array
            && let Some(elements) = FromDatum::from_polymorphic_datum(
                pg_sys::Datum::from(detoasted),
                false,
                searchqueryinput_typoid(),
            )
        {
            return Some(Self::boolean_disjunction(elements));
        }

        let bytes = varlena_to_byte_slice(detoasted);

        serde_cbor::from_slice::<SearchQueryInput>(bytes)
            .or_else(|_| serde_json::from_slice::<SearchQueryInput>(bytes))
            .ok()
    }

    pub fn boolean_disjunction(mut elements: Vec<SearchQueryInput>) -> SearchQueryInput {
        match elements.len() {
            0 => SearchQueryInput::Empty,
            1 => elements.pop().unwrap(),
            _ => SearchQueryInput::Boolean {
                must: vec![],
                should: elements,
                must_not: vec![],
                minimum_should_match: None,
            },
        }
    }
}

/// Legacy wire format for a term set entry, from when `SearchQueryInput::TermSet` was a flat
/// `terms: Vec<TermInput>` list. Kept so values serialized by earlier versions still
/// deserialize, including JSON inputs in the 3-element positional form
/// `[field, value, is_datetime]`. `is_datetime` no longer affects parsing —
/// `PdbOwnedValue::Date` carries the datetime intent now — but the slot must exist for serde's
/// positional (array) deserialization to accept the 3-element shape.
#[derive(Deserialize)]
struct TermInputWire {
    field: FieldName,
    value: PdbOwnedValue,
    #[serde(default)]
    #[allow(dead_code)]
    is_datetime: bool,
}

/// Deserializes `SearchQueryInput::TermSet`'s field-grouped `termset` map, or the legacy flat
/// `terms` list of [`TermInputWire`] entries (grouped by field as it is read).
fn deserialize_termset<'de, D>(
    deserializer: D,
) -> Result<Arc<std::collections::BTreeMap<FieldName, Vec<PdbOwnedValue>>>, D::Error>
where
    D: Deserializer<'de>,
{
    use std::collections::BTreeMap;

    struct TermSetVisitor;

    impl<'de> Visitor<'de> for TermSetVisitor {
        type Value = Arc<BTreeMap<FieldName, Vec<PdbOwnedValue>>>;

        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a map of field to term values, or a legacy list of term set entries")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut termset: BTreeMap<FieldName, Vec<PdbOwnedValue>> = BTreeMap::new();
            while let Some((field, values)) = map.next_entry::<FieldName, Vec<PdbOwnedValue>>()? {
                termset.entry(field).or_default().extend(values);
            }
            Ok(Arc::new(termset))
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> Result<Self::Value, A::Error> {
            let mut termset: BTreeMap<FieldName, Vec<PdbOwnedValue>> = BTreeMap::new();
            while let Some(TermInputWire { field, value, .. }) = seq.next_element()? {
                termset.entry(field).or_default().push(value);
            }
            Ok(Arc::new(termset))
        }
    }

    deserializer.deserialize_any(TermSetVisitor)
}

/// Serialize a `SearchQueryInput` node to a Postgres [`pg_sys::Const`] node, palloc'd
/// in the current memory context.
impl From<SearchQueryInput> for *mut pg_sys::Const {
    fn from(value: SearchQueryInput) -> Self {
        unsafe {
            pg_sys::makeConst(
                searchqueryinput_typoid(),
                -1,
                pg_sys::Oid::INVALID,
                -1,
                value.into_datum().unwrap(),
                false,
                false,
            )
        }
    }
}

fn check_range_bounds(
    typeoid: PgOid,
    lower_bound: Bound<PdbOwnedValue>,
    upper_bound: Bound<PdbOwnedValue>,
    index_created_by_version: Option<Version>,
) -> Result<(Bound<PdbOwnedValue>, Bound<PdbOwnedValue>), QueryError> {
    // For NUMRANGEOID, convert numeric values to hex-encoded sortable bytes
    // to match the indexed format (see SortableDecimal in range.rs)
    let lower_bound = convert_numrange_bound(typeoid, lower_bound, index_created_by_version);
    let upper_bound = convert_numrange_bound(typeoid, upper_bound, index_created_by_version);
    // The ranges in an INT4RANGEOID or INT8RANGEOID field hold integers, so the bounds become the
    // integer bounds that admit the same integers
    let (lower_bound, upper_bound) = match typeoid {
        PgOid::BuiltIn(PgBuiltInOids::INT4RANGEOID | PgBuiltInOids::INT8RANGEOID) => {
            let field_type = crate::schema::SearchFieldType::Range(typeoid.value());
            numeric::clamp_int_range_bounds(&field_type, lower_bound, upper_bound)?
        }
        _ => (lower_bound, upper_bound),
    };

    let lower_bound = match (typeoid, lower_bound.clone()) {
        // Excluded U64 needs to be canonicalized, unless it is the maximum, which has no next value
        (_, Bound::Excluded(PdbOwnedValue::U64(n))) if n < u64::MAX => {
            Bound::Included(PdbOwnedValue::U64(n + 1))
        }
        // Excluded I64 needs to be canonicalized, unless it is the maximum
        (_, Bound::Excluded(PdbOwnedValue::I64(n))) if n < i64::MAX => {
            Bound::Included(PdbOwnedValue::I64(n + 1))
        }
        // Excluded date needs to be canonicalized
        (
            PgOid::BuiltIn(PgBuiltInOids::DATEOID) | PgOid::BuiltIn(PgBuiltInOids::DATERANGEOID),
            Bound::Excluded(PdbOwnedValue::Date(date)),
        ) => shift_date_bound(date, Bound::Excluded, Bound::Included)?,
        // String date needs parsed
        (
            PgOid::BuiltIn(PgBuiltInOids::DATEOID) | PgOid::BuiltIn(PgBuiltInOids::DATERANGEOID),
            Bound::Included(PdbOwnedValue::Str(s)),
        ) => {
            let date = PostgresDateTime::try_from_date_str(s.as_str())
                .map_err(|e| anyhow::anyhow!("{e:?}"))?;
            Bound::Included(PdbOwnedValue::Date(date))
        }
        // String date needs parsed and excluded date needs to be canonicalized
        (
            PgOid::BuiltIn(PgBuiltInOids::DATEOID) | PgOid::BuiltIn(PgBuiltInOids::DATERANGEOID),
            Bound::Excluded(PdbOwnedValue::Str(s)),
        ) => {
            let date = PostgresDateTime::try_from_date_str(s.as_str())
                .map_err(|e| anyhow::anyhow!("{e:?}"))?;
            shift_date_bound(date, Bound::Excluded, Bound::Included)?
        }
        // String timestamp needs to be parsed
        (
            PgOid::BuiltIn(PgBuiltInOids::TIMESTAMPOID)
            | PgOid::BuiltIn(PgBuiltInOids::TIMESTAMPTZOID)
            | PgOid::BuiltIn(PgBuiltInOids::TSRANGEOID)
            | PgOid::BuiltIn(PgBuiltInOids::TSTZRANGEOID),
            Bound::Included(PdbOwnedValue::Str(s)) | Bound::Excluded(PdbOwnedValue::Str(s)),
        ) => {
            let date = match typeoid {
                PgOid::BuiltIn(PgBuiltInOids::TIMESTAMPOID)
                | PgOid::BuiltIn(PgBuiltInOids::TSRANGEOID) => {
                    PostgresDateTime::try_from_timestamp_str(s.as_str())
                        .map_err(|e| anyhow::anyhow!("{e:?}"))?
                }
                PgOid::BuiltIn(PgBuiltInOids::TIMESTAMPTZOID)
                | PgOid::BuiltIn(PgBuiltInOids::TSTZRANGEOID) => {
                    PostgresDateTime::try_from_timestamptz_str(s.as_str())
                        .map_err(|e| anyhow::anyhow!("{e:?}"))?
                }
                _ => unreachable!(),
            };
            match lower_bound {
                Bound::Included(_) => Bound::Included(PdbOwnedValue::Date(date)),
                Bound::Excluded(_) => Bound::Excluded(PdbOwnedValue::Date(date)),
                Bound::Unbounded => unreachable!(),
            }
        }
        _ => lower_bound,
    };

    let upper_bound = match (typeoid, upper_bound.clone()) {
        // Included U64 needs to be canonicalized, unless it is the maximum
        (_, Bound::Included(PdbOwnedValue::U64(n))) if n < u64::MAX => {
            Bound::Excluded(PdbOwnedValue::U64(n + 1))
        }
        // Included I64 needs to be canonicalized, unless it is the maximum
        (_, Bound::Included(PdbOwnedValue::I64(n))) if n < i64::MAX => {
            Bound::Excluded(PdbOwnedValue::I64(n + 1))
        }
        // Included Date needs to be canonicalized
        (
            PgOid::BuiltIn(PgBuiltInOids::DATEOID) | PgOid::BuiltIn(PgBuiltInOids::DATERANGEOID),
            Bound::Included(PdbOwnedValue::Date(date)),
        ) => shift_date_bound(date, Bound::Included, Bound::Excluded)?,
        // String date needs parsed and Included Date needs to be canonicalized
        (
            PgOid::BuiltIn(PgBuiltInOids::DATEOID) | PgOid::BuiltIn(PgBuiltInOids::DATERANGEOID),
            Bound::Included(PdbOwnedValue::Str(s)),
        ) => {
            let date = PostgresDateTime::try_from_date_str(s.as_str())
                .map_err(|e| anyhow::anyhow!("{e:?}"))?;
            shift_date_bound(date, Bound::Included, Bound::Excluded)?
        }
        // String date needs parsed
        (
            PgOid::BuiltIn(PgBuiltInOids::DATEOID) | PgOid::BuiltIn(PgBuiltInOids::DATERANGEOID),
            Bound::Excluded(PdbOwnedValue::Str(s)),
        ) => {
            let date = PostgresDateTime::try_from_date_str(s.as_str())
                .map_err(|e| anyhow::anyhow!("{e:?}"))?;
            Bound::Excluded(PdbOwnedValue::Date(date))
        }
        // String timestamp needs to be parsed
        (
            PgOid::BuiltIn(PgBuiltInOids::TIMESTAMPOID)
            | PgOid::BuiltIn(PgBuiltInOids::TIMESTAMPTZOID)
            | PgOid::BuiltIn(PgBuiltInOids::TSRANGEOID)
            | PgOid::BuiltIn(PgBuiltInOids::TSTZRANGEOID),
            Bound::Included(PdbOwnedValue::Str(s)) | Bound::Excluded(PdbOwnedValue::Str(s)),
        ) => {
            let date = match typeoid {
                PgOid::BuiltIn(PgBuiltInOids::TIMESTAMPOID)
                | PgOid::BuiltIn(PgBuiltInOids::TSRANGEOID) => {
                    PostgresDateTime::try_from_timestamp_str(s.as_str())
                        .map_err(|e| anyhow::anyhow!("{e:?}"))?
                }
                PgOid::BuiltIn(PgBuiltInOids::TIMESTAMPTZOID)
                | PgOid::BuiltIn(PgBuiltInOids::TSTZRANGEOID) => {
                    PostgresDateTime::try_from_timestamptz_str(s.as_str())
                        .map_err(|e| anyhow::anyhow!("{e:?}"))?
                }
                _ => unreachable!(),
            };
            match upper_bound {
                Bound::Included(_) => Bound::Included(PdbOwnedValue::Date(date)),
                Bound::Excluded(_) => Bound::Excluded(PdbOwnedValue::Date(date)),
                Bound::Unbounded => unreachable!(),
            }
        }
        _ => upper_bound,
    };
    Ok(canonicalize_f64_zero_bounds(lower_bound, upper_bound))
}

/// Canonicalizes `PdbOwnedValue::F64` zero endpoints so Tantivy's IEEE-754 bit
/// order (`-0.0 < +0.0`) matches SQL equality (`-0.0 = +0.0`):
/// - Inclusive lower zero widens to `-0.0` (covering both `-0.0` and `+0.0`).
/// - Exclusive lower zero tightens to `+0.0` (excluding both `-0.0` and `+0.0`).
/// - Inclusive upper zero widens to `+0.0` (covering both `-0.0` and `+0.0`).
/// - Exclusive upper zero tightens to `-0.0` (excluding both `-0.0` and `+0.0`).
pub fn canonicalize_f64_zero_bounds(
    lower_bound: Bound<PdbOwnedValue>,
    upper_bound: Bound<PdbOwnedValue>,
) -> (Bound<PdbOwnedValue>, Bound<PdbOwnedValue>) {
    // Float literal patterns match by IEEE-754 `==`, so `0.0` matches both `-0.0` and `+0.0`.
    let lower_bound = match lower_bound {
        Bound::Included(PdbOwnedValue::F64(0.0)) => Bound::Included(PdbOwnedValue::F64(-0.0)),
        Bound::Excluded(PdbOwnedValue::F64(0.0)) => Bound::Excluded(PdbOwnedValue::F64(0.0)),
        other => other,
    };
    let upper_bound = match upper_bound {
        Bound::Included(PdbOwnedValue::F64(0.0)) => Bound::Included(PdbOwnedValue::F64(0.0)),
        Bound::Excluded(PdbOwnedValue::F64(0.0)) => Bound::Excluded(PdbOwnedValue::F64(-0.0)),
        other => other,
    };
    (lower_bound, upper_bound)
}

/// Canonicalizes an excluded lower or an included upper `date` bound into the opposite kind of
/// bound one day later. `infinity` and `-infinity` have no next day, so their bound keeps its kind.
fn shift_date_bound(
    date: PostgresDateTime,
    unshifted: fn(PdbOwnedValue) -> Bound<PdbOwnedValue>,
    shifted: fn(PdbOwnedValue) -> Bound<PdbOwnedValue>,
) -> Result<Bound<PdbOwnedValue>, QueryError> {
    if date.is_infinity() || date.is_neg_infinity() {
        return Ok(unshifted(PdbOwnedValue::Date(date)));
    }
    let next_day = date.add_days(1).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    Ok(shifted(PdbOwnedValue::Date(next_day)))
}

/// Convert numeric values in NUMRANGEOID bounds to hex-encoded sortable bytes.
/// This matches the format used for indexing (see SortableDecimal in range.rs).
fn convert_numrange_bound(
    typeoid: PgOid,
    bound: Bound<PdbOwnedValue>,
    index_created_by_version: Option<Version>,
) -> Bound<PdbOwnedValue> {
    use decimal_bytes::Decimal;
    use std::str::FromStr;

    // Only process NUMRANGEOID bounds
    if !matches!(typeoid, PgOid::BuiltIn(PgBuiltInOids::NUMRANGEOID)) {
        return bound;
    }

    // Helper to convert a numeric value to hex-encoded bytes
    let convert_to_hex = |value: &PdbOwnedValue| -> Option<PdbOwnedValue> {
        let numeric_str = match value {
            PdbOwnedValue::Str(s) => s.clone(),
            PdbOwnedValue::F64(f) => f.to_string(),
            PdbOwnedValue::I64(i) => i.to_string(),
            PdbOwnedValue::U64(u) => u.to_string(),
            _ => return None,
        };

        Decimal::from_str(&numeric_str).ok().map(|dec| {
            PdbOwnedValue::Str(numeric::bytes_to_hex(&numeric::decimal_to_index_bytes(
                dec,
                index_created_by_version,
            )))
        })
    };

    match bound {
        Bound::Included(ref value) => {
            if let Some(hex_value) = convert_to_hex(value) {
                Bound::Included(hex_value)
            } else {
                bound
            }
        }
        Bound::Excluded(ref value) => {
            if let Some(hex_value) = convert_to_hex(value) {
                Bound::Excluded(hex_value)
            } else {
                bound
            }
        }
        Bound::Unbounded => Bound::Unbounded,
    }
}

fn coerce_bound_to_field_type(
    bound: Bound<PdbOwnedValue>,
    field_type: &FieldType,
) -> Bound<PdbOwnedValue> {
    match bound {
        Bound::Included(PdbOwnedValue::U64(n)) if matches!(field_type, FieldType::F64(_)) => {
            Bound::Included(PdbOwnedValue::F64(n as f64))
        }
        Bound::Included(PdbOwnedValue::I64(n)) if matches!(field_type, FieldType::F64(_)) => {
            Bound::Included(PdbOwnedValue::F64(n as f64))
        }
        Bound::Excluded(PdbOwnedValue::U64(n)) if matches!(field_type, FieldType::F64(_)) => {
            Bound::Excluded(PdbOwnedValue::F64(n as f64))
        }
        Bound::Excluded(PdbOwnedValue::I64(n)) if matches!(field_type, FieldType::F64(_)) => {
            Bound::Excluded(PdbOwnedValue::F64(n as f64))
        }
        bound => bound,
    }
}

impl SearchQueryInput {
    #[allow(clippy::too_many_arguments)]
    pub fn into_tantivy_query<QueryParserCtor: Fn() -> QueryParser>(
        self,
        schema: &SearchIndexSchema,
        index_created_by_version: Option<Version>,
        parser: &QueryParserCtor,
        searcher: &Searcher,
        index_oid: pg_sys::Oid,
        relation_oid: Option<pg_sys::Oid>,
        expr_context: Option<std::ptr::NonNull<pg_sys::ExprContext>>,
        planstate: Option<std::ptr::NonNull<pg_sys::PlanState>>,
    ) -> Result<Box<dyn TantivyQuery>> {
        self.into_tantivy_query_generic(
            &QueryOnlyBuilder,
            schema,
            index_created_by_version,
            parser,
            searcher,
            index_oid,
            relation_oid,
            expr_context,
            planstate,
        )
    }

    /// Convert SearchQueryInput using the provided builder pattern.
    #[allow(clippy::too_many_arguments)]
    pub fn into_tantivy_query_generic<B: QueryBuilder, QueryParserCtor: Fn() -> QueryParser>(
        self,
        builder: &B,
        schema: &SearchIndexSchema,
        index_created_by_version: Option<Version>,
        parser: &QueryParserCtor,
        searcher: &Searcher,
        index_oid: pg_sys::Oid,
        relation_oid: Option<pg_sys::Oid>,
        expr_context: Option<std::ptr::NonNull<pg_sys::ExprContext>>,
        planstate: Option<std::ptr::NonNull<pg_sys::PlanState>>,
    ) -> Result<B::Output> {
        let recurse = |input: SearchQueryInput| {
            input.into_tantivy_query_generic(
                builder,
                schema,
                index_created_by_version,
                parser,
                searcher,
                index_oid,
                relation_oid,
                expr_context,
                planstate,
            )
        };

        // Conditionally clone for QueryTreeBuilder estimation (zero-cost for QueryOnlyBuilder).
        // Used by all query types (including leaf nodes like All, Empty, Parse, TermSet, etc.)
        // to provide the original SearchQueryInput for cost estimation in EXPLAIN VERBOSE.
        let cloned_for_estimate = if B::NEEDS_QUERY_INPUT {
            Some(self.clone())
        } else {
            None
        };

        match self {
            SearchQueryInput::Uninitialized => {
                panic!("this `SearchQueryInput` instance is uninitialized")
            }
            SearchQueryInput::All => {
                let query = Box::new(ConstScoreQuery::new(AllQuery, 0.0));
                Ok(builder.build_leaf(query, || "All Query".to_string(), cloned_for_estimate))
            }
            SearchQueryInput::Boolean {
                mut must,
                should,
                must_not,
                minimum_should_match,
            } => {
                // `NOT NULL` is NULL, and a filter keeps a row only when the
                // predicate is true, so a NULL under `must_not` makes the whole
                // boolean match nothing. `must_not: [Empty]` is different: it
                // excludes nothing, so the boolean can still match rows.
                if must_not
                    .iter()
                    .any(|input| matches!(input, SearchQueryInput::Null))
                {
                    let query = Box::new(EmptyQuery);
                    return Ok(builder.build_leaf(
                        query,
                        || "Null Boolean Query".to_string(),
                        cloned_for_estimate,
                    ));
                }

                // ---------------------------------
                // We use B::split_for_parent() to avoid cloning for QueryOnlyBuilder.
                //
                // For QueryOnlyBuilder (normal queries):
                //   - split_for_parent returns (query, None)
                //   - No clone happens, query ownership is transferred
                //   - *_outputs vectors stay empty (opt_output is None)
                //
                // For QueryTreeBuilder (EXPLAIN VERBOSE):
                //   - split_for_parent returns (cloned_query, Some(output))
                //   - Clone is necessary because we need both:
                //     * The query for BooleanQuery::new()
                //     * The output for the children closure (to build estimate tree)
                //   - *_outputs vectors are populated for use in children closure
                let mut subqueries = vec![];
                let mut must_outputs = vec![];

                // Parameterized predicates acquire their WithIndex wrapper after planning.
                for input in &must_not {
                    if let Self::WithIndex { query, .. } = input
                        && let Some(guard) = schema.null_guard(query)
                    {
                        must.push(unscored_guard(guard));
                    }
                }
                for input in must {
                    let output = recurse(input)?;
                    let (query, opt_output) = B::split_for_parent(output);
                    subqueries.push((Occur::Must, query));
                    if let Some(out) = opt_output {
                        must_outputs.push(out);
                    }
                }

                let mut should_outputs = vec![];
                for input in should {
                    let output = recurse(input)?;
                    let (query, opt_output) = B::split_for_parent(output);
                    subqueries.push((Occur::Should, query));
                    if let Some(out) = opt_output {
                        should_outputs.push(out);
                    }
                }

                let mut must_not_outputs = vec![];
                for input in must_not {
                    let output = recurse(input)?;
                    let (query, opt_output) = B::split_for_parent(output);
                    subqueries.push((Occur::MustNot, query));
                    if let Some(out) = opt_output {
                        must_not_outputs.push(out);
                    }
                }

                let query: Box<dyn TantivyQuery> = match minimum_should_match {
                    Some(n) => Box::new(BooleanQuery::with_minimum_required_clauses(
                        subqueries, n as usize,
                    )),
                    None => Box::new(BooleanQuery::new(subqueries)),
                };

                // Children are built lazily inside the closure - QueryOnlyBuilder
                // never calls this closure, so wrapping work is skipped entirely
                Ok(builder.build_with_children(
                    query,
                    || "Boolean Query".to_string(),
                    |b| {
                        let mut children = Vec::new();
                        for (idx, child) in must_outputs.into_iter().enumerate() {
                            let child_query = B::extract_query(&child);
                            let wrapped = b.build_with_children(
                                child_query.box_clone(),
                                || format!("Must Clause [{}]", idx),
                                |_| vec![child],
                                Some(SearchQueryInput::Empty),
                            );
                            children.push(wrapped);
                        }
                        for (idx, child) in should_outputs.into_iter().enumerate() {
                            let child_query = B::extract_query(&child);
                            let wrapped = b.build_with_children(
                                child_query.box_clone(),
                                || format!("Should Clause [{}]", idx),
                                |_| vec![child],
                                Some(SearchQueryInput::Empty),
                            );
                            children.push(wrapped);
                        }
                        for (idx, child) in must_not_outputs.into_iter().enumerate() {
                            let child_query = B::extract_query(&child);
                            let wrapped = b.build_with_children(
                                child_query.box_clone(),
                                || format!("MustNot Clause [{}]", idx),
                                |_| vec![child],
                                Some(SearchQueryInput::Empty),
                            );
                            children.push(wrapped);
                        }
                        children
                    },
                    cloned_for_estimate,
                ))
            }
            SearchQueryInput::Boost {
                query: inner_query,
                factor,
            } => {
                let inner_output = recurse(*inner_query)?;
                // Use split_for_parent: zero-cost for QueryOnlyBuilder
                let (inner_tantivy, opt_output) = B::split_for_parent(inner_output);
                let query = Box::new(BoostQuery::new(inner_tantivy, factor));
                Ok(builder.build_with_children(
                    query,
                    || format!("Boost Query (factor: {})", factor),
                    |_| opt_output.into_iter().collect(),
                    cloned_for_estimate,
                ))
            }
            SearchQueryInput::ConstScore {
                query: inner_query,
                score,
            } => {
                let inner_output = recurse(*inner_query)?;
                // Use split_for_parent: zero-cost for QueryOnlyBuilder
                let (inner_tantivy, opt_output) = B::split_for_parent(inner_output);
                let query = Box::new(ConstScoreQuery::new(inner_tantivy, score));
                Ok(builder.build_with_children(
                    query,
                    || format!("ConstScore Query (score: {})", score),
                    |_| opt_output.into_iter().collect(),
                    cloned_for_estimate,
                ))
            }
            SearchQueryInput::ScoreFilter {
                bounds,
                query: inner_query,
            } => {
                let inner_output =
                    recurse(*inner_query.expect("ScoreFilter's query should have been set"))?;
                // Use split_for_parent: zero-cost for QueryOnlyBuilder
                let (inner_tantivy, opt_output) = B::split_for_parent(inner_output);
                let query = Box::new(ScoreFilter::new(bounds.clone(), inner_tantivy));
                Ok(builder.build_with_children(
                    query,
                    || "ScoreFilter Query".to_string(),
                    |_| opt_output.into_iter().collect(),
                    cloned_for_estimate,
                ))
            }
            SearchQueryInput::DisjunctionMax {
                disjuncts,
                tie_breaker,
            } => {
                let mut tantivy_disjuncts = vec![];
                let mut disjunct_outputs = vec![];

                for disjunct in disjuncts {
                    let output = recurse(disjunct)?;
                    // Use split_for_parent: zero-cost for QueryOnlyBuilder
                    let (query, opt_output) = B::split_for_parent(output);
                    tantivy_disjuncts.push(query);
                    if let Some(out) = opt_output {
                        disjunct_outputs.push(out);
                    }
                }

                let query = if let Some(tie_breaker) = tie_breaker {
                    Box::new(DisjunctionMaxQuery::with_tie_breaker(
                        tantivy_disjuncts,
                        tie_breaker,
                    ))
                } else {
                    Box::new(DisjunctionMaxQuery::new(tantivy_disjuncts))
                };

                // Children are built lazily inside the closure
                Ok(builder.build_with_children(
                    query,
                    || {
                        if let Some(tb) = tie_breaker {
                            format!("DisjunctionMax Query (tie_breaker: {})", tb)
                        } else {
                            "DisjunctionMax Query".to_string()
                        }
                    },
                    |b| {
                        disjunct_outputs
                            .into_iter()
                            .enumerate()
                            .map(|(idx, output)| {
                                let child_query = B::extract_query(&output);
                                b.build_with_children(
                                    child_query.box_clone(),
                                    || format!("Disjunct [{}]", idx),
                                    |_| vec![output],
                                    Some(SearchQueryInput::All), // Placeholder
                                )
                            })
                            .collect()
                    },
                    cloned_for_estimate,
                ))
            }
            SearchQueryInput::Empty => {
                let query = Box::new(EmptyQuery);
                Ok(builder.build_leaf(query, || "Empty Query".to_string(), cloned_for_estimate))
            }
            SearchQueryInput::Null => {
                let query = Box::new(EmptyQuery);
                Ok(builder.build_leaf(query, || "Null Query".to_string(), cloned_for_estimate))
            }
            SearchQueryInput::MoreLikeThis { options, document } => {
                let query = MoreLikeThisQueryBuilder::new(options, index_created_by_version)
                    .with_named_document(document, schema)?;
                Ok(builder.build_leaf(
                    Box::new(query),
                    || "MoreLikeThis Query".to_string(),
                    cloned_for_estimate,
                ))
            }
            SearchQueryInput::Parse {
                query_string,
                lenient,
                conjunction_mode,
            } => {
                let mut query_parser = parser();
                if let Some(true) = conjunction_mode {
                    query_parser.set_conjunction_by_default();
                }

                let query = pdb_query::parse_tantivy_query(
                    &mut query_parser,
                    &query_string,
                    lenient.unwrap_or(false),
                    schema,
                    index_created_by_version,
                )?;
                Ok(builder.build_leaf(query, || "Parse Query".to_string(), cloned_for_estimate))
            }
            SearchQueryInput::TermSet { termset } => {
                let term_count = termset.values().map(|s| s.len()).sum();
                check_term_set_size(term_count);
                let mut terms = Vec::with_capacity(term_count);
                let mut saw_str_field = false;
                let mut all_str_fields_exact = true;
                for (field, values) in termset.iter() {
                    let search_field = schema
                        .search_field(field.root())
                        .ok_or_else(|| QueryError::NonIndexedField(field.clone()))?;

                    let field_type = search_field.field_entry().field_type();
                    let path = field.path();
                    let json_leaf = search_field.json_path_leaf(path.as_deref());
                    if matches!(field_type, tantivy::schema::FieldType::Str(_)) {
                        saw_str_field = true;
                        all_str_fields_exact &= search_field.exact_fast_field_for_term_set()
                            == tantivy::query::ExactFastField::Available;
                    }
                    for value in values {
                        // The tantivy `FieldType` can't tell a scaled `Numeric64` or an encoded
                        // `NumericBytes` column from a plain `I64` or `Bytes` one, so the term has
                        // to be converted from the schema-level type, same as a single `Term`.
                        // A `pdb.json_dynamic` path is converted to its rule's type when the
                        // term is built.
                        let value = if json_leaf.is_some() {
                            value.clone()
                        } else {
                            match numeric::convert_term_for_field(
                                value.clone(),
                                &search_field.field_type(),
                                index_created_by_version,
                            )? {
                                Some(value) => value,
                                None => continue,
                            }
                        };

                        if let Some(term) = value_to_term(
                            search_field.field(),
                            &value,
                            field_type,
                            path.as_deref(),
                            json_leaf,
                            index_created_by_version,
                        )? {
                            terms.push(term);
                        }
                    }
                }
                let exact_fast_field = if saw_str_field && all_str_fields_exact {
                    tantivy::query::ExactFastField::Available
                } else {
                    tantivy::query::ExactFastField::Infer
                };
                let query = Box::new(SharedTermSetQuery(Arc::new(
                    TermSetQuery::new(terms).with_exact_fast_field(exact_fast_field),
                )));

                Ok(builder.build_leaf(query, || "TermSet Query".to_string(), cloned_for_estimate))
            }
            SearchQueryInput::WithIndex {
                oid: _,
                query: inner_query,
            } => {
                let inner_output = recurse(*inner_query)?;
                // Use split_for_parent: zero-cost for QueryOnlyBuilder
                let (inner_tantivy, opt_output) = B::split_for_parent(inner_output);
                Ok(builder.build_with_children(
                    inner_tantivy,
                    || "WithIndex Query".to_string(),
                    |_| opt_output.into_iter().collect(),
                    cloned_for_estimate,
                ))
            }
            SearchQueryInput::HeapFilter {
                indexed_query,
                always_filters,
                recheck_filters,
                uses_tid_bitmap: _,
                bitmap_consumer_id,
                bitmap_cell,
            } => {
                // Convert indexed query first
                let inner_output = recurse(*indexed_query)?;
                // Use split_for_parent: zero-cost for QueryOnlyBuilder
                let (indexed_tantivy_query, opt_output) = B::split_for_parent(inner_output);

                // Is initialized in `begin_custom_scan` if `has_heap_filters`.
                let expr_context = expr_context
                    .expect("An expression context must be provided when heap filtering.");

                // Create combined query with heap field filters
                let query = Box::new(heap_field_filter::HeapFilterQuery::new(
                    indexed_tantivy_query,
                    always_filters.clone(),
                    recheck_filters.clone(),
                    bitmap_consumer_id,
                    bitmap_cell.clone(),
                    relation_oid.expect("relation_oid is required for HeapFilter queries"),
                    expr_context,
                    planstate,
                ));

                Ok(builder.build_with_children(
                    query,
                    || "HeapFilter Query".to_string(),
                    |_| opt_output.into_iter().collect(),
                    cloned_for_estimate,
                ))
            }
            SearchQueryInput::PostgresExpression { .. } => {
                panic!("postgres expressions have not been solved")
            }
            SearchQueryInput::FieldedQuery {
                field,
                query: pdb_query,
            } => {
                let query = pdb_query.into_tantivy_query(
                    field.clone(),
                    schema,
                    index_created_by_version,
                    parser,
                    searcher,
                    index_oid,
                )?;
                Ok(builder.build_leaf(
                    query,
                    || format!("FieldedQuery (field: {})", field),
                    cloned_for_estimate,
                ))
            }
        }
    }

    /// Convert SearchQueryInput into both a Tantivy Query and a QueryWithEstimates tree.
    /// This is used for EXPLAIN ANALYZE VERBOSE to show recursive cost estimates.
    #[allow(clippy::too_many_arguments)]
    pub fn into_tantivy_query_with_tree<QueryParserCtor: Fn() -> QueryParser>(
        self,
        schema: &SearchIndexSchema,
        index_created_by_version: Option<Version>,
        parser: &QueryParserCtor,
        searcher: &Searcher,
        index_oid: pg_sys::Oid,
        relation_oid: Option<pg_sys::Oid>,
        expr_context: Option<std::ptr::NonNull<pg_sys::ExprContext>>,
        planstate: Option<std::ptr::NonNull<pg_sys::PlanState>>,
    ) -> Result<(Box<dyn TantivyQuery>, QueryWithEstimates)> {
        // Use the generic method with QueryTreeBuilder to get both query and tree
        self.into_tantivy_query_generic(
            &QueryTreeBuilder,
            schema,
            index_created_by_version,
            parser,
            searcher,
            index_oid,
            relation_oid,
            expr_context,
            planstate,
        )
    }
}

#[derive(Debug, Clone)]
struct SharedTermSetQuery(Arc<TermSetQuery>);
impl tantivy::query::Query for SharedTermSetQuery {
    fn weight(
        &self,
        enable_scoring: tantivy::query::EnableScoring<'_>,
    ) -> tantivy::Result<Box<dyn tantivy::query::Weight>> {
        self.0.weight(enable_scoring)
    }

    fn query_terms(
        &self,
        field: Field,
        segment_reader: &tantivy::SegmentReader,
        visitor: &mut dyn FnMut(&Term, bool),
    ) {
        self.0.query_terms(field, segment_reader, visitor)
    }

    fn count(&self, searcher: &Searcher) -> tantivy::Result<usize> {
        self.0.count(searcher)
    }

    fn explain(
        &self,
        searcher: &Searcher,
        doc_address: tantivy::DocAddress,
    ) -> tantivy::Result<tantivy::query::Explanation> {
        self.0.explain(searcher, doc_address)
    }
}

fn value_to_json_term(
    field: Field,
    value: &PdbOwnedValue,
    path: Option<&str>,
    expand_dots: bool,
    index_created_by_version: Option<Version>,
) -> Result<Term> {
    let mut term = Term::from_field_json_path(field, path.unwrap_or_default(), expand_dots);
    match value {
        PdbOwnedValue::Str(text) => {
            if let Ok(pgdt) = PostgresDateTime::try_from(text.as_str()) {
                if index_created_by_version.stores_datetimes_in_i64() {
                    term.append_type_and_fast_value(pgdt.into_inner());
                } else {
                    let dt: tantivy::DateTime = pgdt.try_into()?;
                    // https://github.com/quickwit-oss/tantivy/pull/2456
                    // It's a footgun that date needs to truncated when creating the Term
                    term.append_type_and_fast_value(dt.truncate(DATE_TIME_PRECISION_INDEXED));
                }
            } else {
                term.append_type_and_str(text);
            }
        }
        PdbOwnedValue::U64(value) => {
            if let Ok(i64_val) = (*value).try_into() {
                term.append_type_and_fast_value::<i64>(i64_val);
            } else {
                term.append_type_and_fast_value(*value);
            }
        }
        PdbOwnedValue::I64(value) => {
            term.append_type_and_fast_value(*value);
        }
        PdbOwnedValue::F64(value) => {
            term.append_type_and_fast_value(*value);
        }
        PdbOwnedValue::Bool(value) => {
            term.append_type_and_fast_value(*value);
        }
        PdbOwnedValue::Date(value) => {
            if index_created_by_version.stores_datetimes_in_i64() {
                term.append_type_and_fast_value(value.into_inner());
            } else {
                let dt: tantivy::DateTime = (*value).try_into()?;
                // https://github.com/quickwit-oss/tantivy/pull/2456
                // It's a footgun that date needs to truncated when creating the Term
                term.append_type_and_fast_value(dt.truncate(DATE_TIME_PRECISION_INDEXED));
            }
        }
        unsupported => panic!(
            "Tantivy PdbOwnedValue type {:?} not supported for JSON term",
            unsupported
        ),
    };

    Ok(term)
}

fn coerce_json_dynamic_value<'a>(
    value: &'a PdbOwnedValue,
    leaf: &JsonDynamicLeaf,
) -> Option<CoercedLeaf<'a>> {
    let value = match (leaf, value) {
        (JsonDynamicLeaf::Date, PdbOwnedValue::Date(date)) => {
            ReferenceValueLeaf::I64(date.into_inner())
        }
        (JsonDynamicLeaf::Date, PdbOwnedValue::Str(text)) => {
            ReferenceValueLeaf::I64(parse_json_dynamic_timestamp(text)?.into_inner())
        }
        (JsonDynamicLeaf::Date, _) => return None,
        (JsonDynamicLeaf::Text { .. }, PdbOwnedValue::Date(date)) => {
            return Some(CoercedLeaf::Str(date.to_rfc3339()?.into()));
        }
        (_, PdbOwnedValue::Str(value)) => ReferenceValueLeaf::Str(value),
        (_, PdbOwnedValue::I64(value)) => ReferenceValueLeaf::I64(*value),
        (_, PdbOwnedValue::U64(value)) => ReferenceValueLeaf::U64(*value),
        (_, PdbOwnedValue::F64(value)) => ReferenceValueLeaf::F64(*value),
        (_, PdbOwnedValue::Bool(value)) => ReferenceValueLeaf::Bool(*value),
        _ => return None,
    };
    coerce_leaf(value, &leaf.to_tantivy())
}

/// Converts a dot-separated path string (e.g. `"Top.Science.Biology"`) to a Tantivy `Facet`.
pub(super) fn dot_path_to_facet(text: &str) -> tantivy::schema::Facet {
    tantivy::schema::Facet::from_path(text.split('.'))
}

/// `json_leaf` is the `pdb.json_dynamic` rule of a JSON path (`SearchField::json_path_leaf`);
/// `None` for any other field or path. Returns `Ok(None)` if a rule cannot represent the value.
pub fn value_to_term(
    field: Field,
    value: &PdbOwnedValue,
    field_type: &FieldType,
    path: Option<&str>,
    json_leaf: Option<&JsonDynamicLeaf>,
    index_created_by_version: Option<Version>,
) -> Result<Option<Term>> {
    if let FieldType::JsonObject(json_options) = field_type {
        let expand_dots = json_options.is_expand_dots_enabled();
        if let Some(leaf) = json_leaf {
            let Some(value) = coerce_json_dynamic_value(value, leaf) else {
                return Ok(None);
            };
            let mut term = Term::from_field_json_path(field, path.unwrap_or_default(), expand_dots);
            match value {
                CoercedLeaf::Str(value) => term.append_type_and_str(&value),
                CoercedLeaf::I64(value) => term.append_type_and_fast_value(value),
                CoercedLeaf::U64(value) => term.append_type_and_fast_value(value),
                CoercedLeaf::F64(value) => term.append_type_and_fast_value(value),
                CoercedLeaf::Bool(value) => term.append_type_and_fast_value(value),
                CoercedLeaf::Date(value) => {
                    term.append_type_and_fast_value(value.truncate(DATE_TIME_PRECISION_INDEXED))
                }
            }
            return Ok(Some(term));
        }
        return value_to_json_term(field, value, path, expand_dots, index_created_by_version)
            .map(Some);
    }

    // For facet fields, convert string values to facet terms
    if matches!(field_type, FieldType::Facet(_))
        && let PdbOwnedValue::Str(text) = value
    {
        return Ok(Some(Term::from_facet(field, &dot_path_to_facet(text))));
    }

    Ok(Some(match value {
        PdbOwnedValue::Str(text) => Term::from_field_text(field, text),
        PdbOwnedValue::PreTokStr(_) => panic!("pre-tokenized text cannot be converted to term"),
        PdbOwnedValue::U64(u64) => {
            // Positive numbers seem to be automatically turned into u64s even if they are i64s,
            // so we should use the field type to assign the term type
            match field_type {
                FieldType::I64(_) => Term::from_field_i64(
                    field,
                    i64::try_from(*u64)
                        .map_err(|_| anyhow::anyhow!("{u64} is out of range for an i64 field"))?,
                ),
                FieldType::U64(_) => Term::from_field_u64(field, *u64),
                _ => panic!("invalid field type for u64 value"),
            }
        }
        PdbOwnedValue::I64(i64) => Term::from_field_i64(field, *i64),
        PdbOwnedValue::F64(f64) => Term::from_field_f64(field, *f64),
        PdbOwnedValue::Bool(bool) => Term::from_field_bool(field, *bool),
        PdbOwnedValue::Date(date) => {
            if index_created_by_version.stores_datetimes_in_i64() {
                Term::from_field_i64(field, date.into_inner())
            } else {
                let tantivy_date = tantivy::DateTime::try_from(*date)?;
                Term::from_field_date(field, tantivy_date.truncate(DATE_TIME_PRECISION_INDEXED))
            }
        }
        PdbOwnedValue::Facet(facet) => Term::from_facet(field, facet),
        PdbOwnedValue::Bytes(bytes) => Term::from_field_bytes(field, bytes),
        PdbOwnedValue::Object(_) => panic!("json cannot be converted to term"),
        PdbOwnedValue::IpAddr(ip) => Term::from_field_ip_addr(field, *ip),
        _ => panic!("Tantivy PdbOwnedValue type not supported"),
    }))
}

/// Converts a `PdbOwnedValue` into all Tantivy terms that match it under SQL
/// equality. For non-zero values this returns at most one term; for `F64` zero
/// on an `F64` (or JSON float) field it returns both `-0.0` and `+0.0` because
/// Tantivy indexes their bit patterns separately while SQL treats `-0.0 = +0.0`.
pub fn value_to_terms(
    field: Field,
    value: &PdbOwnedValue,
    field_type: &FieldType,
    path: Option<&str>,
    json_leaf: Option<&JsonDynamicLeaf>,
    index_created_by_version: Option<Version>,
) -> Result<Vec<Term>> {
    let is_f64_term_target = matches!(field_type, FieldType::F64(_))
        || (matches!(field_type, FieldType::JsonObject(_))
            && matches!(json_leaf, None | Some(JsonDynamicLeaf::F64)));
    if is_f64_term_target && matches!(value, PdbOwnedValue::F64(v) if *v == 0.0) {
        let mut terms = Vec::with_capacity(2);
        for zero in [-0.0f64, 0.0f64] {
            if let Some(term) = value_to_term(
                field,
                &PdbOwnedValue::F64(zero),
                field_type,
                path,
                json_leaf,
                index_created_by_version,
            )? {
                terms.push(term);
            }
        }
        return Ok(terms);
    }
    Ok(value_to_term(
        field,
        value,
        field_type,
        path,
        json_leaf,
        index_created_by_version,
    )?
    .into_iter()
    .collect())
}

#[allow(dead_code)]
#[derive(Debug, Error)]
pub enum QueryError {
    #[error("wrong field type for field: {0}")]
    WrongFieldType(FieldName),
    #[error("invalid field map json: {0}")]
    FieldMapJsonValue(#[source] serde_json::Error),
    #[error("field map json must be an object")]
    FieldMapJsonObject,
    #[error(
        "field '{field}' was tokenized with '{tokenizer:?}' which does not support this query type"
    )]
    TokenizerDoesNotSupportQueryType {
        field: FieldName,
        tokenizer: Option<String>,
    },
    #[error(
        "query requires fields indexed with positions; field '{field}' does not support positions"
    )]
    PositionsRequired { field: FieldName },
    #[error("field '{0}' is not part of the pg_search index")]
    NonIndexedField(FieldName),
    #[error(
        "field `{field}` stores `uuid` values as bytes, which this query cannot read. {advice}"
    )]
    UuidHasNoText { field: String, advice: String },
    #[error("wrong type given for field")]
    FieldTypeMismatch,
    #[error("could not build regex with pattern '{1}': {0}")]
    RegexError(#[source] tantivy::TantivyError, String),
    #[error(
        r#"could not parse query string '{0}'.
           make sure to use column:term pairs, and to capitalize AND/OR."#
    )]
    GrammarParseError(String),
    #[error(
        r#"could not parse query string '{1}'.
           make sure to use column:term pairs, and to capitalize AND/OR."#
    )]
    ParseError(#[source] tantivy::query::QueryParserError, String),
    #[error("{0}")]
    TantivyError(#[source] tantivy::TantivyError),
    #[error("{0}")]
    InternalError(#[source] anyhow::Error),
}

impl QueryError {
    pub fn uuid_has_no_text(schema: &SearchIndexSchema, field: &str) -> Self {
        let data = schema.search_field_with_data(field).map(|(_, data)| data);
        let is_array = data.as_ref().is_some_and(|data| data.is_array);
        let cast = if is_array { "::text[]" } else { "" };
        // Only a plain column field has a column name to put in the index expression.
        let advice = if data.is_some_and(|data| matches!(data.source, FieldSource::Heap { .. })) {
            format!(
                "Add `({field}{cast}::pdb.literal('alias={field}_text'))` to the index, then use \
                 `{field}{cast}::pdb.alias('{field}_text')` in a text query or the field \
                 `{field}_text` in `pdb.agg` and `pdb.more_like_this`"
            )
        } else {
            "Add a `pdb.literal` field with an alias for the same column to the index, then \
             use that field"
                .to_string()
        };
        Self::UuidHasNoText {
            field: field.to_owned(),
            advice,
        }
    }
}

impl From<tantivy::TantivyError> for QueryError {
    fn from(err: tantivy::TantivyError) -> QueryError {
        QueryError::TantivyError(err)
    }
}

impl From<anyhow::Error> for QueryError {
    fn from(err: anyhow::Error) -> QueryError {
        QueryError::InternalError(err)
    }
}

#[derive(Debug, Clone)]
struct PostgresPointer(*mut std::os::raw::c_void);

impl PartialEq for PostgresPointer {
    fn eq(&self, other: &Self) -> bool {
        if self.0 == other.0 {
            return true;
        }
        if self.0.is_null() || other.0.is_null() {
            return false;
        }
        crate::postgres::customscan::mpp::run_on_main_thread(|_| unsafe {
            pg_sys::equal(self.0.cast(), other.0.cast())
        })
    }
}

// SAFETY: All dereferences of the underlying Postgres node pointer (`PartialEq`, `Serialize`,
// `Deserialize`, and evaluation) are dispatched to the Postgres main thread via
// `run_on_main_thread`.
unsafe impl Send for PostgresPointer {}
unsafe impl Sync for PostgresPointer {}

impl Default for PostgresPointer {
    fn default() -> Self {
        PostgresPointer(std::ptr::null_mut())
    }
}

impl Serialize for PostgresPointer {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        if self.0.is_null() {
            serializer.serialize_none()
        } else {
            let string = crate::postgres::customscan::mpp::run_on_main_thread(|_| unsafe {
                let stripped = crate::postgres::utils::strip_placeholder_vars_deep(self.0.cast());
                let s = pg_sys::nodeToString(stripped.cast());
                let res = core::ffi::CStr::from_ptr(s).to_str().map(|s| s.to_owned());
                pg_sys::pfree(s.cast());
                res
            })
            .map_err(serde::ser::Error::custom)?;
            serializer.serialize_some(&string)
        }
    }
}

impl<'de> Deserialize<'de> for PostgresPointer {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct NodeVisitor;
        impl<'de2> Visitor<'de2> for NodeVisitor {
            type Value = PostgresPointer;

            fn expecting(&self, formatter: &mut Formatter) -> std::fmt::Result {
                write!(formatter, "a string representing a Postgres node")
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                let cstr = std::ffi::CString::new(v).map_err(E::custom)?;
                let node = crate::postgres::customscan::mpp::run_on_main_thread(|_| unsafe {
                    pg_sys::stringToNode(cstr.as_ptr())
                });
                Ok(PostgresPointer(node.cast()))
            }

            fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
            where
                D: Deserializer<'de2>,
            {
                deserializer.deserialize_str(self)
            }

            fn visit_none<E>(self) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(PostgresPointer::default())
            }
        }

        deserializer.deserialize_option(NodeVisitor)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PostgresExpression {
    node: PostgresPointer,
    pub expr_desc: String,
    #[serde(skip)]
    expr_state: PostgresPointer,
}

impl PostgresExpression {
    pub fn new(node: *mut pg_sys::Node, expr_desc: String) -> Self {
        Self {
            node: PostgresPointer(node.cast()),
            expr_state: PostgresPointer::default(),
            expr_desc,
        }
    }

    pub fn set_expr_state(&mut self, expr_state: *mut pg_sys::ExprState) {
        self.expr_state = PostgresPointer(expr_state.cast())
    }

    #[inline]
    pub fn node(&self) -> *mut pg_sys::Node {
        self.node.0.cast()
    }

    #[inline]
    pub fn expr_state(&self) -> *mut pg_sys::ExprState {
        assert!(
            !self.expr_state.0.is_null(),
            "ExprState has not been initialized"
        );
        self.expr_state.0.cast()
    }
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use std::sync::Arc;

    use super::SearchQueryInput;
    use crate::postgres::pdb_owned_value::PdbOwnedValue;
    use crate::query::pdb_query::pdb;

    use pgrx::prelude::*;

    #[pg_test]
    fn pushdown_filter_admits_sql_restrictions_only() {
        let filter = |_: &crate::api::FieldName| true;
        let no_filter = |_: &crate::api::FieldName| false;
        let term_set = create_term_query();
        let term = SearchQueryInput::FieldedQuery {
            field: "test".into(),
            query: pdb::Query::Term {
                value: PdbOwnedValue::Str("value".to_string()),
            },
        };
        let and = SearchQueryInput::Boolean {
            must: vec![term_set.clone(), term.clone()],
            should: vec![],
            must_not: vec![],
            minimum_should_match: None,
        };
        let or = SearchQueryInput::Boolean {
            must: vec![],
            should: vec![term_set.clone(), term.clone()],
            must_not: vec![],
            minimum_should_match: None,
        };
        let score_filter = SearchQueryInput::ScoreFilter {
            bounds: vec![],
            query: Some(Box::new(term_set.clone())),
        };
        let not_score_filter = SearchQueryInput::Boolean {
            must: vec![SearchQueryInput::All],
            should: vec![],
            must_not: vec![score_filter.clone()],
            minimum_should_match: None,
        };
        let not_term = SearchQueryInput::Boolean {
            must: vec![SearchQueryInput::All],
            should: vec![],
            must_not: vec![term.clone()],
            minimum_should_match: None,
        };
        let const_over_filter = SearchQueryInput::ConstScore {
            query: Box::new(term_set.clone()),
            score: 7.0,
        };
        let explicit_term = SearchQueryInput::WithIndex {
            oid: pgrx::pg_sys::Oid::INVALID,
            query: Box::new(term.clone()),
        };
        let explicit_term_set = SearchQueryInput::WithIndex {
            oid: pgrx::pg_sys::Oid::INVALID,
            query: Box::new(term_set.clone()),
        };
        let zero_const_over_filter = SearchQueryInput::ConstScore {
            query: Box::new(term_set.clone()),
            score: 0.0,
        };
        let const_over_text = SearchQueryInput::ConstScore {
            query: Box::new(term.clone()),
            score: 7.0,
        };

        let explicit_or_of_filters = SearchQueryInput::WithIndex {
            oid: pgrx::pg_sys::Oid::INVALID,
            query: Box::new(SearchQueryInput::Boolean {
                must: vec![],
                should: vec![term_set.clone(), zero_const_over_filter.clone()],
                must_not: vec![],
                minimum_should_match: None,
            }),
        };
        let explicit_text = SearchQueryInput::WithIndex {
            oid: pgrx::pg_sys::Oid::INVALID,
            query: Box::new(SearchQueryInput::FieldedQuery {
                field: "test".into(),
                query: pdb::Query::ParseWithField {
                    query_string: "value".to_string(),
                    lenient: None,
                    conjunction_mode: None,
                    fuzzy_data: None,
                    synonyms: None,
                },
            }),
        };
        let zero_const_over_text = SearchQueryInput::ConstScore {
            query: Box::new(SearchQueryInput::WithIndex {
                oid: pgrx::pg_sys::Oid::INVALID,
                query: Box::new(SearchQueryInput::FieldedQuery {
                    field: "test".into(),
                    query: pdb::Query::ParseWithField {
                        query_string: "value".to_string(),
                        lenient: None,
                        conjunction_mode: None,
                        fuzzy_data: None,
                        synonyms: None,
                    },
                }),
            }),
            score: 0.0,
        };
        let zero_const_over_or = SearchQueryInput::ConstScore {
            query: Box::new(or.clone()),
            score: 0.0,
        };
        let zero_const_over_score_filter = SearchQueryInput::ConstScore {
            query: Box::new(score_filter.clone()),
            score: 0.0,
        };
        let or_of_zero_consts = SearchQueryInput::Boolean {
            must: vec![],
            should: vec![
                zero_const_over_filter.clone(),
                SearchQueryInput::WithIndex {
                    oid: pgrx::pg_sys::Oid::INVALID,
                    query: Box::new(zero_const_over_text.clone()),
                },
            ],
            must_not: vec![],
            minimum_should_match: None,
        };
        let or_with_one_scored_branch = SearchQueryInput::Boolean {
            must: vec![],
            should: vec![zero_const_over_filter.clone(), term_set.clone()],
            must_not: vec![],
            minimum_should_match: None,
        };

        let pg_expr =
            SearchQueryInput::postgres_expression(std::ptr::null_mut(), "expr".to_string());
        let and_pg_expr = SearchQueryInput::Boolean {
            must: vec![pg_expr.clone(), term.clone()],
            should: vec![],
            must_not: vec![],
            minimum_should_match: None,
        };

        assert!(SearchQueryInput::All.is_pushdown_filter(&no_filter));
        assert!(SearchQueryInput::Empty.is_pushdown_filter(&no_filter));
        assert!(SearchQueryInput::Null.is_pushdown_filter(&no_filter));
        assert!(pg_expr.is_pushdown_filter(&no_filter));
        assert!(and_pg_expr.is_pushdown_filter(&filter));
        assert!(!and_pg_expr.is_pushdown_filter(&no_filter));
        assert!(term_set.is_pushdown_filter(&no_filter));
        assert!(term.is_pushdown_filter(&filter));
        assert!(!term.is_pushdown_filter(&no_filter));
        assert!(and.is_pushdown_filter(&filter));
        assert!(!and.is_pushdown_filter(&no_filter));
        assert!(!or.is_pushdown_filter(&filter));
        assert!(or_of_zero_consts.is_pushdown_filter(&no_filter));
        assert!(!or_with_one_scored_branch.is_pushdown_filter(&no_filter));
        assert!(!score_filter.is_pushdown_filter(&filter));
        assert!(!not_score_filter.is_pushdown_filter(&filter));
        assert!(not_term.is_pushdown_filter(&filter));
        assert!(!not_term.is_pushdown_filter(&no_filter));
        assert!(explicit_term.is_pushdown_filter(&filter));
        assert!(!explicit_term.is_pushdown_filter(&no_filter));
        assert!(explicit_term_set.is_pushdown_filter(&no_filter));
        assert!(!explicit_or_of_filters.is_pushdown_filter(&no_filter));
        assert!(!explicit_text.is_pushdown_filter(&filter));
        assert!(!const_over_filter.is_pushdown_filter(&no_filter));
        assert!(zero_const_over_filter.is_pushdown_filter(&no_filter));
        assert!(zero_const_over_text.is_pushdown_filter(&no_filter));
        assert!(zero_const_over_or.is_pushdown_filter(&no_filter));
        assert!(!zero_const_over_score_filter.is_pushdown_filter(&filter));
        assert!(!const_over_text.is_pushdown_filter(&no_filter));
    }

    fn create_term_query() -> SearchQueryInput {
        let mut termset = std::collections::BTreeMap::new();
        termset.insert("test".into(), vec![PdbOwnedValue::Str("value".to_string())]);
        SearchQueryInput::TermSet {
            termset: Arc::new(termset),
        }
    }

    fn create_match_query() -> SearchQueryInput {
        SearchQueryInput::FieldedQuery {
            field: "test".into(),
            query: pdb::Query::Match {
                value: "value".to_string(),
                tokenizer: None,
                distance: None,
                transposition_cost_one: None,
                prefix: None,
                conjunction_mode: None,
                synonyms: None,
            },
        }
    }

    fn create_regex_query() -> SearchQueryInput {
        SearchQueryInput::FieldedQuery {
            field: "test".into(),
            query: pdb::Query::Regex {
                pattern: "charg.*".into(),
            },
        }
    }

    fn create_fuzzy_query() -> SearchQueryInput {
        SearchQueryInput::FieldedQuery {
            field: "test".into(),
            query: pdb::Query::FuzzyTerm {
                value: "value".into(),
                distance: Some(1),
                transposition_cost_one: None,
                prefix: None,
            },
        }
    }

    fn conjunction(must: Vec<SearchQueryInput>) -> SearchQueryInput {
        SearchQueryInput::Boolean {
            must,
            should: vec![],
            must_not: vec![],
            minimum_should_match: None,
        }
    }

    fn boolean(
        must: Vec<SearchQueryInput>,
        should: Vec<SearchQueryInput>,
        minimum_should_match: Option<i64>,
    ) -> SearchQueryInput {
        SearchQueryInput::Boolean {
            must,
            should,
            must_not: vec![],
            minimum_should_match,
        }
    }

    #[pg_test]
    fn test_selectivity_heuristic_ignores_optional_should_clauses() {
        // Beside a `must`, a `should` is optional: it adds score and keeps no row out, so the
        // estimate is the `must` alone.
        let optional = boolean(vec![create_regex_query()], vec![create_fuzzy_query()], None);
        assert_eq!(optional.selectivity_heuristic(), crate::REGEX_SELECTIVITY);

        // Asking for one of them makes it required, so now it narrows.
        let required = boolean(
            vec![create_regex_query()],
            vec![create_fuzzy_query()],
            Some(1),
        );
        assert_eq!(
            required.selectivity_heuristic(),
            crate::REGEX_SELECTIVITY * crate::FUZZY_LOW_SELECTIVITY
        );

        // On its own a `should` is required, the same default Tantivy applies.
        let alone = boolean(vec![], vec![create_regex_query()], None);
        assert_eq!(alone.selectivity_heuristic(), crate::REGEX_SELECTIVITY);
    }

    #[pg_test]
    fn test_selectivity_heuristic_reads_should_group_as_a_union() {
        // `minimum_should_match` of two still reads as a union. Counting the matches would
        // report fewer rows, and too few rows is what leaves a scan looking too cheap to split.
        let two_of_two = boolean(
            vec![],
            vec![create_regex_query(), create_fuzzy_query()],
            Some(2),
        );
        assert_eq!(
            two_of_two.selectivity_heuristic(),
            crate::REGEX_SELECTIVITY.max(crate::FUZZY_LOW_SELECTIVITY)
        );
    }

    #[pg_test]
    fn test_selectivity_heuristic_ignores_unestimatable_conjuncts() {
        // A term set has no heuristic of its own, so it must leave the regex estimate alone
        // rather than scale it down by the unknown sentinel.
        let regex_only = create_regex_query().selectivity_heuristic();
        assert_eq!(regex_only, crate::REGEX_SELECTIVITY);

        let with_unknown =
            conjunction(vec![create_regex_query(), create_term_query()]).selectivity_heuristic();
        assert_eq!(with_unknown, crate::REGEX_SELECTIVITY);

        // More of them still cannot move it.
        let with_two_unknowns = conjunction(vec![
            create_regex_query(),
            create_term_query(),
            create_match_query(),
        ])
        .selectivity_heuristic();
        assert_eq!(with_two_unknowns, crate::REGEX_SELECTIVITY);
    }

    #[pg_test]
    fn test_selectivity_heuristic_multiplies_estimatable_conjuncts() {
        let both = conjunction(vec![create_regex_query(), create_fuzzy_query()]);
        assert_eq!(
            both.selectivity_heuristic(),
            crate::REGEX_SELECTIVITY * crate::FUZZY_LOW_SELECTIVITY
        );
    }

    #[pg_test]
    fn test_selectivity_heuristic_falls_back_when_nothing_is_estimatable() {
        let unknown_only = conjunction(vec![create_term_query(), create_match_query()]);
        assert_eq!(
            unknown_only.selectivity_heuristic(),
            crate::UNKNOWN_SELECTIVITY
        );
    }

    #[pg_test]
    fn test_is_full_scan_query_base_cases() {
        // All query is a full scan
        assert!(SearchQueryInput::All.is_full_scan_query());

        // Empty query is not a full scan
        assert!(!SearchQueryInput::Empty.is_full_scan_query());

        // Null matches no row, so it is not a full scan
        assert!(!SearchQueryInput::Null.is_full_scan_query());

        // Uninitialized is not a full scan
        assert!(!SearchQueryInput::Uninitialized.is_full_scan_query());

        // Term queries are not full scans
        assert!(!create_term_query().is_full_scan_query());

        // Match queries are not full scans
        assert!(!create_match_query().is_full_scan_query());

        // Exists queries are not full scans
        assert!(
            !SearchQueryInput::FieldedQuery {
                field: "test".into(),
                query: pdb::Query::Exists,
            }
            .is_full_scan_query()
        );
    }

    #[pg_test]
    fn test_is_full_scan_query_boolean_must_only() {
        // Single Must clause with All → full scan
        assert!(
            SearchQueryInput::Boolean {
                must: vec![SearchQueryInput::All],
                should: vec![],
                must_not: vec![],
                minimum_should_match: None,
            }
            .is_full_scan_query()
        );

        // Multiple Must clauses with all All → full scan
        assert!(
            SearchQueryInput::Boolean {
                must: vec![SearchQueryInput::All, SearchQueryInput::All],
                should: vec![],
                must_not: vec![],
                minimum_should_match: None,
            }
            .is_full_scan_query()
        );

        // Must clause with All and term → not full scan (not all Must are full scan)
        assert!(
            !SearchQueryInput::Boolean {
                must: vec![SearchQueryInput::All, create_term_query()],
                should: vec![],
                must_not: vec![],
                minimum_should_match: None,
            }
            .is_full_scan_query()
        );

        // Must clause with only term → not full scan
        assert!(
            !SearchQueryInput::Boolean {
                must: vec![create_term_query()],
                should: vec![],
                must_not: vec![],
                minimum_should_match: None,
            }
            .is_full_scan_query()
        );
    }

    #[pg_test]
    fn test_is_full_scan_query_boolean_should_only() {
        // Should clause with All → full scan
        assert!(
            SearchQueryInput::Boolean {
                must: vec![],
                should: vec![SearchQueryInput::All],
                must_not: vec![],
                minimum_should_match: None,
            }
            .is_full_scan_query()
        );

        // Should clause with All and term → full scan (any Should is full scan)
        assert!(
            SearchQueryInput::Boolean {
                must: vec![],
                should: vec![SearchQueryInput::All, create_term_query()],
                must_not: vec![],
                minimum_should_match: None,
            }
            .is_full_scan_query()
        );

        // Should clause with only term → not full scan
        assert!(
            !SearchQueryInput::Boolean {
                must: vec![],
                should: vec![create_term_query()],
                must_not: vec![],
                minimum_should_match: None,
            }
            .is_full_scan_query()
        );

        // Empty Should clause → not full scan
        assert!(
            !SearchQueryInput::Boolean {
                must: vec![],
                should: vec![],
                must_not: vec![],
                minimum_should_match: None,
            }
            .is_full_scan_query()
        );
    }

    #[pg_test]
    fn test_is_full_scan_query_boolean_must_not() {
        // Must with All, MustNot with term → not full scan (MustNot excludes docs)
        assert!(
            !SearchQueryInput::Boolean {
                must: vec![SearchQueryInput::All],
                should: vec![],
                must_not: vec![create_term_query()],
                minimum_should_match: None,
            }
            .is_full_scan_query()
        );

        // Must with All, MustNot with Empty → full scan (MustNot excludes nothing)
        assert!(
            SearchQueryInput::Boolean {
                must: vec![SearchQueryInput::All],
                should: vec![],
                must_not: vec![SearchQueryInput::Empty],
                minimum_should_match: None,
            }
            .is_full_scan_query()
        );

        // Must with All, MustNot with multiple Empty → full scan
        assert!(
            SearchQueryInput::Boolean {
                must: vec![SearchQueryInput::All],
                should: vec![],
                must_not: vec![SearchQueryInput::Empty, SearchQueryInput::Empty],
                minimum_should_match: None,
            }
            .is_full_scan_query()
        );

        // Must with All, MustNot with Empty and term → not full scan (one MustNot excludes docs)
        assert!(
            !SearchQueryInput::Boolean {
                must: vec![SearchQueryInput::All],
                should: vec![],
                must_not: vec![SearchQueryInput::Empty, create_term_query()],
                minimum_should_match: None,
            }
            .is_full_scan_query()
        );

        // Must with All, MustNot with Null → not full scan (NOT NULL matches nothing)
        assert!(
            !SearchQueryInput::Boolean {
                must: vec![SearchQueryInput::All],
                should: vec![],
                must_not: vec![SearchQueryInput::Null],
                minimum_should_match: None,
            }
            .is_full_scan_query()
        );
    }

    #[pg_test]
    fn test_is_full_scan_query_boolean_mixed() {
        // Must with All, Should with term → full scan (Must satisfies "at least one")
        assert!(
            SearchQueryInput::Boolean {
                must: vec![SearchQueryInput::All],
                should: vec![create_term_query()],
                must_not: vec![],
                minimum_should_match: None,
            }
            .is_full_scan_query()
        );

        // Must with term, Should with All → not full scan (not all Must are full scan)
        assert!(
            !SearchQueryInput::Boolean {
                must: vec![create_term_query()],
                should: vec![SearchQueryInput::All],
                must_not: vec![],
                minimum_should_match: None,
            }
            .is_full_scan_query()
        );
    }

    #[pg_test]
    fn test_is_full_scan_query_disjunction_max() {
        // DisjunctionMax with All → full scan
        assert!(
            SearchQueryInput::DisjunctionMax {
                disjuncts: vec![SearchQueryInput::All],
                tie_breaker: None,
            }
            .is_full_scan_query()
        );

        // DisjunctionMax with All and term → full scan (any disjunct is full scan)
        assert!(
            SearchQueryInput::DisjunctionMax {
                disjuncts: vec![SearchQueryInput::All, create_term_query()],
                tie_breaker: None,
            }
            .is_full_scan_query()
        );

        // DisjunctionMax with only terms → not full scan
        assert!(
            !SearchQueryInput::DisjunctionMax {
                disjuncts: vec![create_term_query(), create_match_query()],
                tie_breaker: None,
            }
            .is_full_scan_query()
        );
    }

    #[pg_test]
    fn test_is_match_all_looks_through_index_wrappers() {
        let with_index = |query| SearchQueryInput::WithIndex {
            oid: 12345.into(),
            query: Box::new(query),
        };
        assert!(SearchQueryInput::All.is_match_all());
        assert!(with_index(SearchQueryInput::All).is_match_all());
        assert!(!with_index(create_term_query()).is_match_all());
        assert!(
            !with_index(conjunction(vec![
                SearchQueryInput::All,
                create_term_query()
            ]))
            .is_match_all()
        );
        assert!(!conjunction(vec![SearchQueryInput::All, create_match_query()]).is_match_all());
    }

    #[pg_test]
    fn test_is_full_scan_query_wrapper_queries() {
        // WithIndex wrapping All → full scan
        assert!(
            SearchQueryInput::WithIndex {
                oid: 12345.into(),
                query: Box::new(SearchQueryInput::All),
            }
            .is_full_scan_query()
        );

        // WithIndex wrapping term → not full scan
        assert!(
            !SearchQueryInput::WithIndex {
                oid: 12345.into(),
                query: Box::new(create_term_query()),
            }
            .is_full_scan_query()
        );

        // Boost wrapping All → full scan
        assert!(
            SearchQueryInput::Boost {
                query: Box::new(SearchQueryInput::All),
                factor: 2.0,
            }
            .is_full_scan_query()
        );

        // ConstScore wrapping All → full scan
        assert!(
            SearchQueryInput::ConstScore {
                query: Box::new(SearchQueryInput::All),
                score: 1.0,
            }
            .is_full_scan_query()
        );

        // ScoreFilter with All → full scan
        assert!(
            SearchQueryInput::ScoreFilter {
                bounds: vec![],
                query: Some(Box::new(SearchQueryInput::All)),
            }
            .is_full_scan_query()
        );

        // ScoreFilter without query → not full scan
        assert!(
            !SearchQueryInput::ScoreFilter {
                bounds: vec![],
                query: None,
            }
            .is_full_scan_query()
        );

        // HeapFilter with All → full scan
        assert!(
            SearchQueryInput::HeapFilter {
                indexed_query: Box::new(SearchQueryInput::All),
                always_filters: vec![],
                recheck_filters: vec![],
                uses_tid_bitmap: false,
                bitmap_consumer_id: None,
                bitmap_cell: None,
            }
            .is_full_scan_query()
        );
    }

    #[pg_test]
    fn test_is_full_scan_query_nested_queries() {
        // Nested Boolean with All deep inside Should
        assert!(
            SearchQueryInput::Boolean {
                must: vec![],
                should: vec![SearchQueryInput::Boolean {
                    must: vec![SearchQueryInput::All],
                    should: vec![],
                    must_not: vec![],
                    minimum_should_match: None,
                }],
                must_not: vec![],
                minimum_should_match: None,
            }
            .is_full_scan_query()
        );

        // Nested WithIndex(Boolean(All))
        assert!(
            SearchQueryInput::WithIndex {
                oid: 12345.into(),
                query: Box::new(SearchQueryInput::Boolean {
                    must: vec![SearchQueryInput::All],
                    should: vec![],
                    must_not: vec![],
                    minimum_should_match: None,
                }),
            }
            .is_full_scan_query()
        );

        // Complex nesting that should not be full scan
        assert!(
            !SearchQueryInput::Boolean {
                must: vec![SearchQueryInput::Boolean {
                    must: vec![SearchQueryInput::All, create_term_query()], // Not all Must are full scan
                    should: vec![],
                    must_not: vec![],
                    minimum_should_match: None,
                }],
                should: vec![],
                must_not: vec![],
                minimum_should_match: None,
            }
            .is_full_scan_query()
        );
    }

    #[pg_test]
    fn read_only_and_mutable_visitors_follow_the_same_nodes_in_the_same_order() {
        let query = SearchQueryInput::Boolean {
            must: vec![SearchQueryInput::Boost {
                query: Box::new(SearchQueryInput::All),
                factor: 2.0,
            }],
            should: vec![SearchQueryInput::ScoreFilter {
                bounds: vec![],
                query: Some(Box::new(SearchQueryInput::ConstScore {
                    query: Box::new(SearchQueryInput::Empty),
                    score: 1.0,
                })),
            }],
            must_not: vec![SearchQueryInput::DisjunctionMax {
                disjuncts: vec![SearchQueryInput::WithIndex {
                    oid: 42.into(),
                    query: Box::new(SearchQueryInput::HeapFilter {
                        indexed_query: Box::new(SearchQueryInput::Parse {
                            query_string: "term".into(),
                            lenient: None,
                            conjunction_mode: None,
                        }),
                        always_filters: vec![],
                        recheck_filters: vec![],
                        uses_tid_bitmap: false,
                        bitmap_consumer_id: None,
                        bitmap_cell: None,
                    }),
                }],
                tie_breaker: None,
            }],
            minimum_should_match: None,
        };

        let mut read_only_order = Vec::new();
        query.visit_ref(&mut |node| {
            read_only_order.push(std::mem::discriminant(node));
        });

        let mut mutable_query = query.clone();
        let mut mutable_order = Vec::new();
        mutable_query.visit(&mut |node| {
            mutable_order.push(std::mem::discriminant(node));
        });

        assert_eq!(read_only_order.len(), 10);
        assert_eq!(read_only_order, mutable_order);
        assert_eq!(query, mutable_query);
    }

    #[pg_test]
    fn check_range_bounds_keeps_bounds_at_the_maximum() {
        use super::{PgBuiltInOids, PgOid, check_range_bounds};
        use std::ops::Bound::{Excluded, Included};

        let int8 = PgOid::BuiltIn(PgBuiltInOids::INT8OID);
        for (lower, upper) in [
            (
                Excluded(PdbOwnedValue::I64(i64::MAX)),
                Included(PdbOwnedValue::I64(i64::MAX)),
            ),
            (
                Excluded(PdbOwnedValue::U64(u64::MAX)),
                Included(PdbOwnedValue::U64(u64::MAX)),
            ),
        ] {
            assert_eq!(
                check_range_bounds(int8, lower.clone(), upper.clone(), None).unwrap(),
                (lower, upper)
            );
        }
    }

    #[pg_test]
    fn value_to_term_rejects_u64_beyond_i64_field() {
        use super::value_to_term;
        use tantivy::schema::{Field, FieldType, NumericOptions};

        let field = Field::from_field_id(0);
        let field_type = FieldType::I64(NumericOptions::default());
        let term = |value| value_to_term(field, &value, &field_type, None, None, None);
        assert_eq!(
            term(PdbOwnedValue::U64(i64::MAX as u64)).unwrap(),
            Some(tantivy::Term::from_field_i64(field, i64::MAX))
        );
        assert!(term(PdbOwnedValue::U64(1 << 63)).is_err());
    }

    #[pg_test]
    fn term_set_reads_legacy_format_and_writes_grouped_format() {
        use pgrx::IntoDatum;

        // Every legacy entry shape: a map, a map with `is_datetime`, and the positional form.
        let legacy = serde_json::json!({
            "term_set": {
                "terms": [
                    {"field": "a", "value": "x"},
                    {"field": "b", "value": 1, "is_datetime": false},
                    ["a", "y", false],
                ]
            }
        });
        let parsed: SearchQueryInput = serde_json::from_value(legacy).unwrap();
        let SearchQueryInput::TermSet { termset } = &parsed else {
            panic!("expected a term set, got {parsed:?}");
        };
        assert_eq!(termset.len(), 2);
        assert_eq!(
            termset[&"a".into()],
            vec![
                PdbOwnedValue::Str("x".to_string()),
                PdbOwnedValue::Str("y".to_string())
            ]
        );
        assert_eq!(termset[&"b".into()], vec![PdbOwnedValue::U64(1)]);

        // Serialization writes the grouped format, which also reads back.
        let single = create_term_query();
        let written = serde_json::to_value(&single).unwrap();
        assert_eq!(
            written,
            serde_json::json!({"term_set": {"termset": {"test": ["value"]}}})
        );
        assert_eq!(
            serde_json::from_value::<SearchQueryInput>(written).unwrap(),
            single
        );

        // The CBOR datum round-trips.
        let datum = parsed.clone().into_datum().unwrap();
        let decoded = unsafe { SearchQueryInput::from_datum(datum, false) }.unwrap();
        assert_eq!(decoded, parsed);
    }

    // `PdbOwnedValue`'s serde reaches Postgres's date functions, so these can't be plain tests.
    #[pg_test]
    fn non_finite_floats_survive_json() {
        use crate::postgres::pdb_owned_value::PDB_FLOAT_TAG;

        for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let json = serde_json::to_string(&PdbOwnedValue::F64(value)).unwrap();
            assert!(json.contains(PDB_FLOAT_TAG), "not tagged: {json}");
            let PdbOwnedValue::F64(decoded) = serde_json::from_str(&json).unwrap() else {
                panic!("did not decode as a float: {json}");
            };
            assert_eq!(decoded.to_bits(), value.to_bits());
        }
    }

    #[pg_test]
    fn finite_floats_stay_plain_json_numbers() {
        assert_eq!(
            serde_json::to_string(&PdbOwnedValue::F64(1.5)).unwrap(),
            "1.5"
        );
    }

    #[pg_test]
    fn float_tag_only_decodes_non_finite_values() {
        use crate::postgres::pdb_owned_value::PDB_FLOAT_TAG;

        for text in ["1.5", "not a float"] {
            let value: PdbOwnedValue =
                serde_json::from_value(serde_json::json!({ PDB_FLOAT_TAG: text })).unwrap();
            assert!(matches!(value, PdbOwnedValue::Object(_)), "{value:?}");
        }
    }
}
