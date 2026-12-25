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

use common::postgres::pdb_owned_value::PdbOwnedValue;
use common::postgres::range::multirange_ranges;
use pgrx::datum::RangeSubType;
use pgrx::*;

use crate::api::FieldName;
use crate::api::builder_fns::{
    range_date, range_i32, range_i64, range_timestamp, range_timestamptz,
};
use crate::postgres::catalog::is_citext_oid;
use crate::postgres::types::{TantivyValue, TantivyValueError};
use crate::query::SearchQueryInput;
use crate::query::pdb_query::pdb;
use pgrx::nullable::IntoNullableIterator;
use std::ops::Bound;
use std::sync::Arc;

#[pg_extern(immutable, parallel_safe)]
pub fn all() -> SearchQueryInput {
    SearchQueryInput::All
}

#[pg_extern(name = "boolean", immutable, parallel_safe)]
pub fn boolean_arrays(
    must: default!(Vec<SearchQueryInput>, "ARRAY[]::searchqueryinput[]"),
    should: default!(Vec<SearchQueryInput>, "ARRAY[]::searchqueryinput[]"),
    must_not: default!(Vec<SearchQueryInput>, "ARRAY[]::searchqueryinput[]"),
    minimum_should_match: default!(Option<i64>, "NULL"),
) -> SearchQueryInput {
    SearchQueryInput::Boolean {
        must,
        should,
        must_not,
        minimum_should_match,
    }
}

#[pg_extern(name = "boolean", immutable, parallel_safe)]
pub fn boolean_singles(
    must: default!(Option<SearchQueryInput>, "NULL"),
    should: default!(Option<SearchQueryInput>, "NULL"),
    must_not: default!(Option<SearchQueryInput>, "NULL"),
    minimum_should_match: default!(Option<i64>, "NULL"),
) -> SearchQueryInput {
    boolean_arrays(
        must.map_or(vec![], |v| vec![v]),
        should.map_or(vec![], |v| vec![v]),
        must_not.map_or(vec![], |v| vec![v]),
        minimum_should_match,
    )
}

#[pg_extern(immutable, parallel_safe, name = "boost")]
pub fn boost_search_query_input(factor: f32, query: SearchQueryInput) -> SearchQueryInput {
    SearchQueryInput::Boost {
        query: Box::new(query),
        factor,
    }
}

#[pg_extern(immutable, parallel_safe)]
pub fn const_score(score: f32, query: SearchQueryInput) -> SearchQueryInput {
    SearchQueryInput::ConstScore {
        query: Box::new(query),
        score,
    }
}

#[pg_extern(immutable, parallel_safe)]
pub fn disjunction_max(
    disjuncts: Array<SearchQueryInput>,
    tie_breaker: default!(Option<f32>, "NULL"),
) -> SearchQueryInput {
    SearchQueryInput::DisjunctionMax {
        disjuncts: disjuncts.iter_deny_null().collect(),
        tie_breaker,
    }
}

#[pg_extern(immutable, parallel_safe)]
pub fn empty() -> SearchQueryInput {
    SearchQueryInput::Empty
}

#[pg_extern(immutable, parallel_safe)]
pub fn parse(
    query_string: String,
    lenient: default!(Option<bool>, "NULL"),
    conjunction_mode: default!(Option<bool>, "NULL"),
) -> SearchQueryInput {
    SearchQueryInput::Parse {
        query_string,
        lenient,
        conjunction_mode,
    }
}

unsafe fn contained_by_range<T: RangeSubType>(
    value: AnyElement,
    to_query: fn(Range<T>) -> pdb::Query,
) -> pdb::Query {
    match to_query(Range::from_datum(value.datum(), false).expect("range should not be NULL")) {
        // A `Range` query needs at least one bound.
        pdb::Query::Range {
            lower_bound: Bound::Unbounded,
            upper_bound: Bound::Unbounded,
        } => pdb::Query::Exists,
        query => query,
    }
}

