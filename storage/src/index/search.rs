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

use crate::postgres::rel::PgSearchRelation;
use crate::schema::SearchFieldConfig;
use anyhow::Result;
use tantivy::Index;
use tantivy::schema::{FieldEntry, FieldType};
use tokenizers::manager::SearchTokenizerFilters;
use tokenizers::{
    SearchTokenizer, StoredFieldTokenizer, create_index_tokenizer_manager,
    create_normalizer_manager, register_index_tokenizers_into, register_normalizers_into,
};

/// Install this index's tokenizers on a freshly opened `index` by replacing its managers.
/// Only correct before any reader is built from `index`: replacement swaps this instance's
/// manager and leaves already-built readers holding the old one.
///
/// Reader opens defer this setup until the query reports that it needs tokenization, avoiding
/// analyzer registration for queries that never use it. Index writers still call it eagerly
/// while constructing the index, before any reader exists.
pub fn setup_tokenizers(index_relation: &PgSearchRelation, index: &mut Index) -> Result<()> {
    let (tokenizers, stored_fields) = collect_search_tokenizers(index_relation)?;
    let manager = create_index_tokenizer_manager(tokenizers, &stored_fields);
    index_relation.register_type_tokenizers(&manager);
    index.set_tokenizers(manager);
    index.set_fast_field_tokenizers(create_normalizer_manager());
    Ok(())
}

/// Install this index's tokenizers by registering into the managers `index` already shares
/// with live readers (e.g. a manifest's searcher). Registration mutates the shared registry,
/// so readers built before this call see the entries too. Unlike [`setup_tokenizers`], the
/// managers keep tantivy's default entries alongside ours; lookups are by name, so the extra
/// entries are inert.
///
/// Manifest capture deliberately builds its searcher without custom tokenizers. If the eventual
/// query needs them, reader construction calls this method lazily because replacing the managers
/// after that searcher exists would not update the managers it already holds.
pub fn register_tokenizers(index_relation: &PgSearchRelation, index: &Index) -> Result<()> {
    let (tokenizers, stored_fields) = collect_search_tokenizers(index_relation)?;
    register_index_tokenizers_into(index.tokenizers(), tokenizers, &stored_fields);
    index_relation.register_type_tokenizers(index.tokenizers());
    register_normalizers_into(index.fast_field_tokenizer());
    Ok(())
}

/// The tokenizer name persisted in the index's stored schema for a text (or JSON) field.
fn stored_tokenizer_name(field_entry: &FieldEntry) -> Option<&str> {
    match field_entry.field_type() {
        FieldType::Str(options) => options.get_indexing_options().map(|i| i.tokenizer()),
        FieldType::JsonObject(options) => {
            options.get_text_indexing_options().map(|i| i.tokenizer())
        }
        _ => None,
    }
}

