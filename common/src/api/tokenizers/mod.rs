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

use crate::postgres::catalog::{
    is_citext_oid, lookup_type_category, lookup_type_name, lookup_typoid,
};
use once_cell::sync::Lazy;
use pgrx::callconv::{Arg, ArgAbi, BoxRet, FcInfo};
use pgrx::pgrx_sql_entity_graph::metadata::{
    ArgumentError, ReturnsError, ReturnsRef, SqlMappingRef, SqlTranslatable, TypeOrigin,
};
use pgrx::{FromDatum, IntoDatum, pg_sys};
use std::marker::PhantomData;
use tokenizers::SearchTokenizer;
use tokenizers::manager::{LinderaLanguage, SearchTokenizerFilters};

pub mod json_dynamic;
pub mod typmod;

/// Internal structure to store bytes from any type along with the info
/// needed to recover what type it is.
#[repr(C)]
pub struct DatumWithType {
    // varlena header
    vl_len_: pg_sys::varlena,
    // contents, separate for convenience with vardata functions.
    contents: DatumWithTypeContents,
}

#[repr(C)]
struct DatumWithTypeContents {
    // magic number to identify wrapped datums
    magic: u32,
    // Metadata needed when extracting the wrapped data
    elem_length: i16,
    elem_by_val: bool,
    // Reserved padding; always written as 0.
    _padding: u8,
    // original type OID
    typoid: pg_sys::Oid,
    // underlying types data goes here
}

// Check that there's no extra padding
const _: () = assert!(
    std::mem::size_of::<DatumWithType>()
        == std::mem::size_of::<i32>()
            + std::mem::size_of::<u32>()
            + std::mem::size_of::<i16>()
            + std::mem::size_of::<bool>()
            + std::mem::size_of::<u8>()
            + std::mem::size_of::<pg_sys::Oid>()
);

// Magic number: "err\0" - includes null bytes to ensure no valid text string can match
// (PostgreSQL text values cannot contain embedded nulls). Prints as the string "err" if
// interpreted as TEXT, making it a bit easier to catch.
const ALIAS_MAGIC: u32 = u32::from_ne_bytes(*b"err\0");

impl DatumWithType {
    pub unsafe fn new(mut datum: pg_sys::Datum, typoid: pg_sys::Oid) -> *mut Self {
        use std::mem::size_of;

        // load metadata about the underlying type.
        let mut elem_length = 0;
        let mut elem_by_val = false;
        // Check that the data section is sufficiently aligned to store any
        // type. So we don't need to use `elem_align`
        const _: () = assert!(std::mem::size_of::<DatumWithType>().is_multiple_of(8));
        let mut _elem_align = 0;
        pg_sys::get_typlenbyvalalign(typoid, &mut elem_length, &mut elem_by_val, &mut _elem_align);

        // Ensure that the data isn't TOASTed.
        if elem_length == -1 {
            datum = pg_sys::pg_detoast_datum(datum.cast_mut_ptr()).into();
        }

        // based on Postgres's `att_addlength_datum`
        // (specifically `att_addlength_pointer` which it calls)
        let data_len = if elem_length > 0 {
            elem_length as usize
        } else if elem_length == -1 {
            pgrx::VARSIZE_ANY!(datum.cast_mut_ptr::<pg_sys::varlena>()).get() as usize
        } else {
            unreachable!("tried to pass a C string as a tokenizer")
        };

        // DatumWithType is a multiple of 8bytes (the largest alignment
        // postgres uses) so we don't need any additional aligning.
        let size = size_of::<DatumWithType>() + data_len;
        let ptr = pg_sys::palloc(size).cast::<DatumWithType>();

        *ptr = DatumWithType {
            vl_len_: pg_sys::varlena::default(),
            contents: DatumWithTypeContents {
                // Set the magic number to identify this as a wrapped datum
                // This prevents false positives when text happens to be the same size
                magic: ALIAS_MAGIC,
                elem_length,
                elem_by_val,
                _padding: 0,
                // set the original type OID and the actual datum value
                typoid,
            },
        };

        // Set the varlena header so Postgres knows the length.
        let header: *mut pg_sys::varlena = &raw mut (*ptr).vl_len_;
        pgrx::SET_VARSIZE_4B!(header, size as i32);

        // Copy in the data for the underlying type
        // (based on Postgres's `ArrayCastAndSet()`).
        let data_ptr = ptr.add(1).cast::<u8>();
        if elem_by_val {
            crate::postgres::utils::store_att_byval(
                data_ptr.cast(),
                datum,
                data_len.try_into().unwrap(),
            );
        } else {
            data_ptr.copy_from(datum.cast_mut_ptr(), data_len);
        }

        ptr
    }