unsafe fn contained_by_multirange<T: RangeSubType>(
    value: AnyElement,
    to_query: fn(Range<T>) -> pdb::Query,
) -> pdb::Query {
    let ranges = multirange_ranges(value.datum(), value.oid())
        .into_iter()
        .filter_map(|range| match to_query(range) {
            pdb::Query::Range {
                lower_bound,
                upper_bound,
            } => Some(pdb::ValueRange {
                lower_bound,
                upper_bound,
            }),
            _ => None,
        })
        .collect();
    pdb::Query::RangeSet { ranges }
}

/// Builds the query for `column <@ value`, where `value` is a range or a multirange.
unsafe fn contained_by(value: AnyElement) -> pdb::Query {
    match value.oid() {
        pg_sys::INT4RANGEOID => contained_by_range(value, range_i32),
        pg_sys::INT8RANGEOID => contained_by_range(value, range_i64),
        pg_sys::DATERANGEOID => contained_by_range(value, range_date),
        pg_sys::TSRANGEOID => contained_by_range(value, range_timestamp),
        pg_sys::TSTZRANGEOID => contained_by_range(value, range_timestamptz),
        pg_sys::INT4MULTIRANGEOID => contained_by_multirange(value, range_i32),
        pg_sys::INT8MULTIRANGEOID => contained_by_multirange(value, range_i64),
        pg_sys::DATEMULTIRANGEOID => contained_by_multirange(value, range_date),
        pg_sys::TSMULTIRANGEOID => contained_by_multirange(value, range_timestamp),
        pg_sys::TSTZMULTIRANGEOID => contained_by_multirange(value, range_timestamptz),
        other => panic!("unsupported type for `<@`: {other:?}"),
    }
}

#[rustfmt::skip]
#[pg_extern(immutable, parallel_safe)]
pub unsafe fn term_with_operator(
    field: FieldName,
    operator: String,
    value: AnyElement,
) -> anyhow::Result<SearchQueryInput> {
    macro_rules! make_query {
        ($operator:expr, $field:expr, $eq_func_name:ident, $value_type:ty, $anyelement:expr) => {
            match $operator.as_str() {
                "=" => Ok(SearchQueryInput::FieldedQuery { field: $field, query: $eq_func_name(<$value_type>::from_datum($anyelement.datum(), false).unwrap())}),
                "<>" => Ok(
                    SearchQueryInput::Boolean {
                        // ensure that we don't match NULL nulls as not being equal to whatever the user specified
                        must: vec![SearchQueryInput::FieldedQuery {field: $field.clone(), query: pdb::Query::Exists}],
                        should: vec![],
                        must_not: vec![SearchQueryInput::FieldedQuery { field: $field, query: $eq_func_name(<$value_type>::from_datum($anyelement.datum(), false).unwrap())}],
                        minimum_should_match: None,
                    }
                ),
                ">" => generic_range_query(Bound::Excluded($anyelement), Bound::Unbounded).map(|query| SearchQueryInput::FieldedQuery { field: $field, query }),
                ">=" => generic_range_query(Bound::Included($anyelement), Bound::Unbounded).map(|query| SearchQueryInput::FieldedQuery { field: $field, query }),
                "<" => generic_range_query(Bound::Unbounded, Bound::Excluded($anyelement)).map(|query| SearchQueryInput::FieldedQuery { field: $field, query }),
                "<=" => generic_range_query(Bound::Unbounded, Bound::Included($anyelement)).map(|query| SearchQueryInput::FieldedQuery { field: $field, query }),
                other => panic!("unsupported operator: {other}"),
            }
        };
    }

    if operator == "<@" {
        return Ok(SearchQueryInput::FieldedQuery { field, query: contained_by(value) });
    }

    use crate::api::builder_fns::*;
    use crate::query::pdb_query::pdb;
    match value.oid() {
        pg_sys::CHAROID => make_query!(operator, field, term_i8, i8, value),
        pg_sys::INT2OID => make_query!(operator, field, term_i16, i16, value),
        pg_sys::INT4OID => make_query!(operator, field, term_i32, i32, value),
        pg_sys::INT8OID => make_query!(operator, field, term_i64, i64, value),
        pg_sys::FLOAT4OID => make_query!(operator, field, term_f32, f32, value),
        pg_sys::FLOAT8OID => make_query!(operator, field, term_f64, f64, value),
        pg_sys::BOOLOID => make_query!(operator, field, term_bool, bool, value),
        pg_sys::NUMERICOID => make_query!(operator, field, numeric, AnyNumeric, value),

        pg_sys::TEXTOID => make_query!(operator, field, term_str, String, value),
        pg_sys::VARCHAROID => make_query!(operator, field, term_str, String, value),
        pg_sys::UUIDOID => make_query!(operator, field, uuid, pgrx::datum::Uuid, value),

        pg_sys::DATEOID => make_query!(operator, field, date, pgrx::datum::Date, value),
        pg_sys::TIMEOID => make_query!(operator, field, time, pgrx::datum::Time, value),
        pg_sys::TIMETZOID => make_query!(operator, field, time_with_time_zone, pgrx::datum::TimeWithTimeZone, value),
        pg_sys::TIMESTAMPOID => make_query!(operator, field, timestamp, pgrx::datum::Timestamp, value),
        pg_sys::TIMESTAMPTZOID => make_query!(operator, field, timestamp_with_time_zone, pgrx::datum::TimestampWithTimeZone, value),

        other if is_citext_oid(other) => {
            make_query!(operator, field, term_str, String, value)
        }
        other => panic!("unsupported type: {other:?}"),
    }
}

