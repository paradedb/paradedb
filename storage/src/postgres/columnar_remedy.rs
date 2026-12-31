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
use crate::api::tokenizers::typmod::load_typmod;
use crate::postgres::catalog::{format_type_name, lookup_index_expressions, lookup_type_name};
use crate::postgres::deparse::deparse_expr;
use crate::postgres::index::root_index_name;
use crate::postgres::planner_warnings::{WarningText, shared_warning_text};
use crate::postgres::rel::PgSearchRelation;
use crate::postgres::utils::{FieldSource, resolve_base_type, strip_tokenizer_cast};
use crate::schema::SearchFieldType;
use pgrx::pg_sys;
use pgrx::pg_sys::panic::ErrorReport;
use pgrx::spi::quote_identifier;
use pgrx::{PgLogLevel, PgSqlErrorCode};

/// A field that a scan can't read from `index`. Building its message reads the catalog, so only a
/// scan that reports the field does it.
#[derive(Debug, Clone)]
pub struct UnreadableField {
    /// How the message shows the field.
    what: String,
    index: PgSearchRelation,
    field: FieldName,
    lacks: Lacks,
    /// Fields with the same `owner` and message share one text.
    owner: pg_sys::Oid,
}

#[derive(Debug, Clone, Copy)]
enum Lacks {
    ColumnarStorage,
    /// The index doesn't have the ORDER BY column, which is of this type.
    Column(pg_sys::Oid),
    /// The scan can't sort by a column of this type, even if it is indexed.
    SortableType(pg_sys::Oid),
    /// No field of the index sorts by the ORDER BY expression, which is of this type.
    Expression {
        type_oid: pg_sys::Oid,
        indexable: bool,
    },
}

impl UnreadableField {
    pub fn not_columnar(what: String, index: &PgSearchRelation, field: &str) -> Self {
        Self::new(what, index, field, Lacks::ColumnarStorage)
    }

    /// An ORDER BY column that is not in `index`. The message shows it as `shown`.
    pub fn not_indexed(
        shown: String,
        index: &PgSearchRelation,
        column: &str,
        type_oid: pg_sys::Oid,
    ) -> Self {
        Self::new(shown, index, column, Lacks::Column(type_oid))
    }

    /// An ORDER BY column that the scan can't sort by because of its type.
    pub fn unsortable(
        shown: String,
        index: &PgSearchRelation,
        column: &str,
        type_oid: pg_sys::Oid,
    ) -> Self {
        Self::new(shown, index, column, Lacks::SortableType(type_oid))
    }

    /// An ORDER BY expression that no field of `index` sorts. The message shows it as `shown`,
    /// and so does the HINT when the scan can sort by it as an index field.
    pub fn unsorted_expression(
        shown: String,
        index: &PgSearchRelation,
        type_oid: pg_sys::Oid,
        indexable: bool,
    ) -> Self {
        let lacks = Lacks::Expression {
            type_oid,
            indexable,
        };
        Self::new(shown, index, "", lacks)
    }

    fn new(what: String, index: &PgSearchRelation, field: &str, lacks: Lacks) -> Self {
        Self {
            what,
            index: index.clone(),
            field: field.into(),
            lacks,
            owner: index.oid(),
        }
    }

    /// The indexes of a table's partitions give the same text, so they can share it through the
    /// table's OID.
    pub fn shared_through(self, owner: pg_sys::Oid) -> Self {
        Self { owner, ..self }
    }

    /// The message that `wrap` makes from the reason. It points to the HINT when there is one.
    pub fn text(&self, wrap: impl Fn(&str) -> String) -> WarningText {
        shared_warning_text((self.owner, wrap(&self.what)), || self.build_text(&wrap))
    }

