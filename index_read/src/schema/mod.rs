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

pub use storage::schema::*;

use crate::query::{QueryError, Remedy, SearchQueryInput, pdb_query::pdb};
use tokenizers::SearchTokenizer;

pub trait SearchIndexSchemaQueryExt {
    fn null_guard(&self, query: &SearchQueryInput) -> Option<SearchQueryInput>;
}

pub fn unscored_guard(guard: SearchQueryInput) -> SearchQueryInput {
    SearchQueryInput::ConstScore {
        query: Box::new(guard),
        score: 0.0,
    }
}

impl SearchIndexSchemaQueryExt for SearchIndexSchema {
    /// Returns an additional existence check without replacing the original query.
    ///
    /// For a scalar fast field, `color @@@ 'blue'` gets an `exists(color)` guard.
    /// Both 'red' and NULL fail to match 'blue', but the guard distinguishes them:
    /// 'red' exists, so the predicate returns FALSE; NULL is missing, so it returns NULL.
    ///
    /// A compound search query such as `exists(color) AND NOT term(color, 'red')`
    /// gets no guard: a missing color makes that whole query FALSE, not NULL.
    fn null_guard(&self, query: &SearchQueryInput) -> Option<SearchQueryInput> {
        let field = match query {
            SearchQueryInput::WithIndex { query, .. }
            | SearchQueryInput::Boost { query, .. }
            | SearchQueryInput::ConstScore { query, .. } => return self.null_guard(query),
            SearchQueryInput::Null => return Some(SearchQueryInput::Empty),
            SearchQueryInput::DisjunctionMax { disjuncts, .. } => {
                // An OR is known if any predicate matches or every predicate is known.
                let must: Vec<_> = disjuncts
                    .iter()
                    .filter_map(|q| self.null_guard(q))
                    .collect();
                return (!must.is_empty()).then(|| {
                    SearchQueryInput::boolean_disjunction(vec![
                        query.clone(),
                        SearchQueryInput::Boolean {
                            must,
                            should: vec![],
                            must_not: vec![],
                            minimum_should_match: None,
                        },
                    ])
                });
            }
            SearchQueryInput::FieldedQuery { field, .. } if !query.is_exists() => field,
            _ => return None,
        };
        let search_field = self.search_field(field)?;
        if !search_field.is_fast() {
            return None;
        }

        // Empty arrays and JSON can have no indexed values without being SQL NULL.
        let root = search_field.field_name().root();
        if self
            .categorized_fields()
            .iter()
            .find(|(field, _)| field.field_name().root() == root)
            .is_some_and(|(_, data)| data.is_array || data.is_json)
        {
            return None;
        }

        Some(SearchQueryInput::FieldedQuery {
            field: field.root().into(),
            query: pdb::Query::Exists,
        })
    }
}

pub trait SearchFieldQueryExt: Sized {
    fn with_positions(self) -> Result<Self, QueryError>;
    fn with_phrase_positions(self, needs_positions: bool) -> Result<Self, QueryError>;
}

impl SearchFieldQueryExt for SearchField {
    fn with_positions(self) -> Result<Self, QueryError> {
        if self.supports_positions() {
            return Ok(self);
        }
        let field = self.field_name().clone();
        let mut cause = String::new();
        let mut remedy = None;
        match self.field_config().tokenizer() {
            // A tokenizer cast would discard the field rules in `pdb.json_dynamic`.
            _ if self.json_dynamic().is_some() => {}
            Some(SearchTokenizer::Ngram {
                min_gram,
                max_gram,
                prefix_only,
                ..
            }) if min_gram == max_gram => {
                let prefix = if *prefix_only {
                    "'prefix_only=true',"
                } else {
                    ""
                };
                // The index can omit positions even when the tokenizer supplies them.
                let record = if self
                    .field_entry()
                    .field_type()
                    .get_index_record_option()
                    .is_some_and(|option| option.has_positions())
                {
                    ""
                } else {
                    ",'record=position'"
                };
                remedy = Some(Remedy {
                    action: "Recreate the index as shown in the HINT.",
                    hint: format!(
                        "Use pdb.ngram({min_gram},{max_gram},{prefix}'positions=true'{record}) \
                         for field '{field}'. Keep the other tokenizer options."
                    ),
                });
            }
            Some(SearchTokenizer::Ngram {
                min_gram, max_gram, ..
            }) => {
                cause = format!(
                    ". pdb.ngram({min_gram},{max_gram}) cannot record positions because its grams \
                     have different sizes"
                );
            }
            _ if !self.is_text() && !self.is_json() => {
                cause = ". Phrase and proximity queries apply only to text and JSON fields".into();
            }
            _ => {}
        }
        Err(QueryError::PositionsRequired {
            field,
            cause,
            remedy,
        })
    }

    /// Single-token tokenizers (`literal`, `literal_normalized`, `keyword`) default to
    /// `record = basic` without positions. A single-term phrase executes as a `TermQuery` (or
    /// single-term prefix range) and needs no positions, while a multi-term phrase requires real
    /// indexed positions.
    fn with_phrase_positions(self, needs_positions: bool) -> Result<Self, QueryError> {
        if !needs_positions
            && (self.is_text() || self.is_json())
            && self
                .field_config()
                .tokenizer()
                .is_some_and(SearchTokenizer::is_single_token)
        {
            return Ok(self);
        }
        self.with_positions()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pgrx::pg_sys;
    use tantivy::schema::TextOptions;

    fn make_text_field(text_json: serde_json::Value) -> SearchField {
        let field_config = SearchFieldConfig::text_from_json(text_json).unwrap();
        let opts: TextOptions = field_config.clone().into();
        let mut builder = tantivy::schema::Schema::builder();
        let field = builder.add_text_field("body", opts);
        let schema = builder.build();
        SearchField::for_testing(
            field,
            &schema,
            SearchFieldType::Text(pg_sys::TEXTOID),
            field_config,
        )
    }

    #[test]
    fn keyword_allows_only_single_term_phrases_without_positions() {
        let field = make_text_field(serde_json::json!({ "tokenizer": { "type": "keyword" } }));
        assert!(field.clone().with_phrase_positions(false).is_ok());
        assert!(matches!(
            field.with_phrase_positions(true),
            Err(QueryError::PositionsRequired { .. })
        ));
    }

    #[test]
    fn non_literal_fields_still_reject_single_term_phrase_without_positions() {
        let simple_basic = make_text_field(serde_json::json!({
            "tokenizer": { "type": "default" },
            "record": "basic"
        }));
        assert!(matches!(
            simple_basic.with_phrase_positions(false),
            Err(QueryError::PositionsRequired { .. })
        ));

        let ngram_no_pos = make_text_field(serde_json::json!({
            "tokenizer": { "type": "ngram", "min_gram": 3, "max_gram": 3, "prefix_only": false }
        }));
        assert!(matches!(
            ngram_no_pos.with_phrase_positions(false),
            Err(QueryError::PositionsRequired { .. })
        ));
    }
}
