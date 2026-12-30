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

use crate::api::HashMap;
use crate::api::version::Version;
use crate::postgres::composite::CompositeSlotValues;
use crate::postgres::heap::{ExpressionState, RequiredSources};
use crate::postgres::index_owner::IndexOwnerGuard;
use crate::postgres::pdb_owned_value::PdbOwnedValue;
use crate::postgres::rel::PgSearchRelation;
use crate::postgres::types::TantivyValue;
use crate::postgres::utils::{
    collect_composites_from_expressions, resolve_field_value, unwrap_alias_datum,
};
use crate::query::QueryError;
use crate::query::numeric::convert_value_for_field;
use crate::schema::{SearchFieldType, SearchIndexSchema};
use pgrx::pg_sys;
use pgrx::spi::SpiError;
use serde::{Deserialize, Serialize};
use tantivy::query::{
    BooleanQuery, EnableScoring, MoreLikeThis as TantivyMoreLikeThis, Query, Weight,
};
use tantivy::schema::{Field, OwnedValue, Value};
use tantivy::{Searcher, TantivyError};

#[derive(Debug, Default, Clone)]
pub struct MoreLikeThis {
    inner: TantivyMoreLikeThis,
}

impl MoreLikeThis {
    pub fn query_with_document_fields<'a, V: Value<'a>>(
        &self,
        searcher: &Searcher,
        doc_fields: &[(Field, Vec<V>)],
    ) -> tantivy::Result<BooleanQuery> {
        self.inner.query_with_document_fields(searcher, doc_fields)
    }
}

#[derive(Debug, Clone)]
pub struct MoreLikeThisQuery {
    mlt: MoreLikeThis,
    doc_fields: Vec<(Field, Vec<PdbOwnedValue>)>,
    index_created_by_version: Option<Version>,
}

impl Query for MoreLikeThisQuery {
    fn weight(&self, enable_scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let searcher = enable_scoring.searcher().ok_or_else(|| {
            let err = "MoreLikeThisQuery requires a searcher.".to_string();
            TantivyError::InvalidArgument(err)
        })?;

        let values = self
            .doc_fields
            .iter()
            .map(|(field, values)| {
                (
                    *field,
                    values
                        .iter()
                        .map(|v| v.clone().into_tantivy_value(self.index_created_by_version))
                        .collect::<Vec<OwnedValue>>(),
                )
            })
            .collect::<Vec<_>>();
        let value_refs = values
            .iter()
            .map(|(field, values)| (*field, values.iter().collect::<Vec<&OwnedValue>>()))
            .collect::<Vec<_>>();

        self.mlt
            .query_with_document_fields(searcher, &value_refs)?
            .weight(enable_scoring)
    }
}