    /// Returns the a Datum for the underlying type,
    /// along with its type Oid if it isn't a text type
    /// SAFETY: datum must be a pointer to a valid `DatumWithType`
    pub unsafe fn get_underlying_type(this: pg_sys::Datum) -> (pg_sys::Datum, Option<pg_sys::Oid>) {
        use std::mem::offset_of;

        // It would be nice to use pg_detoast_datum_packed(), but then if the
        // stored type was using the 4B header reading it could be unaligned.
        let ptr = pg_sys::pg_detoast_datum(this.cast_mut_ptr());
        debug_assert!(!ptr.is_null());

        let vl_len = pgrx::VARSIZE_ANY!(ptr).get() as usize;
        let minimum_size = std::mem::size_of::<DatumWithTypeContents>();

        // Check both size AND magic number to avoid false positives.
        // NOTE: False negatives are less risky than false positives since
        //       any element of this type is prefixed with the valid C string
        //       `err`
        if vl_len < minimum_size
            || pgrx::VARDATA_ANY!(ptr)
                .get()
                .byte_add(offset_of!(DatumWithTypeContents, magic))
                .cast::<u32>()
                .read_unaligned()
                != ALIAS_MAGIC
        {
            // Must have been a text type, return the detoasted value as-is
            return (pg_sys::Datum::from(ptr), None);
        }

        let contents_ptr = pgrx::VARDATA_ANY!(ptr)
            .get()
            .cast::<DatumWithTypeContents>();
        let contents = contents_ptr.read();

        let data_ptr = contents_ptr.add(1).cast();
        let underlying = crate::postgres::utils::fetch_att(
            data_ptr,
            contents.elem_by_val,
            contents.elem_length.into(),
        );
        (underlying, Some(contents.typoid))
    }
}

use crate::schema::{IndexRecordOption, SearchFieldConfig};

pub use crate::api::tokenizers::typmod::{
    AliasTypmod, ChineseCompatibleTypmod, EdgeNgramTypmod, GenericTypmod, JiebaTypmod,
    LinderaTypmod, NgramTypmod, RegexTypmod, Typmod, UncheckedTypmod, UnicodeWordsTypmod,
};

// if a ::pdb.<tokenizer> cast is used, ie ::pdb.simple, ::pdb.lindera, etc.
#[inline]
pub fn type_is_tokenizer(oid: pg_sys::Oid) -> bool {
    // TODO:  could this benefit from a local cache?
    lookup_type_category(oid)
        .map(|c| c == b't')
        .unwrap_or(false)
}
// if a ::pdb.alias cast is used
#[inline]
pub fn type_is_alias(oid: pg_sys::Oid) -> bool {
    // TODO:  could this benefit from a local cache?
    Some(oid) == lookup_typoid(c"pdb", c"alias")
}
// only fields that could contain text can be tokenized
#[inline]
pub fn type_can_be_tokenized(oid: pg_sys::Oid) -> bool {
    [
        pg_sys::VARCHAROID,
        pg_sys::TEXTOID,
        pg_sys::JSONOID,
        pg_sys::JSONBOID,
        pg_sys::TEXTARRAYOID,
        pg_sys::VARCHARARRAYOID,
    ]
    .contains(&oid)
        || is_citext_oid(oid)
}
// given an oid and typmod, return the alias name if it is an alias, otherwise return None
#[inline]
pub fn try_get_alias(oid: pg_sys::Oid, typmod: Typmod) -> Option<String> {
    if type_is_alias(oid) {
        AliasTypmod::try_from(typmod)
            .unwrap_or_else(|e| e.report())
            .alias()
    } else if type_is_tokenizer(oid) {
        UncheckedTypmod::try_from(typmod)
            .unwrap_or_else(|e| e.report())
            .alias()
    } else {
        None
    }
}

fn tokenizer_from_name(name: &str) -> Option<SearchTokenizer> {
    Some(match name {
        "simple" => SearchTokenizer::Simple(SearchTokenizerFilters::default()),
        "lindera" => SearchTokenizer::Lindera {
            language: LinderaLanguage::default(),
            filters: SearchTokenizerFilters::default(),
            keep_whitespace: false,
            nfkc: false,
            reading_form: false,
        },
        "icu" => SearchTokenizer::ICUTokenizer(SearchTokenizerFilters::default()),
        "jieba" => SearchTokenizer::Jieba {
            chinese_convert: None,
            search_mode: true,
            filters: SearchTokenizerFilters::default(),
        },
        "ngram" => SearchTokenizer::Ngram {
            min_gram: 0,
            max_gram: 0,
            prefix_only: false,
            positions: false,
            filters: SearchTokenizerFilters::default(),
        },
        "edge_ngram" => SearchTokenizer::EdgeNgram {
            min_gram: 0,
            max_gram: 0,
            token_chars: vec![],
            filters: SearchTokenizerFilters::default(),
        },
        "whitespace" => SearchTokenizer::WhiteSpace(SearchTokenizerFilters::default()),
        "literal" => SearchTokenizer::Keyword,
        "literal_normalized" => {
            SearchTokenizer::LiteralNormalized(SearchTokenizerFilters::default())
        }
        "chinese_compatible" => SearchTokenizer::ChineseCompatible {
            chinese_convert: None,
            filters: SearchTokenizerFilters::default(),
        },
        "regex_pattern" => SearchTokenizer::RegexTokenizer {
            pattern: "".to_string(),
            filters: Default::default(),
        },
        "source_code" => SearchTokenizer::SourceCode(SearchTokenizerFilters::default()),
        "unicode_words" | "unicode" => SearchTokenizer::UnicodeWords {
            remove_emojis: false,
            filters: SearchTokenizerFilters::default(),
        },
        _ => return None,
    })
}

