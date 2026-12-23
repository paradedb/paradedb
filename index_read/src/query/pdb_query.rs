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
#![allow(rustdoc::private_intra_doc_links)]

use crate::api::version::{Version, VersionInfo};
use crate::api::{FieldName, HashSet};
use crate::gucs;
use crate::index::synonym_index::{
    expand_each_with_index, expand_each_with_rules, open_synonym_index, rule_tokenizer,
};
use crate::postgres::catalog::OidExt;
use crate::postgres::columnar_remedy::UnreadableField;
use crate::postgres::datetime::PostgresDateTime;
use crate::postgres::index::{is_partitioned_index, leaf_partition_indexes};
use crate::postgres::pdb_owned_value::PdbOwnedValue;
use crate::postgres::rel::PgSearchRelation;
use crate::postgres::types::{is_datetime_type, parse_json_dynamic_timestamp};
use crate::query::estimate::RangeQueryWithEstimate;
use crate::query::more_like_this::MoreLikeThisQueryBuilder;
use crate::query::numeric::{
    clamp_int_bounds, convert_term_for_field, convert_value_for_field,
    convert_value_for_range_field, is_outside_int_domain, map_bound, numeric_bound_to_bytes,
    string_to_f64, string_to_i64, string_to_json_numeric, uuid_bound_to_bytes,
};
use crate::query::pdb_query::pdb::{FuzzyData, ScoreAdjustStyle, SlopData};
use crate::query::proximity::ProximityClause;
use crate::query::proximity::query::ProximityQuery;
use crate::query::range::{Comparison, RangeField};
use crate::query::range_set::RangeSetQuery;
use crate::query::{
    QueryError, Remedy, SearchQueryInput, check_range_bounds, coerce_bound_to_field_type,
    value_to_term,
};
use crate::schema::{
    FieldSource, IndexRecordOption, JsonDynamicLeaf, SearchField, SearchFieldQueryExt,
    SearchFieldType, SearchIndexSchema, uuid_bytes_to_term, uuid_term_to_bytes,
};
use anyhow::Context;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use pgrx::AnyNumeric;
use pgrx::PgOid;
use pgrx::pg_sys::{self, BuiltinOid};
use pgrx::{InOutFuncs, StringInfo, pg_schema};
use serde_json::Value;
use std::collections::Bound;
use std::ffi::CStr;
use tantivy::query::{
    AllQuery, BooleanQuery, BoostQuery, BoundsRange, ConstScoreQuery, DisjunctionMaxQuery,
    EmptyQuery, ExistsQuery, FastFieldRangeQuery, FuzzyTermQuery, Occur, PhrasePrefixQuery,
    PhraseQuery, Query as TantivyQuery, Query, QueryParser, QueryParserError, RangeQuery,
    RegexPhraseQuery, RegexQuery, SynonymQuery, TermQuery, TermSetQuery,
};
use tantivy::query_grammar::{self, UserInputAst, UserInputBound, UserInputLeaf, UserInputLiteral};
use tantivy::schema::{Field, FieldType, Type};
use tantivy::synonyms::{Expansion, expansion_query};
use tantivy::tokenizer::TextAnalyzer;
use tantivy::{Searcher, Term};
use tantivy_common::json_path_writer::JSON_END_OF_PATH;
use tokenizers::SearchTokenizer;

use super::dot_path_to_facet;

pub fn to_search_query_input(field: FieldName, query: pdb::Query) -> SearchQueryInput {
    match query {
        pdb::Query::ScoreAdjusted { query, score } => {
            SearchQueryInput::score_adjusted(to_search_query_input(field, *query), score)
        }
        query => SearchQueryInput::FieldedQuery { field, query },
    }
}

pub fn to_search_query_input_unfielded(query: pdb::Query) -> SearchQueryInput {
    SearchQueryInput::from_unfielded(query)
}

#[pg_schema]
pub mod pdb {
    use crate::postgres::pdb_owned_value::PdbOwnedValue;
    use crate::query::more_like_this::MoreLikeThisOptions;
    use crate::query::proximity::{ProximityClause, ProximityDistance};
    use crate::query::range::{deserialize_bound, serialize_bound};
    use pgrx::{PostgresType, pg_sys};
    use serde::{Deserialize, Serialize};
    use std::collections::Bound;
    use std::fmt::{Display, Formatter};

    /// Reads a `Proximity` query, also in the `{left, distance, right}` form that releases before
    /// `{clause}` stored.
    fn deserialize_proximity<'de, D>(deserializer: D) -> Result<ProximityClause, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct Shape {
            clause: Option<ProximityClause>,
            left: Option<ProximityClause>,
            distance: Option<ProximityDistance>,
            right: Option<ProximityClause>,
        }

        let shape = Shape::deserialize(deserializer)?;
        match (shape.clause, shape.left, shape.distance, shape.right) {
            (Some(clause), None, None, None) => Ok(clause),
            (None, Some(left), Some(distance), Some(right)) => Ok(ProximityClause::Proximity {
                left: Box::new(left),
                distance,
                right: Box::new(right),
            }),
            _ => Err(serde::de::Error::custom(
                "a proximity query has either `clause`, or `left`, `distance` and `right`",
            )),
        }
    }

    #[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
    #[serde(rename_all = "snake_case")]
    pub struct FuzzyData {
        pub distance: u8,
        pub prefix: bool,
        pub transposition_cost_one: bool,
    }

    impl Display for FuzzyData {
        #[rustfmt::skip]
        fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
            write!(
                f,
                "{},{},{}",
                self.distance,
                if self.prefix { "t" } else { "f" },
                if self.transposition_cost_one { "t" } else { "f" }
            )
        }
    }

    impl From<i32> for FuzzyData {
        fn from(value: i32) -> Self {
            let distance = (value >> 2) as u8;
            let prefix = (value & 2) != 0;
            let transposition_cost_one = (value & 1) != 0;
            FuzzyData {
                distance,
                prefix,
                transposition_cost_one,
            }
        }
    }

    impl From<FuzzyData> for i32 {
        fn from(data: FuzzyData) -> Self {
            ((data.distance as i32) << 2)
                | ((data.prefix as i32) << 1)
                | (data.transposition_cost_one as i32)
        }
    }

    #[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
    #[serde(rename_all = "snake_case")]
    pub struct SlopData {
        pub slop: u32,
    }

    impl Display for SlopData {
        #[rustfmt::skip]
        fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
            write!(
                f,
                "{}",
                self.slop,
            )
        }
    }

    impl From<i32> for SlopData {
        fn from(value: i32) -> Self {
            SlopData { slop: value as u32 }
        }
    }

    impl From<SlopData> for i32 {
        fn from(data: SlopData) -> Self {
            data.slop as i32
        }
    }

    #[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
    pub enum ScoreAdjustStyle {
        Boost(tantivy::Score),
        Const(tantivy::Score),
    }

    #[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
    pub struct ValueRange {
        #[serde(
            serialize_with = "serialize_bound",
            deserialize_with = "deserialize_bound"
        )]
        pub lower_bound: Bound<PdbOwnedValue>,
        #[serde(
            serialize_with = "serialize_bound",
            deserialize_with = "deserialize_bound"
        )]
        pub upper_bound: Bound<PdbOwnedValue>,
    }

    /// Where a query reads its synonym rules.
    #[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
    #[serde(untagged)]
    pub enum SynonymRules {
        /// A synonym index that holds the rules that a `pdb.expand` subquery reads.
        Index(pg_sys::Oid),
        /// The rules that a `pdb.expand` subquery read.
        Rules(Vec<String>),
    }

    #[derive(Debug, PostgresType, Deserialize, Serialize, Clone, PartialEq)]
    #[inoutfuncs]
    #[serde(rename_all = "snake_case")]
    pub enum Query {
        All,
        Empty,
        MoreLikeThis {
            key_value: PdbOwnedValue,
            fields: Option<Vec<String>>,
            #[serde(flatten)]
            options: MoreLikeThisOptions,
        },
        MoreLikeThisDocument {
            document: Vec<(String, PdbOwnedValue)>,
            #[serde(flatten)]
            options: MoreLikeThisOptions,
        },

        /// This is instantiated in places where a string literal is used
        /// as the right-hand-side of one of our operators.  For example, in
        ///
        /// ```sql
        /// SELECT * FROM t WHERE f @@@ 'some string'
        /// ```
        ///
        /// This variant is constructed first, then the "SUPPORT" function for our various operators
        /// will rewrite it to the [`Query`] variant that is correct for its usage.
        ///
        /// For example, the `===` operator will rewrite it to a [`Query::Term`] and `@@@` to
        /// a [`Query::ParseWithField`].
        UnclassifiedString {
            string: String,
            #[serde(skip_serializing_if = "Option::is_none")]
            fuzzy_data: Option<FuzzyData>,
            #[serde(skip_serializing_if = "Option::is_none")]
            slop_data: Option<SlopData>,
            /// The rules that a `pdb.expand` subquery gives to the query.
            #[serde(skip_serializing_if = "Option::is_none")]
            synonyms: Option<SynonymRules>,
        },
        /// This is instantiated in places where a text array is used
        /// as the right-hand-side of one of our operators.  For example, in
        ///
        /// ```sql
        /// SELECT * FROM t WHERE f @@@ ARRAY['some', 'terms']
        /// ```
        ///
        /// This variant is constructed first, then the "SUPPORT" function for our various operators
        /// will rewrite it to the [`Query`] variant that is correct for its usage.
        ///
        /// For example, the `===` operator will rewrite it to a [`Query::TermSet`] and `|||` to
        /// a [`Query::MatchArray`]. The `@@@` operator does not take an array.
        UnclassifiedArray {
            array: Vec<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            fuzzy_data: Option<FuzzyData>,
            #[serde(skip_serializing_if = "Option::is_none")]
            slop_data: Option<SlopData>,
        },
        ScoreAdjusted {
            query: Box<Query>,
            score: Option<ScoreAdjustStyle>,
        },
        Exists,
        FastFieldRangeWeight {
            #[serde(
                serialize_with = "serialize_bound",
                deserialize_with = "deserialize_bound"
            )]
            lower_bound: Bound<u64>,
            #[serde(
                serialize_with = "serialize_bound",
                deserialize_with = "deserialize_bound"
            )]
            upper_bound: Bound<u64>,
        },
        FuzzyTerm {
            value: String,
            distance: Option<u8>,
            transposition_cost_one: Option<bool>,
            prefix: Option<bool>,
        },
        Match {
            value: String,
            tokenizer: Option<serde_json::Value>,
            distance: Option<u8>,
            transposition_cost_one: Option<bool>,
            prefix: Option<bool>,
            conjunction_mode: Option<bool>,
            /// The rules that expand the tokens of `value`.
            #[serde(skip_serializing_if = "Option::is_none")]
            synonyms: Option<SynonymRules>,
        },
        MatchArray {
            tokens: Vec<String>,
            distance: Option<u8>,
            transposition_cost_one: Option<bool>,
            prefix: Option<bool>,
            conjunction_mode: Option<bool>,
        },
        Parse {
            query_string: String,
            lenient: Option<bool>,
            conjunction_mode: Option<bool>,
        },
        ParseWithField {
            query_string: String,
            lenient: Option<bool>,
            conjunction_mode: Option<bool>,
            #[serde(skip_serializing_if = "Option::is_none")]
            fuzzy_data: Option<FuzzyData>,
            /// The rules that expand the terms and phrases of `query_string`.
            #[serde(skip_serializing_if = "Option::is_none")]
            synonyms: Option<SynonymRules>,
        },
        Phrase {
            phrases: Vec<String>,
            slop: Option<u32>,
        },
        PhraseArray {
            tokens: Vec<String>,
            slop: Option<u32>,
        },
        PhrasePrefix {
            phrases: Vec<String>,
            max_expansions: Option<u32>,
        },
        #[serde(deserialize_with = "deserialize_proximity")]
        Proximity {
            clause: ProximityClause,
        },
        TokenizedPhrase {
            phrase: String,
            slop: Option<u32>,
            /// The rules that expand the tokens of `phrase`.
            #[serde(skip_serializing_if = "Option::is_none")]
            synonyms: Option<SynonymRules>,
        },
        Range {
            #[serde(
                serialize_with = "serialize_bound",
                deserialize_with = "deserialize_bound"
            )]
            lower_bound: Bound<PdbOwnedValue>,
            #[serde(
                serialize_with = "serialize_bound",
                deserialize_with = "deserialize_bound"
            )]
            upper_bound: Bound<PdbOwnedValue>,
        },
        RangeSet {
            ranges: Vec<ValueRange>,
        },
        /// Internal range form used for partition bounds. Unlike `Range`, its bounds are already
        /// in stored form, so `into_tantivy_query` skips value conversion.
        StoredRange {
            #[serde(
                serialize_with = "serialize_bound",
                deserialize_with = "deserialize_bound"
            )]
            lower_bound: Bound<PdbOwnedValue>,
            #[serde(
                serialize_with = "serialize_bound",
                deserialize_with = "deserialize_bound"
            )]
            upper_bound: Bound<PdbOwnedValue>,
        },
        RangeContains {
            #[serde(
                serialize_with = "serialize_bound",
                deserialize_with = "deserialize_bound"
            )]
            lower_bound: Bound<PdbOwnedValue>,
            #[serde(
                serialize_with = "serialize_bound",
                deserialize_with = "deserialize_bound"
            )]
            upper_bound: Bound<PdbOwnedValue>,
        },
        RangeIntersects {
            #[serde(
                serialize_with = "serialize_bound",
                deserialize_with = "deserialize_bound"
            )]
            lower_bound: Bound<PdbOwnedValue>,
            #[serde(
                serialize_with = "serialize_bound",
                deserialize_with = "deserialize_bound"
            )]
            upper_bound: Bound<PdbOwnedValue>,
        },
        RangeTerm {
            value: PdbOwnedValue,
        },
        RangeWithin {
            #[serde(
                serialize_with = "serialize_bound",
                deserialize_with = "deserialize_bound"
            )]
            lower_bound: Bound<PdbOwnedValue>,
            #[serde(
                serialize_with = "serialize_bound",
                deserialize_with = "deserialize_bound"
            )]
            upper_bound: Bound<PdbOwnedValue>,
        },
        Regex {
            pattern: String,
        },
        RegexPhrase {
            regexes: Vec<String>,
            slop: Option<u32>,
            max_expansions: Option<u32>,
        },
        Term {
            value: PdbOwnedValue,
        },
        TermSet {
            terms: Vec<PdbOwnedValue>,
        },
    }
}

impl pdb::Query {
    pub fn unclassified_string(s: &str) -> pdb::Query {
        pdb::Query::UnclassifiedString {
            string: s.to_string(),
            fuzzy_data: None,
            slop_data: None,
            synonyms: None,
        }
    }

    /// The string of a query that [`Self::unclassified_string`] made, with nothing added since.
    pub fn plain_string(&self) -> Option<&str> {
        match self {
            pdb::Query::UnclassifiedString {
                string,
                fuzzy_data: None,
                slop_data: None,
                synonyms: None,
            } => Some(string),
            _ => None,
        }
    }

    pub fn unclassified_string_with_fuzz(s: &str, fuzz: FuzzyData) -> pdb::Query {
        pdb::Query::UnclassifiedString {
            string: s.to_string(),
            fuzzy_data: Some(fuzz),
            slop_data: None,
            synonyms: None,
        }
    }

    pub fn unclassified_string_with_slop(s: &str, slop: SlopData) -> pdb::Query {
        pdb::Query::UnclassifiedString {
            string: s.to_string(),
            fuzzy_data: None,
            slop_data: Some(slop),
            synonyms: None,
        }
    }

    pub fn apply_fuzzy_data(&mut self, new_fuzzy_data: Option<FuzzyData>) {
        if new_fuzzy_data.is_none() {
            return;
        }
        let new_fuzzy_data = new_fuzzy_data.unwrap();
        match self {
            pdb::Query::UnclassifiedString { fuzzy_data, .. } => {
                *fuzzy_data = Some(new_fuzzy_data);
            }
            pdb::Query::UnclassifiedArray { fuzzy_data, .. } => {
                *fuzzy_data = Some(new_fuzzy_data);
            }

            pdb::Query::Term {
                value: PdbOwnedValue::Str(value),
            } => {
                *self = pdb::Query::FuzzyTerm {
                    value: value.to_string(),
                    distance: Some(new_fuzzy_data.distance),
                    transposition_cost_one: Some(new_fuzzy_data.transposition_cost_one),
                    prefix: Some(new_fuzzy_data.prefix),
                }
            }

            pdb::Query::TermSet { terms } => {
                // must convert to an OR'd set of FuzzyTerms
                let mut fuzzy_terms = Vec::with_capacity(terms.len());
                for term in terms {
                    let PdbOwnedValue::Str(term) = term else {
                        continue;
                    };
                    fuzzy_terms.push(term.clone());
                }

                *self = pdb::Query::MatchArray {
                    tokens: fuzzy_terms,
                    distance: Some(new_fuzzy_data.distance),
                    transposition_cost_one: Some(new_fuzzy_data.transposition_cost_one),
                    prefix: Some(new_fuzzy_data.prefix),
                    conjunction_mode: Some(false),
                }
            }

            pdb::Query::FuzzyTerm {
                distance,
                transposition_cost_one,
                prefix,
                ..
            } => {
                *distance = Some(new_fuzzy_data.distance);
                *transposition_cost_one = Some(new_fuzzy_data.transposition_cost_one);
                *prefix = Some(new_fuzzy_data.prefix);
            }

            pdb::Query::Match {
                distance,
                transposition_cost_one,
                prefix,
                ..
            }
            | pdb::Query::MatchArray {
                distance,
                transposition_cost_one,
                prefix,
                ..
            } => {
                *distance = Some(new_fuzzy_data.distance);
                *transposition_cost_one = Some(new_fuzzy_data.transposition_cost_one);
                *prefix = Some(new_fuzzy_data.prefix);
            }

            pdb::Query::ParseWithField { fuzzy_data, .. } => *fuzzy_data = Some(new_fuzzy_data),

            pdb::Query::ScoreAdjusted { query, .. } => {
                query.apply_fuzzy_data(Some(new_fuzzy_data));
            }

            _ => panic!("query type is not compatible with fuzzy"),
        }
    }

    pub fn apply_slop_data(&mut self, new_slop_data: Option<SlopData>) {
        if new_slop_data.is_none() {
            return;
        }
        let new_slop_data = new_slop_data.unwrap();
        match self {
            pdb::Query::UnclassifiedString { slop_data, .. } => {
                *slop_data = Some(new_slop_data);
            }
            pdb::Query::UnclassifiedArray { slop_data, .. } => {
                *slop_data = Some(new_slop_data);
            }
            pdb::Query::Phrase { slop, .. } => *slop = Some(new_slop_data.slop),

            pdb::Query::PhraseArray { slop, .. } => *slop = Some(new_slop_data.slop),

            pdb::Query::TokenizedPhrase { slop, .. } => *slop = Some(new_slop_data.slop),

            _ => panic!("query type is not compatible with slop"),
        }
    }

