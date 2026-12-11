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
#![allow(unsafe_op_in_unsafe_fn)]

pub use pdb::*;

#[pgrx::pg_schema]
mod pdb {
    use std::collections::Bound;
    use std::fmt::{Display, Formatter};

    use crate::postgres::datetime::PostgresDateTime;
    use crate::postgres::pdb_owned_value::PdbOwnedValue;
    use crate::postgres::types::TantivyValue;
    use crate::query::pdb_query::pdb;
    use crate::schema::AnyEnum;

    use macros::builder_fn;
    use pgrx::datum::RangeBound;
    use pgrx::{
        AnyElement, AnyNumeric, Array, PostgresEnum, Range, default, extension_sql, pg_extern,
    };
    use serde::Serialize;

    #[pg_extern(immutable, parallel_safe, name = "all")]
    pub fn pdb_all() -> pdb::Query {
        pdb::Query::All
    }

    #[pg_extern(immutable, parallel_safe, name = "boolean")]
    pub fn pdb_boolean(
        must: default!(Option<Array<pdb::Query>>, "ARRAY[]::pdb.query[]"),
        should: default!(Option<Array<pdb::Query>>, "ARRAY[]::pdb.query[]"),
        must_not: default!(Option<Array<pdb::Query>>, "ARRAY[]::pdb.query[]"),
        minimum_should_match: default!(Option<i32>, "NULL"),
    ) -> pdb::Query {
        let minimum_should_match = match minimum_should_match.map(u32::try_from) {
            Some(Err(_)) => {
                pgrx::ereport!(
                    ERROR,
                    pgrx::PgSqlErrorCode::ERRCODE_INVALID_PARAMETER_VALUE,
                    "minimum_should_match must be non-negative"
                );
            }
            Some(Ok(n)) => Some(n),
            None => None,
        };
        pdb::Query::Boolean {
            must: query_array("must", must),
            should: query_array("should", should),
            must_not: query_array("must_not", must_not),
            minimum_should_match,
        }
    }

    // `pdb.boolean` isn't strict, since `minimum_should_match` can be NULL, so a NULL array
    // reaches it.
    fn query_array(name: &str, queries: Option<Array<pdb::Query>>) -> Vec<pdb::Query> {
        let Some(queries) = queries else {
            pgrx::ereport!(
                ERROR,
                pgrx::PgSqlErrorCode::ERRCODE_NULL_VALUE_NOT_ALLOWED,
                format!("the {name} array cannot be NULL")
            );
        };
        let mut out = Vec::with_capacity(queries.len());
        for query in queries.iter() {
            let Some(query) = query else {
                pgrx::ereport!(
                    ERROR,
                    pgrx::PgSqlErrorCode::ERRCODE_NULL_VALUE_NOT_ALLOWED,
                    format!("the {name} array cannot contain NULL")
                );
            };
            out.push(query);
        }
        out
    }

    #[pg_extern(immutable, parallel_safe, name = "empty")]
    pub fn pdb_empty() -> pdb::Query {
        pdb::Query::Empty
    }

    #[builder_fn]
    #[pg_extern(immutable, parallel_safe, name = "match_conjunction")]
    pub fn match_conjunction(terms_to_tokenize: String) -> pdb::Query {
        pdb::Query::Match {
            value: terms_to_tokenize,
            conjunction_mode: Some(true),
            tokenizer: None,
            distance: None,
            transposition_cost_one: None,
            prefix: None,
            synonyms: None,
        }
    }
    #[builder_fn]
    #[pg_extern(immutable, parallel_safe, name = "match_conjunction")]
    pub fn match_conjunction_array(tokens: Vec<String>) -> pdb::Query {
        pdb::Query::MatchArray {
            tokens,
            conjunction_mode: Some(true),
            distance: None,
            transposition_cost_one: None,
            prefix: None,
        }
    }

    #[builder_fn]
    #[pg_extern(immutable, parallel_safe, name = "match_disjunction")]
    pub fn match_disjunction(terms_to_tokenize: String) -> pdb::Query {
        pdb::Query::Match {
            value: terms_to_tokenize,
            conjunction_mode: Some(false),
            tokenizer: None,
            distance: None,
            transposition_cost_one: None,
            prefix: None,
            synonyms: None,
        }
    }

    #[builder_fn]
    #[pg_extern(immutable, parallel_safe, name = "match_disjunction")]
    pub fn match_disjunction_array(tokens: Vec<String>) -> pdb::Query {
        pdb::Query::MatchArray {
            tokens,
            conjunction_mode: Some(false),
            distance: None,
            transposition_cost_one: None,
            prefix: None,
        }
    }

