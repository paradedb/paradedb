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

use crate::api::tokenizers::typmod::ParsedTypmod;
use crate::api::tokenizers::{parse_tokenizer_expression, search_field_config};
use crate::schema::{JsonDynamicLeaf, JsonDynamicRule, SearchFieldConfig};
use tantivy::schema::{JsonObjectOptions, JsonPathPattern};

/// The parsed options of a `pdb.json_dynamic` cast.
#[derive(Debug, Clone, PartialEq)]
pub struct JsonDynamicSpec {
    pub rules: Vec<JsonDynamicRule>,
    pub config: SearchFieldConfig,
}

impl TryFrom<&ParsedTypmod> for JsonDynamicSpec {
    type Error = String;

    fn try_from(parsed: &ParsedTypmod) -> Result<Self, Self::Error> {
        let mut spec = Self {
            rules: Vec::new(),
            config: SearchFieldConfig::default_json(),
        };
        let mut columnar = None;
        for prop in parsed.iter() {
            let raw = prop.to_string_unescaped();
            if raw.starts_with("match(") || raw.starts_with("match_path(") {
                spec.rules.push(JsonDynamicRule::try_from(raw.as_str())?);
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
                    let value = prop
                        .value()
                        .ok_or_else(|| format!("`{key}` needs a value, e.g. `{key}=literal`"))?;
                    match key {
                        "tokenizer" => {
                            let (tokenizer, params) = parse_tokenizer_expression(&value)?;
                            validate_tokenizer_options(&params)?;
                            spec.config = search_field_config(tokenizer, &params, true);
                        }
                        "columnar" => {
                            columnar = Some(prop.as_bool().ok_or_else(|| {
                                format!("`columnar` must be true or false, got `{value}`")
                            })?);
                        }
                        // Read by the generic alias handling of tokenizer casts.
                        _ => {}
                    }
                }
                Some(key) if !key.is_empty() && prop.value().is_some() => {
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
        if let Some(columnar) = columnar
            && let SearchFieldConfig::Json { fast, .. } = &mut spec.config
        {
            *fast = columnar;
        }
        Ok(spec)
    }
}

/// Parses `match(<pattern>)=<type>` or `match_path(<pattern>)=<type>`, where `<pattern>` is
/// either simple or a `/regex/`.
impl TryFrom<&str> for JsonDynamicRule {
    type Error = String;

    fn try_from(raw: &str) -> Result<Self, Self::Error> {
        let (kind, body) = if let Some(body) = raw.strip_prefix("match(") {
            ("match", body)
        } else if let Some(body) = raw.strip_prefix("match_path(") {
            ("match_path", body)
        } else {
            return Err(format!(
                "`{raw}` is not a rule. Use `match(<pattern>)=<type>` or `match_path(<pattern>)=<type>`"
            ));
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
        let leaf = JsonDynamicLeaf::try_from(leaf)?;
        Ok(Self { pattern, leaf })
    }
}

impl TryFrom<&str> for JsonDynamicLeaf {
    type Error = String;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Ok(match value {
            "i64" => Self::I64,
            "u64" => Self::U64,
            "f64" => Self::F64,
            "bool" => Self::Bool,
            "date" => Self::Date,
            other => {
                let (tokenizer, params) = parse_tokenizer_expression(other)?;
                if params.get("columnar").is_some() {
                    return Err(
                        "set `columnar` on `pdb.json_dynamic`, not inside a match rule".into(),
                    );
                }
                validate_tokenizer_options(&params)?;
                let config = search_field_config(tokenizer.clone(), &params, true);
                let options = JsonObjectOptions::from(config);
                Self::Text {
                    tokenizer,
                    indexing: options.get_text_indexing_options().unwrap().clone(),
                }
            }
        })
    }
}

fn validate_tokenizer_options(parsed: &ParsedTypmod) -> Result<(), String> {
    for key in ["alias", "pnorms"] {
        if parsed.get(key).is_some() {
            return Err(format!(
                "`{key}` is not supported inside a JSON tokenizer expression"
            ));
        }
    }
    Ok(())
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use super::*;
    use crate::api::tokenizers::search_field_config_from_type;
    use crate::postgres::catalog::lookup_typoid;
    use pgrx::{Spi, pg_sys, pg_test};
    use tantivy::schema::{IndexRecordOption, TextOptions};
    use tokenizers::SearchTokenizer;

    fn parse(options: &[&str]) -> Result<JsonDynamicSpec, String> {
        let parsed =
            ParsedTypmod::try_from(options.iter().map(|s| s.to_string()).collect::<Vec<_>>())
                .map_err(|e| e.to_string())?;
        JsonDynamicSpec::try_from(&parsed)
    }

    fn patterns(options: &[&str]) -> Vec<JsonPathPattern> {
        parse(options)
            .unwrap()
            .rules
            .into_iter()
            .map(|rule| rule.pattern)
            .collect()
    }

    #[pg_test]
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

    #[pg_test]
    fn test_leaf_types() {
        let spec = parse(&["match(*_date)=date", "match(*_str)=literal"]).unwrap();
        assert_eq!(spec.rules[0].leaf, JsonDynamicLeaf::Date);
        assert!(matches!(spec.rules[1].leaf, JsonDynamicLeaf::Text { .. }));
    }

    #[pg_test]
    fn test_regex_with_equals_and_parens() {
        assert_eq!(
            patterns(&[
                "match(/a=(b|c)/)=i64",
                r"match_path(/x\)=y/)=i64",
                "match(/can't/)=i64",
            ]),
            vec![
                JsonPathPattern::leaf_regex("a=(b|c)"),
                JsonPathPattern::path_regex(r"x\)=y"),
                JsonPathPattern::leaf_regex("can't"),
            ]
        );
    }

    #[pg_test]
    fn test_settings() {
        let spec = parse(&["match(*_int)=i64", "columnar=false", "alias=a"]).unwrap();
        assert!(matches!(
            spec.config,
            SearchFieldConfig::Json { fast: false, .. }
        ));
        assert_eq!(spec.rules.len(), 1);
    }

    #[pg_test]
    fn test_default_matches_plain_json() {
        assert_eq!(
            parse(&[]).unwrap().config,
            SearchFieldConfig::default_json()
        );
    }

    #[pg_test]
    fn test_rule_indexing_options_reach_tantivy() {
        let spec = parse(&[
            "match(body)=simple(stemmer=english,b=1,k1=2,bitmap_postings=false,fieldnorms=false)",
            "match_path(user.code)=literal",
        ])
        .unwrap();
        let mut config = spec.config;
        if let SearchFieldConfig::Json { dynamic_rules, .. } = &mut config {
            *dynamic_rules = spec.rules;
        }
        let options = JsonObjectOptions::from(config);
        let restored = serde_json::from_value(serde_json::to_value(&options).unwrap()).unwrap();
        assert_eq!(options, restored);
        let options: JsonObjectOptions = restored;
        let mapping = options.get_dynamic_mapping().unwrap();
        let indexing = mapping
            .resolve_leaf_type("body")
            .unwrap()
            .text_indexing()
            .unwrap();
        assert_eq!(indexing.bm25_params().b(), 1.0);
        assert_eq!(indexing.bm25_params().k1(), 2.0);
        assert!(!indexing.bitmap_postings());
        assert!(!indexing.fieldnorms());
        assert_ne!(indexing.tokenizer(), "simple");
        let indexing = mapping.rules()[1].leaf_type().text_indexing().unwrap();
        assert_eq!(indexing.index_option(), IndexRecordOption::Basic);
        assert!(!indexing.fieldnorms());
        assert!(indexing.bitmap_postings());
    }

    #[pg_test]
    fn test_rule_tokenizer_matches_text_cast() {
        let spec =
            parse(&["match(body)=edge_ngram(1,3,lowercase=false,b=1,k1=2,bitmap_postings=false)"])
                .unwrap();
        let JsonDynamicLeaf::Text {
            tokenizer,
            indexing,
        } = &spec.rules[0].leaf
        else {
            panic!("expected text rule");
        };
        let typmod = Spi::get_one::<i32>(
            "SELECT paradedb._save_typmod(ARRAY['1', '3', 'lowercase=false', 'b=1', 'k1=2', 'bitmap_postings=false'])",
        )
        .unwrap()
        .unwrap();
        let config = search_field_config_from_type(
            lookup_typoid(c"pdb", c"edge_ngram").unwrap(),
            typmod,
            pg_sys::TEXTOID,
        )
        .unwrap();
        assert_eq!(config.tokenizer(), Some(tokenizer));
        let options = TextOptions::from(config);
        assert_eq!(options.get_indexing_options(), Some(indexing));
        let SearchTokenizer::EdgeNgram { token_chars, .. } = tokenizer else {
            panic!("expected edge_ngram tokenizer");
        };
        assert_eq!(token_chars, &["letter", "digit"]);
    }

    #[pg_test]
    fn test_fallback_tokenizer_options_and_columnar_override() {
        for options in [
            [
                "tokenizer=simple(b=1,k1=2,bitmap_postings=false)",
                "columnar=true",
            ],
            [
                "columnar=true",
                "tokenizer=simple(b=1,k1=2,bitmap_postings=false)",
            ],
        ] {
            let spec = parse(&options).unwrap();
            let options = JsonObjectOptions::from(spec.config);
            assert!(options.is_fast());
            let indexing = options.get_text_indexing_options().unwrap();
            assert_eq!(indexing.bm25_params().b(), 1.0);
            assert_eq!(indexing.bm25_params().k1(), 2.0);
            assert!(!indexing.bitmap_postings());
        }
    }

    #[pg_test]
    fn test_errors() {
        assert!(JsonDynamicRule::try_from("tokenizer=simple").is_err());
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
            &["match(x)=simple(b=2)"],
            &["match(x)=simple(k1=-1)"],
            &["match(x)=simple(bitmap_postings=maybe)"],
            &["match(x)=simple(unknown=true)"],
            &["match(x)=simple(b=1"],
            &["match(x)=simple(columnar=true)"],
            &["match(x)=simple(alias=x)"],
            &["match(x)=simple(pnorms=true)"],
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