    fn build_text(&self, wrap: impl Fn(&str) -> String) -> WarningText {
        let what = &self.what;
        let index_name = root_index_name(&self.index);
        let (reason, remedy, pointer) = match self.lacks {
            Lacks::ColumnarStorage => (
                format!("{what} is not columnar in index \"{index_name}\""),
                columnar_remedy(&self.index, &self.field),
                "Enable columnar storage as shown in the HINT.",
            ),
            Lacks::Column(type_oid) if is_sortable_type(type_oid) => (
                format!("ORDER BY column {what} is not in index \"{index_name}\""),
                add_column_remedy(&self.index, &self.field, type_oid),
                "Add the column to the index as shown in the HINT.",
            ),
            Lacks::Column(type_oid) | Lacks::SortableType(type_oid) => {
                let type_name = format_type_name(type_oid);
                let reason = format!("cannot sort by column {what} of type {type_name}");
                return WarningText::from(wrap(&reason)).or_feature_request();
            }
            Lacks::Expression {
                type_oid,
                indexable: true,
            } if sorts_as_text(type_oid).is_some() => (
                format!(
                    "ORDER BY expression {what} is not a sortable field of index \"{index_name}\""
                ),
                add_expression_remedy(&self.index, what, type_oid),
                "Add the expression to the index as shown in the HINT.",
            ),
            Lacks::Expression { .. } => {
                let reason = format!("cannot sort by expression {what}");
                return WarningText::from(wrap(&reason)).or_feature_request();
            }
        };
        let message = wrap(&reason);
        let message = match remedy {
            Some(_) => format!("{}. {pointer}", message.trim_end_matches('.')),
            None => message,
        };
        WarningText {
            message,
            hint: remedy,
        }
        .or_feature_request()
    }

    /// Raises an ERROR with the message that `wrap` makes from the reason.
    pub fn report(&self, wrap: impl Fn(&str) -> String) -> ! {
        let text = self.build_text(wrap);
        let mut report = ErrorReport::new(
            PgSqlErrorCode::ERRCODE_INVALID_PARAMETER_VALUE,
            text.message,
            pgrx::function_name!(),
        );
        if let Some(hint) = text.hint {
            report = report.set_hint(hint);
        }
        report.report(PgLogLevel::ERROR);
        unreachable!("an ERROR does not return")
    }
}

/// Whether a column of this type can be indexed and sorted by a scan. This includes ranges, which
/// only Top K can sort.
pub fn is_sortable_type(type_oid: pg_sys::Oid) -> bool {
    let is_array = resolve_base_type(type_oid.into()).is_some_and(|(_, is_array)| is_array);
    let field_type = SearchFieldType::try_from_type_info(type_oid.into(), -1, type_oid, None);
    !is_array
        && field_type.is_ok_and(|field_type| {
            !matches!(
                field_type,
                SearchFieldType::Json(_) | SearchFieldType::Vector(..)
            )
        })
}

/// How to add `column`, of type `type_oid`, to `index` so that a scan can sort by it.
/// `None` for a type that may not sort once indexed.
fn add_column_remedy(
    index: &PgSearchRelation,
    column: &str,
    type_oid: pg_sys::Oid,
) -> Option<String> {
    // An unaliased expression uses its column's name. An index can't have two fields with the
    // same name.
    if index.schema().ok()?.search_field(column).is_some() {
        return None;
    }
    let column = quote_identifier(column);
    // Text has no columnar storage by default. The column isn't searched yet, so a tokenizer that
    // keeps the value as is changes no results.
    let field = if sorts_as_text(type_oid)? {
        format!("({column}::pdb.literal)")
    } else {
        column
    };
    Some(format!(
        "Recreate index \"{}\" and add {field} to its columns.",
        root_index_name(index)
    ))
}

/// How to add `expression`, of type `type_oid`, to `index` so that a scan can sort by it.
/// `None` for a type that may not sort once indexed.
fn add_expression_remedy(
    index: &PgSearchRelation,
    expression: &str,
    type_oid: pg_sys::Oid,
) -> Option<String> {
    let schema = index.schema().ok()?;
    let name = std::iter::once("sort_key".to_string())
        .chain((2..).map(|n| format!("sort_key{n}")))
        .find(|name| schema.search_field(name).is_none())?;
    let cast = if sorts_as_text(type_oid)? {
        format!("pdb.literal('alias={name}')")
    } else {
        format!("pdb.alias('{name}')")
    };
    Some(format!(
        "Recreate index \"{}\" and add ({expression}::{cast}) to its columns.",
        root_index_name(index)
    ))
}