    #[builder_fn]
    #[pg_extern(immutable, parallel_safe, name = "phrase")]
    pub fn phrase_string(phrase: String) -> pdb::Query {
        pdb::Query::TokenizedPhrase {
            phrase,
            slop: None,
            synonyms: None,
        }
    }

    #[builder_fn]
    #[pg_extern(immutable, parallel_safe, name = "phrase_array")]
    pub fn phrase_array(tokens: Vec<String>) -> pdb::Query {
        pdb::Query::PhraseArray { tokens, slop: None }
    }

    #[builder_fn]
    #[pg_extern(immutable, parallel_safe, name = "exists")]
    pub fn exists() -> pdb::Query {
        pdb::Query::Exists
    }

    fn checked_fuzzy_distance(distance: i32) -> u8 {
        u8::try_from(distance).unwrap_or_else(|_| {
            pgrx::ereport!(
                ERROR,
                pgrx::PgSqlErrorCode::ERRCODE_NUMERIC_VALUE_OUT_OF_RANGE,
                "distance must be between 0 and 2"
            );
        })
    }

    #[builder_fn]
    #[pg_extern(immutable, parallel_safe, name = "fuzzy_term")]
    pub fn fuzzy_term(
        value: default!(Option<String>, "NULL"),
        distance: default!(Option<i32>, "NULL"),
        transposition_cost_one: default!(Option<bool>, "NULL"),
        prefix: default!(Option<bool>, "NULL"),
    ) -> pdb::Query {
        pdb::Query::FuzzyTerm {
            value: value.expect("`value` argument is required"),
            distance: distance.map(checked_fuzzy_distance),
            transposition_cost_one,
            prefix,
        }
    }

    #[builder_fn]
    #[pg_extern(immutable, parallel_safe, name = "match")]
    pub fn match_query(
        value: String,
        tokenizer: default!(Option<pgrx::JsonB>, "NULL"),
        distance: default!(Option<i32>, "NULL"),
        transposition_cost_one: default!(Option<bool>, "NULL"),
        prefix: default!(Option<bool>, "NULL"),
        conjunction_mode: default!(Option<bool>, "NULL"),
    ) -> pdb::Query {
        pdb::Query::Match {
            value,
            tokenizer: tokenizer.map(|t| t.0),
            distance: distance.map(checked_fuzzy_distance),
            transposition_cost_one,
            prefix,
            conjunction_mode,
            synonyms: None,
        }
    }

    #[builder_fn]
    #[pg_extern(immutable, parallel_safe, name = "parse")]
    pub fn parse_query(
        query_string: String,
        lenient: default!(Option<bool>, "NULL"),
        conjunction_mode: default!(Option<bool>, "NULL"),
    ) -> pdb::Query {
        pdb::Query::Parse {
            query_string,
            lenient,
            conjunction_mode,
        }
    }

    #[builder_fn]
    #[pg_extern(immutable, parallel_safe, name = "parse_with_field")]
    pub fn parse_with_field(
        query_string: String,
        lenient: default!(Option<bool>, "NULL"),
        conjunction_mode: default!(Option<bool>, "NULL"),
    ) -> pdb::Query {
        pdb::Query::ParseWithField {
            query_string,
            lenient,
            conjunction_mode,
            fuzzy_data: None,
            synonyms: None,
        }
    }

    fn non_negative_slop(slop: i32) -> u32 {
        if slop < 0 {
            pgrx::ereport!(
                ERROR,
                pgrx::PgSqlErrorCode::ERRCODE_INVALID_PARAMETER_VALUE,
                "slop must be non-negative"
            );
        }
        slop as u32
    }

    #[builder_fn]
    #[pg_extern(immutable, parallel_safe, name = "phrase")]
    pub fn phrase(phrases: Vec<String>, slop: default!(Option<i32>, "NULL")) -> pdb::Query {
        pdb::Query::Phrase {
            phrases,
            slop: slop.map(non_negative_slop),
        }
    }

    #[builder_fn]
    #[pg_extern(immutable, parallel_safe, name = "phrase_prefix")]
    pub fn phrase_prefix(
        phrases: Vec<String>,
        max_expansion: default!(Option<i32>, "NULL"),
    ) -> pdb::Query {
        if max_expansion.is_some_and(|n| n < 0) {
            pgrx::ereport!(
                ERROR,
                pgrx::PgSqlErrorCode::ERRCODE_INVALID_PARAMETER_VALUE,
                "max_expansion must be non-negative"
            );
        }

        pdb::Query::PhrasePrefix {
            phrases,
            max_expansions: max_expansion.map(|n| n as u32),
        }
    }

