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

//! Options of the `pdb.json_dynamic` cast.
//!
//! Every option is a rule or one of the reserved `key=value` settings:
//!
//! ```sql
//! attrs::pdb.json_dynamic('match(*_int)=i64', 'match(/.*_(id|key)/)=literal',
//!                         'match_path(user.*.id)=u64', 'match_path(/metrics\..*/)=f64',
//!                         'tokenizer=simple', 'columnar=true', 'alias=a')
//! ```
//!
//! `match(...)` selects leaves by their name (the last key of the path), `match_path(...)` by
//! their full dotted path. A pattern is either simple, where `*` matches any characters, or a
//! `/regex/` that must match the whole name or path. Rules keep their order: the first rule
//! matching a leaf wins, and leaves matching no rule have their type inferred from the value.

use crate::api::tokenizers::tokenizer_from_expression;
use crate::api::tokenizers::typmod::{ParsedTypmod, Property};
use crate::schema::{JsonDynamicLeaf, JsonDynamicRule};
use tantivy::schema::JsonPathPattern;
use tokenizers::SearchTokenizer;

/// The parsed options of a `pdb.json_dynamic` cast.
#[derive(Debug, Clone, PartialEq)]
pub struct JsonDynamicSpec {
    pub rules: Vec<JsonDynamicRule>,
    /// Tokenizer for string leaves whose type is inferred.
    pub tokenizer: SearchTokenizer,
    pub columnar: bool,
}

/// Parses the options of a `pdb.json_dynamic` cast, in order.
pub fn parse_json_dynamic(parsed: &ParsedTypmod) -> Result<JsonDynamicSpec, String> {
    let mut spec = JsonDynamicSpec {
        rules: Vec::new(),
        tokenizer: SearchTokenizer::default(),
        // Ranges, exists and aggregates on JSON paths need fast fields, and typed paths are
        // mostly there to be ranged and aggregated over.
        columnar: true,
    };
    for prop in parsed.iter() {
        let raw = raw_option(prop);
        if raw.starts_with("match(") || raw.starts_with("match_path(") {
            spec.rules.push(parse_rule(&raw)?);
            continue;
        }
        match prop.key() {
            Some("fallback") => {
                return Err(
                    "`fallback` is not supported by `pdb.json_dynamic`: leaves matching \
                            no rule always have their type inferred from the value"
                        .into(),
                );
            }
            Some(key @ ("tokenizer" | "columnar" | "alias")) => {
                let value = property_value(prop)
                    .ok_or_else(|| format!("`{key}` needs a value, e.g. `{key}=literal`"))?;
                match key {
                    "tokenizer" => {
                        spec.tokenizer = parse_tokenizer(&value).ok_or_else(|| {
                            format!("unknown tokenizer for `tokenizer`: `{value}`")
                        })?;
                    }
                    "columnar" => {
                        spec.columnar = prop.as_bool().ok_or_else(|| {
                            format!("`columnar` must be true or false, got `{value}`")
                        })?;
                    }
                    // Read by the generic alias handling of tokenizer casts.
                    _ => {}
                }
            }
            Some(key) if !key.is_empty() && property_value(prop).is_some() => {
                return Err(format!(
                    "`pdb.json_dynamic` rules are written `match(<pattern>)=<type>` or \
                     `match_path(<pattern>)=<type>`, got `{raw}`; did you mean \
                     `match({key})={}`?",
                    &raw[key.len() + 1..]
                ));
            }
            _ => {
                return Err(format!(
                    "`pdb.json_dynamic` options must be `match(<pattern>)=<type>` or \
                     `match_path(<pattern>)=<type>` rules, or `key=value` settings, got `{raw}`"
                ));
            }
        }
    }
    Ok(spec)
}

/// Parses `match(<pattern>)=<type>` or `match_path(<pattern>)=<type>`, where `<pattern>` is
/// either simple or a `/regex/`.
fn parse_rule(raw: &str) -> Result<JsonDynamicRule, String> {
    let (kind, body) = if let Some(body) = raw.strip_prefix("match(") {
        ("match", body)
    } else if let Some(body) = raw.strip_prefix("match_path(") {
        ("match_path", body)
    } else {
        unreachable!("callers check the rule prefix")
    };
    let missing_type =
        || format!("`{raw}` is not a rule: rules are written `{kind}(<pattern>)=<type>`");
    let (is_regex, pattern, leaf) = match body.strip_prefix('/') {
        // A regex ends at the first `/)=`, so it may itself contain `)` and `=`.
        Some(regex_body) => {
            let (regex, leaf) = regex_body.split_once("/)=").ok_or_else(missing_type)?;
            (true, regex, leaf)
        }
        None => {
            let (pattern, leaf) = body.split_once(")=").ok_or_else(missing_type)?;
            (false, pattern, leaf)
        }
    };
    if pattern.is_empty() {
        return Err(format!("the rule `{raw}` needs a non-empty pattern"));
    }
    if leaf == "auto" {
        return Err(format!(
            "`auto` is not a rule type (in `{raw}`): leaves matching no rule already have their \
             type inferred"
        ));
    }
    if is_regex {
        regex::Regex::new(pattern)
            .map_err(|e| format!("invalid regex in `{kind}(/{pattern}/)`: {e}"))?;
    }
    let pattern = match (kind, is_regex) {
        ("match", false) => JsonPathPattern::leaf_match(pattern),
        ("match", true) => JsonPathPattern::leaf_regex(pattern),
        (_, false) => JsonPathPattern::path_match(pattern),
        (_, true) => JsonPathPattern::path_regex(pattern),
    };
    let leaf = parse_leaf(raw, leaf)?;
    Ok(JsonDynamicRule { pattern, leaf })
}