    pub fn into_tantivy_query<QueryParserCtor: Fn() -> QueryParser>(
        self,
        field: FieldName,
        schema: &SearchIndexSchema,
        index_created_by_version: Option<Version>,
        parser: &QueryParserCtor,
        searcher: &Searcher,
        index_oid: pgrx::pg_sys::Oid,
    ) -> anyhow::Result<Box<dyn TantivyQuery>> {
        if self.matches_term_text()
            && schema
                .search_field(field.root())
                .is_some_and(|search_field| search_field.is_uuid_bytes())
        {
            return Err(QueryError::uuid_has_no_text(schema, &field.root()).into());
        }

        let query: Box<dyn TantivyQuery> = match self {
            pdb::Query::All => Box::new(AllQuery),
            pdb::Query::Empty => Box::new(EmptyQuery),
            pdb::Query::MoreLikeThis {
                key_value,
                fields,
                options,
            } => match MoreLikeThisQueryBuilder::new(options, index_created_by_version)
                .with_field_value(field, key_value, fields, index_oid)?
            {
                Some(query) => Box::new(query),
                None => Box::new(EmptyQuery),
            },
            pdb::Query::MoreLikeThisDocument { document, options } => Box::new(
                MoreLikeThisQueryBuilder::new(options, index_created_by_version)
                    .with_named_document(document, schema)?,
            ),

            pdb::Query::UnclassifiedString { .. } => {
                // this would indicate a problem with the various operator SUPPORT functions failing
                // to convert the UnclassifiedString into the pdb::Query variant they require
                unreachable!(
                    "pdb::Query::UnclassifiedString cannot be converted into a TantivyQuery"
                )
            }
            pdb::Query::UnclassifiedArray { .. } => {
                // this would indicate a problem with the various operator SUPPORT functions failing
                // to convert the UnclassifiedArray into the pdb::Query variant they require
                unreachable!(
                    "pdb::Query::UnclassifiedArray cannot be converted into a TantivyQuery"
                )
            }
            pdb::Query::Exists => Box::new(exists(field, searcher, index_oid)?),
            pdb::Query::ScoreAdjusted { query, score } => {
                let query = query.into_tantivy_query(
                    field,
                    schema,
                    index_created_by_version,
                    parser,
                    searcher,
                    index_oid,
                )?;
                match score.expect("score adjustment value should have been set") {
                    ScoreAdjustStyle::Boost(boost) => Box::new(BoostQuery::new(query, boost)),
                    ScoreAdjustStyle::Const(score) => Box::new(ConstScoreQuery::new(query, score)),
                }
            }
            pdb::Query::FastFieldRangeWeight {
                lower_bound,
                upper_bound,
            } => Box::new(fast_field_range_weight(
                &field,
                schema,
                lower_bound,
                upper_bound,
            )),
            pdb::Query::FuzzyTerm {
                value,
                distance,
                transposition_cost_one,
                prefix,
            } => fuzzy_term(
                &field,
                schema,
                index_created_by_version,
                value,
                distance,
                transposition_cost_one,
                prefix,
            )?,
            pdb::Query::Match {
                value,
                tokenizer,
                distance,
                transposition_cost_one,
                prefix,
                conjunction_mode,
                synonyms,
            } => match_query(
                &field,
                schema,
                index_created_by_version,
                searcher,
                &value,
                tokenizer,
                distance,
                transposition_cost_one,
                prefix,
                conjunction_mode,
                synonyms,
            )?,
            pdb::Query::MatchArray {
                tokens: value,
                distance,
                transposition_cost_one,
                prefix,
                conjunction_mode,
            } => match_array_query(
                &field,
                schema,
                index_created_by_version,
                value,
                distance,
                transposition_cost_one,
                prefix,
                conjunction_mode,
            )?,
            pdb::Query::Parse {
                query_string,
                lenient,
                conjunction_mode,
            } => parse(
                parser,
                schema,
                index_created_by_version,
                query_string,
                lenient,
                conjunction_mode,
            )?,
            pdb::Query::ParseWithField {
                query_string,
                lenient,
                conjunction_mode,
                fuzzy_data,
                synonyms,
            } => parse_with_field(
                &field,
                parser,
                schema,
                index_created_by_version,
                searcher,
                query_string,
                lenient,
                conjunction_mode,
                fuzzy_data,
                synonyms,
            )?,

            pdb::Query::Phrase { phrases, slop } => phrase(
                &field,
                schema,
                index_created_by_version,
                searcher,
                phrases,
                slop,
            )?,
            pdb::Query::PhraseArray { tokens, slop } => {
                phrase_array(&field, schema, index_created_by_version, tokens, slop)?
            }

            pdb::Query::PhrasePrefix {
                phrases,
                max_expansions,
            } => phrase_prefix(
                &field,
                schema,
                index_created_by_version,
                phrases,
                max_expansions,
            )?,
            pdb::Query::Proximity { clause } => proximity(&field, schema, clause)?,
            pdb::Query::TokenizedPhrase {
                phrase,
                slop,
                synonyms,
            } => tokenized_phrase(
                &field,
                schema,
                index_created_by_version,
                searcher,
                &phrase,
                slop,
                synonyms,
            )?,
            pdb::Query::Range {
                lower_bound,
                upper_bound,
            } => range(
                &field,
                schema,
                index_created_by_version,
                lower_bound,
                upper_bound,
            )?,
            pdb::Query::RangeSet { ranges } => {
                range_set(&field, schema, index_created_by_version, ranges)?
            }
            pdb::Query::StoredRange {
                lower_bound,
                upper_bound,
            } => stored_range(
                &field,
                schema,
                index_created_by_version,
                lower_bound,
                upper_bound,
            )?,
            pdb::Query::RangeContains {
                lower_bound,
                upper_bound,
            } => Box::new(range_contains(
                &field,
                schema,
                index_created_by_version,
                lower_bound,
                upper_bound,
            )?),
            pdb::Query::RangeIntersects {
                lower_bound,
                upper_bound,
            } => range_intersects(
                &field,
                schema,
                index_created_by_version,
                lower_bound,
                upper_bound,
            )?,
            pdb::Query::RangeTerm { value } => {
                range_term(&field, schema, index_created_by_version, &value)?
            }
            pdb::Query::RangeWithin {
                lower_bound,
                upper_bound,
            } => range_within(
                &field,
                schema,
                index_created_by_version,
                lower_bound,
                upper_bound,
            )?,
            pdb::Query::Regex { pattern } => Box::new(regex(&field, schema, &pattern)?),
            pdb::Query::RegexPhrase {
                regexes,
                slop,
                max_expansions,
            } => Box::new(regex_phrase(&field, schema, regexes, slop, max_expansions)?),
            pdb::Query::Term { value } => term(field, schema, index_created_by_version, &value)?,
            pdb::Query::TermSet { terms } => {
                Box::new(term_set(field, schema, index_created_by_version, terms)?)
            }
        };

        Ok(query)
    }

    fn matches_term_text(&self) -> bool {
        match self {
            pdb::Query::FuzzyTerm { .. }
            | pdb::Query::Match { .. }
            | pdb::Query::MatchArray { .. }
            | pdb::Query::Phrase { .. }
            | pdb::Query::PhraseArray { .. }
            | pdb::Query::PhrasePrefix { .. }
            | pdb::Query::Proximity { .. }
            | pdb::Query::TokenizedPhrase { .. }
            | pdb::Query::Regex { .. }
            | pdb::Query::RegexPhrase { .. } => true,
            pdb::Query::ParseWithField {
                fuzzy_data,
                synonyms,
                ..
            } => fuzzy_data.is_some() || synonyms.is_some(),
            _ => false,
        }
    }

    pub fn need_scores(&self) -> bool {
        match self {
            pdb::Query::MoreLikeThis { .. } | pdb::Query::MoreLikeThisDocument { .. } => true,
            pdb::Query::ScoreAdjusted { query, .. } => query.need_scores(),
            _ => false,
        }
    }

    /// [`SearchQueryInput::is_pushdown_filter`] for one field's query: a term counts only on a
    /// field `term_is_filter` accepts, a score adjustment never does, and the remaining forms
    /// count when their score is constant (ranges, exists, term sets).
    ///
    /// [`SearchQueryInput::is_pushdown_filter`]: crate::query::SearchQueryInput::is_pushdown_filter
    pub fn is_pushdown_filter(
        &self,
        field: &FieldName,
        term_is_filter: &dyn Fn(&FieldName) -> bool,
    ) -> bool {
        match self {
            pdb::Query::Term { .. } => term_is_filter(field),
            _ => self.is_constant_score(),
        }
    }

    pub fn is_constant_score(&self) -> bool {
        match self {
            pdb::Query::All
            | pdb::Query::Empty
            | pdb::Query::Exists
            | pdb::Query::FastFieldRangeWeight { .. }
            | pdb::Query::Range { .. }
            | pdb::Query::RangeContains { .. }
            | pdb::Query::RangeIntersects { .. }
            | pdb::Query::RangeSet { .. }
            | pdb::Query::RangeTerm { .. }
            | pdb::Query::RangeWithin { .. }
            | pdb::Query::Regex { .. }
            | pdb::Query::StoredRange { .. }
            | pdb::Query::TermSet { .. } => true,
            pdb::Query::ScoreAdjusted { query, score } => match score {
                Some(ScoreAdjustStyle::Const(_)) => true,
                _ => query.is_constant_score(),
            },
            pdb::Query::MoreLikeThis { .. }
            | pdb::Query::MoreLikeThisDocument { .. }
            | pdb::Query::UnclassifiedString { .. }
            | pdb::Query::UnclassifiedArray { .. }
            | pdb::Query::FuzzyTerm { .. }
            | pdb::Query::Match { .. }
            | pdb::Query::MatchArray { .. }
            | pdb::Query::Parse { .. }
            | pdb::Query::ParseWithField { .. }
            | pdb::Query::Phrase { .. }
            | pdb::Query::PhraseArray { .. }
            | pdb::Query::PhrasePrefix { .. }
            | pdb::Query::Proximity { .. }
            | pdb::Query::TokenizedPhrase { .. }
            | pdb::Query::RegexPhrase { .. }
            | pdb::Query::Term { .. } => false,
        }
    }

    pub fn estimate_max_score(&self) -> f64 {
        match self {
            pdb::Query::ScoreAdjusted { query, score } => match score {
                Some(ScoreAdjustStyle::Boost(b)) => {
                    (*b as f64).max(0.0) * query.estimate_max_score()
                }
                Some(ScoreAdjustStyle::Const(c)) => (*c as f64).max(0.0),
                None => query.estimate_max_score(),
            },
            _ => 1.0,
        }
    }

    pub fn needs_tokenizer(&self) -> bool {
        match self {
            pdb::Query::All
            | pdb::Query::Empty
            | pdb::Query::Exists
            | pdb::Query::Term { .. }
            | pdb::Query::TermSet { .. }
            | pdb::Query::FuzzyTerm { .. }
            | pdb::Query::Range { .. }
            | pdb::Query::StoredRange { .. }
            | pdb::Query::RangeContains { .. }
            | pdb::Query::RangeIntersects { .. }
            | pdb::Query::RangeSet { .. }
            | pdb::Query::RangeTerm { .. }
            | pdb::Query::RangeWithin { .. }
            | pdb::Query::FastFieldRangeWeight { .. }
            | pdb::Query::Regex { .. }
            | pdb::Query::RegexPhrase { .. }
            | pdb::Query::PhrasePrefix { .. }
            | pdb::Query::Proximity { .. }
            | pdb::Query::MatchArray { .. }
            | pdb::Query::PhraseArray { .. } => false,

            pdb::Query::MoreLikeThis { .. }
            | pdb::Query::MoreLikeThisDocument { .. }
            | pdb::Query::Parse { .. }
            | pdb::Query::ParseWithField { .. }
            | pdb::Query::Match { .. }
            | pdb::Query::Phrase { .. }
            | pdb::Query::TokenizedPhrase { .. }
            | pdb::Query::UnclassifiedString { .. }
            | pdb::Query::UnclassifiedArray { .. } => true,

            pdb::Query::ScoreAdjusted { query, .. } => query.needs_tokenizer(),
        }
    }

    /// Returns `true` if constructing a Tantivy Scorer for this query type is expensive.
    /// Fuzzy and regex queries require building DFAs/automata and scanning the term
    /// dictionary during scorer construction, which can be too costly for planner selectivity
    /// estimation.
    ///
    /// Range queries are intentionally excluded: range queries on numeric fast fields are
    /// cheap to score, and their selectivity is highly data-dependent making heuristics
    /// unreliable. Inaccurate heuristics for them cause plan regressions (e.g. wrong join
    /// strategies, wrong append methods).
    pub fn is_expensive_to_estimate(&self) -> bool {
        match self {
            pdb::Query::FuzzyTerm { .. }
            | pdb::Query::Regex { .. }
            | pdb::Query::MoreLikeThis { .. }
            | pdb::Query::MoreLikeThisDocument { .. }
            | pdb::Query::RegexPhrase { .. } => true,

            // A match builds one fuzzy automaton per token, but only for a non-zero distance.
            pdb::Query::Match { distance, .. } | pdb::Query::MatchArray { distance, .. } => {
                distance.is_some_and(|distance| distance > 0)
            }

            pdb::Query::ParseWithField { fuzzy_data, .. } => fuzzy_data.is_some(),

            // A regex clause scans the term dictionary, like a regex query does. A regex that only
            // excludes is expanded for the estimate, up to its `max_expansions` terms, since the
            // regex heuristic would say nothing about the include it narrows.
            pdb::Query::Proximity { clause } => clause.matches_regex(),

            pdb::Query::ScoreAdjusted { query, .. } => query.is_expensive_to_estimate(),

            _ => false,
        }
    }

    /// Returns a heuristic selectivity for this query type, avoiding expensive scorer construction.
    pub fn selectivity_heuristic(&self) -> f64 {
        self.estimated_selectivity()
            .unwrap_or(crate::UNKNOWN_SELECTIVITY)
    }

    /// The heuristic selectivity, or `None` for the leaves we have no heuristic for. See
    /// [`crate::query::SearchQueryInput::estimated_selectivity`] for why the two are distinct.
    pub fn estimated_selectivity(&self) -> Option<f64> {
        use crate::{FUZZY_HIGH_SELECTIVITY, FUZZY_LOW_SELECTIVITY, REGEX_SELECTIVITY};

        let fuzzy_selectivity = |distance: u8| {
            if distance <= 1 {
                FUZZY_LOW_SELECTIVITY
            } else {
                FUZZY_HIGH_SELECTIVITY
            }
        };

        match self {
            pdb::Query::MoreLikeThis { .. } | pdb::Query::MoreLikeThisDocument { .. } => {
                Some(crate::MORE_LIKE_THIS_SELECTIVITY)
            }
            pdb::Query::FuzzyTerm { distance, .. } => {
                Some(fuzzy_selectivity(distance.unwrap_or(1)))
            }

            pdb::Query::Match {
                distance: Some(distance),
                ..
            }
            | pdb::Query::MatchArray {
                distance: Some(distance),
                ..
            } if *distance > 0 => Some(fuzzy_selectivity(*distance)),

            pdb::Query::ParseWithField { .. } => Some(FUZZY_LOW_SELECTIVITY),

            pdb::Query::Regex { .. } | pdb::Query::RegexPhrase { .. } => Some(REGEX_SELECTIVITY),
            pdb::Query::Proximity { clause } if clause.matches_regex() => Some(REGEX_SELECTIVITY),

            pdb::Query::ScoreAdjusted { query, .. } => query.estimated_selectivity(),

            _ => None,
        }
    }
}

impl InOutFuncs for pdb::Query {
    fn input(input: &CStr) -> Self
    where
        Self: Sized,
    {
        if let Ok(from_json) = serde_json::from_slice::<pdb::Query>(input.to_bytes()) {
            from_json
        } else {
            // assume it's just a string and write it as a "match"
            pdb::Query::UnclassifiedString {
                string: input
                    .to_str()
                    .expect("input should be valid UTF8")
                    .to_string(),
                fuzzy_data: None,
                slop_data: None,
                synonyms: None,
            }
        }
    }

    fn output(&self, buffer: &mut StringInfo) {
        serde_json::to_writer(buffer, self).unwrap();
    }
}

fn proximity(
    field: &FieldName,
    schema: &SearchIndexSchema,
    clause: ProximityClause,
) -> anyhow::Result<Box<dyn Query>> {
    if clause.is_empty() {
        return Ok(Box::new(EmptyQuery));
    }

    let search_field = schema
        .search_field(field.root())
        .ok_or(QueryError::NonIndexedField(field.clone()))?
        .with_positions()?;

    Ok(Box::new(ProximityQuery::new(search_field.field(), clause)))
}

fn term_set(
    field: FieldName,
    schema: &SearchIndexSchema,
    index_created_by_version: Option<Version>,
    terms: Vec<PdbOwnedValue>,
) -> anyhow::Result<TermSetQuery> {
    crate::query::check_term_set_size(terms.len());
    let search_field = schema
        .search_field(&field)
        .expect("field should exist in schema");
    let field_type = search_field.field_entry().field_type();
    let tantivy_field = search_field.field();
    let search_field_type = search_field.field_type();

    let path = field.path();
    let json_leaf = search_field.json_path_leaf(path.as_deref());
    let mut converted_terms = Vec::with_capacity(terms.len());
    for value in terms {
        let value = if json_leaf.is_some() {
            value
        } else {
            match convert_term_for_field(value, &search_field_type, index_created_by_version)? {
                Some(value) => value,
                None => continue,
            }
        };
        if let Some(term) = value_to_term(
            tantivy_field,
            &value,
            field_type,
            path.as_deref(),
            json_leaf,
            index_created_by_version,
        )? {
            converted_terms.push(term);
        }
    }

    Ok(TermSetQuery::new(converted_terms)
        .with_exact_fast_field(search_field.exact_fast_field_for_term_set()))
}

fn term(
    field: FieldName,
    schema: &SearchIndexSchema,
    index_created_by_version: Option<Version>,
    value: &PdbOwnedValue,
) -> anyhow::Result<Box<dyn TantivyQuery>> {
    let record_option = IndexRecordOption::WithFreqs;
    let search_field = schema
        .search_field(field.root())
        .ok_or(QueryError::NonIndexedField(field.clone()))?;
    let field_type = search_field.field_entry().field_type();
    let search_field_type = search_field.field_type();

    // Convert value based on field type (handles NUMERIC scaling, JSON types, etc.). A
    // `pdb.json_dynamic` path is converted to its rule's type when the term is built instead.
    let value = if search_field
        .json_path_leaf(field.path().as_deref())
        .is_some()
    {
        value.clone()
    } else {
        match convert_term_for_field(value.clone(), &search_field_type, index_created_by_version)? {
            Some(value) => value,
            None => return Ok(Box::new(EmptyQuery)),
        }
    };

    let Some(term) = value_to_term(
        search_field.field(),
        &value,
        field_type,
        field.path().as_deref(),
        search_field.json_path_leaf(field.path().as_deref()),
        index_created_by_version,
    )?
    else {
        return Ok(Box::new(EmptyQuery));
    };

    Ok(Box::new(TermQuery::new(term, record_option.into())))
}