    #[builder_fn]
    #[pg_extern(immutable, parallel_safe, name = "range")]
    pub fn range_i32(range: Range<i32>) -> pdb::Query {
        match range.into_inner() {
            // PostgreSQL empty range (e.g., 'empty'::int4range) matches nothing
            None => pdb::Query::Empty,
            Some((lower, upper)) => pdb::Query::Range {
                lower_bound: match lower {
                    RangeBound::Infinite => Bound::Unbounded,
                    RangeBound::Inclusive(n) => Bound::Included(PdbOwnedValue::I64(n as i64)),
                    RangeBound::Exclusive(n) => Bound::Excluded(PdbOwnedValue::I64(n as i64)),
                },
                upper_bound: match upper {
                    RangeBound::Infinite => Bound::Unbounded,
                    RangeBound::Inclusive(n) => Bound::Included(PdbOwnedValue::I64(n as i64)),
                    RangeBound::Exclusive(n) => Bound::Excluded(PdbOwnedValue::I64(n as i64)),
                },
            },
        }
    }

    #[builder_fn]
    #[pg_extern(immutable, parallel_safe, name = "range")]
    pub fn range_i64(range: Range<i64>) -> pdb::Query {
        match range.into_inner() {
            // PostgreSQL empty range (e.g., 'empty'::int8range) matches nothing
            None => pdb::Query::Empty,
            Some((lower, upper)) => pdb::Query::Range {
                lower_bound: match lower {
                    RangeBound::Infinite => Bound::Unbounded,
                    RangeBound::Inclusive(n) => Bound::Included(PdbOwnedValue::I64(n)),
                    RangeBound::Exclusive(n) => Bound::Excluded(PdbOwnedValue::I64(n)),
                },
                upper_bound: match upper {
                    RangeBound::Infinite => Bound::Unbounded,
                    RangeBound::Inclusive(n) => Bound::Included(PdbOwnedValue::I64(n)),
                    RangeBound::Exclusive(n) => Bound::Excluded(PdbOwnedValue::I64(n)),
                },
            },
        }
    }

    #[builder_fn]
    #[pg_extern(immutable, parallel_safe, name = "range")]
    pub fn range_numeric(range: Range<AnyNumeric>) -> pdb::Query {
        match range.into_inner() {
            // PostgreSQL empty range (e.g., 'empty'::numrange) matches nothing
            None => pdb::Query::Empty,
            Some((lower, upper)) => pdb::Query::Range {
                // Store as string to preserve full NUMERIC precision until the query processor
                // can determine the target field type (Numeric64, NumericBytes, F64, etc.)
                lower_bound: match lower {
                    RangeBound::Infinite => Bound::Unbounded,
                    RangeBound::Inclusive(n) => {
                        Bound::Included(PdbOwnedValue::Str(n.normalize().to_string()))
                    }
                    RangeBound::Exclusive(n) => {
                        Bound::Excluded(PdbOwnedValue::Str(n.normalize().to_string()))
                    }
                },
                upper_bound: match upper {
                    RangeBound::Infinite => Bound::Unbounded,
                    RangeBound::Inclusive(n) => {
                        Bound::Included(PdbOwnedValue::Str(n.normalize().to_string()))
                    }
                    RangeBound::Exclusive(n) => {
                        Bound::Excluded(PdbOwnedValue::Str(n.normalize().to_string()))
                    }
                },
            },
        }
    }