/// An internal function, not intended to be used directly by end users
/// but instead used by our pushdown code.
///
/// Our pushdown code will rewrite the former into the latter.
///
/// ```sql
/// SELECT * FROM mock_items WHERE rating = ANY(ARRAY[1, 2, 3]);
/// ```
///
/// is equivalent to:
///
/// ```sql
/// SELECT * FROM mock_items WHERE id @@@ paradedb.terms_with_operator('rating', '=', ARRAY[1, 2, 3], false);
/// ```
///
#[pg_extern(immutable, parallel_safe)]
pub unsafe fn terms_with_operator(
    field: FieldName,
    operator: String,
    value: AnyElement,
    conjunction_mode: bool,
) -> anyhow::Result<SearchQueryInput> {
    let array_type = unsafe { pg_sys::get_element_type(value.oid()) };
    if array_type == pg_sys::InvalidOid {
        panic!("terms_with_operator: value is not an array");
    }

    let array = Array::<pg_sys::Datum>::from_datum(value.datum(), false).unwrap();
    if !conjunction_mode && operator.trim() == "=" {
        // represents:
        //    - field IN (x, y, z)
        //    - = ANY(ARRAY[x, y, z])
        //
        // this case can be optimized to use the tantivy TermSet
        let array_type = PgOid::from_untagged(array_type);
        let values = array
            .into_nullable_iter()
            // skip NULL values in the array -- SQL boolean logic says we can't match them
            // and since this is the disjunction case ("OR"), we don't need to anyway
            .filter(|datum| datum.is_valid())
            .map(|datum| {
                let value = TantivyValue::try_from_datum(datum.unwrap(), array_type)?;

                Ok(value.0)
            })
            .collect::<Result<Vec<_>, TantivyValueError>>()?;
        let mut termset = std::collections::BTreeMap::new();
        termset.insert(field, values);
        Ok(SearchQueryInput::TermSet {
            termset: Arc::new(termset),
        })
    } else {
        // this case must form a tantivy Boolean expression of individual terms
        // which are OR'd or AND'd together
        //
        // represents the general forms of:
        //      - field $op ANY|ALL(ARRAY[x, y, z])
        //
        // and specifically the cases of:
        //      - field NOT IN (x, y, z), which is actually rewritten as...
        //      - field <> ALL(ARRAY[x, y, z])
        //

        if conjunction_mode && array.contains_nulls() {
            // if the array contains a null, it cannot be matched in a conjunction because in SQL a NULL doesn't
            // compare in any way to another NULL
            return Ok(SearchQueryInput::Empty);
        }

        let quals = array
            .into_nullable_iter()
            .filter(|datum| datum.is_valid())
            .map(|datum| {
                let anyelement =
                    AnyElement::from_polymorphic_datum(datum.unwrap(), false, array_type)
                        .expect("should be a valid AnyElement");
                term_with_operator(field.clone(), operator.clone(), anyelement)
                    .expect("should return a valid SearchQueryInput")
            })
            .collect::<Vec<_>>();

        if conjunction_mode && quals.is_empty() {
            // `field <op> ALL('{}')` is true for every row, including NULLs
            return Ok(SearchQueryInput::All);
        }

        if conjunction_mode {
            // AND the queries together
            Ok(SearchQueryInput::Boolean {
                must: quals,
                should: vec![],
                must_not: vec![],
                minimum_should_match: None,
            })
        } else {
            // OR the queries together
            Ok(SearchQueryInput::Boolean {
                must: vec![],
                should: quals,
                must_not: vec![],
                minimum_should_match: None,
            })
        }
    }
}