fn regex_phrase(
    field: &FieldName,
    schema: &SearchIndexSchema,
    regexes: Vec<String>,
    slop: Option<u32>,
    max_expansions: Option<u32>,
) -> anyhow::Result<RegexPhraseQuery> {
    let search_field = schema
        .search_field(field.root())
        .ok_or(QueryError::NonIndexedField(field.clone()))?
        .with_positions()?;

    let mut query = RegexPhraseQuery::new(search_field.field(), regexes);

    if let Some(slop) = slop {
        query.set_slop(slop)
    }
    if let Some(max_expansions) = max_expansions {
        query.set_max_expansions(max_expansions)
    }
    Ok(query)
}

fn regex(
    field: &FieldName,
    schema: &SearchIndexSchema,
    pattern: &str,
) -> anyhow::Result<RegexQuery> {
    let search_field = schema
        .search_field(field.root())
        .ok_or(QueryError::NonIndexedField(field.clone()))?;

    RegexQuery::from_pattern(pattern, search_field.field())
        .map_err(|err| QueryError::RegexError(err, pattern.to_string()).into())
}

/// Note: For JSON numeric fast field limitations, see documentation on [`range`].
fn range_within(
    field: &FieldName,
    schema: &SearchIndexSchema,
    index_created_by_version: Option<Version>,
    lower_bound: Bound<PdbOwnedValue>,
    upper_bound: Bound<PdbOwnedValue>,
) -> anyhow::Result<Box<dyn TantivyQuery>> {
    let search_field = schema
        .search_field(field.root())
        .ok_or(QueryError::NonIndexedField(field.clone()))?;
    let typeoid = search_field.field_type().typeoid();
    let (lower_bound, upper_bound) =
        check_range_bounds(typeoid, lower_bound, upper_bound, index_created_by_version)?;

    let range_field = RangeField::new(search_field.field());

    let mut satisfies_lower_bound: Vec<(Occur, Box<dyn TantivyQuery>)> = vec![];
    let mut satisfies_upper_bound: Vec<(Occur, Box<dyn TantivyQuery>)> = vec![];

    match lower_bound {
        Bound::Excluded(ref lower) => {
            satisfies_lower_bound.push((
                Occur::Must,
                Box::new(BooleanQuery::new(vec![(
                    Occur::Must,
                    Box::new(range_field.compare_lower_bound(
                        lower,
                        Comparison::GreaterThanOrEqual,
                        index_created_by_version,
                    )?),
                )])),
            ));
        }
        Bound::Included(ref lower) => satisfies_lower_bound.push((
            Occur::Must,
            (Box::new(BooleanQuery::new(vec![
                (
                    Occur::Should,
                    Box::new(BooleanQuery::new(vec![
                        (
                            Occur::Must,
                            Box::new(range_field.compare_lower_bound(
                                lower,
                                Comparison::GreaterThan,
                                index_created_by_version,
                            )?),
                        ),
                        (
                            Occur::Must,
                            Box::new(range_field.lower_bound_inclusive(false)?),
                        ),
                    ])),
                ),
                (
                    Occur::Should,
                    Box::new(BooleanQuery::new(vec![
                        (
                            Occur::Must,
                            Box::new(range_field.compare_lower_bound(
                                lower,
                                Comparison::GreaterThanOrEqual,
                                index_created_by_version,
                            )?),
                        ),
                        (
                            Occur::Must,
                            Box::new(range_field.lower_bound_inclusive(true)?),
                        ),
                    ])),
                ),
            ]))),
        )),
        _ => {}
    }

    match upper_bound {
        Bound::Excluded(ref upper) => {
            satisfies_upper_bound.push((
                Occur::Must,
                Box::new(BooleanQuery::new(vec![(
                    Occur::Must,
                    Box::new(range_field.compare_upper_bound(
                        upper,
                        Comparison::LessThanOrEqual,
                        index_created_by_version,
                    )?),
                )])),
            ));
        }
        Bound::Included(ref upper) => satisfies_upper_bound.push((
            Occur::Must,
            (Box::new(BooleanQuery::new(vec![
                (
                    Occur::Should,
                    Box::new(BooleanQuery::new(vec![
                        (
                            Occur::Must,
                            Box::new(range_field.compare_upper_bound(
                                upper,
                                Comparison::LessThan,
                                index_created_by_version,
                            )?),
                        ),
                        (
                            Occur::Must,
                            Box::new(range_field.upper_bound_inclusive(false)?),
                        ),
                    ])),
                ),
                (
                    Occur::Should,
                    Box::new(BooleanQuery::new(vec![
                        (
                            Occur::Must,
                            Box::new(range_field.compare_upper_bound(
                                upper,
                                Comparison::LessThanOrEqual,
                                index_created_by_version,
                            )?),
                        ),
                        (
                            Occur::Must,
                            Box::new(range_field.upper_bound_inclusive(true)?),
                        ),
                    ])),
                ),
            ]))),
        )),
        _ => {}
    }

    let satisfies_lower_bound = BooleanQuery::new(vec![
        (
            Occur::Should,
            Box::new(range_field.lower_bound_unbounded(true)?),
        ),
        (
            Occur::Should,
            Box::new(BooleanQuery::new(satisfies_lower_bound)),
        ),
    ]);

    let satisfies_upper_bound = BooleanQuery::new(vec![
        (
            Occur::Should,
            Box::new(range_field.upper_bound_unbounded(true)?),
        ),
        (
            Occur::Should,
            Box::new(BooleanQuery::new(satisfies_upper_bound)),
        ),
    ]);

    let is_empty = match (lower_bound, upper_bound) {
        (Bound::Included(lower), Bound::Excluded(upper)) => lower == upper,
        _ => false,
    };

    Ok(if is_empty {
        Box::new(range_field.exists()?)
    } else {
        Box::new(BooleanQuery::new(vec![
            (Occur::Must, Box::new(satisfies_lower_bound)),
            (Occur::Must, Box::new(satisfies_upper_bound)),
        ]))
    })
}

fn range_term(
    field: &FieldName,
    schema: &SearchIndexSchema,
    index_created_by_version: Option<Version>,
    value: &PdbOwnedValue,
) -> anyhow::Result<Box<dyn TantivyQuery>> {
    let search_field = schema
        .search_field(field.root())
        .ok_or(QueryError::NonIndexedField(field.clone()))?;

    // A number that no integer equals lies in no range of an integer range field.
    if is_outside_int_domain(value, &search_field.field_type()) {
        return Ok(Box::new(EmptyQuery));
    }

    // Convert numeric values to appropriate types based on range field type.
    // Range fields are indexed as JSON with specific element types:
    // - INT4RANGEOID, INT8RANGEOID: indexed as i32/i64 → convert to I64
    // - NUMRANGEOID: indexed as hex-encoded sortable bytes (see SortableDecimal) → convert to hex string
    // - Date/time ranges: handling is determined by examining the schema
    let value = convert_value_for_range_field(
        value.clone(),
        &search_field.field_type(),
        index_created_by_version,
    );

    let range_field = RangeField::new(search_field.field());

    let satisfies_lower_bound = BooleanQuery::new(vec![
        (
            Occur::Should,
            Box::new(range_field.lower_bound_unbounded(true)?),
        ),
        (
            Occur::Should,
            Box::new(BooleanQuery::new(vec![
                (
                    Occur::Should,
                    Box::new(BooleanQuery::new(vec![
                        (
                            Occur::Must,
                            Box::new(range_field.lower_bound_inclusive(true)?),
                        ),
                        (
                            Occur::Must,
                            Box::new(range_field.compare_lower_bound(
                                &value,
                                Comparison::GreaterThanOrEqual,
                                index_created_by_version,
                            )?),
                        ),
                    ])),
                ),
                (
                    Occur::Should,
                    Box::new(BooleanQuery::new(vec![
                        (
                            Occur::Must,
                            Box::new(range_field.lower_bound_inclusive(false)?),
                        ),
                        (
                            Occur::Must,
                            Box::new(range_field.compare_lower_bound(
                                &value,
                                Comparison::GreaterThan,
                                index_created_by_version,
                            )?),
                        ),
                    ])),
                ),
            ])),
        ),
    ]);

    let satisfies_upper_bound = BooleanQuery::new(vec![
        (
            Occur::Should,
            Box::new(range_field.upper_bound_unbounded(true)?),
        ),
        (
            Occur::Should,
            Box::new(BooleanQuery::new(vec![
                (
                    Occur::Should,
                    Box::new(BooleanQuery::new(vec![
                        (
                            Occur::Must,
                            Box::new(range_field.upper_bound_inclusive(true)?),
                        ),
                        (
                            Occur::Must,
                            Box::new(range_field.compare_upper_bound(
                                &value,
                                Comparison::LessThanOrEqual,
                                index_created_by_version,
                            )?),
                        ),
                    ])),
                ),
                (
                    Occur::Should,
                    Box::new(BooleanQuery::new(vec![
                        (
                            Occur::Must,
                            Box::new(range_field.upper_bound_inclusive(false)?),
                        ),
                        (
                            Occur::Must,
                            Box::new(range_field.compare_upper_bound(
                                &value,
                                Comparison::LessThan,
                                index_created_by_version,
                            )?),
                        ),
                    ])),
                ),
            ])),
        ),
    ]);

    Ok(Box::new(BooleanQuery::new(vec![
        (Occur::Must, Box::new(satisfies_lower_bound)),
        (Occur::Must, Box::new(satisfies_upper_bound)),
    ])))
}

fn range_intersects(
    field: &FieldName,
    schema: &SearchIndexSchema,
    index_created_by_version: Option<Version>,
    lower_bound: Bound<PdbOwnedValue>,
    upper_bound: Bound<PdbOwnedValue>,
) -> anyhow::Result<Box<dyn TantivyQuery>> {
    let search_field = schema
        .search_field(field.root())
        .ok_or(QueryError::NonIndexedField(field.clone()))?;
    let typeoid = search_field.field_type().typeoid();

    let (lower_bound, upper_bound) =
        check_range_bounds(typeoid, lower_bound, upper_bound, index_created_by_version)?;
    let range_field = RangeField::new(search_field.field());

    let mut satisfies_lower_bound: Vec<(Occur, Box<dyn TantivyQuery>)> = vec![];
    let mut satisfies_upper_bound: Vec<(Occur, Box<dyn TantivyQuery>)> = vec![];

    match lower_bound {
        Bound::Excluded(ref lower) => {
            satisfies_lower_bound.push((
                Occur::Must,
                Box::new(BooleanQuery::new(vec![(
                    Occur::Must,
                    Box::new(range_field.compare_upper_bound(
                        lower,
                        Comparison::LessThan,
                        index_created_by_version,
                    )?),
                )])),
            ));
        }
        Bound::Included(ref lower) => satisfies_lower_bound.push((
            Occur::Must,
            (Box::new(BooleanQuery::new(vec![
                (
                    Occur::Should,
                    Box::new(BooleanQuery::new(vec![
                        (
                            Occur::Must,
                            Box::new(range_field.compare_upper_bound(
                                lower,
                                Comparison::LessThanOrEqual,
                                index_created_by_version,
                            )?),
                        ),
                        (
                            Occur::Must,
                            Box::new(range_field.upper_bound_inclusive(true)?),
                        ),
                    ])),
                ),
                (
                    Occur::Should,
                    Box::new(BooleanQuery::new(vec![
                        (
                            Occur::Must,
                            Box::new(range_field.compare_upper_bound(
                                lower,
                                Comparison::LessThan,
                                index_created_by_version,
                            )?),
                        ),
                        (
                            Occur::Must,
                            Box::new(range_field.upper_bound_inclusive(false)?),
                        ),
                    ])),
                ),
            ]))),
        )),
        Bound::Unbounded => {
            satisfies_lower_bound.push((Occur::Should, Box::new(range_field.exists()?)))
        }
    }

    match upper_bound {
        Bound::Excluded(ref upper) => {
            satisfies_upper_bound.push((
                Occur::Must,
                Box::new(BooleanQuery::new(vec![(
                    Occur::Must,
                    Box::new(range_field.compare_lower_bound(
                        upper,
                        Comparison::GreaterThan,
                        index_created_by_version,
                    )?),
                )])),
            ));
        }
        Bound::Included(ref upper) => satisfies_upper_bound.push((
            Occur::Must,
            (Box::new(BooleanQuery::new(vec![
                (
                    Occur::Should,
                    Box::new(BooleanQuery::new(vec![
                        (
                            Occur::Must,
                            Box::new(range_field.compare_lower_bound(
                                upper,
                                Comparison::GreaterThanOrEqual,
                                index_created_by_version,
                            )?),
                        ),
                        (
                            Occur::Must,
                            Box::new(range_field.lower_bound_inclusive(true)?),
                        ),
                    ])),
                ),
                (
                    Occur::Should,
                    Box::new(BooleanQuery::new(vec![
                        (
                            Occur::Must,
                            Box::new(range_field.compare_lower_bound(
                                upper,
                                Comparison::GreaterThan,
                                index_created_by_version,
                            )?),
                        ),
                        (
                            Occur::Must,
                            Box::new(range_field.lower_bound_inclusive(false)?),
                        ),
                    ])),
                ),
            ]))),
        )),
        Bound::Unbounded => {
            satisfies_upper_bound.push((Occur::Should, Box::new(range_field.exists()?)))
        }
    }

    let satisfies_lower_bound = BooleanQuery::new(vec![
        (
            Occur::Should,
            Box::new(range_field.upper_bound_unbounded(true)?),
        ),
        (
            Occur::Should,
            Box::new(BooleanQuery::new(satisfies_lower_bound)),
        ),
    ]);

    let satisfies_upper_bound = BooleanQuery::new(vec![
        (
            Occur::Should,
            Box::new(range_field.lower_bound_unbounded(true)?),
        ),
        (
            Occur::Should,
            Box::new(BooleanQuery::new(satisfies_upper_bound)),
        ),
    ]);

    let is_empty = match (lower_bound, upper_bound) {
        (Bound::Included(lower), Bound::Excluded(upper)) => lower == upper,
        _ => false,
    };

    Ok(if is_empty {
        Box::new(EmptyQuery)
    } else {
        Box::new(BooleanQuery::new(vec![
            (Occur::Must, Box::new(satisfies_lower_bound)),
            (Occur::Must, Box::new(satisfies_upper_bound)),
            (Occur::Must, Box::new(range_field.empty(false)?)),
        ]))
    })
}

fn range_contains(
    field: &FieldName,
    schema: &SearchIndexSchema,
    index_created_by_version: Option<Version>,
    lower_bound: Bound<PdbOwnedValue>,
    upper_bound: Bound<PdbOwnedValue>,
) -> anyhow::Result<BooleanQuery> {
    let search_field = schema
        .search_field(field.root())
        .ok_or(QueryError::NonIndexedField(field.clone()))?;
    let typeoid = search_field.field_type().typeoid();
    let (lower_bound, upper_bound) =
        check_range_bounds(typeoid, lower_bound, upper_bound, index_created_by_version)?;
    let range_field = RangeField::new(search_field.field());

    let mut satisfies_lower_bound: Vec<(Occur, Box<dyn TantivyQuery>)> = vec![];
    let mut satisfies_upper_bound: Vec<(Occur, Box<dyn TantivyQuery>)> = vec![];

    match lower_bound {
        Bound::Included(lower) => {
            satisfies_lower_bound.push((
                Occur::Must,
                Box::new(BooleanQuery::new(vec![(
                    Occur::Must,
                    Box::new(range_field.compare_lower_bound(
                        &lower,
                        Comparison::LessThanOrEqual,
                        index_created_by_version,
                    )?),
                )])),
            ));
        }
        Bound::Excluded(lower) => satisfies_lower_bound.push((
            Occur::Must,
            (Box::new(BooleanQuery::new(vec![
                (
                    Occur::Should,
                    Box::new(BooleanQuery::new(vec![
                        (
                            Occur::Must,
                            Box::new(range_field.compare_lower_bound(
                                &lower,
                                Comparison::LessThan,
                                index_created_by_version,
                            )?),
                        ),
                        (
                            Occur::Must,
                            Box::new(range_field.lower_bound_inclusive(true)?),
                        ),
                    ])),
                ),
                (
                    Occur::Should,
                    Box::new(BooleanQuery::new(vec![
                        (
                            Occur::Must,
                            Box::new(range_field.compare_lower_bound(
                                &lower,
                                Comparison::LessThanOrEqual,
                                index_created_by_version,
                            )?),
                        ),
                        (
                            Occur::Must,
                            Box::new(range_field.lower_bound_inclusive(false)?),
                        ),
                    ])),
                ),
            ]))),
        )),
        _ => satisfies_lower_bound.push((Occur::Should, Box::new(range_field.exists()?))),
    }

    match upper_bound {
        Bound::Included(upper) => {
            satisfies_upper_bound.push((
                Occur::Must,
                Box::new(BooleanQuery::new(vec![(
                    Occur::Must,
                    Box::new(range_field.compare_upper_bound(
                        &upper,
                        Comparison::GreaterThanOrEqual,
                        index_created_by_version,
                    )?),
                )])),
            ));
        }
        Bound::Excluded(upper) => satisfies_upper_bound.push((
            Occur::Must,
            (Box::new(BooleanQuery::new(vec![
                (
                    Occur::Should,
                    Box::new(BooleanQuery::new(vec![
                        (
                            Occur::Must,
                            Box::new(range_field.compare_upper_bound(
                                &upper,
                                Comparison::GreaterThan,
                                index_created_by_version,
                            )?),
                        ),
                        (
                            Occur::Must,
                            Box::new(range_field.upper_bound_inclusive(true)?),
                        ),
                    ])),
                ),
                (
                    Occur::Should,
                    Box::new(BooleanQuery::new(vec![
                        (
                            Occur::Must,
                            Box::new(range_field.compare_upper_bound(
                                &upper,
                                Comparison::GreaterThanOrEqual,
                                index_created_by_version,
                            )?),
                        ),
                        (
                            Occur::Must,
                            Box::new(range_field.upper_bound_inclusive(false)?),
                        ),
                    ])),
                ),
            ]))),
        )),
        _ => satisfies_upper_bound.push((Occur::Should, Box::new(range_field.exists()?))),
    }

    let satisfies_lower_bound = BooleanQuery::new(vec![
        (Occur::Should, Box::new(range_field.empty(true)?)),
        (
            Occur::Should,
            Box::new(BooleanQuery::new(satisfies_lower_bound)),
        ),
    ]);

    let satisfies_upper_bound = BooleanQuery::new(vec![
        (Occur::Should, Box::new(range_field.empty(true)?)),
        (
            Occur::Should,
            Box::new(BooleanQuery::new(satisfies_upper_bound)),
        ),
    ]);

    Ok(BooleanQuery::new(vec![
        (Occur::Must, Box::new(satisfies_lower_bound)),
        (Occur::Must, Box::new(satisfies_upper_bound)),
    ]))
}

