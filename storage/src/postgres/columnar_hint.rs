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
use crate::postgres::rel::PgSearchRelation;
use pgrx::{IntoDatum, PgOid, direct_function_call, pg_sys};

/// The `HINT` for a text or JSON field of `index` that lacks columnar storage.
///
/// It names the index column to change. A JSON path names its parent JSON column, which holds
/// the setting. A different tokenizer would change which rows a search matches, so the hint
/// keeps the column's tokenizer and adds `'columnar=true'` to its options.
pub fn columnar_hint(index: &PgSearchRelation, field: &str) -> String {
    let column = FieldName::from(field).root();
    let index_name = index.name();
    let rewrite = index_column_definition(index, &column)
        .and_then(|current| Some((with_columnar(&current)?, current)));
    match rewrite {
        Some((columnar, current)) => format!(
            "Recreate index \"{index_name}\" and replace {current} with {columnar}. \
             This adds columnar storage and keeps the tokenizer and its options."
        ),
        None => format!(
            "Recreate index \"{index_name}\" with 'columnar=true' in the tokenizer options of \
             column \"{column}\". Keep the tokenizer and its other options."
        ),
    }
}

/// The definition of the index column that holds `column`, as `pg_get_indexdef` prints it.
/// `None` unless the column is text or JSON, either with a tokenizer cast or of a type that
/// `pdb.unicode_words` reads the same way.
fn index_column_definition(index: &PgSearchRelation, column: &str) -> Option<String> {
    let schema = index.schema().ok()?;
    let (field, data) = schema.search_field_with_data(column)?;
    if data.is_array || !(field.is_text() || field.is_json()) {
        return None;
    }
    let colno = i32::try_from(data.attno + 1).ok()?;
    let definition = unsafe {
        direct_function_call::<String>(
            pg_sys::pg_get_indexdef_ext,
            &[
                index.oid().into_datum(),
                colno.into_datum(),
                true.into_datum(),
            ],
        )
    }?;
    let plain_text_or_json = matches!(
        data.base_oid,
        PgOid::BuiltIn(
            pg_sys::BuiltinOid::TEXTOID
                | pg_sys::BuiltinOid::VARCHAROID
                | pg_sys::BuiltinOid::JSONOID
                | pg_sys::BuiltinOid::JSONBOID
        )
    );
    (plain_text_or_json || definition.contains("::pdb.")).then_some(definition)
}

/// `definition` with `'columnar=true'` in its tokenizer options. A column without a tokenizer
/// cast uses the default tokenizer, `pdb.unicode_words`.
fn with_columnar(definition: &str) -> Option<String> {
    let inner = definition
        .strip_prefix('(')
        .and_then(|d| d.strip_suffix(')'))
        .unwrap_or(definition);
    let Some(cast) = inner.rfind("::pdb.") else {
        if definition.contains("::") {
            return None;
        }
        return Some(format!(
            "({definition}::pdb.unicode_words('columnar=true'))"
        ));
    };
    let (expression, tokenizer) = inner.split_at(cast + "::".len());
    let name_end = tokenizer["pdb.".len()..]
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .map_or(tokenizer.len(), |end| end + "pdb.".len());
    let (name, options) = tokenizer.split_at(name_end);
    let options = if options.is_empty() {
        "('columnar=true')".to_string()
    } else if options.contains("'columnar=false'") {
        options.replace("'columnar=false'", "'columnar=true'")
    } else {
        let args = options.strip_prefix('(')?.strip_suffix(')')?;
        format!("({args}, 'columnar=true')")
    };
    Some(format!("({expression}{name}{options})"))
}

#[cfg(test)]
mod tests {
    use super::with_columnar;

    #[test]
    fn plain_column_uses_the_default_tokenizer() {
        assert_eq!(
            with_columnar("title").as_deref(),
            Some("(title::pdb.unicode_words('columnar=true'))")
        );
    }

    #[test]
    fn expression_is_cast_as_a_whole() {
        assert_eq!(
            with_columnar("(first || last)").as_deref(),
            Some("((first || last)::pdb.unicode_words('columnar=true'))")
        );
    }

    #[test]
    fn tokenizer_without_options() {
        assert_eq!(
            with_columnar("((name)::pdb.simple)").as_deref(),
            Some("((name)::pdb.simple('columnar=true'))")
        );
    }

    #[test]
    fn tokenizer_options_are_kept() {
        assert_eq!(
            with_columnar("((description)::pdb.ngram('3', '5', 'alias=ngram'))").as_deref(),
            Some("((description)::pdb.ngram('3', '5', 'alias=ngram', 'columnar=true'))")
        );
        assert_eq!(
            with_columnar("((body)::pdb.regex_pattern('(a|b)'))").as_deref(),
            Some("((body)::pdb.regex_pattern('(a|b)', 'columnar=true'))")
        );
    }

    #[test]
    fn explicit_columnar_false_is_replaced() {
        assert_eq!(
            with_columnar("((name)::pdb.literal('columnar=false'))").as_deref(),
            Some("((name)::pdb.literal('columnar=true'))")
        );
    }

    #[test]
    fn other_casts_get_no_rewrite() {
        assert_eq!(with_columnar("((name)::text)"), None);
    }
}