/// Evaluate the required index expressions as the owner of the index. The results live in the
/// current memory context.
unsafe fn evaluate_expressions(
    index_relation: &PgSearchRelation,
    heap_relation: &PgSearchRelation,
    required: &RequiredSources,
    values: &[pg_sys::Datum],
    isnull: &[bool],
) -> Vec<(pg_sys::Datum, bool)> {
    if required.expressions.is_empty() {
        return Vec::new();
    }
    unsafe {
        let owner = IndexOwnerGuard::enter_if_needed(index_relation);
        let state = ExpressionState::new_in_context(
            index_relation,
            &owner,
            &mut pgrx::PgMemoryContexts::CurrentMemoryContext,
        );
        // A copied descriptor has no reference count, so the slot needs no explicit release.
        let slot = pg_sys::MakeSingleTupleTableSlot(
            pg_sys::CreateTupleDescCopy(heap_relation.rd_att),
            &pg_sys::TTSOpsVirtual,
        );
        std::ptr::copy_nonoverlapping(values.as_ptr(), (*slot).tts_values, values.len());
        std::ptr::copy_nonoverlapping(isnull.as_ptr(), (*slot).tts_isnull, isnull.len());
        pg_sys::ExecStoreVirtualTuple(slot);
        state.evaluate_selected(slot, &owner, |index| required.expressions.contains(&index))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MoreLikeThisOptions {
    pub min_doc_frequency: Option<u64>,
    pub max_doc_frequency: Option<u64>,
    pub min_term_frequency: Option<usize>,
    pub max_query_terms: Option<usize>,
    pub min_word_length: Option<usize>,
    pub max_word_length: Option<usize>,
    pub boost_factor: Option<f32>,
    pub stopwords: Option<Vec<String>>,
}

#[derive(Debug, Clone)]
pub struct MoreLikeThisQueryBuilder {
    mlt: MoreLikeThis,
    index_created_by_version: Option<Version>,
}

impl MoreLikeThisQueryBuilder {
    pub fn new(options: MoreLikeThisOptions, index_created_by_version: Option<Version>) -> Self {
        let defaults = TantivyMoreLikeThis::default();
        Self {
            mlt: MoreLikeThis {
                inner: TantivyMoreLikeThis {
                    // ParadeDB includes terms occurring once, unlike Tantivy's defaults.
                    min_doc_frequency: Some(options.min_doc_frequency.unwrap_or(1)),
                    min_term_frequency: Some(options.min_term_frequency.unwrap_or(1)),
                    max_doc_frequency: options.max_doc_frequency,
                    max_query_terms: options.max_query_terms.or(defaults.max_query_terms),
                    min_word_length: options.min_word_length,
                    max_word_length: options.max_word_length,
                    boost_factor: options.boost_factor.or(defaults.boost_factor),
                    stop_words: options.stopwords.unwrap_or_default(),
                },
            },
            index_created_by_version,
        }
    }

    pub fn with_field_value(
        self,
        lookup_field: crate::api::FieldName,
        key_value: PdbOwnedValue,
        fields: Option<Vec<String>>,
        index_oid: pgrx::pg_sys::Oid,
    ) -> anyhow::Result<Option<MoreLikeThisQuery>> {
        let index_relation = PgSearchRelation::open(index_oid);
        let heap_relation = index_relation
            .heap_relation()
            .expect("more_like_this: index should have a heap relation");
        let schema = index_relation
            .schema()
            .expect("more_like_this: should be able to open schema");
        let categorized_fields = schema.categorized_fields();
        let source = categorized_fields
            .iter()
            .find(|(field, _)| field.field_name() == &lookup_field)
            .map(|(_, field)| field.source)
            .unwrap_or_else(|| {
                panic!("more_like_this: lookup field '{lookup_field}' does not exist")
            });
        let attno = source.heap_attno().expect(
            "more_like_this(key_value => ...) requires a heap column on the left-hand side",
        );
        let tuple_desc = heap_relation.tuple_desc();
        let attribute = tuple_desc.get(attno).expect("lookup column should exist");
        let lookup_field = attribute.name();
        let lookup_type = attribute.type_oid();
        let mut document_fields = Vec::new();
        for entry @ (search_field, categorized) in categorized_fields.iter() {
            if search_field.is_ctid() {
                continue;
            }
            let name = search_field.field_name();
            let field_type = search_field.field_type();
            if let Some(fields) = &fields {
                if !fields.iter().any(|field| field == name.as_ref()) {
                    continue;
                }
                if search_field.is_json() {
                    anyhow::bail!("json fields are not supported for more_like_this");
                }
                match field_type {
                    SearchFieldType::Vector(..) => {
                        anyhow::bail!("vector fields are not supported for more_like_this");
                    }
                    SearchFieldType::NumericBytes(..) => anyhow::bail!(
                        "numeric field '{name}' is not supported for more_like_this: its precision \
                         or scale is too wide for the fixed-point representation, so it is \
                         stored as bytes, which MoreLikeThis cannot compare"
                    ),
                    SearchFieldType::UuidBytes(_) => {
                        return Err(QueryError::uuid_has_no_text(&schema, name.as_ref()).into());
                    }
                    _ => (),
                }
            }
            // Tantivy cannot extract similarity terms from JSON or bytes.
            if !categorized.is_json && !field_type.is_bytes_storage() {
                document_fields.push(entry);
            }
        }
        let required = unsafe {
            RequiredSources::new(
                &index_relation,
                &heap_relation,
                document_fields.iter().map(|(_, categorized)| categorized),
            )
        };
        // Read the row as the current user, with their permissions and row security.
        let columns = required.attributes.iter().copied().collect::<Vec<_>>();
        let projection = columns
            .iter()
            .map(|&column| {
                pgrx::spi::quote_identifier(
                    tuple_desc
                        .get(column)
                        .expect("source column should exist")
                        .name(),
                )
            })
            .collect::<Vec<_>>()
            .join(", ");

        let index_created_by_version = self.index_created_by_version;
        let maybe_doc_fields: Result<Vec<(Field, Vec<PdbOwnedValue>)>, SpiError> =
            pgrx::Spi::connect(|client| {
                let mut doc_fields = Vec::new();
                // Bound to a local rather than built inline: in edition 2024 the temporary array
                // produced by the `unsafe` block's tail expression is dropped at the end of that
                // block instead of living until the end of the enclosing statement.
                let key_args = unsafe {
                    [pgrx::datum::DatumWithOid::new(
                        TantivyValue(key_value)
                            .try_into_datum(lookup_type)
                            .expect("more_like_this: should be able to convert key value to datum"),
                        lookup_type.value(),
                    )]
                };
                let result = client
                    .select(
                        &format!(
                            // Duplicate lookup values intentionally select an arbitrary source row.
                            "SELECT {projection} FROM {}.{} WHERE {} = $1 LIMIT 1",
                            pgrx::spi::quote_identifier(heap_relation.namespace()),
                            pgrx::spi::quote_identifier(heap_relation.name()),
                            pgrx::spi::quote_identifier(lookup_field)
                        ),
                        None,
                        &key_args,
                    )?
                    .first();

                if result.is_empty() && !document_fields.is_empty() {
                    return Err(SpiError::InvalidPosition);
                }
                let mut values = vec![pg_sys::Datum::null(); tuple_desc.len()];
                let mut isnull = vec![true; tuple_desc.len()];
                for (position, &column) in columns.iter().enumerate() {
                    if let Some(datum) = result.get_datum_by_ordinal(position + 1)? {
                        values[column] = datum;
                        isnull[column] = false;
                    }
                }
                let expr_results = unsafe {
                    evaluate_expressions(
                        &index_relation,
                        &heap_relation,
                        &required,
                        &values,
                        &isnull,
                    )
                };
                let composites = unsafe {
                    CompositeSlotValues::from_composites(collect_composites_from_expressions(
                        document_fields.iter().map(|(_, categorized)| categorized),
                        &expr_results,
                    ))
                };

                for (search_field, categorized) in &document_fields {
                    let (datum, is_null) = unsafe {
                        resolve_field_value(
                            &categorized.source,
                            &values,
                            &isnull,
                            &expr_results,
                            &composites,
                        )
                    };
                    if !is_null {
                        let datum = unsafe { unwrap_alias_datum(datum, categorized.pg_type) };
                        // A datum carries the PostgreSQL type, not the representation the field
                        // was indexed with. Numeric64 is physically an I64 column, so handing it
                        // the string form of a NUMERIC makes Tantivy fail to build a weight.
                        let field_type = search_field.field_type();
                        let to_indexed_form = |value: PdbOwnedValue| {
                            convert_value_for_field(value, &field_type, index_created_by_version)
                                .unwrap_or_else(|e| {
                                    panic!(
                                        "more_like_this: could not convert value of field '{}': {e}",
                                        search_field.field_name()
                                    )
                                })
                        };
                        if categorized.is_array {
                            let values = unsafe {
                                TantivyValue::try_from_datum_array(datum, categorized.base_oid)
                                .expect("more_like_this: should be able to convert array to tantivy value")
                                .into_iter()
                                .map(|v| to_indexed_form(v.0))
                                .collect::<Vec<_>>()
                            };
                            doc_fields.push((search_field.field(), values));
                        } else {
                            let value = unsafe {
                                TantivyValue::try_from_datum(datum, categorized.base_oid)
                                .expect("more_like_this: should be able to convert datum to tantivy value")
                            };
                            doc_fields.push((search_field.field(), vec![to_indexed_form(value.0)]));
                        }
                    }
                }

                Ok::<_, SpiError>(doc_fields)
            });

        Ok(maybe_doc_fields.ok().map(|doc_fields| MoreLikeThisQuery {
            mlt: self.mlt,
            doc_fields,
            index_created_by_version: self.index_created_by_version,
        }))
    }

    pub fn with_named_document(
        self,
        document: Vec<(String, PdbOwnedValue)>,
        schema: &SearchIndexSchema,
    ) -> anyhow::Result<MoreLikeThisQuery> {
        let mut doc_fields = HashMap::<Field, Vec<PdbOwnedValue>>::default();
        for (field, mut value) in document {
            let search_field = schema
                .search_field(&field)
                .ok_or_else(|| QueryError::NonIndexedField(field.clone().into()))?;
            if search_field.is_uuid_bytes() {
                return Err(QueryError::uuid_has_no_text(schema, &field).into());
            }
            search_field.try_coerce(&mut value)?;
            doc_fields
                .entry(search_field.field())
                .or_default()
                .push(value);
        }
        Ok(MoreLikeThisQuery {
            mlt: self.mlt,
            doc_fields: doc_fields.into_iter().collect(),
            index_created_by_version: self.index_created_by_version,
        })
    }
}