/// The option as written. The typmod parser splits options on their first `=`, which for a rule
/// may fall inside its pattern, so rules are parsed again from the whole option.
fn raw_option(prop: &Property) -> String {
    match (prop.key(), property_value(prop)) {
        (Some(key), Some(value)) => format!("{key}={value}"),
        (Some(key), None) => key.to_string(),
        (None, Some(value)) => value,
        (None, None) => String::new(),
    }
}

fn parse_leaf(key: &str, value: &str) -> Result<JsonDynamicLeaf, String> {
    Ok(match value {
        "i64" => JsonDynamicLeaf::I64,
        "u64" => JsonDynamicLeaf::U64,
        "f64" => JsonDynamicLeaf::F64,
        "bool" => JsonDynamicLeaf::Bool,
        "date" => JsonDynamicLeaf::Date,
        other => JsonDynamicLeaf::Text {
            tokenizer: parse_tokenizer(other).ok_or_else(|| {
                format!(
                    "unknown type or tokenizer for `{key}`: `{other}`; expected i64, u64, f64, \
                     bool, date, or a tokenizer such as literal, default or \
                     simple(stemmer=english)"
                )
            })?,
        },
    })
}

/// A tokenizer expression; `default` is ParadeDB's default text tokenizer.
fn parse_tokenizer(expr: &str) -> Option<SearchTokenizer> {
    match expr {
        "default" => Some(SearchTokenizer::default()),
        other => tokenizer_from_expression(other),
    }
}

/// The value of a `key=value` option as written. The typmod parser types values that look like
/// numbers or booleans; the rule syntax only needs them back as text.
fn property_value(prop: &Property) -> Option<String> {
    match prop {
        Property::String(_, s) => Some(s.clone()),
        Property::Boolean(_, b) => Some(b.to_string()),
        Property::Integer(_, i) => Some(i.to_string()),
        Property::Float(_, f) => Some(f.to_string()),
        Property::Regex(_, r) => Some(format!("/{}/", r.as_str())),
        Property::None(_) | Property::NoSuchProperty => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(options: &[&str]) -> Result<JsonDynamicSpec, String> {
        let parsed =
            ParsedTypmod::try_from(options.iter().map(|s| s.to_string()).collect::<Vec<_>>())
                .map_err(|e| e.to_string())?;
        parse_json_dynamic(&parsed)
    }

    fn patterns(options: &[&str]) -> Vec<JsonPathPattern> {
        parse(options)
            .unwrap()
            .rules
            .into_iter()
            .map(|rule| rule.pattern)
            .collect()
    }

    #[test]
    fn test_rule_kinds() {
        assert_eq!(
            patterns(&[
                "match(*_int)=i64",
                "match(/.*_(id|key)/)=u64",
                "match_path(user.*.id)=f64",
                r"match_path(/metrics\..*/)=bool",
            ]),
            vec![
                JsonPathPattern::leaf_match("*_int"),
                JsonPathPattern::leaf_regex(".*_(id|key)"),
                JsonPathPattern::path_match("user.*.id"),
                JsonPathPattern::path_regex(r"metrics\..*"),
            ]
        );
    }

    #[test]
    fn test_leaf_types() {
        let spec = parse(&["match(*_date)=date", "match(*_str)=literal"]).unwrap();
        assert_eq!(spec.rules[0].leaf, JsonDynamicLeaf::Date);
        assert!(matches!(spec.rules[1].leaf, JsonDynamicLeaf::Text { .. }));
    }

    #[test]
    fn test_regex_with_equals_and_parens() {
        assert_eq!(
            patterns(&["match(/a=(b|c)/)=i64", "match_path(/x)=y/)=i64"]),
            vec![
                JsonPathPattern::leaf_regex("a=(b|c)"),
                JsonPathPattern::path_regex("x)=y"),
            ]
        );
    }

    #[test]
    fn test_settings() {
        let spec = parse(&["match(*_int)=i64", "columnar=false", "alias=a"]).unwrap();
        assert!(!spec.columnar);
        assert_eq!(spec.rules.len(), 1);
    }

    #[test]
    fn test_errors() {
        for options in [
            &["*_int=i64"][..],
            &["i64"],
            &["match(*_int)"],
            &["match(*_int=i64"],
            &["match()=i64"],
            &["match(//)=i64"],
            &["match(/(/)=i64"],
            &["match_path(*_x)=auto"],
            &["match(*_x)=decimal"],
            &["fallback=auto"],
            &["columnar=maybe"],
        ] {
            assert!(parse(options).is_err(), "{options:?} should be rejected");
        }
        assert!(
            parse(&["*_int=i64"])
                .unwrap_err()
                .contains("did you mean `match(*_int)=i64`")
        );
    }
}