    macro_rules! datetime_range_fn {
        ($func_name:ident, $value_type:ty) => {
            #[builder_fn]
            #[pg_extern(immutable, parallel_safe, name = "range")]
            pub fn $func_name(range: Range<$value_type>) -> pdb::Query {
                match range.into_inner() {
                    // PostgreSQL empty range (e.g., 'empty'::tsrange) matches nothing
                    None => pdb::Query::Empty,
                    Some((lower, upper)) => pdb::Query::Range {
                        lower_bound: match lower {
                            RangeBound::Infinite => Bound::Unbounded,
                            RangeBound::Inclusive(n) => Bound::Included(
                                TantivyValue::try_from(n)
                                    .expect("n should be a valid TantivyValue representation")
                                    .into_owned_datetime()
                                    .expect("TantivyValue should be a valid datetime value"),
                            ),
                            RangeBound::Exclusive(n) => Bound::Excluded(
                                TantivyValue::try_from(n)
                                    .expect("n should be a valid TantivyValue representation")
                                    .into_owned_datetime()
                                    .expect("TantivyValue should be a valid datetime value"),
                            ),
                        },
                        upper_bound: match upper {
                            RangeBound::Infinite => Bound::Unbounded,
                            RangeBound::Inclusive(n) => Bound::Included(
                                TantivyValue::try_from(n)
                                    .expect("n should be a valid TantivyValue representation")
                                    .into_owned_datetime()
                                    .expect("TantivyValue should be a valid datetime value"),
                            ),
                            RangeBound::Exclusive(n) => Bound::Excluded(
                                TantivyValue::try_from(n)
                                    .expect("n should be a valid TantivyValue representation")
                                    .into_owned_datetime()
                                    .expect("TantivyValue should be a valid datetime value"),
                            ),
                        },
                    },
                }
            }
        };
    }

    datetime_range_fn!(range_date, pgrx::datum::Date);
    datetime_range_fn!(range_timestamp, pgrx::datum::Timestamp);
    datetime_range_fn!(range_timestamptz, pgrx::datum::TimestampWithTimeZone);

    pub unsafe fn generic_range_query(
        lower: Bound<AnyElement>,
        upper: Bound<AnyElement>,
    ) -> anyhow::Result<pdb::Query> {
        let query = match (lower, upper) {
            (Bound::Included(s), Bound::Included(e)) => pdb::Query::Range {
                lower_bound: Bound::Included(TantivyValue::try_from_anyelement(s)?.0),
                upper_bound: Bound::Included(TantivyValue::try_from_anyelement(e)?.0),
            },
            (Bound::Included(s), Bound::Excluded(e)) => pdb::Query::Range {
                lower_bound: Bound::Included(TantivyValue::try_from_anyelement(s)?.0),
                upper_bound: Bound::Included(TantivyValue::try_from_anyelement(e)?.0),
            },
            (Bound::Included(s), Bound::Unbounded) => pdb::Query::Range {
                lower_bound: Bound::Included(TantivyValue::try_from_anyelement(s)?.0),
                upper_bound: Bound::Unbounded,
            },
            (Bound::Excluded(s), Bound::Excluded(e)) => pdb::Query::Range {
                lower_bound: Bound::Excluded(TantivyValue::try_from_anyelement(s)?.0),
                upper_bound: Bound::Excluded(TantivyValue::try_from_anyelement(e)?.0),
            },
            (Bound::Excluded(s), Bound::Included(e)) => pdb::Query::Range {
                lower_bound: Bound::Excluded(TantivyValue::try_from_anyelement(s)?.0),
                upper_bound: Bound::Included(TantivyValue::try_from_anyelement(e)?.0),
            },
            (Bound::Excluded(s), Bound::Unbounded) => pdb::Query::Range {
                lower_bound: Bound::Excluded(TantivyValue::try_from_anyelement(s)?.0),
                upper_bound: Bound::Unbounded,
            },
            (Bound::Unbounded, Bound::Unbounded) => pdb::Query::Range {
                lower_bound: Bound::Unbounded,
                upper_bound: Bound::Unbounded,
            },
            (Bound::Unbounded, Bound::Included(e)) => pdb::Query::Range {
                lower_bound: Bound::Unbounded,
                upper_bound: Bound::Included(TantivyValue::try_from_anyelement(e)?.0),
            },
            (Bound::Unbounded, Bound::Excluded(e)) => pdb::Query::Range {
                lower_bound: Bound::Unbounded,
                upper_bound: Bound::Excluded(TantivyValue::try_from_anyelement(e)?.0),
            },
        };

        Ok(query)
    }

    #[builder_fn]
    #[pg_extern(immutable, parallel_safe, name = "regex")]
    pub fn regex(pattern: String) -> pdb::Query {
        pdb::Query::Regex { pattern }
    }

    #[builder_fn]
    #[pg_extern(immutable, parallel_safe, name = "regex_phrase")]
    pub fn regex_phrase(
        regexes: Vec<String>,
        slop: default!(Option<i32>, "NULL"),
        max_expansions: default!(Option<i32>, "NULL"),
    ) -> pdb::Query {
        pdb::Query::RegexPhrase {
            regexes,
            slop: slop.map(non_negative_slop),
            max_expansions: max_expansions.map(|n| n as u32),
        }
    }