/// Canonicalize range endpoints into the storage-level scalar representation used by `range`.
/// Consumers such as segment pruning must call this helper rather than maintaining a second
/// field-specific conversion path.
pub fn canonicalize_range_bounds_for_field(
    search_field: &SearchField,
    index_created_by_version: Option<Version>,
    lower_bound: Bound<PdbOwnedValue>,
    upper_bound: Bound<PdbOwnedValue>,
) -> anyhow::Result<(Bound<PdbOwnedValue>, Bound<PdbOwnedValue>)> {
    let field_type = search_field.field_entry().field_type();
    let typeoid = search_field.field_type().typeoid();
    let search_field_type = search_field.field_type();

    // Handle NUMERIC field types with special storage strategies
    // Also handle string-encoded numeric values for JSON and other numeric fields
    let bounds = match search_field_type {
        SearchFieldType::NumericBytes(..) => {
            // Convert bounds to lexicographically sortable bytes
            let lower = numeric_bound_to_bytes(lower_bound, index_created_by_version)?;
            let upper = numeric_bound_to_bytes(upper_bound, index_created_by_version)?;
            (lower, upper)
        }
        SearchFieldType::UuidBytes(_) => (
            uuid_bound_to_bytes(lower_bound)?,
            uuid_bound_to_bytes(upper_bound)?,
        ),
        SearchFieldType::Json(_) => {
            // For JSON fields, convert string numeric values to appropriate JSON types.
            // A JSON path can also hold fractional values, so integer bounds keep their kind
            // rather than being canonicalized to the next integer.
            let lower = map_bound(lower_bound, string_to_json_numeric);
            let upper = map_bound(upper_bound, string_to_json_numeric);
            (lower, upper)
        }
        // Dates and times are stored in I64 fields, but they are not numbers
        SearchFieldType::I64(oid) if is_datetime_type(oid) => {
            let lower = map_bound(lower_bound, string_to_i64);
            let upper = map_bound(upper_bound, string_to_i64);
            check_range_bounds(typeoid, lower, upper, index_created_by_version)?
        }
        SearchFieldType::I64(_) | SearchFieldType::U64(_) | SearchFieldType::Numeric64(..) => {
            let (lower, upper) = clamp_int_bounds(&search_field_type, lower_bound, upper_bound)?;
            check_range_bounds(typeoid, lower, upper, index_created_by_version)?
        }
        SearchFieldType::F64(_) => {
            let lower = map_bound(lower_bound, string_to_f64);
            let upper = map_bound(upper_bound, string_to_f64);
            check_range_bounds(typeoid, lower, upper, index_created_by_version)?
        }
        _ => {
            // Standard path for other field types
            let lower_bound = coerce_bound_to_field_type(lower_bound, field_type);
            let upper_bound = coerce_bound_to_field_type(upper_bound, field_type);
            check_range_bounds(typeoid, lower_bound, upper_bound, index_created_by_version)?
        }
    };
    Ok(bounds)
}

/// Converts raw `I64` bounds on datetime fields into [`PdbOwnedValue::Date`] so range estimation
/// can compare them against `.stats` (`EmpiricalStats`) and `pg_statistic` datums, both of which
/// decode datetime values into `PdbOwnedValue::Date`.
fn lift_datetime_bound_for_estimate(
    search_field: &SearchField,
    bound: Bound<PdbOwnedValue>,
) -> Bound<PdbOwnedValue> {
    if !matches!(search_field.field_type(), SearchFieldType::I64(oid) if is_datetime_type(oid)) {
        return bound;
    }
    bound.map(|v| match v {
        PdbOwnedValue::I64(raw) => PostgresDateTime::try_from_raw(raw)
            .map(PdbOwnedValue::Date)
            .unwrap_or(PdbOwnedValue::I64(raw)),
        other => other,
    })
}

/// The bounds must already be in the field's stored form.
fn range_query_from_bounds(
    search_field: &SearchField,
    field: &FieldName,
    index_created_by_version: Option<Version>,
    lower_bound: Bound<PdbOwnedValue>,
    upper_bound: Bound<PdbOwnedValue>,
) -> anyhow::Result<Box<dyn TantivyQuery>> {
    let bounds = (
        lift_datetime_bound_for_estimate(search_field, lower_bound.clone()),
        lift_datetime_bound_for_estimate(search_field, upper_bound.clone()),
    );
    let field_path = field.path();
    let field_type = search_field.field_entry().field_type();
    if let FieldType::JsonObject(options) = field_type
        && !options.is_fast_for_path(field_path.as_deref().unwrap_or_default())
    {
        anyhow::bail!("Range queries require a columnar JSON path: '{field}'");
    }
    let json_leaf = search_field.json_path_leaf(field_path.as_deref());
    let to_term = |value| {
        value_to_term(
            search_field.field(),
            &value,
            field_type,
            field_path.as_deref(),
            json_leaf,
            index_created_by_version,
        )
    };
    let to_term_bound = |bound: Bound<PdbOwnedValue>| -> anyhow::Result<Option<Bound<Term>>> {
        Ok(match bound.map(to_term) {
            Bound::Included(term) => term?.map(Bound::Included),
            Bound::Excluded(term) => term?.map(Bound::Excluded),
            Bound::Unbounded => Some(Bound::Unbounded),
        })
    };
    let (Some(lower_bound), Some(upper_bound)) =
        (to_term_bound(lower_bound)?, to_term_bound(upper_bound)?)
    else {
        return Ok(Box::new(EmptyQuery));
    };

    let query = RangeQuery::new(lower_bound, upper_bound);
    if let FieldType::JsonObject(options) = field_type {
        query.validate_json_bounds(options)?;
    }
    Ok(Box::new(RangeQueryWithEstimate::new(
        Box::new(query),
        search_field.clone(),
        field_path,
        vec![bounds],
    )))
}

fn range_set(
    field: &FieldName,
    schema: &SearchIndexSchema,
    index_created_by_version: Option<Version>,
    ranges: Vec<pdb::ValueRange>,
) -> anyhow::Result<Box<dyn TantivyQuery>> {
    let search_field = schema
        .search_field(field.root())
        .ok_or(QueryError::NonIndexedField(field.clone()))?;
    if !search_field.supports_range_set() {
        return Err(QueryError::WrongFieldType(field.clone()).into());
    }
    let mut bounds = Vec::with_capacity(ranges.len());
    for range in ranges {
        let (lower, upper) = canonicalize_range_bounds_for_field(
            &search_field,
            index_created_by_version,
            range.lower_bound,
            range.upper_bound,
        )?;
        let range = BoundsRange::new(lower, upper).map_bound_res(|v| -> anyhow::Result<i64> {
            match v {
                PdbOwnedValue::I64(n) => Ok(*n),
                PdbOwnedValue::U64(n) => Ok(i64::try_from(*n)?),
                PdbOwnedValue::Date(date) => Ok(date.into_inner()),
                _ => anyhow::bail!("invalid range bound for `{field}`"),
            }
        })?;
        bounds.push((range.lower_bound, range.upper_bound));
    }
    let query = RangeSetQuery::new(search_field.field(), bounds);
    // PostgreSQL can't represent a timestamp one microsecond from either infinity.
    let bound = |n: i64, infinity| {
        if n.abs_diff(infinity) == 1 {
            Bound::Excluded(PdbOwnedValue::I64(infinity))
        } else {
            Bound::Included(PdbOwnedValue::I64(n))
        }
    };
    match query.ranges() {
        [] => return Ok(Box::new(EmptyQuery)),
        [(i64::MIN, i64::MAX)] => return Ok(Box::new(ExistsQuery::new(field.to_string(), false))),
        &[(lo, hi)] => {
            return range_query_from_bounds(
                &search_field,
                field,
                index_created_by_version,
                bound(lo, i64::MIN),
                bound(hi, i64::MAX),
            );
        }
        _ => {}
    }

    let estimate =
        |n, infinity| lift_datetime_bound_for_estimate(&search_field, bound(n, infinity));
    let estimate_ranges = query
        .ranges()
        .iter()
        .map(|&(lo, hi)| (estimate(lo, i64::MIN), estimate(hi, i64::MAX)))
        .collect();
    Ok(Box::new(RangeQueryWithEstimate::new(
        Box::new(query),
        search_field,
        None,
        estimate_ranges,
    )))
}

/// Creates a range query for the given field and bounds.
///
/// # JSON Numeric Range Queries and Fast Fields
///
/// For JSON fields, Tantivy requires fast fields for range queries (returns error otherwise).
/// Fast field storage has important limitations for JSON numeric values:
///
/// - Each JSON path gets ONE fast field column with ONE numeric type (I64, U64, or F64)
/// - Column type is determined at index time based on values stored:
///   - All integers that fit in i64 → I64 column
///   - All non-negative integers, some exceeding i64::MAX → U64 column
///   - Any float value OR mix of negative + large positive (≥ 2^63) → F64 column
/// - When column is F64, integers > 2^53 lose precision (e.g. 9007199254740993 → 9007199254740992.0)
///
/// At query time, Tantivy discovers the actual column type and converts query bounds accordingly
/// (see `search_on_json_numerical_field` in tantivy's range_query_fastfield.rs).
fn range(
    field: &FieldName,
    schema: &SearchIndexSchema,
    index_created_by_version: Option<Version>,
    lower_bound: Bound<PdbOwnedValue>,
    upper_bound: Bound<PdbOwnedValue>,
) -> anyhow::Result<Box<dyn TantivyQuery>> {
    let search_field = schema
        .search_field(field.root())
        .ok_or(QueryError::NonIndexedField(field.clone()))?;
    let typeoid = search_field.field_type().typeoid().value();
    let (lower_bound, upper_bound) = match search_field.json_path_leaf(field.path().as_deref()) {
        Some(JsonDynamicLeaf::I64 | JsonDynamicLeaf::U64)
            if lower_bound == Bound::Unbounded && upper_bound == Bound::Unbounded =>
        {
            return Ok(Box::new(ExistsQuery::for_field(
                field.to_string(),
                schema.tantivy_schema(),
            )?));
        }
        Some(JsonDynamicLeaf::I64) => {
            clamp_int_bounds(&SearchFieldType::I64(typeoid), lower_bound, upper_bound)?
        }
        Some(JsonDynamicLeaf::U64) => {
            clamp_int_bounds(&SearchFieldType::U64(typeoid), lower_bound, upper_bound)?
        }
        Some(_) => (lower_bound, upper_bound),
        None => canonicalize_range_bounds_for_field(
            &search_field,
            index_created_by_version,
            lower_bound,
            upper_bound,
        )?,
    };

    range_query_from_bounds(
        &search_field,
        field,
        index_created_by_version,
        lower_bound,
        upper_bound,
    )
}

/// Builds the Tantivy query for the internal [`pdb::Query::StoredRange`] representation.
/// Its bounds must already match the field's stored type, so this skips the user-input conversion
/// performed by [`range`].
fn stored_range(
    field: &FieldName,
    schema: &SearchIndexSchema,
    index_created_by_version: Option<Version>,
    lower_bound: Bound<PdbOwnedValue>,
    upper_bound: Bound<PdbOwnedValue>,
) -> anyhow::Result<Box<dyn TantivyQuery>> {
    let search_field = schema
        .search_field(field.root())
        .ok_or(QueryError::NonIndexedField(field.clone()))?;

    range_query_from_bounds(
        &search_field,
        field,
        index_created_by_version,
        lower_bound,
        upper_bound,
    )
}

/// The `search_tokenizer` of the field, or else of the index.
fn search_tokenizer_option(
    search_field: &SearchField,
    schema: &SearchIndexSchema,
) -> Option<SearchTokenizer> {
    search_field
        .field_config()
        .search_tokenizer()
        .cloned()
        .or_else(|| schema.index_search_tokenizer())
}

/// The analyzer for query text on `field`. A `pdb.json_dynamic` text rule's tokenizer wins on
/// the paths it matches, like it does at index time.
fn resolve_search_tokenizer(
    search_field: &SearchField,
    field: &FieldName,
    schema: &SearchIndexSchema,
    searcher: &Searcher,
) -> anyhow::Result<tantivy::tokenizer::TextAnalyzer> {
    if let Some(tokenizer) = search_field
        .json_path_leaf(field.path().as_deref())
        .and_then(|leaf| leaf.tokenizer())
    {
        return Ok(tokenizer
            .to_tantivy_tokenizer()
            .expect("a json_dynamic rule tokenizer should be a valid tantivy tokenizer"));
    }
    if let Some(st) = search_tokenizer_option(search_field, schema) {
        return Ok(st
            .to_tantivy_tokenizer()
            .expect("search_tokenizer should be a valid tantivy tokenizer"));
    }
    Ok(searcher.index().tokenizer_for_field(search_field.field())?)
}

fn tokenized_phrase(
    field: &FieldName,
    schema: &SearchIndexSchema,
    index_created_by_version: Option<Version>,
    searcher: &Searcher,
    phrase: &str,
    slop: Option<u32>,
    synonyms: Option<pdb::SynonymRules>,
) -> anyhow::Result<Box<dyn TantivyQuery>> {
    let search_field = schema
        .search_field(field.root())
        .ok_or(QueryError::NonIndexedField(field.clone()))?
        .with_phrase_positions(false)?;

    let mut analyzer = resolve_search_tokenizer(&search_field, field, schema, searcher)?;
    let mut tokens = Vec::new();
    // A token that the tokenizer removes, such as a stop word, leaves a gap in the positions.
    let mut offsets = Vec::new();
    {
        let mut stream = analyzer.token_stream(phrase);
        while stream.advance() {
            offsets.push(stream.token().position);
            tokens.push(stream.token().text.clone());
        }
    }
    if tokens.is_empty() {
        return Ok(Box::new(EmptyQuery));
    }

    let variants = match synonyms {
        Some(rules) => {
            let expansions =
                expand_tokens(&rules, &search_field, schema, None, &mut analyzer, &tokens)?;
            check_phrase_positions(
                field,
                &search_field,
                || Ok(query_tokenizer(&search_field, schema)),
                &expansions,
            )?;
            phrase_variants(&offsets, &expansions)
        }
        None => vec![offsets.into_iter().zip(tokens).collect()],
    };
    let needs_positions = variants.iter().any(|terms| terms.len() > 1);
    let search_field = search_field.with_phrase_positions(needs_positions)?;
    let field_type = search_field.field_entry().field_type();
    let path = field.path();
    phrases_query(variants, slop.unwrap_or(0), |token| {
        value_to_term(
            search_field.field(),
            &PdbOwnedValue::Str(token),
            field_type,
            path.as_deref(),
            search_field.json_path_leaf(path.as_deref()),
            index_created_by_version,
        )
    })
}

/// The query that matches any of `variants`, the phrases that one typed phrase expands to.
fn phrases_query(
    variants: Vec<Vec<(usize, String)>>,
    slop: u32,
    term: impl Fn(String) -> anyhow::Result<Option<Term>>,
) -> anyhow::Result<Box<dyn TantivyQuery>> {
    let mut term_variants = Vec::with_capacity(variants.len());
    'variants: for variant in variants {
        let mut terms = Vec::with_capacity(variant.len());
        for (offset, token) in variant {
            let Some(term) = term(token)? else {
                continue 'variants;
            };
            terms.push((offset, term));
        }
        term_variants.push(terms);
    }
    let variant_query = |mut terms: Vec<(usize, Term)>| -> Box<dyn TantivyQuery> {
        if terms.len() == 1 {
            return Box::new(TermQuery::new(
                terms.remove(0).1,
                IndexRecordOption::WithFreqs.into(),
            ));
        }
        Box::new(PhraseQuery::new_with_offset_and_slop(terms, slop))
    };
    Ok(match term_variants.len() {
        0 => Box::new(EmptyQuery),
        1 => variant_query(term_variants.remove(0)),
        // A match scores the alternatives of one word as one term, and so does a phrase of one word.
        _ if term_variants.iter().all(|terms| terms.len() == 1) => Box::new(SynonymQuery::new(
            term_variants
                .into_iter()
                .flatten()
                .map(|(_, term)| term)
                .collect(),
        )),
        _ => Box::new(DisjunctionMaxQuery::new(
            term_variants.into_iter().map(variant_query).collect(),
        )),
    })
}

/// One phrase for each choice of an alternative for every run, since a `PhraseQuery` has one term
/// at a position. The choices multiply, so `synonyms_max_alternatives` caps the phrases too.
fn phrase_variants(offsets: &[usize], expansions: &[Expansion]) -> Vec<Vec<(usize, String)>> {
    let max_variants = gucs::synonyms_max_alternatives();
    // An alternative can have more or fewer tokens than its run, so each phrase has its own shift
    // of the offsets that come after.
    let mut variants: Vec<(Vec<(usize, String)>, isize)> = vec![(Vec::new(), 0)];
    let mut next_typed = 0;
    for expansion in expansions {
        let run = &offsets[next_typed..next_typed + expansion.tokens.len()];
        next_typed += expansion.tokens.len();
        let width = (run[run.len() - 1] - run[0] + 1) as isize;
        let mut alternatives: Vec<&Vec<String>> = match &expansion.alternatives {
            Some(alternatives) => alternatives.iter().collect(),
            None => vec![&expansion.tokens],
        };
        // The typed tokens are the first choice of a run, so the cap never drops the typed phrase.
        alternatives.sort_by_key(|alternative| **alternative != expansion.tokens);
        let typed_first = alternatives
            .first()
            .is_some_and(|first| **first == expansion.tokens);
        variants = variants
            .iter()
            .flat_map(|(phrase, shift)| {
                alternatives
                    .iter()
                    .enumerate()
                    .map(move |(choice, alternative)| {
                        // The typed tokens keep their own offsets, which have a gap at a stop word.
                        let typed = typed_first && choice == 0;
                        let start = run[0] as isize + shift;
                        let mut phrase = phrase.clone();
                        phrase.extend(alternative.iter().enumerate().map(|(i, token)| {
                            let offset = if typed { run[i] - run[0] } else { i };
                            ((start + offset as isize) as usize, token.clone())
                        }));
                        let alternative_width = if typed {
                            width
                        } else {
                            alternative.len() as isize
                        };
                        (phrase, shift + alternative_width - width)
                    })
            })
            .take(max_variants)
            .collect();
    }
    variants.into_iter().map(|(phrase, _)| phrase).collect()
}