pub fn tokenizer_from_expression(expr: &str) -> Option<SearchTokenizer> {
    let (name, inner) = match expr.find('(') {
        Some(idx) => (&expr[..idx], Some(&expr[idx + 1..expr.len() - 1])),
        None => (expr, None),
    };

    let mut tokenizer = tokenizer_from_name(name)?;

    if let Some(params_str) = inner {
        let parsed = parse_tokenizer_params(params_str);
        apply_expression_params(&mut tokenizer, &parsed);
    }

    Some(tokenizer)
}

fn parse_tokenizer_params(inner: &str) -> typmod::ParsedTypmod {
    let mut parsed = typmod::ParsedTypmod::new();
    for part in inner.split(',') {
        let trimmed = part.trim();
        if !trimmed.is_empty()
            && let Ok(prop) = trimmed.parse::<typmod::Property>()
        {
            parsed.add_property(prop);
        }
    }
    parsed
}

fn apply_expression_params(tokenizer: &mut SearchTokenizer, parsed: &typmod::ParsedTypmod) {
    match tokenizer {
        SearchTokenizer::Ngram {
            min_gram,
            max_gram,
            prefix_only,
            positions,
            filters,
        } => {
            if let Some(v) = parsed.try_get("min", 0).and_then(|p| p.as_usize()) {
                *min_gram = v;
            }
            if let Some(v) = parsed.try_get("max", 1).and_then(|p| p.as_usize()) {
                *max_gram = v;
            }
            if let Some(v) = parsed.get("prefix_only").and_then(|p| p.as_bool()) {
                *prefix_only = v;
            }
            if let Some(v) = parsed.get("positions").and_then(|p| p.as_bool()) {
                *positions = v;
            }
            *filters = SearchTokenizerFilters::from(parsed);
        }
        SearchTokenizer::EdgeNgram {
            min_gram,
            max_gram,
            token_chars,
            filters,
        } => {
            if let Some(v) = parsed.try_get("min", 0).and_then(|p| p.as_usize()) {
                *min_gram = v;
            }
            if let Some(v) = parsed.try_get("max", 1).and_then(|p| p.as_usize()) {
                *max_gram = v;
            }
            if let Some(s) = parsed.get("token_chars").and_then(|p| p.as_str()) {
                *token_chars = s.split(',').map(|c| c.trim().to_string()).collect();
            }
            *filters = SearchTokenizerFilters::from(parsed);
        }
        SearchTokenizer::RegexTokenizer { pattern, filters }
        | SearchTokenizer::RegexTokenizerDeprecated { pattern, filters } => {
            if let Some(Ok(r)) = parsed.try_get("pattern", 0).and_then(|p| p.as_regex()) {
                *pattern = r.as_str().to_string();
            }
            *filters = SearchTokenizerFilters::from(parsed);
        }
        SearchTokenizer::Lindera {
            language,
            filters,
            keep_whitespace,
            nfkc,
            reading_form,
        } => {
            if let Some(s) = parsed.try_get("language", 0).and_then(|p| p.as_str()) {
                let lcase = s.to_lowercase();
                *language = match lcase.as_str() {
                    "chinese" => LinderaLanguage::Chinese,
                    "japanese" => LinderaLanguage::Japanese,
                    "korean" => LinderaLanguage::Korean,
                    _ => LinderaLanguage::default(),
                };
            }
            *filters = SearchTokenizerFilters::from(parsed);
            if let Some(v) = parsed.get("keep_whitespace").and_then(|p| p.as_bool()) {
                *keep_whitespace = v;
            }
            if let Some(v) = parsed.get("nfkc").and_then(|p| p.as_bool()) {
                *nfkc = v;
            }
            if let Some(v) = parsed.get("reading_form").and_then(|p| p.as_bool()) {
                *reading_form = v;
            }
            if *reading_form && *language == LinderaLanguage::Chinese {
                pgrx::error!(
                    "reading_form=true is not supported for the Lindera Chinese tokenizer"
                );
            }
        }
        SearchTokenizer::Jieba {
            chinese_convert,
            search_mode,
            filters,
        } => {
            if let Some(v) = parsed.get("search_mode").and_then(|p| p.as_bool()) {
                *search_mode = v;
            }
            *chinese_convert = typmod::parse_chinese_convert(parsed);
            *filters = SearchTokenizerFilters::from(parsed);
        }
        SearchTokenizer::UnicodeWords {
            remove_emojis,
            filters,
        }
        | SearchTokenizer::UnicodeWordsDeprecated {
            remove_emojis,
            filters,
        } => {
            if let Some(v) = parsed.get_flag("remove_emojis", 0) {
                *remove_emojis = v;
            }
            *filters = SearchTokenizerFilters::from(parsed);
        }
        SearchTokenizer::ChineseCompatible {
            chinese_convert,
            filters,
        } => {
            *chinese_convert = typmod::parse_chinese_convert(parsed);
            *filters = SearchTokenizerFilters::from(parsed);
        }
        SearchTokenizer::ICUTokenizer(filters)
        | SearchTokenizer::Simple(filters)
        | SearchTokenizer::WhiteSpace(filters)
        | SearchTokenizer::SourceCode(filters)
        | SearchTokenizer::LiteralNormalized(filters) => {
            *filters = SearchTokenizerFilters::from(parsed);
        }
        SearchTokenizer::Keyword => {}
        #[allow(deprecated)]
        SearchTokenizer::KeywordDeprecated
        | SearchTokenizer::Raw(_)
        | SearchTokenizer::ChineseLinderaDeprecated(_)
        | SearchTokenizer::ChineseLindera { .. }
        | SearchTokenizer::JapaneseLinderaDeprecated(_)
        | SearchTokenizer::JapaneseLindera { .. }
        | SearchTokenizer::KoreanLinderaDeprecated(_)
        | SearchTokenizer::KoreanLindera { .. }
        | SearchTokenizer::LinderaDeprecated { .. } => {}
    }
}