/// Whether an index field of this type needs a text tokenizer to sort like the original values.
/// `None` for a type that may not sort once indexed.
pub fn sorts_as_text(type_oid: pg_sys::Oid) -> Option<bool> {
    match unsafe { pg_sys::getBaseType(type_oid) } {
        pg_sys::INT2OID
        | pg_sys::INT4OID
        | pg_sys::INT8OID
        | pg_sys::FLOAT4OID
        | pg_sys::FLOAT8OID
        | pg_sys::NUMERICOID
        | pg_sys::BOOLOID
        | pg_sys::DATEOID
        | pg_sys::TIMEOID
        | pg_sys::TIMESTAMPOID
        | pg_sys::TIMESTAMPTZOID
        | pg_sys::UUIDOID => Some(false),
        pg_sys::TEXTOID | pg_sys::VARCHAROID => Some(true),
        _ => None,
    }
}

/// How to add columnar storage to a text or JSON field of `index`. `None` when the field has no
/// tokenizer that `'columnar=true'` can be added to, when the deprecated `text_fields` or
/// `json_fields` option configures it, or when the columnar value would differ from the column.
///
/// The setting is on the JSON column, so the remedy for a JSON path changes its parent column.
/// A different tokenizer changes which rows a search matches, so the remedy keeps the tokenizer
/// and its options.
fn columnar_remedy(index: &PgSearchRelation, field: &str) -> Option<String> {
    let root = FieldName::from(field).root();
    if has_v1_field_config(index, &root) {
        return None;
    }
    let index_name = root_index_name(index);

    let schema = index.schema().ok()?;
    let (search_field, data) = schema.search_field_with_data(&root)?;
    // `pdb.json_dynamic` takes no `columnar` option.
    if data.is_array || search_field.has_dynamic_json_values() {
        return None;
    }
    let (tokenizer, options) = match search_field.field_type() {
        SearchFieldType::Tokenized(oid, typmod, _) => {
            let parsed = load_typmod(typmod).ok()?;
            let options = (0..parsed.len()).map(|i| parsed[i].to_string()).collect();
            (lookup_type_name(oid)?, options)
        }
        SearchFieldType::Text(oid) | SearchFieldType::Json(oid)
            if [
                pg_sys::TEXTOID,
                pg_sys::VARCHAROID,
                pg_sys::JSONOID,
                pg_sys::JSONBOID,
            ]
            .contains(&oid) =>
        {
            // The default tokenizer of these types.
            ("unicode_words".to_string(), Vec::new())
        }
        _ => return None,
    };
    if tokenizer == "alias" || !keeps_original_value(&options) {
        return None;
    }
    let columnar = tokenizer_cast(&tokenizer, &with_columnar(&options));

    match data.source {
        FieldSource::Heap { attno } => {
            let heap = index.heap_relation()?;
            let column = quote_identifier(heap.tuple_desc().get(attno)?.name());
            Some(replace_remedy(
                &index_name,
                &column,
                &format!("({column}::{columnar})"),
            ))
        }
        FieldSource::Expression { att_idx, .. } => {
            // `pg_get_indexdef` prints these, not the folded `index_expressions()`.
            let expression = *lookup_index_expressions(index.oid()).get(att_idx)?;
            let tokenized = matches!(search_field.field_type(), SearchFieldType::Tokenized(..));
            let operand = deparse_expr(None, index, strip_tokenizer_cast(expression));
            let current = if tokenized {
                format!("({operand}::{})", tokenizer_cast(&tokenizer, &options))
            } else {
                format!("({operand})")
            };
            Some(replace_remedy(
                &index_name,
                &current,
                &format!("({operand}::{columnar})"),
            ))
        }
        FieldSource::CompositeField {
            composite_type_oid, ..
        } => {
            let type_name = format_type_name(composite_type_oid);
            Some(format!(
                "Drop index \"{index_name}\", change field \"{root}\" of type {type_name} to \
                 type {columnar}, and create the index again. This adds columnar storage and \
                 keeps the tokenizer and its options."
            ))
        }
    }
}