fn phrase_prefix(
    field: &FieldName,
    schema: &SearchIndexSchema,
    index_created_by_version: Option<Version>,
    phrases: Vec<String>,
    max_expansions: Option<u32>,
) -> anyhow::Result<Box<dyn TantivyQuery>> {
    let search_field = schema
        .search_field(field.root())
        .ok_or(QueryError::NonIndexedField(field.clone()))?
        .with_phrase_positions(phrases.len() > 1)?;

    let field_type = search_field.field_entry().field_type();
    let mut terms = Vec::with_capacity(phrases.len());
    for phrase in phrases {
        let Some(term) = value_to_term(
            search_field.field(),
            &PdbOwnedValue::Str(phrase),
            field_type,
            field.path().as_deref(),
            search_field.json_path_leaf(field.path().as_deref()),
            index_created_by_version,
        )?
        else {
            return Ok(Box::new(EmptyQuery));
        };
        terms.push(term);
    }
    if terms.is_empty() {
        return Ok(Box::new(EmptyQuery));
    }
    let mut query = PhrasePrefixQuery::new(terms);
    if let Some(max_expansions) = max_expansions {
        query.set_max_expansions(max_expansions)
    }
    Ok(Box::new(query))
}

fn phrase(
    field: &FieldName,
    schema: &SearchIndexSchema,
    index_created_by_version: Option<Version>,
    searcher: &Searcher,
    phrases: Vec<String>,
    slop: Option<u32>,
) -> anyhow::Result<Box<dyn TantivyQuery>> {
    let search_field = schema
        .search_field(field.root())
        .ok_or(QueryError::NonIndexedField(field.clone()))?
        .with_positions()?;
    let field_type = search_field.field_entry().field_type();

    let mut terms = Vec::new();
    let mut analyzer = resolve_search_tokenizer(&search_field, field, schema, searcher)?;
    let mut should_warn = false;
    let mut next_offset = 0;

    for phrase in phrases.into_iter() {
        let mut stream = analyzer.token_stream(&phrase);
        let len_before = terms.len();
        // An element with no token, such as a stop word, keeps its place in the phrase.
        let mut width = 1;

        while stream.advance() {
            let position = stream.token().position;
            width = width.max(position + 1);
            let token = stream.token().text.clone();
            let Some(term) = value_to_term(
                search_field.field(),
                &PdbOwnedValue::Str(token),
                field_type,
                field.path().as_deref(),
                search_field.json_path_leaf(field.path().as_deref()),
                index_created_by_version,
            )?
            else {
                return Ok(Box::new(EmptyQuery));
            };

            terms.push((next_offset + position, term));
        }
        next_offset += width;

        if len_before + 1 < terms.len() {
            should_warn = true;
        }
    }

    // When tokenizers produce more than one token per phrase, their position may not
    // correctly represent the original query.
    // For example, NgramTokenizer can produce many tokens per word and all of them will
    // have position=0 which won't be correctly interpreted when processing slop
    if should_warn {
        pgrx::warning!(
            "Phrase query with multiple tokens per phrase may not be correctly interpreted. Consider using a different tokenizer or switch to parse/match"
        );
    }

    Ok(Box::new(PhraseQuery::new_with_offset_and_slop(
        terms,
        slop.unwrap_or(0),
    )))
}

fn phrase_array(
    field: &FieldName,
    schema: &SearchIndexSchema,
    index_created_by_version: Option<Version>,
    tokens: Vec<String>,
    slop: Option<u32>,
) -> anyhow::Result<Box<dyn TantivyQuery>> {
    let search_field = schema
        .search_field(field.root())
        .ok_or(QueryError::NonIndexedField(field.clone()))?
        .with_phrase_positions(tokens.len() > 1)?;
    let field_type = search_field.field_entry().field_type();

    if tokens.is_empty() {
        return Ok(Box::new(EmptyQuery));
    }

    let mut terms = Vec::with_capacity(tokens.len());
    for token in tokens {
        let Some(term) = value_to_term(
            search_field.field(),
            &PdbOwnedValue::Str(token),
            field_type,
            field.path().as_deref(),
            search_field.json_path_leaf(field.path().as_deref()),
            index_created_by_version,
        )?
        else {
            return Ok(Box::new(EmptyQuery));
        };
        terms.push(term);
    }
    Ok(match terms.len() {
        0 => Box::new(EmptyQuery),
        1 => Box::new(TermQuery::new(
            terms.pop().unwrap(),
            IndexRecordOption::WithFreqs.into(),
        )),
        _ => {
            let mut query = PhraseQuery::new(terms);
            if let Some(slop) = slop {
                query.set_slop(slop);
            }
            Box::new(query)
        }
    })
}

fn parse<QueryParserCtor: Fn() -> QueryParser>(
    parser: &QueryParserCtor,
    schema: &SearchIndexSchema,
    index_created_by_version: Option<Version>,
    query_string: String,
    lenient: Option<bool>,
    conjunction_mode: Option<bool>,
) -> anyhow::Result<Box<dyn TantivyQuery>> {
    let mut parser = parser();
    if let Some(true) = conjunction_mode {
        parser.set_conjunction_by_default();
    }

    let lenient = lenient.unwrap_or(false);
    parse_tantivy_query(
        &mut parser,
        &query_string,
        lenient,
        schema,
        index_created_by_version,
    )
}

#[allow(clippy::too_many_arguments)]
fn parse_with_field<QueryParserCtor: Fn() -> QueryParser>(
    field: &FieldName,
    parser: &QueryParserCtor,
    schema: &SearchIndexSchema,
    index_created_by_version: Option<Version>,
    searcher: &Searcher,
    query_string: String,
    lenient: Option<bool>,
    conjunction_mode: Option<bool>,
    fuzzy_data: Option<FuzzyData>,
    synonyms: Option<pdb::SynonymRules>,
) -> anyhow::Result<Box<dyn TantivyQuery>> {
    let search_field = schema
        .search_field(field)
        .ok_or(QueryError::NonIndexedField(field.clone()))?;
    let field_type = search_field.field_type();

    // A rule holds words, so it applies only to a field that has a tokenizer.
    if synonyms.is_some() && search_field.field_config().tokenizer().is_none() {
        anyhow::bail!(
            "`pdb.expand` needs a text field on the left side of `@@@`, and `{field}` is not one"
        );
    }

    // Handle Numeric64 and NumericBytes fields specially
    // Tantivy's QueryParser can't parse decimal strings directly for these types
    if matches!(
        field_type,
        SearchFieldType::Numeric64(_, _) | SearchFieldType::NumericBytes(..)
    ) {
        // Convert the query string to the appropriate numeric format
        if let Ok(converted) = numeric_literal_to_field_value(
            query_string.trim(),
            field,
            &field_type,
            index_created_by_version,
        ) {
            let Some(converted) = converted else {
                // No value the field can hold equals the literal.
                return Ok(Box::new(EmptyQuery));
            };
            let tantivy_field_type = search_field.field_entry().field_type();
            let Some(term) = value_to_term(
                search_field.field(),
                &converted,
                tantivy_field_type,
                field.path().as_deref(),
                search_field.json_path_leaf(field.path().as_deref()),
                index_created_by_version,
            )?
            else {
                return Ok(Box::new(EmptyQuery));
            };
            return Ok(Box::new(TermQuery::new(
                term,
                IndexRecordOption::WithFreqs.into(),
            )));
        }
        // A query string that is not one NUMERIC literal, such as `[1 TO 2]`, is parsed below,
        // which converts each NUMERIC phrase in it or reports the invalid one.
    }

    if matches!(search_field.field_entry().field_type(), FieldType::Facet(_)) {
        let facet = dot_path_to_facet(query_string.trim());
        return Ok(Box::new(TermQuery::new(
            Term::from_facet(search_field.field(), &facet),
            IndexRecordOption::Basic.into(),
        )));
    }

    let mut parser = parser();
    if let Some(true) = conjunction_mode {
        parser.set_conjunction_by_default();
    }
    let tantivy_field = search_field.field();

    // With rules, only a typed word is fuzzy, so `expand_parsed_query` makes the fuzzy terms.
    if let Some(fuzzy_data) = &fuzzy_data
        && synonyms.is_none()
    {
        parser.set_field_fuzzy(
            tantivy_field,
            fuzzy_data.prefix,
            fuzzy_data.distance,
            fuzzy_data.transposition_cost_one,
        );
    }

    let query_string = format!("{field}:({query_string})");
    let lenient = lenient.unwrap_or(false);
    let query = parse_tantivy_query(
        &mut parser,
        &query_string,
        lenient,
        schema,
        index_created_by_version,
    )?;
    match synonyms {
        Some(rules) => {
            expand_parsed_query(query, field, &search_field, searcher, &rules, fuzzy_data)
        }
        None => Ok(query),
    }
}

/// The tokens of a term or a phrase that the query parser built. `prefix` is the term of the
/// empty text at their path.
struct ParsedLeaf {
    prefix: Term,
    offsets: Vec<usize>,
    tokens: Vec<String>,
    slop: u32,
}

/// Where the text starts in the value bytes of a text term of `field`. A JSON field has text
/// terms at each of its paths, and one tokenizer makes them all, so the rules apply to each path.
fn text_start(field: Field, term: &Term) -> Option<usize> {
    if term.field() != field {
        return None;
    }
    match term.typ() {
        Type::Str => Some(0),
        // The type code of the value is the byte after the end of the path.
        Type::Json if term.value().json_path_type() == Some(Type::Str) => {
            let path_end = term
                .serialized_value_bytes()
                .iter()
                .position(|byte| *byte == JSON_END_OF_PATH)?;
            Some(path_end + 2)
        }
        _ => None,
    }
}