pub fn search_field_config_from_type(
    oid: pg_sys::Oid,
    typmod: Typmod,
    inner_typoid: pg_sys::Oid,
) -> Option<SearchFieldConfig> {
    let type_name = lookup_type_name(oid)?;

    if type_name.as_str() == "alias" && !type_can_be_tokenized(oid) {
        return None;
    }

    if type_name.as_str() == "alias" {
        panic!("`pdb.alias` is not allowed in index definitions");
    }

    if type_name.as_str() == "json_dynamic" {
        return Some(json_dynamic_field_config(typmod, inner_typoid));
    }

    let mut tokenizer = tokenizer_from_name(type_name.as_str())?;

    apply_typmod(&mut tokenizer, typmod);

    let normalizer = tokenizer.normalizer().unwrap_or_default();

    let parsed_typmod = typmod::load_typmod(typmod).unwrap_or_else(|e| e.report());

    let parsed_fieldnorms = parsed_typmod.get("fieldnorms").and_then(|p| p.as_bool());
    let pnorms = parsed_typmod
        .get("pnorms")
        .and_then(|p| p.as_bool())
        .unwrap_or(false);
    let bitmap_postings = parsed_typmod
        .get("bitmap_postings")
        .and_then(|p| p.as_bool())
        .unwrap_or(true);
    // columnar=true/false is our renaming of Tantivy's `fast` option
    // fast is default to true for any field that's not text or JSON
    // if it is text or JSON, it also default to true for literal and literal_normalized
    // otherwise the user needs to explicitly set it to true
    let columnar_explicit = parsed_typmod.get("columnar").and_then(|p| p.as_bool());

    let (fast, fieldnorms, record) = if type_name == "literal" || type_name == "literal_normalized"
    {
        // literal and literal_normalized default to fast=true (columnar=true)
        let fast = columnar_explicit.unwrap_or(true);

        // literal and literal_normalized default to fieldnorms=false
        let fieldnorms = parsed_fieldnorms.unwrap_or(false);
        (fast, fieldnorms, IndexRecordOption::Basic)
    } else {
        // all others default to fast=false (columnar=false)
        let fast = columnar_explicit.unwrap_or(false);
        // all others default to fieldnorms=true
        let fieldnorms = parsed_fieldnorms.unwrap_or(true);
        (fast, fieldnorms, IndexRecordOption::WithFreqsAndPositions)
    };
    let record = match parsed_typmod
        .get("record")
        .and_then(|p| p.as_str())
        .map(str::to_lowercase)
        .as_deref()
    {
        Some("basic") => IndexRecordOption::Basic,
        Some("freq") => IndexRecordOption::WithFreqs,
        Some("position") => IndexRecordOption::WithFreqsAndPositions,
        _ => record,
    };

    let search_tokenizer = parsed_typmod
        .get("search_tokenizer")
        .and_then(|p| p.as_str())
        .map(|expr| {
            tokenizer_from_expression(expr)
                .unwrap_or_else(|| panic!("unknown search_tokenizer: {expr}"))
        });

    let k1 = parsed_typmod.get("k1").and_then(|p| p.as_f32());
    let b = parsed_typmod.get("b").and_then(|p| p.as_f32());
    let expand_dots = parsed_typmod.get("expand_dots").and_then(|p| p.as_bool());

    if inner_typoid == pg_sys::JSONOID || inner_typoid == pg_sys::JSONBOID {
        assert!(!pnorms, "pnorms=true is only supported for text fields");
        Some(SearchFieldConfig::Json {
            indexed: true,
            fast,
            fieldnorms,
            bitmap_postings,
            tokenizer,
            search_tokenizer,
            record,
            normalizer,
            column: None,
            expand_dots: expand_dots.unwrap_or(true),
            k1,
            b,
            dynamic_rules: Vec::new(),
        })
    } else {
        if expand_dots.is_some() {
            pgrx::ereport!(
                ERROR,
                pgrx::PgSqlErrorCode::ERRCODE_INVALID_PARAMETER_VALUE,
                "expand_dots is only supported for JSON fields"
            );
        }
        Some(SearchFieldConfig::Text {
            indexed: true,
            fast,
            fieldnorms,
            bitmap_postings,
            pnorms,
            tokenizer,
            search_tokenizer,
            record,
            normalizer,
            column: None,
            k1,
            b,
        })
    }
}