fn replace_remedy(index_name: &str, current: &str, columnar: &str) -> String {
    format!(
        "Recreate index \"{index_name}\" and replace {current} with {columnar}. \
         This adds columnar storage and keeps the tokenizer and its options."
    )
}

/// Whether the `text_fields` or `json_fields` option of `index` configures `field`. The field's
/// tokenizer is then in that option, not in the column list.
fn has_v1_field_config(index: &PgSearchRelation, field: &str) -> bool {
    let field = FieldName::from(field);
    let options = index.options();
    options
        .text_config()
        .as_ref()
        .is_some_and(|configs| configs.contains_key(&field))
        || options
            .json_config()
            .as_ref()
            .is_some_and(|configs| configs.contains_key(&field))
}

/// A `normalizer` other than `raw` stores a changed value, which can't sort or group the
/// column's values.
fn keeps_original_value(options: &[String]) -> bool {
    options.iter().all(|option| {
        option.split_once('=').is_none_or(|(key, value)| {
            !key.trim().eq_ignore_ascii_case("normalizer")
                || value.trim().eq_ignore_ascii_case("raw")
        })
    })
}

/// `pdb.<tokenizer>` with `options`, the way `CREATE INDEX` takes it.
fn tokenizer_cast(tokenizer: &str, options: &[String]) -> String {
    if options.is_empty() {
        return format!("pdb.{tokenizer}");
    }
    let options = options
        .iter()
        .map(|option| format!("'{option}'"))
        .collect::<Vec<_>>()
        .join(", ");
    format!("pdb.{tokenizer}({options})")
}

/// `options` with `columnar=true` in place of any other `columnar` setting.
fn with_columnar(options: &[String]) -> Vec<String> {
    options
        .iter()
        .filter(|option| {
            option
                .split_once('=')
                .is_none_or(|(key, _)| !key.trim().eq_ignore_ascii_case("columnar"))
        })
        .cloned()
        .chain(std::iter::once("columnar=true".to_string()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{keeps_original_value, tokenizer_cast, with_columnar};

    fn options(options: &[&str]) -> Vec<String> {
        options.iter().map(|option| option.to_string()).collect()
    }

    #[test]
    fn tokenizer_without_options() {
        assert_eq!(tokenizer_cast("simple", &[]), "pdb.simple");
        assert_eq!(
            tokenizer_cast("simple", &with_columnar(&[])),
            "pdb.simple('columnar=true')"
        );
    }

    #[test]
    fn tokenizer_options_are_kept_in_order() {
        assert_eq!(
            tokenizer_cast(
                "ngram",
                &with_columnar(&options(&["3", "5", "alias=ngram"]))
            ),
            "pdb.ngram('3', '5', 'alias=ngram', 'columnar=true')"
        );
    }

    #[test]
    fn only_a_raw_normalizer_keeps_the_original_value() {
        assert!(keeps_original_value(&options(&["alias=name"])));
        assert!(keeps_original_value(&options(&["normalizer=raw"])));
        assert!(!keeps_original_value(&options(&[
            "lowercase=false",
            "normalizer=lowercase"
        ])));
    }

    #[test]
    fn columnar_false_is_replaced() {
        assert_eq!(
            tokenizer_cast(
                "literal_normalized",
                &with_columnar(&options(&["columnar=false", "alias=name"]))
            ),
            "pdb.literal_normalized('alias=name', 'columnar=true')"
        );
        assert_eq!(
            with_columnar(&options(&["columnar = FALSE"])),
            options(&["columnar=true"])
        );
    }
}