/// Every tokenizer this index's fields can reference at query time, including the
/// deprecated-name aliases older index versions were built with, plus each field's tokenizer
/// paired with the name the index's stored schema holds for it.
fn collect_search_tokenizers(
    index_relation: &PgSearchRelation,
) -> Result<(Vec<SearchTokenizer>, Vec<StoredFieldTokenizer>)> {
    let schema = index_relation.schema()?;
    let categorized_fields = schema.categorized_fields();

    let mut tokenizers: Vec<SearchTokenizer> = Vec::new();
    let mut stored_fields: Vec<StoredFieldTokenizer> = Vec::new();
    for (search_field, _) in categorized_fields.iter() {
        if search_field.is_ctid() {
            continue;
        }

        let config = search_field.field_config();
        // `pdb.json_dynamic` text rules name their own tokenizers in the schema.
        tokenizers.extend(
            config
                .json_dynamic()
                .iter()
                .filter_map(|rule| rule.leaf.tokenizer().cloned()),
        );
        // Before 0.26.0, range fields used the default JSON tokenizer.
        let legacy_range_tokenizer =
            matches!(config, SearchFieldConfig::Range { .. }).then(SearchTokenizer::default);
        if let Some(tokenizer) = config.tokenizer().or(legacy_range_tokenizer.as_ref()) {
            tokenizers.push(tokenizer.clone());
            if let Some(stored_name) = stored_tokenizer_name(search_field.field_entry()) {
                stored_fields.push(StoredFieldTokenizer {
                    tokenizer: tokenizer.clone(),
                    stored_name: stored_name.to_string(),
                });
            }

            match tokenizer {
                // <= `0.20.5`, `unicode_words` was accidentally named `remove_emojis`, so we need to register the old name for backwards compatibility
                SearchTokenizer::UnicodeWords {
                    remove_emojis,
                    filters,
                } => {
                    tokenizers.push(SearchTokenizer::UnicodeWordsDeprecated {
                        remove_emojis: *remove_emojis,
                        filters: filters.clone(),
                    });

                    // Before #6873, any `unicode_words` typmod with at least one option (even
                    // `remove_emojis=false`) was parsed as `remove_emojis=true`, so indexes built
                    // then reference the `remove_emojis=true` tokenizer name
                    if !remove_emojis {
                        tokenizers.push(SearchTokenizer::UnicodeWords {
                            remove_emojis: true,
                            filters: filters.clone(),
                        });
                        tokenizers.push(SearchTokenizer::UnicodeWordsDeprecated {
                            remove_emojis: true,
                            filters: filters.clone(),
                        });
                    }
                }

                // <= `0.22.3`, Lindera tokenizers did not support user-specified keep_whitespace. They defaulted to true.
                // Going forward, they default to false (to match Lindera behavior), but we need to register the old ones
                // (that still default to false) for backwards compatibility
                SearchTokenizer::ChineseLindera {
                    filters,
                    keep_whitespace: _,
                } => {
                    tokenizers.push(SearchTokenizer::ChineseLinderaDeprecated(filters.clone()));
                }
                SearchTokenizer::JapaneseLindera {
                    filters,
                    keep_whitespace: _,
                } => {
                    tokenizers.push(SearchTokenizer::JapaneseLinderaDeprecated(filters.clone()));
                }
                SearchTokenizer::KoreanLindera {
                    filters,
                    keep_whitespace: _,
                } => {
                    tokenizers.push(SearchTokenizer::KoreanLinderaDeprecated(filters.clone()));
                }
                SearchTokenizer::Lindera {
                    language, filters, ..
                } => {
                    tokenizers.push(SearchTokenizer::LinderaDeprecated(
                        language.clone(),
                        filters.clone(),
                    ));
                }
                _ => {}
            }
        }

        if let Some(search_tokenizer) = config.search_tokenizer() {
            tokenizers.push(search_tokenizer.clone());
        }
    }

    if let Some(index_search_tokenizer) = index_relation.options().search_tokenizer() {
        tokenizers.push(index_search_tokenizer);
    }

    // In 0.19.0 we changed the default `remove_long` filter for the keyword tokenizer from `usize::MAX` to `None`
    // As such, the tokenizer name of `keyword` went from `keyword[remove_long=...]` to just `keyword[...]`
    // so this is necessary to maintain backwards compatibility with existing indexes
    #[allow(deprecated)]
    tokenizers.push(SearchTokenizer::KeywordDeprecated);
    #[allow(deprecated)]
    tokenizers.push(SearchTokenizer::Raw(
        SearchTokenizerFilters::keyword_deprecated().clone(),
    ));
    // In 0.20.0 we changed the default tokenizer from `simple` to `unicode_words`
    tokenizers.push(SearchTokenizer::Simple(SearchTokenizerFilters::default()));

    Ok((with_regex_legacy_names(tokenizers), stored_fields))
}

/// Regex tokenizers used to be named without their pattern, so every regex tokenizer with the
/// same filters registered under one name, and indexes built back then still reference it.
/// Each regex tokenizer is followed by its old-name twin, in the same order as before, so the
/// last one still owns the shared name, exactly as when those indexes were built.
fn with_regex_legacy_names(tokenizers: Vec<SearchTokenizer>) -> Vec<SearchTokenizer> {
    let mut out = Vec::with_capacity(tokenizers.len());
    for tokenizer in tokenizers {
        let legacy = match &tokenizer {
            SearchTokenizer::RegexTokenizer { pattern, filters } => {
                Some(SearchTokenizer::RegexTokenizerDeprecated {
                    pattern: pattern.clone(),
                    filters: filters.clone(),
                })
            }
            _ => None,
        };
        out.push(tokenizer);
        out.extend(legacy);
    }
    out
}