/// The field config of a `pdb.json_dynamic` cast: a JSON field carrying the cast's rules.
fn json_dynamic_field_config(typmod: Typmod, inner_typoid: pg_sys::Oid) -> SearchFieldConfig {
    assert!(
        inner_typoid == pg_sys::JSONOID || inner_typoid == pg_sys::JSONBOID,
        "`pdb.json_dynamic` can only be applied to json and jsonb columns"
    );
    let parsed = typmod::load_typmod(typmod).unwrap_or_else(|e| e.report());
    let spec = json_dynamic::parse_json_dynamic(&parsed).unwrap_or_else(|e| panic!("{e}"));
    let normalizer = spec.tokenizer.normalizer().unwrap_or_default();
    SearchFieldConfig::Json {
        indexed: true,
        fast: spec.columnar,
        fieldnorms: true,
        bitmap_postings: true,
        tokenizer: spec.tokenizer,
        search_tokenizer: None,
        record: IndexRecordOption::WithFreqsAndPositions,
        normalizer,
        column: None,
        expand_dots: true,
        k1: None,
        b: None,
        dynamic_rules: spec.rules,
    }
}

pub fn apply_typmod(tokenizer: &mut SearchTokenizer, typmod: Typmod) {
    match tokenizer {
        SearchTokenizer::Ngram {
            min_gram,
            max_gram,
            prefix_only,
            positions,
            filters,
        } => {
            let ngram_typmod = NgramTypmod::try_from(typmod).unwrap_or_else(|e| e.report());
            *min_gram = ngram_typmod.min_gram;
            *max_gram = ngram_typmod.max_gram;
            *prefix_only = ngram_typmod.prefix_only;
            *positions = ngram_typmod.positions;
            *filters = ngram_typmod.filters;
        }
        SearchTokenizer::EdgeNgram {
            min_gram,
            max_gram,
            token_chars,
            filters,
        } => {
            let edge_ngram_typmod =
                EdgeNgramTypmod::try_from(typmod).unwrap_or_else(|e| e.report());
            *min_gram = edge_ngram_typmod.min_gram;
            *max_gram = edge_ngram_typmod.max_gram;
            *token_chars = edge_ngram_typmod.token_chars;
            *filters = edge_ngram_typmod.filters;
        }
        SearchTokenizer::RegexTokenizer { pattern, filters }
        | SearchTokenizer::RegexTokenizerDeprecated { pattern, filters } => {
            let regex_typmod = RegexTypmod::try_from(typmod).unwrap_or_else(|e| e.report());
            *pattern = regex_typmod.pattern.to_string();
            *filters = regex_typmod.filters;
        }

        SearchTokenizer::LinderaDeprecated(style, filters) => {
            let lindera_typmod = LinderaTypmod::try_from(typmod).unwrap_or_else(|e| e.report());
            *style = lindera_typmod.language;
            *filters = lindera_typmod.filters;
        }
        SearchTokenizer::Lindera {
            language,
            filters,
            keep_whitespace,
            nfkc,
            reading_form,
        } => {
            let lindera_typmod = LinderaTypmod::try_from(typmod).unwrap_or_else(|e| e.report());
            *language = lindera_typmod.language;
            *filters = lindera_typmod.filters;
            *keep_whitespace = lindera_typmod.keep_whitespace;
            *nfkc = lindera_typmod.nfkc;
            *reading_form = lindera_typmod.reading_form;
        }

        SearchTokenizer::ChineseLindera {
            filters,
            keep_whitespace,
        }
        | SearchTokenizer::JapaneseLindera {
            filters,
            keep_whitespace,
        }
        | SearchTokenizer::KoreanLindera {
            filters,
            keep_whitespace,
        } => {
            let lindera_typmod = LinderaTypmod::try_from(typmod).unwrap_or_else(|e| e.report());
            *filters = lindera_typmod.filters;
            *keep_whitespace = lindera_typmod.keep_whitespace;
        }

        #[allow(deprecated)]
        SearchTokenizer::Raw(filters)
        | SearchTokenizer::LiteralNormalized(filters)
        | SearchTokenizer::Simple(filters)
        | SearchTokenizer::SourceCode(filters)
        | SearchTokenizer::WhiteSpace(filters)
        | SearchTokenizer::ChineseLinderaDeprecated(filters)
        | SearchTokenizer::JapaneseLinderaDeprecated(filters)
        | SearchTokenizer::KoreanLinderaDeprecated(filters) => {
            // | SearchTokenizer::Jieba(filters) =>  {
            let generic_typmod = GenericTypmod::try_from(typmod).unwrap_or_else(|e| e.report());
            *filters = generic_typmod.filters;
        }

        SearchTokenizer::ChineseCompatible {
            chinese_convert,
            filters,
        } => {
            let chinese_compatible_typmod = ChineseCompatibleTypmod::try_from(typmod)
                .unwrap_or_else(|e| {
                    panic!("{}", e);
                });
            *filters = chinese_compatible_typmod.filters;
            *chinese_convert = chinese_compatible_typmod.chinese_convert;
        }

        SearchTokenizer::Jieba {
            chinese_convert,
            search_mode,
            filters,
        } => {
            let jieba_typmod = JiebaTypmod::try_from(typmod).unwrap_or_else(|e| e.report());
            *filters = jieba_typmod.filters;
            *chinese_convert = jieba_typmod.chinese_convert;
            *search_mode = jieba_typmod.search_mode;
        }

        SearchTokenizer::ICUTokenizer(filters) => {
            let generic_typmod = GenericTypmod::try_from(typmod).unwrap_or_else(|e| e.report());
            *filters = generic_typmod.filters;
        }

        SearchTokenizer::UnicodeWords {
            remove_emojis,
            filters,
        }
        | SearchTokenizer::UnicodeWordsDeprecated {
            remove_emojis,
            filters,
        } => {
            let unicode_typmod =
                UnicodeWordsTypmod::try_from(typmod).unwrap_or_else(|e| e.report());
            *remove_emojis = unicode_typmod.remove_emojis;
            *filters = unicode_typmod.filters;
        }

        SearchTokenizer::Keyword => {}
        #[allow(deprecated)]
        SearchTokenizer::KeywordDeprecated => {}
    }
}