macro_rules! term_fn_unsupported {
    ($func_name:ident, $value_type:ty, $term_type:literal) => {
        #[pg_extern(name = "term", immutable, parallel_safe)]
        #[allow(unused)]
        pub fn $func_name(
            field: FieldName,
            value: default!(Option<$value_type>, "NULL"),
        ) -> SearchQueryInput {
            unimplemented!("{} in term query not implemented", $term_type)
        }
    };
}

// Generate functions for each type
// NOTE: We cannot use AnyElement for `term` because it sullies the user experience.
//       For example, searching for a string value is an ambiguous type, so the user
//       would have to search for 'string'::text or 'string'::varchar in the `value`
//       argument.

term_fn_unsupported!(json, pgrx::Json, "json");
term_fn_unsupported!(jsonb, pgrx::JsonB, "jsonb");
term_fn_unsupported!(anyarray, pgrx::AnyArray, "array");
term_fn_unsupported!(pg_box, pgrx::pg_sys::BOX, "box");
term_fn_unsupported!(point, pgrx::pg_sys::Point, "point");
term_fn_unsupported!(tid, pgrx::pg_sys::ItemPointerData, "tid");
term_fn_unsupported!(int4range, pgrx::Range<i32>, "int4 range");
term_fn_unsupported!(int8range, pgrx::Range<i64>, "int8 range");
term_fn_unsupported!(numrange, pgrx::Range<pgrx::AnyNumeric>, "numeric range");
term_fn_unsupported!(daterange, pgrx::Range<pgrx::datum::Date>, "date range");
term_fn_unsupported!(
    tsrange,
    pgrx::Range<pgrx::datum::Timestamp>,
    "timestamp range"
);
term_fn_unsupported!(
    tstzrange,
    pgrx::Range<pgrx::datum::TimestampWithTimeZone>,
    "timestamp ranges with time zone"
);

#[pg_extern(immutable, parallel_safe)]
pub fn term_set(terms: Vec<SearchQueryInput>) -> SearchQueryInput {
    use std::collections::BTreeMap;

    let mut termset: BTreeMap<FieldName, Vec<PdbOwnedValue>> = BTreeMap::new();
    for input in terms {
        match input {
            SearchQueryInput::FieldedQuery {
                field,
                query: pdb::Query::Term { value },
            } => {
                termset.entry(field).or_default().push(value);
            }
            _ => panic!("only term queries can be passed to term_set"),
        }
    }

    SearchQueryInput::TermSet {
        termset: Arc::new(termset),
    }
}

#[pg_cast(implicit)]
fn jsonb_to_searchqueryinput(query: JsonB) -> SearchQueryInput {
    serde_path_to_error::deserialize(query.0).unwrap_or_else(|err| {
        panic!(
            r#"error parsing search query input json at "{}": {}"#,
            err.path(),
            match err.inner().to_string() {
                msg if msg.contains("expected unit") => {
                    format!(
                        r#"invalid type: map, pass null as value for "{}""#,
                        err.path()
                    )
                }
                msg => msg,
            }
        )
    })
}

extension_sql!(
    "ALTER FUNCTION jsonb_to_searchqueryinput IMMUTABLE STRICT PARALLEL SAFE;",
    name = "jsonb_to_searchqueryinput",
    requires = [jsonb_to_searchqueryinput]
);