    macro_rules! term_fn {
        ($func_name:ident, $value_type:ty) => {
            #[builder_fn]
            #[pg_extern(immutable, parallel_safe, name = "term")]
            pub fn $func_name(value: $value_type) -> pdb::Query {
                let tantivy_value = TantivyValue::try_from(value)
                    .expect("value should be a valid TantivyValue representation")
                    .0;

                pdb::Query::Term {
                    value: tantivy_value,
                }
            }
        };
    }

    term_fn!(term_bytes, Vec<u8>);
    term_fn!(term_str, String);
    term_fn!(term_i8, i8);
    term_fn!(term_i16, i16);
    term_fn!(term_i32, i32);
    term_fn!(term_i64, i64);
    term_fn!(term_f32, f32);
    term_fn!(term_f64, f64);
    term_fn!(term_bool, bool);
    term_fn!(date, pgrx::datum::Date);
    term_fn!(time, pgrx::datum::Time);
    term_fn!(timestamp, pgrx::datum::Timestamp);
    term_fn!(time_with_time_zone, pgrx::datum::TimeWithTimeZone);
    term_fn!(timestamp_with_time_zone, pgrx::datum::TimestampWithTimeZone);
    term_fn!(numeric, pgrx::AnyNumeric);
    term_fn!(uuid, pgrx::Uuid);
    term_fn!(inet, pgrx::Inet);
    term_fn!(term_anyenum, AnyEnum);

    macro_rules! term_set_fn {
        ($func_name:ident, $value_type:ty) => {
            #[builder_fn]
            #[pg_extern(immutable, parallel_safe, name = "term_set")]
            pub fn $func_name(terms: Vec<$value_type>) -> pdb::Query {
                let terms = terms
                    .into_iter()
                    .map(|term| {
                        TantivyValue::try_from(term)
                            .expect("value should be a valid TantivyValue representation")
                            .0
                    })
                    .collect::<Vec<_>>();
                pdb::Query::TermSet { terms }
            }
        };
    }

    term_set_fn!(term_set_str, String);
    term_set_fn!(term_set_i8, i8);
    term_set_fn!(term_set_i16, i16);
    term_set_fn!(term_set_i32, i32);
    term_set_fn!(term_set_i64, i64);
    term_set_fn!(term_set_f32, f32);
    term_set_fn!(term_set_f64, f64);
    term_set_fn!(term_set_bool, bool);
    term_set_fn!(term_set_date, pgrx::datum::Date);
    term_set_fn!(term_set_time, pgrx::datum::Time);
    term_set_fn!(term_set_timestamp, pgrx::datum::Timestamp);
    term_set_fn!(term_set_time_with_time_zone, pgrx::datum::TimeWithTimeZone);
    term_set_fn!(
        term_set_timestamp_with_time_zone,
        pgrx::datum::TimestampWithTimeZone
    );
    term_set_fn!(term_set_numeric, pgrx::AnyNumeric);
    term_set_fn!(term_set_uuid, pgrx::Uuid);

    // TODO:  this requires `impl UnboxDatum for Inet` in pgrx
    // term_set_fn!(term_set_inet, pgrx::Inet);

    macro_rules! range_term_fn {
        ($func_name:ident, $value_type:ty) => {
            #[builder_fn]
            #[pg_extern(immutable, parallel_safe, name = "range_term")]
            pub fn $func_name(term: $value_type) -> pdb::Query {
                pdb::Query::RangeTerm {
                    value: TantivyValue::try_from(term)
                        .expect("term should be a valid TantivyValue representation")
                        .0,
                }
            }
        };
    }

    range_term_fn!(range_term_i8, i8);
    range_term_fn!(range_term_i16, i16);
    range_term_fn!(range_term_i32, i32);
    range_term_fn!(range_term_i64, i64);
    range_term_fn!(range_term_f32, f32);
    range_term_fn!(range_term_f64, f64);
    range_term_fn!(range_term_numeric, pgrx::AnyNumeric);
    range_term_fn!(range_term_date, pgrx::datum::Date);
    range_term_fn!(range_term_timestamp, pgrx::datum::Timestamp);
    range_term_fn!(
        range_term_timestamp_with_time_zone,
        pgrx::datum::TimestampWithTimeZone
    );

    #[derive(PostgresEnum, Serialize)]
    pub enum RangeRelation {
        Intersects,
        Contains,
        Within,
    }

    impl Display for RangeRelation {
        fn fmt(&self, f: &mut Formatter) -> Result<(), std::fmt::Error> {
            match self {
                RangeRelation::Intersects => write!(f, "Intersects"),
                RangeRelation::Contains => write!(f, "Contains"),
                RangeRelation::Within => write!(f, "Within"),
            }
        }
    }