pub trait DatumWrapper {
    fn as_datum(&self) -> pg_sys::Datum;
}

// SAFETY: to_tokenize must be raw text or a tokenizer type
pub unsafe fn tokenize<T>(to_tokenize: T, tokenizer: SearchTokenizer) -> Vec<String>
where
    T: DatumWrapper,
{
    let mut analyzer = tokenizer
        .to_tantivy_tokenizer()
        .expect("failed to convert tokenizer to tantivy tokenizer");

    let mut tokens = Vec::new();
    let mut tokenize = |s: &str| {
        let mut stream = analyzer.token_stream(s);

        while stream.advance() {
            let token = stream.token();
            tokens.push(token.text.to_string());
        }
    };

    // Check if this is a wrapped DatumWithType using magic number verification
    // For text literals, PostgreSQL might pass them directly without wrapping
    // due to the binary casts
    let wrapper_datum = to_tokenize.as_datum();
    let (underlying, typ) = DatumWithType::get_underlying_type(wrapper_datum);
    let typoid = match typ {
        Some(typoid) => typoid,
        None => {
            // Not wrapped, it's raw text (or null)
            let varlena = wrapper_datum.cast_mut_ptr::<pg_sys::varlena>();
            let s = convert_varlena_to_str_memoized(varlena);
            tokenize(s);
            return tokens;
        }
    };

    match typoid {
        pg_sys::TEXTOID => {
            let detoasted = pg_sys::pg_detoast_datum(underlying.cast_mut_ptr::<pg_sys::varlena>());
            let s = convert_varlena_to_str_memoized(detoasted);
            tokenize(s)
        }
        pg_sys::TEXTARRAYOID | pg_sys::VARCHARARRAYOID => {
            let strings = <Vec<String> as pgrx::FromDatum>::from_datum(underlying, false)
                .expect("must have data");
            for s in strings {
                tokenize(&s)
            }
        }

        _ => pgrx::error!(
            "cannot tokenize a {} inline",
            lookup_type_name(typoid).unwrap_or_else(|| "<unknown>".to_string())
        ),
    }

    tokens
}