/// Expands the terms and the phrases of `query`, which the query parser built for `field`. The
/// parser analyzes the text, and a rule holds analyzed tokens, so the rules apply after it.
fn expand_parsed_query(
    query: Box<dyn TantivyQuery>,
    field: &FieldName,
    search_field: &SearchField,
    searcher: &Searcher,
    rules: &pdb::SynonymRules,
    fuzzy_data: Option<FuzzyData>,
) -> anyhow::Result<Box<dyn TantivyQuery>> {
    let tantivy_field = search_field.field();
    let token_of = |term: &Term| -> Option<String> {
        let text = &term.serialized_value_bytes()[text_start(tantivy_field, term)?..];
        std::str::from_utf8(text).ok().map(str::to_owned)
    };
    let prefix_of = |term: &Term| -> Option<Term> {
        let mut prefix = term.clone();
        prefix.truncate_value_bytes(text_start(tantivy_field, term)?);
        Some(prefix)
    };

    let mut leaves = Vec::new();
    collect_leaves(query.as_ref(), &mut leaves);
    let parsed: Vec<Option<ParsedLeaf>> = leaves
        .iter()
        .map(|leaf| {
            if let Some(leaf) = leaf.downcast_ref::<TermQuery>() {
                return Some(ParsedLeaf {
                    prefix: prefix_of(leaf.term())?,
                    offsets: vec![0],
                    tokens: vec![token_of(leaf.term())?],
                    slop: 0,
                });
            }
            let phrase = leaf.downcast_ref::<PhraseQuery>()?;
            let terms = phrase.phrase_terms_with_offsets();
            let (offsets, tokens) = terms
                .iter()
                .map(|(offset, term)| Some((*offset, token_of(term)?)))
                .collect::<Option<_>>()?;
            Some(ParsedLeaf {
                prefix: prefix_of(&terms.first()?.1)?,
                offsets,
                tokens,
                slop: phrase.slop(),
            })
        })
        .collect();

    let mut analyzer = searcher.index().tokenizer_for_field(tantivy_field)?;
    let token_lists: Vec<&[String]> = parsed
        .iter()
        .flatten()
        .map(|leaf| leaf.tokens.as_slice())
        .collect();
    let mut expansions = expand_token_lists(
        rules,
        search_field,
        || Ok(parser_tokenizer(search_field)),
        &mut analyzer,
        &token_lists,
    )?
    .into_iter();

    let fuzzy = |term: Term, fuzzy_data: &FuzzyData| -> Box<dyn TantivyQuery> {
        Box::new(fuzzy_term_query(
            term,
            fuzzy_data.distance,
            fuzzy_data.transposition_cost_one,
            fuzzy_data.prefix,
        ))
    };
    let replacements = leaves
        .iter()
        .zip(&parsed)
        .map(|(leaf, parsed)| {
            let Some(parsed) = parsed else {
                // The parser makes every term of a fuzzy field fuzzy, also one that is not text.
                let term = leaf
                    .downcast_ref::<TermQuery>()
                    .filter(|leaf| leaf.term().field() == tantivy_field);
                return Ok(term
                    .zip(fuzzy_data.as_ref())
                    .map(|(leaf, fuzzy_data)| fuzzy(leaf.term().clone(), fuzzy_data)));
            };
            let expansions = expansions
                .next()
                .expect("each parsed leaf should have its expansions");
            check_phrase_positions(
                field,
                search_field,
                || Ok(parser_tokenizer(search_field)),
                &expansions,
            )?;
            let term_of = |token: &str| {
                let mut term = parsed.prefix.clone();
                term.append_bytes(token.as_bytes());
                term
            };
            if leaf.is::<TermQuery>() {
                let word = &expansions[0];
                return Ok(match &fuzzy_data {
                    Some(fuzzy_data) => {
                        let typed = |token: &str| fuzzy(term_of(token), fuzzy_data);
                        Some(fuzzy_expansion_query(word, typed, term_of)?)
                    }
                    None if word.alternatives.is_none() => None,
                    // A word has the same query as a one-word match.
                    None => Some(expansion_query(word, term_of)?),
                });
            }
            if expansions
                .iter()
                .all(|expansion| expansion.alternatives.is_none())
            {
                return Ok(None);
            }
            let variants = phrase_variants(&parsed.offsets, &expansions);
            phrases_query(variants, parsed.slop, |token| Ok(Some(term_of(&token)))).map(Some)
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    if replacements.iter().all(Option::is_none) {
        return Ok(query);
    }
    Ok(replace_leaves(
        query.as_ref(),
        &mut replacements.into_iter(),
    ))
}

/// The leaves of a parsed query, in the order of the query string. The parser joins its terms
/// and phrases with `BooleanQuery` and `BoostQuery` only.
fn collect_leaves<'a>(query: &'a dyn TantivyQuery, leaves: &mut Vec<&'a dyn TantivyQuery>) {
    if let Some(boolean) = query.downcast_ref::<BooleanQuery>() {
        for (_, clause) in boolean.clauses() {
            collect_leaves(clause.as_ref(), leaves);
        }
    } else if let Some(boost) = query.downcast_ref::<BoostQuery>() {
        collect_leaves(boost.query().as_ref(), leaves);
    } else {
        leaves.push(query);
    }
}

/// `query` with its leaves replaced. `replacements` has one entry for each leaf, in the order of
/// `collect_leaves`, and `None` keeps the leaf.
fn replace_leaves(
    query: &dyn TantivyQuery,
    replacements: &mut impl Iterator<Item = Option<Box<dyn TantivyQuery>>>,
) -> Box<dyn TantivyQuery> {
    if let Some(boolean) = query.downcast_ref::<BooleanQuery>() {
        let clauses = boolean
            .clauses()
            .iter()
            .map(|(occur, clause)| (*occur, replace_leaves(clause.as_ref(), replacements)))
            .collect();
        let mut replaced = BooleanQuery::new(clauses);
        replaced.set_minimum_number_should_match(boolean.get_minimum_number_should_match());
        Box::new(replaced)
    } else if let Some(boost) = query.downcast_ref::<BoostQuery>() {
        let replaced = replace_leaves(boost.query().as_ref(), replacements);
        Box::new(BoostQuery::new(replaced, boost.boost()))
    } else {
        replacements
            .next()
            .flatten()
            .unwrap_or_else(|| query.box_clone())
    }
}

/// Clauses destined for a [`BooleanQuery`].
///
/// Collapses on build: a boolean of one positive clause is that clause, so
/// unwrapping skips the union scorer and preserves `Weight::count` fast
/// paths (e.g. doc_freq for a single term). A lone `MustNot` is not
/// equivalent to its inner query and stays wrapped.
struct BooleanClauses(Vec<(Occur, Box<dyn TantivyQuery>)>);

impl FromIterator<(Occur, Box<dyn TantivyQuery>)> for BooleanClauses {
    fn from_iter<I: IntoIterator<Item = (Occur, Box<dyn TantivyQuery>)>>(iter: I) -> Self {
        Self(iter.into_iter().collect())
    }
}

impl BooleanClauses {
    fn into_query(mut self) -> Box<dyn TantivyQuery> {
        if self.0.len() == 1 && !matches!(self.0[0].0, Occur::MustNot) {
            return self.0.pop().unwrap().1;
        }
        Box::new(BooleanQuery::new(self.0))
    }
}

#[allow(clippy::too_many_arguments)]
fn match_query(
    field: &FieldName,
    schema: &SearchIndexSchema,
    index_created_by_version: Option<Version>,
    searcher: &Searcher,
    value: &str,
    tokenizer: Option<Value>,
    distance: Option<u8>,
    transposition_cost_one: Option<bool>,
    prefix: Option<bool>,
    conjunction_mode: Option<bool>,
    synonyms: Option<pdb::SynonymRules>,
) -> anyhow::Result<Box<dyn TantivyQuery>> {
    let distance = distance.unwrap_or(0);
    let transposition_cost_one = transposition_cost_one.unwrap_or(true);
    let conjunction_mode = conjunction_mode.unwrap_or(false);
    let prefix = prefix.unwrap_or(false);

    let search_field = schema
        .search_field(field.root())
        .ok_or(QueryError::NonIndexedField(field.clone()))?;
    let field_type = search_field.field_entry().field_type();
    let mut analyzer = match tokenizer {
        Some(ref tokenizer) => SearchTokenizer::from_json_value(tokenizer)?
            .to_tantivy_tokenizer()
            .expect("tantivy should support tokenizer {tokenizer:?}"),
        None => resolve_search_tokenizer(&search_field, field, schema, searcher)?,
    };
    let mut tokens = Vec::new();
    {
        let mut stream = analyzer.token_stream(value);
        while stream.advance() {
            tokens.push(stream.token().text.clone());
        }
    }

    let mut expansions = match &synonyms {
        Some(rules) => expand_tokens(
            rules,
            &search_field,
            schema,
            tokenizer.as_ref(),
            &mut analyzer,
            &tokens,
        )?,
        None => no_expansion(&tokens),
    };

    // For conjunction mode, duplicate terms produce redundant Must clauses.
    // This can happen with ngram tokenizers on strings with repeated substrings.
    if conjunction_mode {
        let mut seen = crate::api::HashSet::default();
        expansions.retain(|expansion| {
            let group = expansion
                .alternatives
                .clone()
                .unwrap_or_else(|| vec![expansion.tokens.clone()]);
            // Two fuzzy groups with the same alternatives differ in their typed tokens.
            let typed = (distance > 0).then(|| expansion.tokens.clone());
            seen.insert((typed, group))
        });
    }

    let mut terms = crate::api::HashMap::default();
    for token in expansions.iter().flat_map(|expansion| {
        expansion
            .tokens
            .iter()
            .chain(expansion.alternatives.iter().flatten().flatten())
    }) {
        if !terms.contains_key(token) {
            let term = value_to_term(
                search_field.field(),
                &PdbOwnedValue::Str(token.clone()),
                field_type,
                field.path().as_deref(),
                search_field.json_path_leaf(field.path().as_deref()),
                index_created_by_version,
            )?;
            terms.insert(token.clone(), term);
        }
    }
    let can_match = |tokens: &[String]| tokens.iter().all(|token| terms[token].is_some());
    let term = |token: &str| terms[token].clone().unwrap();

    let occur = if conjunction_mode {
        Occur::Must
    } else {
        Occur::Should
    };

    check_phrase_positions(
        field,
        &search_field,
        || match_tokenizer(tokenizer.as_ref(), &search_field, schema),
        &expansions,
    )?;

    let clauses = expansions
        .into_iter()
        .map(|mut expansion| {
            let valid = match &mut expansion.alternatives {
                Some(alternatives) => {
                    alternatives.retain(|tokens| can_match(tokens));
                    !alternatives.is_empty()
                }
                None => can_match(&expansion.tokens),
            };
            if !valid {
                return Ok((occur, Box::new(EmptyQuery) as Box<dyn TantivyQuery>));
            }
            let query = match (distance, prefix) {
                (0, _) => expansion_query(&expansion, term)?,
                (d, prefix) => {
                    let fuzzy = |token: &str| -> Box<dyn TantivyQuery> {
                        Box::new(fuzzy_term_query(
                            term(token),
                            d,
                            transposition_cost_one,
                            prefix,
                        ))
                    };
                    fuzzy_expansion_query(&expansion, fuzzy, term)?
                }
            };
            Ok((occur, query))
        })
        .collect::<anyhow::Result<BooleanClauses>>()?;

    Ok(clauses.into_query())
}

fn no_expansion(tokens: &[String]) -> Vec<Expansion> {
    tokens
        .iter()
        .map(|token| Expansion {
            tokens: vec![token.clone()],
            alternatives: None,
        })
        .collect()
}

/// Whether `rules` turn `value` into a group of alternatives. The planner has no searcher, so the
/// tokens come from the tokenizer in the index options. `parsed` is for a query parser string.
pub(crate) fn expands_with_synonyms(
    search_field: &SearchField,
    schema: &SearchIndexSchema,
    value: &str,
    rules: &pdb::SynonymRules,
    parsed: bool,
) -> bool {
    let query_tokenizer = if parsed {
        parser_tokenizer(search_field)
    } else {
        query_tokenizer(search_field, schema)
    };
    let Some(mut analyzer) = query_tokenizer
        .as_ref()
        .and_then(SearchTokenizer::to_tantivy_tokenizer)
    else {
        return false;
    };
    let mut tokens = Vec::new();
    {
        let mut stream = analyzer.token_stream(value);
        while stream.advance() {
            tokens.push(stream.token().text.clone());
        }
    }
    // The selectivity estimate builds the same query first, so it has already raised any error.
    let expansions = expand_token_lists(
        rules,
        search_field,
        || Ok(query_tokenizer),
        &mut analyzer,
        &[&tokens],
    );
    expansions.is_ok_and(|expansions| {
        expansions
            .iter()
            .flatten()
            .any(|expansion| !expansion.is_single_term())
    })
}

/// The runs of `tokens` with the alternatives that `rules` give them. `analyzer` is the one that
/// made `tokens`, and `tokenizer` is the one that the query names, if any.
fn expand_tokens(
    rules: &pdb::SynonymRules,
    search_field: &SearchField,
    schema: &SearchIndexSchema,
    tokenizer: Option<&Value>,
    analyzer: &mut TextAnalyzer,
    tokens: &[String],
) -> anyhow::Result<Vec<Expansion>> {
    let mut expansions = expand_token_lists(
        rules,
        search_field,
        || match_tokenizer(tokenizer, search_field, schema),
        analyzer,
        &[tokens],
    )?;
    Ok(expansions.remove(0))
}

/// The tokenizer that a match on `search_field` gives, or else the one from the index options.
fn match_tokenizer(
    tokenizer: Option<&Value>,
    search_field: &SearchField,
    schema: &SearchIndexSchema,
) -> anyhow::Result<Option<SearchTokenizer>> {
    match tokenizer {
        Some(tokenizer) => Ok(Some(SearchTokenizer::from_json_value(tokenizer)?)),
        None => Ok(query_tokenizer(search_field, schema)),
    }
}

/// The expansions of each list of tokens. `analyzer` is the one that made the tokens, and
/// `query_tokenizer` gives the tokenizer of `analyzer`, which only a synonym index needs.
fn expand_token_lists(
    rules: &pdb::SynonymRules,
    search_field: &SearchField,
    query_tokenizer: impl FnOnce() -> anyhow::Result<Option<SearchTokenizer>>,
    analyzer: &mut TextAnalyzer,
    token_lists: &[&[String]],
) -> anyhow::Result<Vec<Vec<Expansion>>> {
    match rules {
        pdb::SynonymRules::Index(index) => {
            expand_match(*index, search_field, query_tokenizer()?, token_lists)
        }
        // The analyzer of the query tokens compiles the rules, so a key matches the same tokens.
        pdb::SynonymRules::Rules(rules) => expand_each_with_rules(rules, analyzer, token_lists),
    }
}

/// The tokenizer of a match or a phrase query on `search_field`, from the index options.
fn query_tokenizer(
    search_field: &SearchField,
    schema: &SearchIndexSchema,
) -> Option<SearchTokenizer> {
    search_tokenizer_option(search_field, schema).or_else(|| parser_tokenizer(search_field))
}

/// The query parser reads the tokenizer of a field from the Tantivy schema, which has no
/// `search_tokenizer`.
fn parser_tokenizer(search_field: &SearchField) -> Option<SearchTokenizer> {
    search_field.field_config().tokenizer().cloned()
}

/// A key of a synonym index matches only the tokens of the tokenizer that analyzed it, so a query
/// with another tokenizer is an error.
fn expand_match(
    index: pg_sys::Oid,
    search_field: &SearchField,
    query_tokenizer: Option<SearchTokenizer>,
    token_lists: &[&[String]],
) -> anyhow::Result<Vec<Vec<Expansion>>> {
    if token_lists.iter().all(|tokens| tokens.is_empty()) {
        return Ok(vec![Vec::new(); token_lists.len()]);
    }
    let index = open_synonym_index(index)?;
    let rule_tokenizer = rule_tokenizer(&index);
    let same_tokens = match (&query_tokenizer, &rule_tokenizer) {
        (Some(query), Some(rule)) => query.produces_same_tokens_as(rule),
        (query, rule) => query.is_none() && rule.is_none(),
    };
    if !same_tokens {
        let name_of = |tokenizer: Option<SearchTokenizer>| {
            tokenizer.map_or_else(|| "none".to_string(), |tokenizer| tokenizer.name())
        };
        return Err(anyhow::anyhow!(
            "field `{}` tokenizes queries with `{}`, but synonym index \"{}\" uses `{}`",
            search_field.field_name(),
            name_of(query_tokenizer),
            index.name(),
            name_of(rule_tokenizer),
        ));
    }
    expand_each_with_index(&index, token_lists)
}

/// The synonym index on the column at `column_index` (from zero) of `table` that `holds_rules`
/// accepts, and that `expand_match` accepts for a query on `field` of the text index `index`.
/// `parsed` is for a query parser string.
pub fn synonym_index_of_column(
    table: &PgSearchRelation,
    column_index: usize,
    holds_rules: impl Fn(&PgSearchRelation) -> bool,
    index: &PgSearchRelation,
    field: &FieldName,
    parsed: bool,
) -> Option<pg_sys::Oid> {
    // The index of a partitioned table has no storage to read a schema from. Each of its leaves
    // has its definition.
    let leaf;
    let index = if is_partitioned_index(index.oid()) {
        leaf = leaf_partition_indexes(index).next()?;
        &leaf
    } else {
        index
    };
    let schema = index.schema().ok()?;
    let search_field = schema.search_field(field.root())?;
    let query_tokenizer = if parsed {
        parser_tokenizer(&search_field)
    } else {
        query_tokenizer(&search_field, &schema)
    }?;
    table
        .indices(pg_sys::AccessShareLock as _)
        .filter(|candidate| unsafe {
            (*candidate.rd_rel).relam.is_paradedb_am()
                && pg_sys::get_rel_relkind(candidate.oid()) as u8
                    != pg_sys::RELKIND_PARTITIONED_INDEX
                && pg_sys::get_index_isvalid(candidate.oid())
        })
        .find(|candidate| {
            let options = candidate.options();
            let reads_column = options.synonym_rule_field().is_some_and(|rule_field| {
                options
                    .attributes()
                    .get(&rule_field)
                    .and_then(|attribute| attribute.source.heap_attno())
                    == Some(column_index)
            });
            reads_column
                && rule_tokenizer(candidate).is_some_and(|rule_tokenizer| {
                    rule_tokenizer.produces_same_tokens_as(&query_tokenizer)
                })
                && holds_rules(candidate)
        })
        .map(|candidate| candidate.oid())
}

/// A multi-token alternative is a phrase with its tokens at consecutive positions. So the field
/// needs positions, and the tokenizer of the query must give each token its own position.
fn check_phrase_positions(
    field: &FieldName,
    search_field: &SearchField,
    query_tokenizer: impl FnOnce() -> anyhow::Result<Option<SearchTokenizer>>,
    expansions: &[Expansion],
) -> anyhow::Result<()> {
    let Some((expansion, phrase)) = expansions.iter().find_map(|expansion| {
        let mut alternatives = expansion.alternatives.iter().flatten();
        let phrase = alternatives.find(|alternative| alternative.len() > 1)?;
        Some((expansion, phrase))
    }) else {
        return Ok(());
    };
    let reason = if !search_field.supports_positions() {
        format!("field `{field}` is not indexed with positions")
    } else if matches!(query_tokenizer()?, Some(SearchTokenizer::EdgeNgram { .. })) {
        "the `edge_ngram` tokenizer of the query gives the grams of a word one position".to_string()
    } else {
        return Ok(());
    };
    Err(anyhow::anyhow!(
        "the synonym `{}` of `{}` is a phrase, and {reason}",
        phrase.join(" "),
        expansion.tokens.join(" "),
    ))
}

/// Only the typed tokens are fuzzy. An alternative comes from a rule, so the query matches it
/// exactly.
fn fuzzy_expansion_query(
    expansion: &Expansion,
    fuzzy: impl Fn(&str) -> Box<dyn TantivyQuery>,
    term: impl Fn(&str) -> Term,
) -> anyhow::Result<Box<dyn TantivyQuery>> {
    let typed = || -> Box<dyn TantivyQuery> {
        match expansion.tokens.as_slice() {
            [token] => fuzzy(token),
            tokens => Box::new(BooleanQuery::new(
                tokens
                    .iter()
                    .map(|token| (Occur::Must, fuzzy(token)))
                    .collect(),
            )),
        }
    };
    let Some(alternatives) = &expansion.alternatives else {
        return Ok(typed());
    };
    let mut disjuncts = alternatives
        .iter()
        .map(|alternative| {
            if *alternative == expansion.tokens {
                return Ok(typed());
            }
            let exact = Expansion {
                tokens: alternative.clone(),
                alternatives: None,
            };
            expansion_query(&exact, &term)
        })
        .collect::<tantivy::Result<Vec<_>>>()?;
    Ok(match disjuncts.len() {
        1 => disjuncts.remove(0),
        _ => Box::new(DisjunctionMaxQuery::new(disjuncts)),
    })
}

#[allow(clippy::too_many_arguments)]
fn match_array_query(
    field: &FieldName,
    schema: &SearchIndexSchema,
    index_created_by_version: Option<Version>,
    tokens: Vec<String>,
    distance: Option<u8>,
    transposition_cost_one: Option<bool>,
    prefix: Option<bool>,
    conjunction_mode: Option<bool>,
) -> anyhow::Result<Box<dyn TantivyQuery>> {
    let distance = distance.unwrap_or(0);
    let transposition_cost_one = transposition_cost_one.unwrap_or(true);
    let conjunction_mode = conjunction_mode.unwrap_or(false);
    let prefix = prefix.unwrap_or(false);

    let search_field = schema
        .search_field(field.root())
        .ok_or(QueryError::NonIndexedField(field.clone()))?;
    let field_type = search_field.field_entry().field_type();
    let mut terms = Vec::with_capacity(tokens.len());

    for token in tokens {
        let Some(term) = value_to_term(
            search_field.field(),
            &PdbOwnedValue::Str(token),
            field_type,
            field.path().as_deref(),
            search_field.json_path_leaf(field.path().as_deref()),
            index_created_by_version,
        )?
        else {
            if conjunction_mode {
                return Ok(Box::new(EmptyQuery));
            }
            continue;
        };
        let term_query: Box<dyn TantivyQuery> = match distance {
            0 => Box::new(TermQuery::new(term, IndexRecordOption::WithFreqs.into())),
            distance => Box::new(fuzzy_term_query(
                term,
                distance,
                transposition_cost_one,
                prefix,
            )),
        };

        let occur = if conjunction_mode {
            Occur::Must
        } else {
            Occur::Should
        };

        terms.push((occur, term_query));
    }

    Ok(BooleanClauses(terms).into_query())
}

fn fuzzy_term(
    field: &FieldName,
    schema: &SearchIndexSchema,
    index_created_by_version: Option<Version>,
    value: String,
    distance: Option<u8>,
    transposition_cost_one: Option<bool>,
    prefix: Option<bool>,
) -> anyhow::Result<Box<dyn TantivyQuery>> {
    let search_field = schema
        .search_field(field.root())
        .ok_or(QueryError::NonIndexedField(field.clone()))?;
    let field_type = search_field.field_entry().field_type();
    let Some(term) = value_to_term(
        search_field.field(),
        &PdbOwnedValue::Str(value),
        field_type,
        field.path().as_deref(),
        search_field.json_path_leaf(field.path().as_deref()),
        index_created_by_version,
    )?
    else {
        return Ok(Box::new(EmptyQuery));
    };
    Ok(Box::new(fuzzy_term_query(
        term,
        distance.unwrap_or(2),
        transposition_cost_one.unwrap_or(true),
        prefix.unwrap_or(false),
    )))
}

fn fuzzy_term_query(
    term: Term,
    distance: u8,
    transposition_cost_one: bool,
    prefix: bool,
) -> FuzzyTermQuery {
    if prefix {
        FuzzyTermQuery::new_prefix(term, distance, transposition_cost_one)
    } else {
        FuzzyTermQuery::new(term, distance, transposition_cost_one)
    }
}

fn fast_field_range_weight(
    field: &FieldName,
    schema: &SearchIndexSchema,
    lower_bound: Bound<u64>,
    upper_bound: Bound<u64>,
) -> FastFieldRangeQuery {
    let field = schema.search_field(field.root()).unwrap().field();
    let new_lower_bound = match lower_bound {
        Bound::Excluded(v) => Bound::Excluded(Term::from_field_u64(field, v)),
        Bound::Included(v) => Bound::Included(Term::from_field_u64(field, v)),
        Bound::Unbounded => Bound::Unbounded,
    };

    let new_upper_bound = match upper_bound {
        Bound::Excluded(v) => Bound::Excluded(Term::from_field_u64(field, v)),
        Bound::Included(v) => Bound::Included(Term::from_field_u64(field, v)),
        Bound::Unbounded => Bound::Unbounded,
    };

    FastFieldRangeQuery::new(new_lower_bound, new_upper_bound)
}

fn exists(
    field: FieldName,
    searcher: &Searcher,
    index_oid: pgrx::pg_sys::Oid,
) -> anyhow::Result<ExistsQuery> {
    let schema_field = searcher.schema().get_field(&field.root()).unwrap();
    let field_type = searcher.schema().get_field_entry(schema_field).field_type();
    if !field_type.is_fast() {
        let index = PgSearchRelation::open(index_oid);
        UnreadableField::not_columnar(format!("field \"{field}\""), &index, &field)
            .report(|reason| format!("{reason}, which pdb.exists() requires"));
    }
    if field_type.is_json() {
        return Ok(ExistsQuery::for_field(
            field.into_inner(),
            searcher.schema(),
        )?);
    }
    Ok(ExistsQuery::new(field.into_inner(), false))
}

pub(super) fn parse_tantivy_query(
    parser: &mut QueryParser,
    query_string: &str,
    lenient: bool,
    schema: &SearchIndexSchema,
    index_created_by_version: Option<Version>,
) -> anyhow::Result<Box<dyn Query>> {
    if lenient {
        let (mut ast, _) = query_grammar::parse_query_lenient(query_string);
        rewrite_field_literals(&mut ast, parser, schema, index_created_by_version, lenient)?;
        let (parsed_query, _) = parser.build_query_from_user_input_ast_lenient(ast);
        Ok(parsed_query)
    } else {
        let mut ast = query_grammar::parse_query(query_string)
            .map_err(|_| QueryError::GrammarParseError(query_string.to_string()))?;
        let written = WrittenFields::of(&ast);
        rewrite_field_literals(&mut ast, parser, schema, index_created_by_version, lenient)?;
        let parsed_query = parser
            .build_query_from_user_input_ast(ast)
            .map_err(|err| parse_error(err, query_string, schema, &written))?;
        Ok(parsed_query)
    }
}

/// Keeps the message for a wide index short.
const MAX_LISTED_FIELDS: usize = 20;

/// The fields written in a query string. A term without a field searches every default field,
/// so an error can be about a field that the query does not contain.
struct WrittenFields {
    fields: HashSet<String>,
    has_term_without_field: bool,
    /// The phrase and field of each phrase prefix term, as in `field:"phrase"*`.
    prefixes: Vec<(String, Option<String>)>,
}

impl WrittenFields {
    fn of(ast: &UserInputAst) -> Self {
        let mut written = Self {
            fields: HashSet::default(),
            has_term_without_field: false,
            prefixes: Vec::new(),
        };
        written.add(ast);
        written
    }

    fn add(&mut self, ast: &UserInputAst) {
        let field = match ast {
            UserInputAst::Clause(children) => {
                children.iter().for_each(|(_, child)| self.add(child));
                return;
            }
            UserInputAst::Boost(inner, _) => return self.add(inner),
            UserInputAst::Leaf(leaf) => match leaf.as_ref() {
                UserInputLeaf::Literal(literal) => {
                    if literal.prefix {
                        self.prefixes
                            .push((literal.phrase.clone(), literal.field_name.clone()));
                    }
                    literal.field_name.clone()
                }
                UserInputLeaf::Range { field, .. }
                | UserInputLeaf::Set { field, .. }
                | UserInputLeaf::Regex { field, .. } => field.clone(),
                UserInputLeaf::Exists { field } => Some(field.clone()),
                UserInputLeaf::All => return,
            },
        };
        match field {
            Some(field) => {
                self.fields.insert(field);
            }
            None => self.has_term_without_field = true,
        }
    }

    /// Whether an error about `field` comes from a term without a field.
    fn is_default(&self, field: &str) -> bool {
        self.has_term_without_field && !self.fields.contains(field)
    }

    /// Whether every term of the query is without a field.
    fn has_none(&self) -> bool {
        self.has_term_without_field && self.fields.is_empty()
    }

    /// The field of the only phrase prefix term for `phrase`.
    fn prefix_field(&self, phrase: &str) -> Option<&str> {
        let mut fields = self
            .prefixes
            .iter()
            .filter(|(written, _)| written == phrase)
            .map(|(_, field)| field.as_deref());
        match (fields.next(), fields.next()) {
            (Some(field), None) => field,
            _ => None,
        }
    }
}

/// Tantivy error text is a sentence, but here it follows a colon.
fn as_clause(text: impl ToString) -> String {
    let text = text.to_string();
    let text = text.trim_end_matches('.');
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_lowercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// The one-word search that keeps what `field:"phrase"*` means. It is given only for a table
/// column whose name SQL takes without quotes, so that the statement runs as written.
fn phrase_prefix_remedy(schema: &SearchIndexSchema, field: &str, phrase: &str) -> Option<Remedy> {
    let is_column = schema
        .search_field_with_data(field)
        .is_some_and(|(_, data)| matches!(data.source, FieldSource::Heap { .. }));
    let is_plain_name = field
        .chars()
        .next()
        .is_some_and(|first| first.is_ascii_lowercase() || first == '_')
        && field
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    (is_column && is_plain_name).then(|| Remedy {
        action: "Search the term with pdb.phrase_prefix as shown in the HINT.",
        hint: format!(
            "Use {field} @@@ pdb.phrase_prefix(ARRAY['{}']) in place of the term {field}:\"{phrase}\"*.",
            phrase.replace('\'', "''")
        ),
    })
}

/// A [`QueryError::ParseError`] that says what is wrong with `query_string`.
fn parse_error(
    error: QueryParserError,
    query_string: &str,
    schema: &SearchIndexSchema,
    written: &WrittenFields,
) -> QueryError {
    let value_cause = |cause: String| {
        if written.has_none() {
            format!("{cause}. A term without a field searches every field of the index")
        } else {
            cause
        }
    };
    let (cause, remedy) = match &error {
        QueryParserError::FieldDoesNotExist(field) => {
            let mut fields = schema
                .categorized_fields()
                .iter()
                .filter(|(field, _)| !field.is_ctid())
                .map(|(field, _)| field.field_name().to_string())
                .collect::<Vec<_>>();
            fields.sort();
            let listed = if fields.len() > MAX_LISTED_FIELDS {
                format!(
                    "{}, and {} more",
                    fields[..MAX_LISTED_FIELDS].join(", "),
                    fields.len() - MAX_LISTED_FIELDS
                )
            } else {
                fields.join(", ")
            };
            (
                format!("'{field}' is not an indexed field. The indexed fields are {listed}"),
                None,
            )
        }
        QueryParserError::FieldDoesNotHavePositionsIndexed(field) => {
            let positions = schema
                .search_field(field)
                .and_then(|field| field.with_positions().err());
            match positions {
                Some(QueryError::PositionsRequired { cause, remedy, .. }) => (
                    format!(
                        "this query requires token positions, but field '{field}' is indexed \
                         without them{cause}"
                    ),
                    remedy,
                ),
                _ => (
                    format!(
                        "this query requires token positions, but field '{field}' is indexed \
                         without them"
                    ),
                    None,
                ),
            }
        }
        QueryParserError::PhrasePrefixRequiresAtLeastTwoTerms { phrase, .. } => (
            format!("the phrase prefix '{phrase}' does not produce at least two terms"),
            written
                .prefix_field(phrase)
                .and_then(|field| phrase_prefix_remedy(schema, field, phrase)),
        ),
        QueryParserError::ExpectedInt(err) => (
            value_cause(format!("a value is not a valid integer: {err}")),
            None,
        ),
        QueryParserError::ExpectedFloat(err) => (
            value_cause(format!("a value is not a valid number: {err}")),
            None,
        ),
        QueryParserError::ExpectedBool(err) => (
            value_cause(format!("a value is not a valid boolean: {err}")),
            None,
        ),
        QueryParserError::ExpectedBase64(err) => (
            value_cause(format!("a value is not valid base64: {}", as_clause(err))),
            None,
        ),
        QueryParserError::FieldNotIndexed(field) if written.is_default(field) => (
            format!(
                "a term without a field searches field '{field}', which is not indexed for search"
            ),
            None,
        ),
        QueryParserError::FieldNotIndexed(field) => {
            (format!("field '{field}' is not indexed for search"), None)
        }
        QueryParserError::AllButQueryForbidden => (
            "the query has no term left to match, because each term is excluded or is a stopword \
             that the tokenizer removes"
                .to_string(),
            None,
        ),
        QueryParserError::NoDefaultFieldDeclared => (
            "a term has no field, and the index has no default field".to_string(),
            None,
        ),
        QueryParserError::SyntaxError(message) => (
            format!("the syntax is not valid: {}", as_clause(message)),
            None,
        ),
        QueryParserError::UnsupportedQuery(message) => (
            format!("this query is not supported: {}", as_clause(message)),
            None,
        ),
        QueryParserError::UnknownTokenizer { tokenizer, field } => (
            format!("field '{field}' uses tokenizer '{tokenizer}', which is not registered"),
            None,
        ),
        QueryParserError::RangeMustNotHavePhrase => {
            ("a range bound cannot be a phrase".to_string(), None)
        }
        QueryParserError::DateFormatError(err) => (
            format!("a date value is not in RFC 3339 format: {}", as_clause(err)),
            None,
        ),
        QueryParserError::FacetFormatError(err) => (
            format!("a facet value is not valid: {}", as_clause(err)),
            None,
        ),
        QueryParserError::IpFormatError(err) => (
            format!("an IP address is not valid: {}", as_clause(err)),
            None,
        ),
    };
    QueryError::ParseError {
        source: Box::new(error),
        query: query_string.to_string(),
        cause,
        remedy,
    }
}

/// Walks the parsed user query AST and rewrites logical Postgres values to their physical Tantivy
/// representation. Invalid field-qualified NUMERIC phrases fail unless parsing is lenient.
fn rewrite_field_literals(
    ast: &mut UserInputAst,
    parser: &QueryParser,
    schema: &SearchIndexSchema,
    index_created_by_version: Option<Version>,
    lenient: bool,
) -> anyhow::Result<()> {
    match ast {
        UserInputAst::Clause(children) => {
            for (_, child) in children {
                rewrite_field_literals(child, parser, schema, index_created_by_version, lenient)?;
            }
        }
        UserInputAst::Boost(inner, _) => {
            rewrite_field_literals(inner, parser, schema, index_created_by_version, lenient)?;
        }
        UserInputAst::Leaf(leaf) => {
            if let UserInputLeaf::Literal(literal) = leaf.as_ref()
                && literal.field_name.is_none()
                && schema.fields().any(|(_, entry)| {
                    entry.is_indexed()
                        && schema
                            .search_field(entry.name())
                            .is_some_and(|field| needs_literal_rewrite(field.field_type()))
                })
            {
                *ast = rewrite_unfielded_literal(
                    literal,
                    parser,
                    schema,
                    index_created_by_version,
                    lenient,
                )?;
            } else if !rewrite_leaf(leaf, schema, index_created_by_version, lenient)? {
                // Tantivy trims empty clauses for invalid literals in lenient mode.
                *ast = UserInputAst::empty_query();
            }
        }
    }
    Ok(())
}

/// Unfielded literals search indexed schema fields, just like the parser's default fields.
/// A single literal can match fields with different storage types.
fn rewrite_unfielded_literal(
    literal: &UserInputLiteral,
    parser: &QueryParser,
    schema: &SearchIndexSchema,
    index_created_by_version: Option<Version>,
    lenient: bool,
) -> anyhow::Result<UserInputAst> {
    let mut alternatives = Vec::new();
    let mut first_error = None;
    for (_, entry) in schema.fields().filter(|(_, entry)| entry.is_indexed()) {
        let mut field_literal = literal.clone();
        field_literal.field_name = Some(entry.name().to_owned());
        let mut leaf = UserInputLeaf::Literal(field_literal);
        if schema
            .search_field(entry.name())
            .is_some_and(|field| needs_literal_rewrite(field.field_type()))
            && let Err(error) = rewrite_leaf(&mut leaf, schema, index_created_by_version, false)
        {
            first_error.get_or_insert(error);
            continue;
        }

        let ast = UserInputAst::from(leaf);
        // Tantivy ignores a field's parse error when another default field produces a term.
        // Validate each alternative before making it explicit, so text such as "shoes" does
        // not fail just because the index also contains integer, NUMERIC, or date fields.
        match parser.build_query_from_user_input_ast(ast.clone()) {
            Ok(query) if !query.is::<EmptyQuery>() => alternatives.push(ast),
            Ok(_) => (), // Tokenizers can remove every token, e.g. stop words.
            Err(error) => {
                first_error.get_or_insert_with(|| error.into());
            }
        }
    }
    if alternatives.is_empty()
        && !lenient
        && let Some(error) = first_error
    {
        return Err(error.context(format!(
            "no indexed field can parse literal '{}'",
            literal.phrase
        )));
    }
    // An impossible NUMERIC equality remains an empty Set, not an empty Clause. Tantivy
    // trims empty clauses, which would otherwise drop an unsatisfiable operand of AND.
    Ok(if alternatives.is_empty() {
        UserInputAst::empty_query()
    } else {
        UserInputAst::or(alternatives)
    })
}

/// Returns false when lenient parsing must discard the leaf.
/// Whether `name`, a field name in a query string, is a `pdb.json_dynamic` path whose rule is
/// `date`. A name that isn't a field is a path of a default JSON field.
fn is_json_dynamic_date_path(schema: &SearchIndexSchema, name: &str) -> bool {
    let field_name = FieldName::from(name);
    let is_date = |leaf: Option<&JsonDynamicLeaf>| matches!(leaf, Some(JsonDynamicLeaf::Date));
    match schema.search_field(field_name.root()) {
        Some(search_field) => is_date(search_field.json_path_leaf(field_name.path().as_deref())),
        None => schema.fields().any(|(_, entry)| {
            entry.field_type().is_json()
                && schema.search_field(entry.name()).is_some_and(|field| {
                    is_date(field.json_dynamic().and_then(|r| r.resolve(name)))
                })
        }),
    }
}

/// tantivy indexes a `pdb.json_dynamic` `date` path as `i64` microseconds since the Postgres
/// epoch, so its query parser would read a timestamp there as a malformed integer. Rewrites each
/// timestamp of a leaf on such a path to those microseconds; a phrase that isn't a timestamp is
/// left for tantivy to reject (or, when lenient, drop). Returns whether the leaf was on a date
/// path.
fn rewrite_json_dynamic_dates(leaf: &mut UserInputLeaf, schema: &SearchIndexSchema) -> bool {
    let to_micros = |phrase: &mut String| {
        if let Some(date) = parse_json_dynamic_timestamp(phrase) {
            *phrase = date.into_inner().to_string();
        }
    };
    match leaf {
        UserInputLeaf::Literal(lit) => {
            let Some(name) = lit.field_name.as_deref() else {
                return false;
            };
            if !is_json_dynamic_date_path(schema, name) {
                return false;
            }
            to_micros(&mut lit.phrase);
        }
        UserInputLeaf::Range {
            field: Some(name),
            lower,
            upper,
        } => {
            if !is_json_dynamic_date_path(schema, name) {
                return false;
            }
            for bound in [lower, upper] {
                if let UserInputBound::Inclusive(phrase) | UserInputBound::Exclusive(phrase) = bound
                {
                    to_micros(phrase);
                }
            }
        }
        UserInputLeaf::Set {
            field: Some(name),
            elements,
        } => {
            if !is_json_dynamic_date_path(schema, name) {
                return false;
            }
            elements.iter_mut().for_each(to_micros);
        }
        _ => return false,
    }
    true
}

fn rewrite_leaf(
    leaf: &mut UserInputLeaf,
    schema: &SearchIndexSchema,
    index_created_by_version: Option<Version>,
    lenient: bool,
) -> anyhow::Result<bool> {
    if rewrite_json_dynamic_dates(leaf, schema) {
        return Ok(true);
    }
    match leaf {
        UserInputLeaf::Literal(lit) => {
            if let Some(field_name) = &lit.field_name
                && let Some(field_type) = schema.search_field(field_name).map(|f| f.field_type())
            {
                match rewrite_phrase(
                    &lit.phrase,
                    field_name,
                    field_type,
                    index_created_by_version,
                    lenient,
                )? {
                    PhraseRewrite::Replace(replacement) => lit.phrase = replacement,
                    // An empty set matches nothing.
                    PhraseRewrite::NoMatch => {
                        *leaf = UserInputLeaf::Set {
                            field: lit.field_name.take(),
                            elements: Vec::new(),
                        };
                    }
                    PhraseRewrite::Keep => (),
                    PhraseRewrite::Discard => return Ok(false),
                }
            }
        }
        UserInputLeaf::Range {
            field: Some(name),
            lower,
            upper,
        } => {
            if let Some(search_field) = schema.search_field(name.as_str()) {
                let field_type = search_field.field_type();
                match field_type {
                    SearchFieldType::Numeric64(..) | SearchFieldType::NumericBytes(..) => {
                        let lower_bound = parse_numeric_bound(lower, name, lenient)?;
                        let upper_bound = parse_numeric_bound(upper, name, lenient)?;
                        let (lower_bound, upper_bound) = canonicalize_range_bounds_for_field(
                            &search_field,
                            index_created_by_version,
                            lower_bound,
                            upper_bound,
                        )?;
                        let to_user_bound = |bound| match bound {
                            Bound::Included(value) => {
                                UserInputBound::Inclusive(numeric_value_to_phrase(value))
                            }
                            Bound::Excluded(value) => {
                                UserInputBound::Exclusive(numeric_value_to_phrase(value))
                            }
                            Bound::Unbounded => UserInputBound::Unbounded,
                        };
                        *lower = to_user_bound(lower_bound);
                        *upper = to_user_bound(upper_bound);
                    }
                    SearchFieldType::UuidBytes(_) => {
                        for bound in [lower, upper] {
                            let (UserInputBound::Inclusive(phrase)
                            | UserInputBound::Exclusive(phrase)) = &mut *bound
                            else {
                                continue;
                            };
                            match uuid_phrase_to_bytes_phrase(phrase) {
                                Some(replacement) => *phrase = replacement,
                                // Tantivy drops a bound it cannot parse in lenient mode.
                                None if lenient => *bound = UserInputBound::Unbounded,
                                None => anyhow::bail!(
                                    "invalid uuid value '{phrase}' for field '{name}'"
                                ),
                            }
                        }
                    }
                    _ => {
                        for bound in [lower, upper] {
                            if let UserInputBound::Inclusive(phrase)
                            | UserInputBound::Exclusive(phrase) = bound
                                && let Some(replacement) = phrase_to_pg_micros_string(
                                    phrase,
                                    field_type.typeoid(),
                                    index_created_by_version,
                                )
                            {
                                *phrase = replacement;
                            }
                        }
                    }
                }
            }
        }
        UserInputLeaf::Set {
            field: Some(name),
            elements,
        } => {
            if let Some(field_type) = schema.search_field(name.as_str()).map(|f| f.field_type()) {
                let mut rewritten = Vec::with_capacity(elements.len());
                for element in std::mem::take(elements) {
                    match rewrite_phrase(
                        &element,
                        name,
                        field_type,
                        index_created_by_version,
                        lenient,
                    )? {
                        PhraseRewrite::Replace(replacement) => rewritten.push(replacement),
                        // Invalid or impossible elements add nothing, but an empty set stays false.
                        PhraseRewrite::NoMatch | PhraseRewrite::Discard => (),
                        PhraseRewrite::Keep => rewritten.push(element),
                    }
                }
                *elements = rewritten;
            }
        }
        // All, Exists, and Regex carry no rewritable phrase.
        // Range/Set without an explicit field can't be resolved here; leave them alone.
        _ => (),
    }
    Ok(true)
}

/// How [`rewrite_leaf`] changes one phrase of the user's query.
#[derive(Debug, PartialEq, Eq)]
enum PhraseRewrite {
    /// Use the phrase that the field's physical representation needs.
    Replace(String),
    /// No value the field can hold equals the phrase.
    NoMatch,
    /// Discard invalid NUMERIC input in lenient mode.
    Discard,
    /// Leave the phrase to Tantivy.
    Keep,
}

fn rewrite_phrase(
    phrase: &str,
    field_name: &str,
    field_type: SearchFieldType,
    index_created_by_version: Option<Version>,
    lenient: bool,
) -> anyhow::Result<PhraseRewrite> {
    match field_type {
        SearchFieldType::Numeric64(..) | SearchFieldType::NumericBytes(..) => {
            match numeric_literal_to_field_value(
                phrase,
                field_name,
                &field_type,
                index_created_by_version,
            ) {
                Ok(Some(value)) => Ok(PhraseRewrite::Replace(numeric_value_to_phrase(value))),
                Ok(None) => Ok(PhraseRewrite::NoMatch),
                // Invalid NUMERIC input can be valid Base64, so Tantivy cannot reject it for us.
                Err(_) if lenient => Ok(PhraseRewrite::Discard),
                Err(err) => Err(err),
            }
        }
        SearchFieldType::UuidBytes(_) => Ok(uuid_phrase_to_bytes_phrase(phrase)
            .map_or(PhraseRewrite::NoMatch, PhraseRewrite::Replace)),
        _ => Ok(
            phrase_to_pg_micros_string(phrase, field_type.typeoid(), index_created_by_version)
                .map_or(PhraseRewrite::Keep, PhraseRewrite::Replace),
        ),
    }
}

fn needs_literal_rewrite(field_type: SearchFieldType) -> bool {
    field_type.is_numeric() || field_type.is_uuid_bytes()
}

fn uuid_phrase_to_bytes_phrase(phrase: &str) -> Option<String> {
    // Tantivy expects Base64 for byte terms and range bounds.
    uuid_term_to_bytes(phrase.trim().as_bytes()).map(|bytes| STANDARD.encode(bytes))
}

pub fn uuid_text_from_base64(encoded: &str) -> Option<String> {
    uuid_bytes_to_term(&STANDARD.decode(encoded).ok()?)
}

/// Converts a NUMERIC query literal to the value its field stores. Returns `None` when the
/// literal falls between or outside the values a `Numeric64` field can hold.
fn numeric_literal_to_field_value(
    phrase: &str,
    field_name: &str,
    field_type: &SearchFieldType,
    index_created_by_version: Option<Version>,
) -> anyhow::Result<Option<PdbOwnedValue>> {
    let value =
        parse_numeric_phrase(phrase).with_context(|| invalid_numeric_value(phrase, field_name))?;
    if is_outside_int_domain(&value, field_type) {
        return Ok(None);
    }
    convert_value_for_field(value, field_type, index_created_by_version)
        .map(Some)
        .with_context(|| invalid_numeric_value(phrase, field_name))
}

/// Parses a NUMERIC range bound, treating invalid phrases as unbounded in lenient mode.
fn parse_numeric_bound(
    bound: &UserInputBound,
    field_name: &str,
    lenient: bool,
) -> anyhow::Result<Bound<PdbOwnedValue>> {
    let (phrase, inclusive) = match bound {
        UserInputBound::Inclusive(phrase) => (phrase, true),
        UserInputBound::Exclusive(phrase) => (phrase, false),
        UserInputBound::Unbounded => return Ok(Bound::Unbounded),
    };
    match parse_numeric_phrase(phrase).with_context(|| invalid_numeric_value(phrase, field_name)) {
        Ok(value) => Ok(if inclusive {
            Bound::Included(value)
        } else {
            Bound::Excluded(value)
        }),
        // Match Tantivy's lenient handling without interpreting invalid input as Base64.
        Err(_) if lenient => Ok(Bound::Unbounded),
        Err(err) => Err(err),
    }
}

/// Parses `phrase` with the PostgreSQL NUMERIC input function, so PostgreSQL decides which
/// literals are valid. Returns the normalized text that stored NUMERIC values are encoded from.
fn parse_numeric_phrase(phrase: &str) -> anyhow::Result<PdbOwnedValue> {
    let numeric = phrase.parse::<AnyNumeric>()?;
    Ok(PdbOwnedValue::Str(numeric.normalize().to_string()))
}

fn invalid_numeric_value(phrase: &str, field_name: &str) -> String {
    format!("invalid NUMERIC value '{phrase}' for field '{field_name}'")
}

/// Formats a stored NUMERIC value as the phrase that Tantivy's query parser reads for its field.
fn numeric_value_to_phrase(value: PdbOwnedValue) -> String {
    match value {
        PdbOwnedValue::I64(value) => value.to_string(),
        // Tantivy's QueryParser decodes Bytes terms and boundaries as standard Base64.
        PdbOwnedValue::Bytes(value) => STANDARD.encode(value),
        _ => unreachable!("NUMERIC fields store only I64 or Bytes values"),
    }
}

/// Parse `phrase` as a postgres date string and return the corresponding
/// PG-epoch microseconds formatted as a decimal i64 string. Returns `None`
/// if the index does not store datetimes as i64, the OID is unsupported, or parsing fails.
/// The caller leaves the phrase untouched in these cases.
fn phrase_to_pg_micros_string(
    phrase: &str,
    oid: PgOid,
    index_created_by_version: Option<Version>,
) -> Option<String> {
    if !index_created_by_version.stores_datetimes_in_i64() {
        return None;
    }

    match oid {
        PgOid::BuiltIn(BuiltinOid::TIMESTAMPOID) => {
            let micros = PostgresDateTime::try_from_timestamp_str(phrase)
                .ok()?
                .into_inner();
            Some(micros.to_string())
        }
        PgOid::BuiltIn(BuiltinOid::TIMESTAMPTZOID) => {
            let micros = PostgresDateTime::try_from_timestamptz_str(phrase)
                .ok()?
                .into_inner();
            Some(micros.to_string())
        }
        PgOid::BuiltIn(BuiltinOid::DATEOID) => {
            let micros = PostgresDateTime::try_from_date_str(phrase)
                .ok()?
                .into_inner();
            Some(micros.to_string())
        }
        PgOid::BuiltIn(BuiltinOid::TIMEOID) => {
            let micros = PostgresDateTime::try_from_time_str(phrase)
                .ok()?
                .into_inner();
            Some(micros.to_string())
        }
        PgOid::BuiltIn(BuiltinOid::TIMETZOID) => {
            let micros = PostgresDateTime::try_from_timetz_str(phrase)
                .ok()?
                .into_inner();
            Some(micros.to_string())
        }
        PgOid::BuiltIn(BuiltinOid::JSONOID) | PgOid::BuiltIn(BuiltinOid::JSONBOID) => {
            // Best-effort: if the phrase parses as a timestamp, rewrite to i64 micros.
            // Otherwise leave alone — could be any non-datetime JSON value.
            PostgresDateTime::try_from(phrase)
                .ok()
                .map(|dt| dt.into_inner().to_string())
        }
        _ => None,
    }
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use super::pdb;
    use super::pdb::FuzzyData;
    use super::{PhraseRewrite, rewrite_phrase};
    use crate::api::version::{NUMERIC_BYTES_SORTABLE_NEGATIVES_VERSION, Version};
    use crate::query::SearchQueryInput;
    use crate::query::proximity::{ProximityClause, ProximityDistance};
    use crate::schema::SearchFieldType;
    use pgrx::prelude::*;
    use serde_json::{Value, json};

    /// How releases before `Proximity { clause }` serialized `pdb.proximity('a', 3, 'b')`.
    fn legacy() -> Value {
        json!({"proximity": {"left": {"term": "a"}, "distance": {"any_order": 3}, "right": {"term": "b"}}})
    }

    fn expected() -> pdb::Query {
        pdb::Query::Proximity {
            clause: ProximityClause::Proximity {
                left: Box::new(ProximityClause::Term("a".into())),
                distance: ProximityDistance::AnyOrder(3),
                right: Box::new(ProximityClause::Term("b".into())),
            },
        }
    }

    fn cbor(value: &Value) -> Vec<u8> {
        serde_cbor::to_vec(value).unwrap()
    }

    #[pg_test]
    fn proximity_reads_the_legacy_shape() {
        assert_eq!(
            serde_json::from_value::<pdb::Query>(legacy()).unwrap(),
            expected()
        );
        assert_eq!(
            serde_cbor::from_slice::<pdb::Query>(&cbor(&legacy())).unwrap(),
            expected()
        );
    }

    #[pg_test]
    fn proximity_reads_a_legacy_fielded_query() {
        let mut fielded = legacy();
        fielded["proximity"]["field"] = json!("t");
        let decoded = [
            serde_json::from_value::<SearchQueryInput>(fielded.clone()).unwrap(),
            serde_cbor::from_slice::<SearchQueryInput>(&cbor(&fielded)).unwrap(),
        ];
        for input in decoded {
            let SearchQueryInput::FieldedQuery { field, query } = input else {
                panic!("not a fielded query: {input:?}");
            };
            assert_eq!(serde_json::to_value(&field).unwrap(), json!("t"));
            assert_eq!(query, expected());
        }
    }

    #[pg_test]
    fn proximity_round_trips() {
        let json = serde_json::to_value(expected()).unwrap();
        assert_eq!(
            json,
            json!({"proximity": {"clause": {"proximity": {"left": {"term": "a"}, "distance": {"any_order": 3}, "right": {"term": "b"}}}}})
        );
        assert_eq!(
            serde_json::from_value::<pdb::Query>(json).unwrap(),
            expected()
        );
        assert_eq!(
            serde_cbor::from_slice::<pdb::Query>(&serde_cbor::to_vec(&expected()).unwrap())
                .unwrap(),
            expected()
        );
    }

    #[pg_test]
    fn proximity_not_round_trips() {
        let not = |pre_distance, post_distance| pdb::Query::Proximity {
            clause: ProximityClause::Not {
                include: Box::new(ProximityClause::Term("a".into())),
                exclude: Box::new(ProximityClause::Term("b".into())),
                pre_distance,
                post_distance,
            },
        };
        // without a distance, the key is left out
        assert_eq!(
            serde_json::to_value(not(None, Some(0))).unwrap(),
            json!({"proximity": {"clause": {"not": {"include": {"term": "a"}, "exclude": {"term": "b"}, "post_distance": 0}}}})
        );
        for query in [not(None, None), not(Some(2), None), not(None, Some(0))] {
            let bytes = serde_cbor::to_vec(&query).unwrap();
            assert_eq!(serde_cbor::from_slice::<pdb::Query>(&bytes).unwrap(), query);
        }
    }

    #[pg_test]
    fn proximity_rejects_a_mixed_shape() {
        let mut mixed = legacy();
        mixed["proximity"]["clause"] = json!({"term": "c"});
        assert!(serde_json::from_value::<pdb::Query>(mixed).is_err());
        let incomplete = json!({"proximity": {"left": {"term": "a"}}});
        assert!(serde_json::from_value::<pdb::Query>(incomplete).is_err());
    }

    #[pg_test]
    fn numeric_phrase_rewrite_uses_physical_representation() {
        let numeric64 = SearchFieldType::Numeric64(pg_sys::NUMERICOID, 2);
        assert_eq!(
            rewrite_phrase("1.23", "price", numeric64, None, false).unwrap(),
            PhraseRewrite::Replace("123".to_string())
        );
        // Off-grid and out-of-range literals cannot equal a value of the field.
        for phrase in ["1.001", "1e100", "-1e100"] {
            assert_eq!(
                rewrite_phrase(phrase, "price", numeric64, None, false).unwrap(),
                PhraseRewrite::NoMatch
            );
        }
        let numeric_bytes = SearchFieldType::NumericBytes(pg_sys::NUMERICOID, None);
        // PostgreSQL rejects these, so they must not be rounded or read as zero.
        for field_type in [numeric64, numeric_bytes] {
            for phrase in ["1.2x", "1..2", "", ".", "+"] {
                assert_eq!(
                    rewrite_phrase(phrase, "price", field_type, None, false)
                        .unwrap_err()
                        .to_string(),
                    format!("invalid NUMERIC value '{phrase}' for field 'price'")
                );
            }
        }

        assert_eq!(
            rewrite_phrase(
                "-100",
                "price",
                numeric_bytes,
                Some(Version::new(0, 25, 4)),
                false
            )
            .unwrap(),
            PhraseRewrite::Replace("AL/87w==".to_string())
        );
        assert_eq!(
            rewrite_phrase(
                "-100",
                "price",
                numeric_bytes,
                Some(NUMERIC_BYTES_SORTABLE_NEGATIVES_VERSION),
                false
            )
            .unwrap(),
            PhraseRewrite::Replace("AL/8if8=".to_string())
        );
        // Even Base64-compatible input must be discarded when it is not a NUMERIC literal.
        for field_type in [numeric64, numeric_bytes] {
            for phrase in ["not-a-number", "null", "abcd", "gA=="] {
                assert_eq!(
                    rewrite_phrase(phrase, "price", field_type, None, true).unwrap(),
                    PhraseRewrite::Discard
                );
            }
        }
    }

    #[pg_test]
    fn fuzzy_data_roundtrip() {
        proptest::proptest!(|(distance in 0u8..=255u8, prefix in 0..=1, transposition_cost_one in 0..=1)| {
            let original = FuzzyData {
                distance,
                prefix: prefix == 1,
                transposition_cost_one: transposition_cost_one == 1,
            };

            let typmod_repr: i32 = original.clone().into();
            assert!(typmod_repr >= 0); // can't be negative
            let from_typmod: FuzzyData = typmod_repr.into();
            assert_eq!(original, from_typmod);
        })
    }

    use super::pdb::Query;
    use std::collections::Bound;

    fn match_query(value: &str) -> Query {
        Query::Match {
            value: value.to_string(),
            tokenizer: None,
            distance: None,
            transposition_cost_one: None,
            prefix: None,
            conjunction_mode: None,
            synonyms: None,
        }
    }

    // Wrap a bare pdb::Query into a SearchQueryInput so the single `is_topk_prunable`
    // impl (on SearchQueryInput) can evaluate it. The field name is irrelevant to
    // prunability.
    fn fielded(query: Query) -> crate::query::SearchQueryInput {
        crate::query::SearchQueryInput::FieldedQuery {
            field: crate::api::FieldName::from("field"),
            query,
        }
    }

    #[pg_test]
    fn to_search_query_input_hoists_score_adjustment() {
        use super::pdb::ScoreAdjustStyle;
        use crate::query::SearchQueryInput;

        let nested = Query::ScoreAdjusted {
            query: Box::new(Query::ScoreAdjusted {
                query: Box::new(match_query("x")),
                score: Some(ScoreAdjustStyle::Boost(2.0)),
            }),
            score: Some(ScoreAdjustStyle::Const(0.0)),
        };
        assert_eq!(
            super::to_search_query_input(crate::api::FieldName::from("field"), nested),
            SearchQueryInput::ConstScore {
                query: Box::new(SearchQueryInput::Boost {
                    query: Box::new(fielded(match_query("x"))),
                    factor: 2.0,
                }),
                score: 0.0,
            }
        );
    }

    #[pg_test]
    fn term_scoring_does_not_open_positions() {
        use crate::postgres::pdb_owned_value::PdbOwnedValue;
        use crate::postgres::rel::PgSearchRelation;
        use tantivy::collector::TopDocs;
        use tantivy::directory::{Directory, RamDirectory};
        use tantivy::index::SegmentComponent;
        use tantivy::query::{QueryParser, TermQuery};
        use tantivy::schema::IndexRecordOption;
        use tantivy::{Term, doc};

        Spi::run(
            "CREATE TABLE term_positions (id BIGINT, title TEXT);
             CREATE INDEX term_positions_idx ON term_positions USING paradedb (id, title);",
        )
        .unwrap();
        let oid = Spi::get_one::<pg_sys::Oid>("SELECT 'term_positions_idx'::regclass::oid")
            .unwrap()
            .unwrap();
        let relation = PgSearchRelation::open(oid);
        let schema = relation.schema().unwrap();
        let field = schema.search_field("title").unwrap().field();
        let directory = RamDirectory::create();
        let index = relation.create_in_memory_index(directory.clone()).unwrap();
        let mut writer = index.writer_with_num_threads(1, 15_000_000).unwrap();
        for title in ["database database", "database systems", "other systems"] {
            writer.add_document(doc!(field => title)).unwrap();
        }
        writer.commit().unwrap();
        writer.wait_merging_threads().unwrap();

        let term = Term::from_field_text(field, "database");
        let with_positions = TermQuery::new(term, IndexRecordOption::WithFreqsAndPositions);
        let top_docs = TopDocs::with_limit(2).order_by_score();
        let reader = index.reader().unwrap();
        let expected = reader
            .searcher()
            .search(&with_positions, &top_docs)
            .unwrap();
        assert_eq!(expected.len(), 2);
        assert!(expected[0].0 > expected[1].0);
        assert!(expected[1].0 > 0.0);
        drop(reader);

        for segment in index.searchable_segment_metas().unwrap() {
            directory
                .delete(&segment.relative_path(SegmentComponent::Positions))
                .unwrap();
        }
        let reader = index.reader().unwrap();
        let searcher = reader.searcher();
        let queries = [
            Query::Term {
                value: PdbOwnedValue::Str("database".into()),
            },
            match_query("database"),
            Query::MatchArray {
                tokens: vec!["database".into()],
                distance: None,
                transposition_cost_one: None,
                prefix: None,
                conjunction_mode: None,
            },
            Query::PhraseArray {
                tokens: vec!["database".into()],
                slop: None,
            },
            Query::TokenizedPhrase {
                phrase: "database".into(),
                slop: None,
                synonyms: None,
            },
        ];
        for query in queries {
            let query = query
                .into_tantivy_query(
                    "title".into(),
                    &schema,
                    relation.created_by_version(),
                    &|| QueryParser::for_index(&index, vec![field]),
                    &searcher,
                    oid,
                )
                .unwrap();
            assert_eq!(searcher.search(&query, &top_docs).unwrap(), expected);
        }
        assert!(searcher.search(&with_positions, &top_docs).is_err());
    }

    #[pg_test]
    fn topk_prunable_only_for_single_posting_list() {
        // A 1-token match is a single posting list: Block-WAND prunes it. (Score-ASC /
        // field-sort gating is the caller's responsibility, not this method's.)
        assert!(fielded(match_query("help")).is_topk_prunable());

        // Multi-term unions are not prunable (Tantivy's cost() weights them).
        assert!(!fielded(match_query("a b c d e")).is_topk_prunable());

        // Non-trivial docsets never prune.
        let range = Query::Range {
            lower_bound: Bound::Unbounded,
            upper_bound: Bound::Unbounded,
        };
        let regex = Query::Regex {
            pattern: "he.*".into(),
        };
        let phrase = Query::Phrase {
            phrases: vec!["help".into(), "common".into()],
            slop: None,
        };
        assert!(!fielded(range).is_topk_prunable());
        assert!(!fielded(regex).is_topk_prunable());
        assert!(!fielded(phrase).is_topk_prunable());

        // A single-token Match with a modifier that expands it past one posting list is
        // NOT prunable: fuzzy (`distance`), `prefix`, or a custom `tokenizer` whose split
        // a whitespace count can't predict.
        let with = |f: fn(&mut Query)| {
            let mut q = match_query("help");
            f(&mut q);
            q
        };
        let fuzzy = with(|q| {
            if let Query::Match { distance, .. } = q {
                *distance = Some(1)
            }
        });
        let prefix = with(|q| {
            if let Query::Match { prefix, .. } = q {
                *prefix = Some(true)
            }
        });
        let custom_tok = with(|q| {
            if let Query::Match { tokenizer, .. } = q {
                *tokenizer = Some(serde_json::Value::Null)
            }
        });
        assert!(!fielded(fuzzy).is_topk_prunable());
        assert!(!fielded(prefix).is_topk_prunable());
        assert!(!fielded(custom_tok).is_topk_prunable());

        // All / Exists have no Block-WAND-pruning weight (AllWeight / ExistsWeight use
        // Tantivy's default full scan), so they route to the cost model, never serial.
        assert!(!fielded(Query::All).is_topk_prunable());
        assert!(!fielded(Query::Exists).is_topk_prunable());

        // Parse strings: a plain token prunes; a parser metacharacter (wildcard/regex)
        // does not -- it can expand past a single posting list.
        let parse = |s: &str| Query::Parse {
            query_string: s.to_string(),
            lenient: None,
            conjunction_mode: None,
        };
        assert!(fielded(parse("alpha")).is_topk_prunable());
        assert!(fielded(parse("alpha_2")).is_topk_prunable());
        assert!(!fielded(parse("alpha*")).is_topk_prunable());
        assert!(!fielded(parse("/al.*/")).is_topk_prunable());
        assert!(!fielded(parse("-foo")).is_topk_prunable()); // negation, not a single posting list
        assert!(!fielded(parse("foo:bar")).is_topk_prunable()); // field qualifier
        assert!(!fielded(parse("(foo)")).is_topk_prunable()); // grouping
    }

    #[pg_test]
    fn topk_prunable_searchqueryinput_top_level_variants() {
        use crate::query::SearchQueryInput;
        use std::collections::BTreeMap;
        use std::sync::Arc;
        // Top-level (non-fielded) variants have no reliably-pruning weight.
        assert!(!SearchQueryInput::All.is_topk_prunable());
        assert!(
            !SearchQueryInput::TermSet {
                termset: Arc::new(BTreeMap::new())
            }
            .is_topk_prunable()
        );
        // A top-level plain parser term prunes; a metacharacter / operator does not.
        let parse = |s: &str| SearchQueryInput::Parse {
            query_string: s.to_string(),
            lenient: None,
            conjunction_mode: None,
        };
        assert!(parse("alpha").is_topk_prunable());
        assert!(!parse("alpha*").is_topk_prunable());
        assert!(!parse("-foo").is_topk_prunable());
    }
}