    // Older `pg_dump` files and SQL function bodies use `paradedb.rangerelation`.
    // TODO(#7934): Remove this domain.
    extension_sql!(
        r#"
        CREATE DOMAIN paradedb.rangerelation AS pdb.rangerelation;
        "#,
        name = "paradedb_rangerelation_domain",
        requires = [RangeRelation]
    );

    macro_rules! range_term_range_fn {
        ($func_name:ident, $value_type:ty, $default:expr) => {
            #[builder_fn]
            #[pg_extern(immutable, parallel_safe, name = "range_term")]
            pub fn $func_name(
                range: $value_type,
                relation: super::super::RangeRelation,
            ) -> pdb::Query {
                let (lower_bound, upper_bound) = match range.into_inner() {
                    None => (Bound::Included($default), Bound::Excluded($default)),
                    Some((lower, upper)) => {
                        let lower_bound = match lower {
                            RangeBound::Infinite => Bound::Unbounded,
                            RangeBound::Inclusive(n) => Bound::Included(
                                TantivyValue::try_from(n)
                                    .expect("value should be a valid TantivyValue representation")
                                    .0,
                            ),
                            RangeBound::Exclusive(n) => Bound::Excluded(
                                TantivyValue::try_from(n)
                                    .expect("value should be a valid TantivyValue representation")
                                    .0,
                            ),
                        };

                        let upper_bound = match upper {
                            RangeBound::Infinite => Bound::Unbounded,
                            RangeBound::Inclusive(n) => Bound::Included(
                                TantivyValue::try_from(n)
                                    .expect("value should be a valid TantivyValue representation")
                                    .0,
                            ),
                            RangeBound::Exclusive(n) => Bound::Excluded(
                                TantivyValue::try_from(n)
                                    .expect("value should be a valid TantivyValue representation")
                                    .0,
                            ),
                        };

                        (lower_bound, upper_bound)
                    }
                };

                match relation {
                    RangeRelation::Intersects => pdb::Query::RangeIntersects {
                        lower_bound,
                        upper_bound,
                    },
                    RangeRelation::Contains => pdb::Query::RangeContains {
                        lower_bound,
                        upper_bound,
                    },
                    RangeRelation::Within => pdb::Query::RangeWithin {
                        lower_bound,
                        upper_bound,
                    },
                }
            }
        };
    }

    range_term_range_fn!(
        range_term_range_int4range,
        pgrx::Range<i32>,
        PdbOwnedValue::I64(0)
    );
    range_term_range_fn!(
        range_term_range_int8range,
        pgrx::Range<i64>,
        PdbOwnedValue::I64(0)
    );
    range_term_range_fn!(
        range_term_range_numrange,
        pgrx::Range<pgrx::AnyNumeric>,
        PdbOwnedValue::F64(0.0)
    );
    range_term_range_fn!(
        range_term_range_daterange,
        pgrx::Range<pgrx::datum::Date>,
        PdbOwnedValue::Date(PostgresDateTime::try_from_raw(0).unwrap())
    );
    range_term_range_fn!(
        range_term_range_tsrange,
        pgrx::Range<pgrx::datum::Timestamp>,
        PdbOwnedValue::Date(PostgresDateTime::try_from_raw(0).unwrap())
    );
    range_term_range_fn!(
        range_term_range_tstzrange,
        pgrx::Range<pgrx::datum::TimestampWithTimeZone>,
        PdbOwnedValue::Date(PostgresDateTime::try_from_raw(0).unwrap())
    );

    // Older upgrade scripts create these C functions before the final migration drops them.
    #[pg_extern(sql = false)]
    fn term_set_agg_i_64_term_set_agg_i_64_state() {
        pgrx::error!(
            "The pdb.term_set(bigint) aggregate has been removed. Use pdb.term_set(array_agg(...))."
        );
    }

    #[pg_extern(sql = false)]
    fn term_set_agg_i_64_term_set_agg_i_64_combine() {
        pgrx::error!(
            "The pdb.term_set(bigint) aggregate has been removed. Use pdb.term_set(array_agg(...))."
        );
    }

    #[pg_extern(sql = false)]
    fn term_set_agg_i_64_term_set_agg_i_64_finalize() {
        pgrx::error!(
            "The pdb.term_set(bigint) aggregate has been removed. Use pdb.term_set(array_agg(...))."
        );
    }
}