pub struct GenericTypeWrapper<Type: DatumWrapper, SqlName: SqlNameMarker> {
    pub datum: pg_sys::Datum,
    pub typoid: pg_sys::Oid,
    __marker: PhantomData<(Type, SqlName)>,
}

// `SqlName::SQL_NAME` deliberately includes the `pdb.` prefix even though the
// tokenizer types in `definitions.rs` drop it. The asymmetry is intentional:
// `GenericTypeWrapper<T, S>` is a generic monomorphization that pgrx 0.18 cannot
// resolve through its schema graph, so the literal is emitted verbatim with no
// auto-prefix. The bare tokenizer types are graph-resolved, so pgrx prepends the
// schema for them and we must not double it.
unsafe impl<Type: DatumWrapper, SqlName: SqlNameMarker> SqlTranslatable
    for GenericTypeWrapper<Type, SqlName>
{
    const TYPE_IDENT: &'static str = pgrx::pgrx_resolved_type!(GenericTypeWrapper<Type, SqlName>);
    const TYPE_ORIGIN: TypeOrigin = TypeOrigin::External;
    const ARGUMENT_SQL: Result<SqlMappingRef, ArgumentError> =
        Ok(SqlMappingRef::literal(SqlName::SQL_NAME));
    const RETURN_SQL: Result<ReturnsRef, ReturnsError> =
        Ok(ReturnsRef::One(SqlMappingRef::literal(SqlName::SQL_NAME)));
}

impl<Type: DatumWrapper, SqlName: SqlNameMarker> IntoDatum for GenericTypeWrapper<Type, SqlName> {
    fn into_datum(self) -> Option<pg_sys::Datum> {
        Some(self.datum)
    }

    fn type_oid() -> pg_sys::Oid {
        todo!("lookup type name?")
    }
}

impl<Type: DatumWrapper, SqlName: SqlNameMarker> FromDatum for GenericTypeWrapper<Type, SqlName> {
    const GET_TYPOID: bool = true;

    unsafe fn from_polymorphic_datum(
        datum: pg_sys::Datum,
        is_null: bool,
        typoid: pg_sys::Oid,
    ) -> Option<Self> {
        if is_null {
            None
        } else {
            Some(Self {
                datum,
                typoid,
                __marker: PhantomData,
            })
        }
    }
}

unsafe impl<'mct, Type: DatumWrapper, SqlName: SqlNameMarker> ArgAbi<'mct>
    for GenericTypeWrapper<Type, SqlName>
{
    unsafe fn unbox_arg_unchecked(arg: Arg<'_, 'mct>) -> Self {
        let index = arg.index();
        unsafe {
            arg.unbox_arg_using_from_datum()
                .unwrap_or_else(|| panic!("argument {index} must not be null"))
        }
    }
}

unsafe impl<Type: DatumWrapper, SqlName: SqlNameMarker> BoxRet
    for GenericTypeWrapper<Type, SqlName>
{
    unsafe fn box_into<'fcx>(self, fcinfo: &mut FcInfo<'fcx>) -> pgrx::datum::Datum<'fcx> {
        fcinfo.return_raw_datum(self.datum)
    }
}

impl<Type: DatumWrapper, SqlName: SqlNameMarker> GenericTypeWrapper<Type, SqlName> {
    pub fn new(datum: pg_sys::Datum, typoid: pg_sys::Oid) -> Self {
        Self {
            datum,
            typoid,
            __marker: PhantomData,
        }
    }
}

macro_rules! datum_wrapper_for {
    ($($ty:ty),+ $(,)?) => {
        $(
            impl DatumWrapper for $ty {
                fn as_datum(&self) -> pg_sys::Datum {
                    unreachable!("this is not supported")
                }
            }
        )+
    };
}

datum_wrapper_for!(
    String,
    pgrx::datum::Uuid,
    pgrx::Json,
    pgrx::JsonB,
    Vec<String>,
    i16,
    i32,
    i64,
    u32,
    f32,
    f64,
    bool,
    pgrx::datum::Date,
    pgrx::datum::Time,
    pgrx::datum::Timestamp,
    pgrx::datum::TimestampWithTimeZone,
    pgrx::datum::TimeWithTimeZone,
    pgrx::datum::Inet,
    pgrx::datum::AnyNumeric,
    pgrx::datum::Range<i32>,
    pgrx::datum::Range<i64>,
    pgrx::datum::Range<pgrx::datum::AnyNumeric>,
    pgrx::datum::Range<pgrx::datum::Date>,
    pgrx::datum::Range<pgrx::datum::Timestamp>,
    pgrx::datum::Range<pgrx::datum::TimestampWithTimeZone>,
    Vec<i16>,
    Vec<i32>,
    Vec<i64>,
    Vec<f32>,
    Vec<f64>,
    Vec<bool>,
    Vec<pgrx::datum::Date>,
    Vec<pgrx::datum::Time>,
    Vec<pgrx::datum::Timestamp>,
    Vec<pgrx::datum::TimestampWithTimeZone>,
    Vec<pgrx::datum::TimeWithTimeZone>,
    Vec<pgrx::datum::AnyNumeric>,
    pgrx::PgBox<pg_sys::bytea>
);

pub trait SqlNameMarker {
    const SQL_NAME: &'static str;
}

pub struct TextArrayMarker;
impl SqlNameMarker for TextArrayMarker {
    const SQL_NAME: &'static str = "text[]";
}

pub struct VarcharArrayMarker;
impl SqlNameMarker for VarcharArrayMarker {
    const SQL_NAME: &'static str = "varchar[]";
}

pub struct JsonMarker;
impl SqlNameMarker for JsonMarker {
    const SQL_NAME: &'static str = "json";
}

pub struct JsonbMarker;
impl SqlNameMarker for JsonbMarker {
    const SQL_NAME: &'static str = "jsonb";
}

pub struct UuidMarker;
impl SqlNameMarker for UuidMarker {
    const SQL_NAME: &'static str = "uuid";
}

//
// taken from pgrx
//

static UTF8DATABASE: Lazy<Utf8Compat> = Lazy::new(|| {
    use pg_sys::pg_enc::*;
    let encoding_int = unsafe { pg_sys::GetDatabaseEncoding() };
    match encoding_int as _ {
        PG_UTF8 => Utf8Compat::Yes,
        // The 0 encoding. It... may be UTF-8
        PG_SQL_ASCII => Utf8Compat::Maybe,
        // Modifies ASCII, and should never be seen as PG doesn't support it as server encoding
        PG_SJIS | PG_SHIFT_JIS_2004
        // Not specified as an ASCII extension, also not a server encoding
        | PG_BIG5
        // Wild vendor differences including non-ASCII are possible, also not a server encoding
        | PG_JOHAB => unreachable!("impossible? unsupported non-ASCII-compatible database encoding is not a server encoding"),
        // Other Postgres encodings either extend US-ASCII or CP437 (which includes US-ASCII)
        // There may be a subtlety that requires us to revisit this later
        1..=41=> Utf8Compat::Ascii,
        // Unfamiliar encoding? Run UTF-8 validation like normal and hope for the best
        _ => Utf8Compat::Maybe,
    }
});

enum Utf8Compat {
    /// It's UTF-8, so... obviously
    Yes,
    /// This is what is assumed about "SQL_ASCII"
    Maybe,
    /// An "extended ASCII" encoding, so we're fine if we only touch ASCII
    Ascii,
}

// This is not marked inline on purpose, to allow it to be in a single code section
// which is then branch-predicted on every time by the CPU.
unsafe fn convert_varlena_to_str_memoized<'a>(varlena: *const pg_sys::varlena) -> &'a str {
    match *UTF8DATABASE {
        Utf8Compat::Yes => pgrx::varlena::text_to_rust_str_unchecked(varlena),
        Utf8Compat::Maybe => pgrx::varlena::text_to_rust_str(varlena)
            .expect("datums converted to &str should be valid UTF-8"),
        Utf8Compat::Ascii => {
            let bytes = pgrx::varlena_to_byte_slice(varlena);
            if bytes.is_ascii() {
                core::str::from_utf8_unchecked(bytes)
            } else {
                panic!(
                    "datums converted to &str should be valid UTF-8, database encoding is only UTF-8 compatible for ASCII"
                )
            }
        }
    }
}

#[cfg(any(test, feature = "pg_test"))]
pub mod tests {
    use super::*;

    fn remove_emojis(expr: &str) -> bool {
        match tokenizer_from_expression(expr) {
            Some(SearchTokenizer::UnicodeWords { remove_emojis, .. }) => remove_emojis,
            other => panic!("expected unicode_words for {expr}, got {other:?}"),
        }
    }

    pub fn unicode_words_expression_remove_emojis() {
        assert!(!remove_emojis("unicode_words"));
        assert!(remove_emojis("unicode_words(remove_emojis)"));
        assert!(remove_emojis("unicode_words(remove_emojis=true)"));
        assert!(remove_emojis("unicode_words(true)"));
        assert!(!remove_emojis("unicode_words(remove_emojis=false)"));
        assert!(!remove_emojis("unicode_words(lowercase=true)"));
        assert!(remove_emojis(
            "unicode_words(lowercase=true, remove_emojis=true)"
        ));
    }
}
