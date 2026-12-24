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

use std::convert::identity;
use std::fmt;
use std::io;
use std::sync::{Arc, OnceLock};

use crate::api::CTID_FIELD_NAME;
use crate::index::mvcc::{SegmentView, SegmentViewDocs};
use crate::index::reader::index::SearchIndexReader;
use crate::postgres::datetime::PostgresDateTime;
use crate::postgres::pdb_owned_value::PdbOwnedValue;
use crate::postgres::storage::metadata::CleanupAdmission;
use crate::postgres::types::{TantivyValue, is_pgoid_datetime_type};
use crate::postgres::types_arrow::datetime_to_pg_micros;
use crate::schema::{SearchFieldType, UUID_BYTE_WIDTH, is_columnar_json_path, uuid_term_to_bytes};

use arrow_array::builder::{
    BooleanBuilder, Float64Builder, GenericByteViewBuilder, Int64Builder,
    TimestampMicrosecondBuilder, UInt64Builder,
};
use arrow_array::types::{BinaryViewType, ByteViewType, StringViewType};
use arrow_array::{Array, ArrayRef, FixedSizeBinaryArray, ListArray, UInt64Array};
use arrow_buffer::{BooleanBufferBuilder, Buffer, NullBuffer, OffsetBuffer};
use arrow_schema::ArrowError;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tantivy::SegmentOrdinal;
use tantivy::columnar::{
    BytesColumn, Cardinality, Dictionary, PlainBytesColumn, PlainValueReader, StrColumn,
};
use tantivy::fastfield::{Column, FastFieldReaders};
use tantivy::termdict::TermOrdinal;
use tantivy::{DocAddress, DocId, IndexSortByField, Searcher, SegmentReader};

/// A fast-field index position value.
pub type FFIndex = usize;

/// Uniquely identifies a specific dictionary/array in the underlying storage layer
/// by combining the table's index relation ID and the fast field index.
#[derive(
    Clone, Debug, Hash, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub struct CanonicalColumn {
    pub indexrelid: u32,
    pub ff_index: FFIndex,
}

struct SegmentCache {
    columns: Vec<OnceLock<FFType>>,
    ctid: OnceLock<FFType>,
}

/// A helper for tracking specific "fast field" readers from a [`SearchIndexReader`] reference
///
/// They're organized by index positions and not names to eliminate as much runtime overhead as
/// possible when looking up the value of a specific fast field.
#[derive(Default)]
pub struct FFHelper(
    // `None` only for the `empty()`/`Default` placeholders, which are never used for column
    // access; `with_fields` always builds the full inner state.
    Option<FFInner>,
);

// NOTE: We intentionally do NOT use `impl_safe_drop!` here because this only forwards the inner
// state to `drop_on_main_thread`, where its own `Drop` impls handle unwinding and process exit.
impl Drop for FFHelper {
    fn drop(&mut self) {
        if let Some(inner) = self.0.take() {
            crate::postgres::customscan::mpp::drop_on_main_thread(inner);
        }
    }
}

struct FFInner {
    // A segment's fast-field file opens on first column access: the tantivy fork's
    // `SegmentReader::fast_fields()` is a lazy open, and for a mutable segment it materializes
    // the segment from the heap. The Searcher also keeps the reader's `MVCCDirectory` and its
    // segment pins alive. Initialize on the backend thread only.
    searcher: Searcher,
    segment_view: SegmentView,
    _cleanup_admission: Arc<CleanupAdmission>,
    columns: Vec<WhichFastField>,
    segment_caches: Vec<SegmentCache>,
}

/// One wording for every scan that asks a segment for a column it cannot give.
#[track_caller]
fn missing_columnar_field(field_name: &str) -> ! {
    panic!("`{field_name}` is missing or is not configured as columnar")
}

impl FFHelper {
    pub fn empty() -> Self {
        Self::default()
    }

    /// Constructs an [`FFHelper`] that only provides `ctid` lookups.
    ///
    /// NOTE: Use of this constructor should be very rare. In most cases a scan loads more than one
    /// column, so the scan should use a multi-column reader constructed with [`Self::with_fields`]
    /// to share segment caches and reader state across all projected columns including `ctid`.
    pub fn for_ctid(reader: &SearchIndexReader) -> Self {
        Self::with_fields(reader, &[])
    }

    pub fn with_fields(reader: &SearchIndexReader, fields: &[WhichFastField]) -> Self {
        Self(Some(FFInner {
            searcher: reader.searcher().clone(),
            segment_view: reader.segment_view(),
            _cleanup_admission: reader.cleanup_admission(),
            segment_caches: Self::segment_caches(reader.segment_readers().len(), fields.len()),
            columns: fields.to_vec(),
        }))
    }

    fn segment_caches(segment_count: usize, width: usize) -> Vec<SegmentCache> {
        (0..segment_count)
            .map(|_| SegmentCache {
                columns: (0..width).map(|_| OnceLock::new()).collect(),
                ctid: OnceLock::new(),
            })
            .collect()
    }

    fn inner(&self) -> &FFInner {
        self.0
            .as_ref()
            .expect("FFHelper::empty() must not be used for column access")
    }

    fn searcher(&self) -> &Searcher {
        &self.inner().searcher
    }

    /// Reads the sort direction from the existing index settings.
    pub fn sort_order(&self) -> Option<&IndexSortByField> {
        self.searcher().index().settings().sort_by_field.as_ref()
    }

    fn caches(&self) -> &[SegmentCache] {
        &self.inner().segment_caches
    }

    /// Returns the pinned reader only when the segment has immutable document IDs.
    pub fn immutable_segment_reader(&self, segment_ord: SegmentOrdinal) -> Option<&SegmentReader> {
        matches!(
            self.inner().segment_view.entries()[segment_ord as usize].docs,
            SegmentViewDocs::Immutable { .. }
        )
        .then(|| self.searcher().segment_reader(segment_ord))
    }

    fn fast_fields(&self, segment_ord: SegmentOrdinal) -> &FastFieldReaders {
        self.searcher().segment_reader(segment_ord).fast_fields()
    }

    pub fn ctid(&self, segment_ord: SegmentOrdinal) -> &FFType {
        self.caches()[segment_ord as usize]
            .ctid
            .get_or_init(|| FFType::new_ctid(self.fast_fields(segment_ord)))
    }

    pub fn column(&self, segment_ord: SegmentOrdinal, field: FFIndex) -> &FFType {
        self.caches()[segment_ord as usize].columns[field].get_or_init(|| {
            match &self.inner().columns[field] {
                WhichFastField::Named { name, .. } => {
                    let ffr = self.fast_fields(segment_ord);
                    FFType::try_new(ffr, name).unwrap_or_else(|| {
                        // A JSON path that no document in this segment carries reads as NULL,
                        // like the missing key does in Postgres. Any other absence is a bug.
                        let has_no_column = ffr
                            .dynamic_column_handles(name)
                            .is_ok_and(|handles| handles.is_empty());
                        if has_no_column && is_columnar_json_path(self.searcher().schema(), name) {
                            FFType::Junk
                        } else {
                            missing_columnar_field(name)
                        }
                    })
                }
                WhichFastField::Ctid
                | WhichFastField::TableOid
                | WhichFastField::Score(_)
                | WhichFastField::VectorScore(_)
                | WhichFastField::Junk(_)
                | WhichFastField::DeferredCtid(_)
                | WhichFastField::MatchTag(_)
                | WhichFastField::DocAddress => FFType::Junk,
            }
        })
    }

    #[track_caller]
    pub fn value(&self, field: FFIndex, doc_address: DocAddress) -> Option<TantivyValue> {
        Some(self.column(doc_address.segment_ord, field).value(
            doc_address.doc_id,
            self.inner().columns[field].field_type().copied(),
        ))
    }

    /// The lists the multi-valued column at `field` holds for `ids`, decoded the way the scan
    /// decodes an eager list column. `None` when the segment wrote no column for the field.
    pub fn list_values(
        &self,
        segment_ord: SegmentOrdinal,
        field: FFIndex,
        ids: &[DocId],
    ) -> Result<Option<ArrayRef>, ArrowError> {
        let Some(field_type) = self
            .inner()
            .columns
            .get(field)
            .and_then(WhichFastField::field_type)
            .copied()
        else {
            return Err(ArrowError::InvalidArgumentError(format!(
                "fast-field helper has no named column at index {field}"
            )));
        };
        match self.column(segment_ord, field) {
            FFType::Junk => Ok(None),
            column => column
                .decode_list_ords(
                    column.fetch_array_values_or_ords_to_arrow(ids, field_type),
                    TermKind::of(&field_type),
                )
                .map(Some),
        }
    }

    pub fn num_segments(&self) -> usize {
        self.0
            .as_ref()
            .map_or(0, |inner| inner.segment_caches.len())
    }

    /// Whether a segment stores `field` with the plain codec, which has no term ordinals.
    pub fn has_plain_segment(&self, field: FFIndex) -> bool {
        (0..self.num_segments())
            .any(|segment_ord| self.column(segment_ord as SegmentOrdinal, field).is_plain())
    }

    /// Whether this helper reads a named column at `field`. A helper rebuilt for one lookup
    /// lays out only the columns that lookup reads, with `Junk` in the gaps.
    pub fn lays_out(&self, field: FFIndex) -> bool {
        self.0.as_ref().is_some_and(|inner| {
            matches!(inner.columns.get(field), Some(WhichFastField::Named { .. }))
        })
    }

    /// A helper over the same reader as this one that also lays out each of `fields` at its
    /// index, with `Junk` in any gap. The columns this helper lays out keep their places, and
    /// so does the segment ordering, since no index is reopened.
    pub fn with_more_fields(&self, fields: &[(FFIndex, WhichFastField)]) -> Self {
        let inner = self.inner();
        let mut columns = inner.columns.clone();
        for (ff_index, field) in fields {
            if columns.len() <= *ff_index {
                columns.resize(ff_index + 1, WhichFastField::Junk(String::new()));
            }
            columns[*ff_index] = field.clone();
        }
        Self(Some(FFInner {
            searcher: inner.searcher.clone(),
            segment_view: inner.segment_view.clone(),
            _cleanup_admission: Arc::clone(&inner._cleanup_admission),
            segment_caches: Self::segment_caches(inner.segment_caches.len(), columns.len()),
            columns,
        }))
    }

    /// Whether both helpers read through one reader, i.e. one was widened from the other.
    #[cfg(any(test, feature = "pg_test"))]
    pub fn shares_reader_with(&self, other: &Self) -> bool {
        Arc::ptr_eq(
            &self.inner()._cleanup_admission,
            &other.inner()._cleanup_admission,
        )
    }
}

/// A macro to fetch values for the given ids into an Arrow array.
macro_rules! fetch_ff_column {
    ($col:expr, $ids:ident, $($ff_type:ident => $conversion:ident => $builder:ident),* $(,)?) => {
        match $col {
            $(
                FFType::$ff_type(col) => {
                    let mut column_results = Vec::with_capacity($ids.len());
                    column_results.resize($ids.len(), None);
                    col.first_vals($ids, &mut column_results);
                    let mut builder = $builder::with_capacity($ids.len());
                    for maybe_val in column_results {
                        if let Some(val) = maybe_val {
                            builder.append_value($conversion(val));
                        } else {
                            builder.append_null();
                        }
                    }
                    Arc::new(builder.finish()) as ArrayRef
                }
            )*
            x => panic!("Unhandled column type {x:?}"),
        }
    };
}

/// A macro to deduplicate fetching term ordinals for String/Bytes columns.
macro_rules! fetch_term_ords {
    ($ords:expr, $ids:expr) => {{
        let mut term_ords = Vec::with_capacity($ids.len());
        term_ords.resize($ids.len(), None);
        $ords.first_vals($ids, &mut term_ords);
        let mut builder = UInt64Builder::with_capacity($ids.len());
        for maybe_ord in term_ords {
            if let Some(ord) = maybe_ord {
                builder.append_value(ord);
            } else {
                builder.append_null();
            }
        }
        Arc::new(builder.finish()) as ArrayRef
    }};
}

/// Helper for working with different "fast field" types as if they're all one type.
///
/// This enum is used *after* a column is open to provide a typed wrapper around the underlying
/// Tantivy column readers.
#[derive(Debug)]
pub enum FFType {
    /// Nothing to read: a synthetic column (`ctid`, `tableoid`, a score, a match tag), or a
    /// real field the segment wrote no column for. Both read as NULL, so a consumer that
    /// wants only the second meaning has to check the [`WhichFastField`] first.
    Junk,
    Text(StrColumn),
    Bytes(BytesColumn),
    PlainUuid(PlainUuidColumn),
    I64(Column<i64>),
    F64(Column<f64>),
    U64(Column<u64>),
    Bool(Column<bool>),
    Date(Column<tantivy::DateTime>),
}

impl FFType {
    /// Whether the column stores the values themselves, with no term ordinals.
    pub fn is_plain(&self) -> bool {
        matches!(self, FFType::PlainUuid(_))
    }

    /// Construct the proper [`FFType`] for the internal `ctid` field, which
    /// should be a known field name in the Tantivy index
    pub fn new_ctid(ffr: &FastFieldReaders) -> Self {
        Self::U64(
            ffr.u64(CTID_FIELD_NAME)
                .expect("ctid should be a u64 fast field"),
        )
    }

    /// Construct the proper [`FFType`] for the specified `field_name`, which
    /// should be a known field name in the Tantivy index
    #[track_caller]
    pub fn new(ffr: &FastFieldReaders, field_name: &str) -> Self {
        match Self::try_new(ffr, field_name) {
            Some(ff) => ff,
            None => missing_columnar_field(field_name),
        }
    }

    /// Like [`FFType::new`], but `None` when the segment has no typed column for `field_name`.
    pub fn try_new(ffr: &FastFieldReaders, field_name: &str) -> Option<Self> {
        if let Ok(ff) = ffr.i64(field_name) {
            Some(Self::I64(ff))
        } else if let Ok(Some(ff)) = ffr.str(field_name) {
            Some(Self::Text(ff))
        } else if let Ok(Some(ff)) = ffr.bytes(field_name) {
            Some(Self::Bytes(ff))
        } else if let Ok(ff) = ffr.u64(field_name) {
            Some(Self::U64(ff))
        } else if let Ok(ff) = ffr.f64(field_name) {
            Some(Self::F64(ff))
        } else if let Ok(ff) = ffr.bool(field_name) {
            Some(Self::Bool(ff))
        } else if let Ok(ff) = ffr.date(field_name) {
            Some(Self::Date(ff))
        } else if let Ok(Some(ff)) = ffr.plain_bytes(field_name) {
            Some(Self::PlainUuid(PlainUuidColumn::new(ff)))
        } else {
            None
        }
    }

    /// Given a [`DocId`], what is its "fast field" value?
    #[inline(always)]
    pub fn value(&self, doc: DocId, search_field_type: Option<SearchFieldType>) -> TantivyValue {
        match self {
            FFType::Junk => TantivyValue(PdbOwnedValue::Null),
            FFType::Text(ff) => {
                let Some(ord) = ff.term_ords(doc).next() else {
                    return TantivyValue(PdbOwnedValue::Null);
                };
                let mut s = String::new();
                ff.ord_to_str(ord, &mut s)
                    .expect("string should be retrievable for term ord");
                TantivyValue(s.into())
            }
            FFType::Bytes(ff) => {
                let Some(ord) = ff.term_ords(doc).next() else {
                    return TantivyValue(PdbOwnedValue::Null);
                };
                let mut bytes = Vec::new();
                ff.ord_to_bytes(ord, &mut bytes)
                    .expect("bytes should be retrievable for term ord");
                TantivyValue(PdbOwnedValue::Bytes(bytes))
            }
            FFType::PlainUuid(ff) => TantivyValue(
                ff.first_value(doc)
                    .expect("a plain column should be readable")
                    .map_or(PdbOwnedValue::Null, PdbOwnedValue::Bytes),
            ),
            FFType::I64(ff) => {
                // versions >= DATETIME_I64_STORAGE_VERSION store datetimes as I64
                if let Some(sft) = search_field_type
                    && is_pgoid_datetime_type(sft.typeoid())
                {
                    let value = ff.first(doc).map(|first| {
                        let pgdt = PostgresDateTime::try_from_raw(first)
                            .expect("This should always be a valid datetime value");
                        PdbOwnedValue::Date(pgdt)
                    });
                    return TantivyValue(value.unwrap_or(PdbOwnedValue::Null));
                }
                let value = ff.first(doc).map(|first| first.into());
                TantivyValue(value.unwrap_or(PdbOwnedValue::Null))
            }
            FFType::F64(ff) => TantivyValue(
                ff.first(doc)
                    .map(|first| first.into())
                    .unwrap_or(PdbOwnedValue::Null),
            ),
            FFType::U64(ff) => TantivyValue(
                ff.first(doc)
                    .map(|first| first.into())
                    .unwrap_or(PdbOwnedValue::Null),
            ),
            FFType::Bool(ff) => TantivyValue(
                ff.first(doc)
                    .map(|first| first.into())
                    .unwrap_or(PdbOwnedValue::Null),
            ),
            FFType::Date(ff) => TantivyValue(
                ff.first(doc)
                    .map(|first| first.into())
                    .unwrap_or(PdbOwnedValue::Null),
            ),
        }
    }

    /// Given a [`DocId`], what is its u64 "fast field" value?
    ///
    /// If this [`FFType`] isn't [`FFType::U64`], this function returns [`None`].
    #[inline(always)]
    pub fn as_u64(&self, doc: DocId) -> Option<u64> {
        if let FFType::U64(ff) = self {
            ff.first(doc)
        } else {
            None
        }
    }

    /// Given [`DocId`]s, what are their u64 "fast field" values?
    ///
    /// The given `output` slice must be the same length as the docs slice.
    #[inline(always)]
    pub fn as_u64s(&self, docs: &[DocId], output: &mut [Option<u64>]) {
        let FFType::U64(ff) = self else {
            panic!("Expected a u64 column.");
        };
        ff.first_vals(docs, output);
    }

    /// Fetches the batch of fast field values (or term ordinals for Text/Bytes with a
    /// dictionary) as an Arrow array.
    pub fn fetch_values_or_ords_to_arrow(
        &self,
        ids: &[u32],
        search_field_type: SearchFieldType,
    ) -> ArrayRef {
        match self {
            FFType::Text(col) => fetch_term_ords!(col.ords(), ids),
            FFType::Bytes(col) => fetch_term_ords!(col.ords(), ids),
            FFType::PlainUuid(col) => col
                .first_values(ids)
                .expect("a plain uuid column should decode"),
            FFType::Junk => Arc::new(arrow_array::new_null_array(
                &arrow_schema::DataType::Null,
                ids.len(),
            )),
            FFType::I64(_) if is_pgoid_datetime_type(search_field_type.typeoid()) => {
                fetch_ff_column!(self, ids, I64 => identity => TimestampMicrosecondBuilder)
            }
            numeric_column => fetch_ff_column!(numeric_column, ids,
                I64  => identity => Int64Builder,
                F64  => identity => Float64Builder,
                U64  => identity => UInt64Builder,
                Bool => identity => BooleanBuilder,
                Date => datetime_to_pg_micros => TimestampMicrosecondBuilder,
            ),
        }
    }

    /// Fetches the batch of multi-valued (array) fast field values
    /// (or term ordinals for Text/Bytes) as an Arrow ListArray.
    pub fn fetch_array_values_or_ords_to_arrow(
        &self,
        ids: &[u32],
        search_field_type: SearchFieldType,
    ) -> ArrayRef {
        fn fetch_list_array<B, I, V>(
            ids: &[u32],
            mut builder: arrow_array::builder::ListBuilder<B>,
            mut iter_fn: impl FnMut(u32) -> I,
            mut append_fn: impl FnMut(&mut B, V),
        ) -> ArrayRef
        where
            B: arrow_array::builder::ArrayBuilder,
            I: IntoIterator<Item = V>,
        {
            for &doc in ids {
                let mut count = 0;
                for val in iter_fn(doc) {
                    append_fn(builder.values(), val);
                    count += 1;
                }
                builder.append(count > 0);
            }
            Arc::new(builder.finish()) as ArrayRef
        }

        match self {
            FFType::Text(col) => fetch_list_array(
                ids,
                arrow_array::builder::ListBuilder::new(arrow_array::builder::UInt64Builder::new()),
                |doc| col.term_ords(doc),
                |b, v| b.append_value(v),
            ),
            FFType::Bytes(col) => fetch_list_array(
                ids,
                arrow_array::builder::ListBuilder::new(arrow_array::builder::UInt64Builder::new()),
                |doc| col.term_ords(doc),
                |b, v| b.append_value(v),
            ),
            FFType::PlainUuid(col) => col
                .value_lists(ids)
                .expect("a plain uuid column should decode"),
            FFType::I64(col) if matches!(search_field_type, SearchFieldType::I64(oid) if crate::postgres::types::is_datetime_type(oid)) => {
                fetch_list_array(
                    ids,
                    arrow_array::builder::ListBuilder::new(
                        arrow_array::builder::TimestampMicrosecondBuilder::new(),
                    ),
                    |doc| col.values_for_doc(doc),
                    |b, v| b.append_value(v),
                )
            }
            FFType::I64(col) => fetch_list_array(
                ids,
                arrow_array::builder::ListBuilder::new(arrow_array::builder::Int64Builder::new()),
                |doc| col.values_for_doc(doc),
                |b, v| b.append_value(v),
            ),
            FFType::U64(col) => fetch_list_array(
                ids,
                arrow_array::builder::ListBuilder::new(arrow_array::builder::UInt64Builder::new()),
                |doc| col.values_for_doc(doc),
                |b, v| b.append_value(v),
            ),
            FFType::F64(col) => fetch_list_array(
                ids,
                arrow_array::builder::ListBuilder::new(arrow_array::builder::Float64Builder::new()),
                |doc| col.values_for_doc(doc),
                |b, v| b.append_value(v),
            ),
            FFType::Bool(col) => fetch_list_array(
                ids,
                arrow_array::builder::ListBuilder::new(arrow_array::builder::BooleanBuilder::new()),
                |doc| col.values_for_doc(doc),
                |b, v| b.append_value(v),
            ),
            FFType::Date(col) => fetch_list_array(
                ids,
                arrow_array::builder::ListBuilder::new(
                    arrow_array::builder::TimestampMicrosecondBuilder::new(),
                ),
                |doc| col.values_for_doc(doc),
                |b, v| b.append_value(datetime_to_pg_micros(v)),
            ),
            FFType::Junk => Arc::new(arrow_array::new_null_array(
                &arrow_schema::DataType::List(list_item_field(arrow_schema::DataType::Null)),
                ids.len(),
            )),
        }
    }

    /// Turns a list of term ordinals, as [`Self::fetch_array_values_or_ords_to_arrow`] reads a
    /// multi-valued Text or Bytes column, into the list of the terms they name. Offsets and
    /// nulls carry over, so a doc with no values stays a NULL list. A list read from any other
    /// column already holds its values and comes back as it is.
    pub fn decode_list_ords(
        &self,
        ords_list: ArrayRef,
        kind: TermKind,
    ) -> Result<ArrayRef, ArrowError> {
        let list = ords_list
            .as_any()
            .downcast_ref::<arrow_array::ListArray>()
            .ok_or_else(|| {
                ArrowError::InvalidArgumentError(format!(
                    "expected a list column, found {:?}",
                    ords_list.data_type()
                ))
            })?;
        let term_ords = || {
            list.values()
                .as_any()
                .downcast_ref::<UInt64Array>()
                .ok_or_else(|| {
                    ArrowError::InvalidArgumentError(format!(
                        "expected UInt64 term ordinals in a list, found {:?}",
                        list.values().data_type()
                    ))
                })
        };
        if !matches!(self, FFType::Text(_) | FFType::Bytes(_)) {
            return Ok(ords_list);
        }
        let terms = kind.decode(self, term_ords()?)?;
        let decoded = arrow_array::ListArray::try_new(
            list_item_field(terms.data_type().clone()),
            list.offsets().clone(),
            terms,
            list.nulls().cloned(),
        )?;
        Ok(Arc::new(decoded))
    }
}

/// How a named fast field's values are delivered by the scan. Orthogonal to the
/// column's type, the way an Arrow `Field` is orthogonal to the encoding of the
/// array that carries it.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize, Hash)]
pub enum FieldDelivery {
    /// Values are fetched and decoded during the initial scan.
    Eager,
    /// The scan emits the packed deferred encoding, a doc address or a term
    /// ordinal per row; values are decoded above the scan, after row-reducing
    /// operators have run. See `crate::scan::deferred_encode`.
    Deferred,
}

/// Whether a named fast field holds one value per row or a list of them.
///
/// Arrow models a list as `DataType::List` wrapping the element field rather
/// than as a parallel set of types, and this follows that: the element type
/// stays in `field_type` and the nesting is recorded here.
#[derive(Debug, Clone, Copy, Eq, PartialEq, PartialOrd, Ord, Serialize, Deserialize, Hash)]
pub enum FieldCardinality {
    Scalar,
    List,
}

impl FieldCardinality {
    /// Wrap an element type in this cardinality's Arrow representation.
    pub fn wrap(self, element: arrow_schema::DataType) -> arrow_schema::DataType {
        match self {
            FieldCardinality::Scalar => element,
            FieldCardinality::List => arrow_schema::DataType::List(list_item_field(element)),
        }
    }

    pub fn from_arrayness(is_array: bool) -> Self {
        match is_array {
            true => FieldCardinality::List,
            false => FieldCardinality::Scalar,
        }
    }
}

/// What the terms of a dictionary-encoded column decode to.
#[derive(Debug, Clone, Copy, Eq, PartialEq, PartialOrd, Ord, Serialize, Deserialize, Hash)]
pub enum TermKind {
    Str,
    Bytes,
    Uuid,
}

impl TermKind {
    pub fn of(field_type: &SearchFieldType) -> Self {
        if field_type.is_uuid() {
            TermKind::Uuid
        } else if field_type.is_bytes_storage() {
            TermKind::Bytes
        } else {
            TermKind::Str
        }
    }

    pub fn data_type(self) -> arrow_schema::DataType {
        match self {
            TermKind::Str => arrow_schema::DataType::Utf8View,
            TermKind::Bytes => arrow_schema::DataType::BinaryView,
            TermKind::Uuid => arrow_schema::DataType::FixedSizeBinary(UUID_BYTE_WIDTH),
        }
    }

    /// Whether `column` is the dictionary column this kind decodes.
    pub fn reads(self, column: &FFType) -> bool {
        matches!(
            (self, column),
            (TermKind::Str | TermKind::Uuid, FFType::Text(_))
                | (TermKind::Bytes | TermKind::Uuid, FFType::Bytes(_))
        )
    }

    /// Decodes `term_ords` of `column` in input order.
    pub fn decode(self, column: &FFType, term_ords: &UInt64Array) -> Result<ArrayRef, ArrowError> {
        match (self, column) {
            (TermKind::Str, FFType::Text(col)) => ords_to_string_array(col.clone(), term_ords),
            (TermKind::Bytes, FFType::Bytes(col)) => ords_to_bytes_array(col.clone(), term_ords),
            (TermKind::Uuid, FFType::Text(col)) => {
                ords_to_uuid_array(col.dictionary(), term_ords, uuid_term_to_bytes)
            }
            (TermKind::Uuid, FFType::Bytes(col)) => {
                ords_to_uuid_array(col.dictionary(), term_ords, |term| term.try_into().ok())
            }
            _ => Err(ArrowError::InvalidArgumentError(format!(
                "the column holds no {self:?} terms"
            ))),
        }
    }
}

/// One value read on its own costs about as much as this many values read with their block.
const PLAIN_BLOCK_READ_BREAK_EVEN_VALUES: usize = 512;

/// A `uuid` column with the plain codec, which has no term ordinals.
pub struct PlainUuidColumn {
    column: PlainBytesColumn,
    // Boxed so that this variant does not set the size of every `FFType`.
    readers: Mutex<Box<PlainReaders>>,
}

struct PlainReaders {
    /// This reader keeps its last block, so a scan in doc order loads each block once.
    block_reader: PlainValueReader,
    /// Reads a value without its block, for the few rows of a selective query or a late read.
    value_reader: PlainValueReader,
    num_values: usize,
    /// The average over the blocks, which is under the block size when the last block is short.
    values_per_block: usize,
    /// The doc of the last read of one value.
    last_doc: DocId,
    /// The number of consecutive reads of one value that were each near the read before it.
    near_reads: usize,
}

impl PlainReaders {
    /// The reader that costs less for `num_docs` docs in doc order from `first` to `last`.
    fn for_docs(&mut self, first: DocId, last: DocId, num_docs: usize) -> &mut PlainValueReader {
        // The block reader loads every block between the two docs.
        let block_reader_values = ((last - first) as usize + 1)
            .next_multiple_of(self.values_per_block)
            .min(self.num_values);
        if num_docs.saturating_mul(PLAIN_BLOCK_READ_BREAK_EVEN_VALUES) < block_reader_values {
            &mut self.value_reader
        } else {
            &mut self.block_reader
        }
    }

    /// The block reader is used once the reads near `doc` have cost as much as its block.
    fn for_doc(&mut self, doc: DocId) -> &mut PlainValueReader {
        let is_near = (doc.abs_diff(self.last_doc) as usize) < PLAIN_BLOCK_READ_BREAK_EVEN_VALUES;
        self.near_reads = if is_near {
            self.near_reads.saturating_add(1)
        } else {
            0
        };
        self.last_doc = doc;
        let near_reads_cost = self
            .near_reads
            .saturating_mul(PLAIN_BLOCK_READ_BREAK_EVEN_VALUES);
        if near_reads_cost < self.values_per_block {
            &mut self.value_reader
        } else {
            &mut self.block_reader
        }
    }
}

impl fmt::Debug for PlainUuidColumn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PlainUuidColumn").finish_non_exhaustive()
    }
}

impl PlainUuidColumn {
    fn new(column: PlainBytesColumn) -> Self {
        let num_values = column.num_values() as usize;
        let num_blocks = column.num_blocks().max(1) as usize;
        Self {
            readers: Mutex::new(Box::new(PlainReaders {
                block_reader: column.reader(),
                value_reader: column.sparse_reader(),
                num_values,
                values_per_block: num_values.div_ceil(num_blocks).max(1),
                last_doc: DocId::MAX,
                near_reads: 0,
            })),
            column,
        }
    }

    fn first_value(&self, doc: DocId) -> io::Result<Option<Vec<u8>>> {
        let mut readers = self.readers.lock();
        let mut value = Vec::with_capacity(UUID_BYTE_WIDTH as usize);
        let has_value = readers.for_doc(doc).append_first_value(doc, &mut value)?;
        Ok(has_value.then_some(value))
    }

    pub fn num_values(&self) -> usize {
        self.column.num_values() as usize
    }

    /// Which of `ids` have a value, or `None` when all of them do.
    pub fn nulls(&self, ids: &[DocId]) -> Option<NullBuffer> {
        let index = self.column.column_index();
        if index.get_cardinality() == Cardinality::Full {
            return None;
        }
        let nulls: NullBuffer = ids.iter().map(|doc| index.has_value(*doc)).collect();
        (nulls.null_count() > 0).then_some(nulls)
    }

    /// A doc without a value reads as NULL.
    pub fn first_values(&self, ids: &[DocId]) -> Result<ArrayRef, ArrowError> {
        let width = UUID_BYTE_WIDTH as usize;
        // Rows of a join or a sort are not in doc order. Reading them in doc order loads each
        // block once.
        let doc_order: Option<Vec<usize>> = (!ids.is_sorted()).then(|| {
            let mut rows: Vec<usize> = (0..ids.len()).collect();
            rows.sort_unstable_by_key(|row| ids[*row]);
            rows
        });
        let row_at = |i: usize| doc_order.as_ref().map_or(i, |rows| rows[i]);

        let mut readers = self.readers.lock();
        let reader = match ids.len() {
            0 => &mut readers.value_reader,
            len => readers.for_docs(ids[row_at(0)], ids[row_at(len - 1)], len),
        };
        let mut values = vec![0u8; ids.len() * width];
        let mut validity = BooleanBufferBuilder::new(ids.len());
        validity.append_n(ids.len(), false);
        let mut value = Vec::with_capacity(width);
        for row in (0..ids.len()).map(row_at) {
            value.clear();
            if !reader
                .append_first_value(ids[row], &mut value)
                .map_err(plain_read_error)?
            {
                continue;
            }
            if value.len() != width {
                return Err(uuid_width_error(value.len()));
            }
            values[row * width..][..width].copy_from_slice(&value);
            validity.set_bit(row, true);
        }
        let nulls = Some(NullBuffer::new(validity.finish())).filter(|nulls| nulls.null_count() > 0);
        Ok(Arc::new(uuid_array(values, nulls)?))
    }

    /// A doc without a value reads as a NULL list.
    fn value_lists(&self, ids: &[DocId]) -> Result<ArrayRef, ArrowError> {
        let width = UUID_BYTE_WIDTH as usize;
        let mut readers = self.readers.lock();
        // The block reader keeps one block, so docs out of order can load a block many times.
        let reader = match (ids.first(), ids.last()) {
            (Some(first), Some(last)) if ids.is_sorted() => {
                readers.for_docs(*first, *last, ids.len())
            }
            _ => &mut readers.value_reader,
        };
        let mut values = Vec::new();
        let mut lengths = Vec::with_capacity(ids.len());
        let mut validity = BooleanBufferBuilder::new(ids.len());
        for &doc in ids {
            let start = values.len();
            let mut bad_width = None;
            reader
                .for_each_value(doc, |value| {
                    if value.len() != width {
                        bad_width = Some(value.len());
                    }
                    values.extend_from_slice(value);
                })
                .map_err(plain_read_error)?;
            if let Some(bad_width) = bad_width {
                return Err(uuid_width_error(bad_width));
            }
            let length = (values.len() - start) / width;
            lengths.push(length);
            validity.append(length > 0);
        }
        let nulls = Some(NullBuffer::new(validity.finish())).filter(|nulls| nulls.null_count() > 0);
        let lists = ListArray::try_new(
            list_item_field(TermKind::Uuid.data_type()),
            OffsetBuffer::from_lengths(lengths),
            Arc::new(uuid_array(values, None)?),
            nulls,
        )?;
        Ok(Arc::new(lists))
    }
}

fn plain_read_error(error: io::Error) -> ArrowError {
    ArrowError::ExternalError(Box::new(error))
}

fn uuid_width_error(width: usize) -> ArrowError {
    ArrowError::InvalidArgumentError(format!("uuid column holds a value of {width} bytes"))
}

fn uuid_array(
    values: Vec<u8>,
    nulls: Option<NullBuffer>,
) -> Result<FixedSizeBinaryArray, ArrowError> {
    FixedSizeBinaryArray::try_new(UUID_BYTE_WIDTH, Buffer::from(values), nulls)
}

/// The child field of an Arrow list, named "item" by Arrow convention.
/// Every list this crate builds constructs its item field here.
pub fn list_item_field(element: arrow_schema::DataType) -> Arc<arrow_schema::Field> {
    Arc::new(arrow_schema::Field::new("item", element, true))
}

/// A request for a specific fast field, used *before* the column is open.
///
/// This enum allows consumers to specify which columns to retrieve and their expected types.
///
/// # Type Widening
///
/// Currently, we "widen" various Postgres types into larger underlying storage types (e.g.
/// based on how they are stored in Tantivy). For instance, JSON and UUID are both stored as Strings.
/// The consumer of the data (e.g. the Arrow conversion layer) is responsible for interpreting
/// these widened types back into their original Postgres OIDs via `SearchFieldType::typeoid()`.
///
/// # Axes
///
/// A named column is described by three independent things: its identity (`name`),
/// its element type (`field_type` plus `cardinality`), and how the scan hands the
/// values over (`delivery`). Keeping them separate is what stops the variant list
/// from growing a twin per combination.
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize, Hash)]
pub enum WhichFastField {
    Junk(String),
    Ctid,
    TableOid,
    Score(Option<String>),
    VectorScore(Option<String>),
    Named {
        name: String,
        field_type: SearchFieldType,
        cardinality: FieldCardinality,
        delivery: FieldDelivery,
    },
    /// Packed DocAddress ctid for deferred visibility (joinscan path only).
    /// The String is the ctid column alias (e.g. "ctid_0").
    DeferredCtid(String),
    /// Synthetic match tag column (e.g. "__users_tag_0") for disjunctive search join filtering.
    MatchTag(String),
    /// The packed `DocAddress` of the row, for a caller that reads the document from the
    /// index again.
    DocAddress,
}

impl<S: AsRef<str>> From<(S, SearchFieldType)> for WhichFastField {
    fn from(value: (S, SearchFieldType)) -> Self {
        let name = value.0.as_ref();
        match name {
            CTID_FIELD_NAME => WhichFastField::Ctid,
            "tableoid" => WhichFastField::TableOid,
            "pdb.score()" => WhichFastField::Score(None),
            "pdb.vector_score()" => WhichFastField::VectorScore(None),
            other => {
                if other.starts_with("junk(") && other.ends_with(")") {
                    WhichFastField::Junk(String::from(
                        other.trim_start_matches("junk(").trim_end_matches(")"),
                    ))
                } else {
                    WhichFastField::eager_scalar(other, value.1)
                }
            }
        }
    }
}

impl WhichFastField {
    pub fn score() -> Self {
        Self::Score(None)
    }

    pub fn score_with_alias(alias: impl Into<String>) -> Self {
        Self::Score(Some(alias.into()))
    }

    pub fn is_score(&self) -> bool {
        matches!(self, Self::Score(_))
    }

    pub fn vector_score() -> Self {
        Self::VectorScore(None)
    }

    pub fn is_vector_score(&self) -> bool {
        matches!(self, Self::VectorScore(_))
    }

    pub fn name(&self) -> String {
        match self {
            WhichFastField::Junk(s) => format!("junk({s})"),
            WhichFastField::Ctid => CTID_FIELD_NAME.into(),
            WhichFastField::TableOid => "tableoid".into(),
            WhichFastField::Score(alias) => alias.as_deref().unwrap_or("pdb.score()").into(),
            WhichFastField::VectorScore(alias) => {
                alias.as_deref().unwrap_or("pdb.vector_score()").into()
            }
            WhichFastField::Named { name, .. } => name.clone(),
            WhichFastField::DeferredCtid(alias) => alias.clone(),
            WhichFastField::MatchTag(alias) => alias.clone(),
            WhichFastField::DocAddress => "doc_address".into(),
        }
    }

    /// Returns the SearchFieldType if this is a Named fast field, None otherwise.
    pub fn field_type(&self) -> Option<&SearchFieldType> {
        match self {
            WhichFastField::Named { field_type, .. } => Some(field_type),
            WhichFastField::DeferredCtid(_) | WhichFastField::MatchTag(_) => None,
            _ => None,
        }
    }

    /// Returns the Arrow DataType for this fast field.
    pub fn arrow_data_type(&self) -> arrow_schema::DataType {
        use arrow_schema::DataType;
        match self {
            WhichFastField::Ctid => DataType::UInt64,
            WhichFastField::TableOid => DataType::UInt32,
            WhichFastField::Score(_) | WhichFastField::VectorScore(_) => DataType::Float32,
            WhichFastField::Named {
                delivery: FieldDelivery::Eager,
                field_type,
                cardinality,
                ..
            } => cardinality.wrap(field_type.arrow_data_type()),
            WhichFastField::Junk(_) => DataType::Null,
            // One packed word per row, a list as much as a scalar: see `deferred_encode`.
            WhichFastField::Named {
                delivery: FieldDelivery::Deferred,
                ..
            } => crate::scan::deferred_encode::deferred_data_type(),
            WhichFastField::DeferredCtid(_) | WhichFastField::DocAddress => DataType::UInt64,
            WhichFastField::MatchTag(_) => DataType::Boolean,
        }
    }

    /// A named column with every axis given explicitly.
    pub fn named(
        name: impl Into<String>,
        field_type: SearchFieldType,
        cardinality: FieldCardinality,
        delivery: FieldDelivery,
    ) -> Self {
        WhichFastField::Named {
            name: name.into(),
            field_type,
            cardinality,
            delivery,
        }
    }

    /// The common case: one value per row, decoded during the scan.
    pub fn eager_scalar(name: impl Into<String>, field_type: SearchFieldType) -> Self {
        Self::named(
            name,
            field_type,
            FieldCardinality::Scalar,
            FieldDelivery::Eager,
        )
    }

    /// The same column with deferred delivery collapsed to eager.
    ///
    /// Schemas and plans that read decoded values need the eager view of a
    /// column that the scan may still choose to defer. Non-named columns carry
    /// no delivery mode and are returned unchanged.
    pub fn to_eager(&self) -> Self {
        match self {
            WhichFastField::Named {
                name,
                field_type,
                cardinality,
                ..
            } => Self::named(
                name.clone(),
                *field_type,
                *cardinality,
                FieldDelivery::Eager,
            ),
            other => other.clone(),
        }
    }

    /// Whether this is a named fast field with eager delivery.
    pub fn is_eager_named(&self) -> bool {
        matches!(
            self,
            WhichFastField::Named {
                delivery: FieldDelivery::Eager,
                ..
            }
        )
    }

    pub fn is_scalar(&self) -> bool {
        match self {
            WhichFastField::Junk(_)
            | WhichFastField::Ctid
            | WhichFastField::TableOid
            | WhichFastField::Score(_)
            | WhichFastField::VectorScore(_)
            | WhichFastField::DeferredCtid(_)
            | WhichFastField::MatchTag(_)
            | WhichFastField::DocAddress => true,
            WhichFastField::Named { cardinality, .. } => match cardinality {
                FieldCardinality::Scalar => true,
                FieldCardinality::List => false,
            },
        }
    }

    pub fn is_array(&self) -> bool {
        !self.is_scalar()
    }
}

/// Build an Arrow schema from a list of fast fields.
///
/// This is used by Scanner and ColumnarExecState to create consistent
/// Arrow schemas for DataFusion execution.
pub fn build_arrow_schema(which_fast_fields: &[WhichFastField]) -> arrow_schema::SchemaRef {
    use arrow_schema::{Field, Schema};
    use std::sync::Arc;

    // A deferred column is a plain `UInt64` to Arrow; its field's metadata is what marks it.
    let fields: Vec<Field> = which_fast_fields
        .iter()
        .map(|wff| match wff {
            WhichFastField::Named {
                name,
                delivery: FieldDelivery::Deferred,
                ..
            } => crate::scan::deferred_encode::deferred_field(name),
            _ => Field::new(wff.name(), wff.arrow_data_type(), true),
        })
        .collect();
    Arc::new(Schema::new(fields))
}

/// Partitions doc addresses by segment ordinal and invokes `process`
/// once per segment (in sorted segment order) with the segment ordinal and
/// its `(row_index, doc_id)` pairs.
pub fn for_each_segment<F>(
    num_segments: usize,
    doc_addresses: impl Iterator<Item = (usize, DocAddress)>,
    mut process: F,
) -> Result<(), ArrowError>
where
    F: FnMut(SegmentOrdinal, Vec<(usize, DocId)>) -> Result<(), ArrowError>,
{
    let mut by_seg: Vec<Vec<(usize, DocId)>> = vec![Vec::new(); num_segments];
    for (row_idx, doc_address) in doc_addresses {
        by_seg[doc_address.segment_ord as usize].push((row_idx, doc_address.doc_id));
    }
    for (seg_ord, mut rows) in by_seg.into_iter().enumerate() {
        if rows.is_empty() {
            continue;
        }

        // A fast-field column reads fastest in DocId order. Rows reach here in whatever
        // order the plan produced them, which a join above the scan no longer keeps, so
        // sort before the fetch. Callers map results back by their row index.
        rows.sort_unstable_by_key(|(_, doc_id)| *doc_id);

        process(seg_ord as SegmentOrdinal, rows)?;
    }
    Ok(())
}

/// Resolve the `ctid` for a single `doc_address` using a cached per-segment [`FFType`].
///
/// On the first call for a given segment, this opens the `ctid` fast-field column and stores
/// it in `cache`.  Subsequent calls for the same segment reuse the cached reader, avoiding the
/// overhead of re-opening the column on every row.
///
/// # Panics
/// Panics if the `ctid` fast field is absent for the given doc (should never happen in a
/// well-formed ParadeDB index).
#[inline]
pub fn resolve_ctid(
    cache: &mut Option<(tantivy::SegmentOrdinal, FFType)>,
    searcher: &tantivy::Searcher,
    doc_address: tantivy::DocAddress,
) -> u64 {
    let seg_ord = doc_address.segment_ord;
    if cache.as_ref().is_none_or(|(o, _)| *o != seg_ord) {
        *cache = Some((
            seg_ord,
            FFType::new_ctid(searcher.segment_reader(seg_ord).fast_fields()),
        ));
    }
    cache
        .as_ref()
        .unwrap()
        .1
        .as_u64(doc_address.doc_id)
        .expect("ctid should be present")
}

pub const NULL_TERM_ORDINAL: TermOrdinal = u64::MAX;

/// Maximum bytes accumulated in a single Arrow byte-view data block before starting a new block.
const MAX_VIEW_BLOCK_BYTES: usize = i32::MAX as usize;

#[derive(Clone)]
struct TermViewRef {
    block_idx: usize,
    bytes: std::ops::Range<u32>,
}

/// Calls `visit` with each row of `term_ords` that holds an ordinal, and that ordinal's term, in
/// ascending ordinal order. Rows that share an ordinal come one after another, and the term is
/// read only once for them.
///
/// Tracks each SSTable block's `end_ord` via [`Dictionary::block_addr_and_end_ord`], avoiding
/// per-ordinal `SSTableIndex` binary searches while consecutive distinct ordinals remain in the
/// same block.
fn visit_terms_in_ord_order(
    dict: &Dictionary,
    term_ords: &UInt64Array,
    mut visit: impl FnMut(usize, TermOrdinal, &[u8]) -> Result<(), ArrowError>,
) -> Result<(), ArrowError> {
    // Enumerate the term ordinals to preserve their positions, and then sort them by ordinal.
    let mut sorted_ords = term_ords
        .iter()
        .enumerate()
        .map(|(i, maybe_ord)| (i, maybe_ord.unwrap_or(NULL_TERM_ORDINAL)))
        .collect::<Vec<_>>();
    sorted_ords.sort_unstable_by_key(|(_, term_ord)| *term_ord);

    let mut bytes = Vec::new();
    let mut current_sstable_delta_reader = None;
    let mut current_ordinal: TermOrdinal = 0;
    let mut current_block_end_ord: TermOrdinal = 0;
    let mut previous_ord: Option<TermOrdinal> = None;

    for (row_idx, ord) in sorted_ords {
        if ord == NULL_TERM_ORDINAL {
            // NULL_TERM_ORDINAL sorts highest, so all remaining rows are null.
            break;
        }
        if previous_ord == Some(ord) {
            visit(row_idx, ord, &bytes)?;
            continue;
        }

        // Only query the SSTable index when opening the first block or crossing into a new block.
        if current_sstable_delta_reader.is_none() || ord >= current_block_end_ord {
            let Some((block_addr, end_ord)) = dict.block_addr_and_end_ord(ord).map_err(|e| {
                ArrowError::ExternalError(
                    format!("Failed to read dictionary block address: {e}").into(),
                )
            })?
            else {
                return Err(ArrowError::ExternalError(
                    format!("Term ordinal {ord} did not exist in the dictionary.").into(),
                ));
            };
            current_ordinal = block_addr.first_ordinal;
            current_block_end_ord = end_ord;
            current_sstable_delta_reader =
                Some(dict.sstable_delta_reader_block(block_addr).map_err(|e| {
                    ArrowError::ExternalError(
                        format!("Failed to fetch next dictionary block: {e}").into(),
                    )
                })?);
            bytes.clear();
        }

        debug_assert!(ord >= current_ordinal);
        let reader = current_sstable_delta_reader
            .as_mut()
            .expect("delta reader should be initialized");

        // Move to `ord` inside the current block.
        for _ in current_ordinal..=ord {
            match reader.advance() {
                Ok(true) => {}
                Ok(false) => {
                    return Err(ArrowError::ExternalError(
                        format!("Term ordinal {ord} did not exist in the dictionary.").into(),
                    ));
                }
                Err(e) => {
                    return Err(ArrowError::ExternalError(
                        format!("Failed to decode dictionary block: {e}").into(),
                    ));
                }
            }
            bytes.truncate(reader.common_prefix_len());
            bytes.extend_from_slice(reader.suffix());
        }
        current_ordinal = ord + 1;
        previous_ord = Some(ord);
        visit(row_idx, ord, &bytes)?;
    }
    Ok(())
}

/// Decodes an unordered collection of term ordinals from `dict` into an Arrow byte-view array
/// (`StringViewArray` or `BinaryViewArray`) preserving the input row order.
///
/// # Safety
/// For `StringViewType`, the caller must guarantee that all terms stored in `dict` are valid UTF-8
/// (as guaranteed by [`StrColumn`]).
unsafe fn decode_ords_to_byte_view_array<T: ByteViewType>(
    dict: &Dictionary,
    term_ords: &UInt64Array,
) -> Result<ArrayRef, ArrowError> {
    let mut builder = GenericByteViewBuilder::<T>::with_capacity(term_ords.len());
    let mut views: Vec<Option<TermViewRef>> = vec![None; term_ords.len()];
    let mut blocks: Vec<Vec<u8>> = Vec::new();
    let mut previous_term: Option<(TermOrdinal, TermViewRef)> = None;

    visit_terms_in_ord_order(dict, term_ords, |row_idx, ord, bytes| {
        // Reuse the previous view when the same term ordinal appears multiple times.
        if let Some((previous_ord, previous_view)) = &previous_term
            && *previous_ord == ord
        {
            views[row_idx] = Some(previous_view.clone());
            return Ok(());
        }

        if bytes.len() > MAX_VIEW_BLOCK_BYTES {
            return Err(ArrowError::ExternalError(
                "Single term exceeds maximum Arrow byte-view block size".into(),
            ));
        }
        if blocks
            .last()
            .is_none_or(|buf| buf.len().saturating_add(bytes.len()) > MAX_VIEW_BLOCK_BYTES)
        {
            blocks.push(Vec::new());
        }
        let block_idx = blocks.len() - 1;
        let buffer = blocks.last_mut().expect("block buffer should exist");
        let start = u32::try_from(buffer.len()).expect("block offset fits in u32");
        buffer.extend_from_slice(bytes);
        let end = u32::try_from(buffer.len()).expect("block end fits in u32");

        let view = TermViewRef {
            block_idx,
            bytes: start..end,
        };
        previous_term = Some((ord, view.clone()));
        views[row_idx] = Some(view);
        Ok(())
    })?;

    let block_nos: Vec<u32> = blocks
        .into_iter()
        .map(|buf| builder.append_block(Buffer::from(buf)))
        .collect();
    for view in views {
        match view {
            Some(TermViewRef { block_idx, bytes }) => unsafe {
                builder.append_view_unchecked(
                    block_nos[block_idx],
                    bytes.start,
                    bytes.end - bytes.start,
                );
            },
            None => builder.append_null(),
        }
    }

    Ok(Arc::new(builder.finish()) as ArrayRef)
}

/// Given an unordered collection of TermOrdinals for the given StrColumn, return a
/// `StringViewArray` with one row per input term ordinal (in the input order).
///
/// `NULL_TERM_ORDINAL` represents NULL, and will be emitted last in the sorted order.
pub fn ords_to_string_array(
    str_ff: StrColumn,
    term_ords: &UInt64Array,
) -> Result<ArrayRef, ArrowError> {
    // SAFETY: `StrColumn` guarantees all dictionary terms are valid UTF-8.
    unsafe { decode_ords_to_byte_view_array::<StringViewType>(str_ff.dictionary(), term_ords) }
}

/// Given an unordered collection of TermOrdinals for the given BytesColumn, return a
/// `BinaryViewArray` with one row per input term ordinal (in the input order).
///
/// `NULL_TERM_ORDINAL` represents NULL, and will be emitted last in the sorted order.
pub fn ords_to_bytes_array(
    bytes_ff: BytesColumn,
    term_ords: &UInt64Array,
) -> Result<ArrayRef, ArrowError> {
    // SAFETY: `BinaryViewType` accepts arbitrary byte slices.
    unsafe { decode_ords_to_byte_view_array::<BinaryViewType>(bytes_ff.dictionary(), term_ords) }
}

/// `NULL_TERM_ORDINAL` represents NULL.
pub fn ords_to_uuid_array(
    dictionary: &Dictionary,
    term_ords: &UInt64Array,
    term_to_uuid: impl Fn(&[u8]) -> Option<[u8; UUID_BYTE_WIDTH as usize]>,
) -> Result<ArrayRef, ArrowError> {
    let width = UUID_BYTE_WIDTH as usize;
    let mut values = vec![0u8; term_ords.len() * width];
    let mut validity = BooleanBufferBuilder::new(term_ords.len());
    validity.append_n(term_ords.len(), false);
    let mut previous: Option<(TermOrdinal, [u8; UUID_BYTE_WIDTH as usize])> = None;

    visit_terms_in_ord_order(dictionary, term_ords, |row_idx, ord, term| {
        let bytes = match previous {
            Some((previous_ord, bytes)) if previous_ord == ord => bytes,
            _ => {
                let bytes = term_to_uuid(term).ok_or_else(|| {
                    ArrowError::InvalidArgumentError(format!(
                        "uuid column holds the term {:?}, which is not a uuid",
                        String::from_utf8_lossy(term)
                    ))
                })?;
                previous = Some((ord, bytes));
                bytes
            }
        };
        values[row_idx * width..(row_idx + 1) * width].copy_from_slice(&bytes);
        validity.set_bit(row_idx, true);
        Ok(())
    })?;

    let nulls = Some(NullBuffer::new(validity.finish())).filter(|nulls| nulls.null_count() > 0);
    Ok(Arc::new(FixedSizeBinaryArray::try_new(
        UUID_BYTE_WIDTH,
        Buffer::from(values),
        nulls,
    )?))
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use super::*;
    use crate::index::mvcc::MvccSatisfies;
    use pgrx::prelude::*;

    #[cfg(test)]
    fn text_field(cardinality: FieldCardinality, delivery: FieldDelivery) -> WhichFastField {
        WhichFastField::named(
            "f",
            SearchFieldType::Text(pg_sys::TEXTOID),
            cardinality,
            delivery,
        )
    }

    /// The Arrow type each `(cardinality, delivery)` pair reports, and `to_eager` changing
    /// only the delivery axis.
    #[test]
    fn named_axes_arrow_data_type() {
        use FieldCardinality::{List, Scalar};
        use FieldDelivery::{Deferred, Eager};
        use arrow_schema::DataType;

        assert_eq!(
            text_field(Scalar, Eager).arrow_data_type(),
            DataType::Utf8View
        );
        assert_eq!(
            text_field(List, Eager).arrow_data_type(),
            DataType::List(list_item_field(DataType::Utf8View))
        );
        for cardinality in [Scalar, List] {
            assert_eq!(
                text_field(cardinality, Deferred).arrow_data_type(),
                crate::scan::deferred_encode::deferred_data_type()
            );
            assert_eq!(
                text_field(cardinality, Deferred).to_eager(),
                text_field(cardinality, Eager)
            );
        }
        assert_eq!(WhichFastField::Ctid.to_eager(), WhichFastField::Ctid);
    }

    /// A deferred list is marked in the schema the same way a deferred scalar is, which is
    /// what the late materialization rule and the decode look for.
    #[test]
    fn build_arrow_schema_marks_a_deferred_list() {
        let schema = build_arrow_schema(&[
            text_field(FieldCardinality::List, FieldDelivery::Deferred),
            text_field(FieldCardinality::List, FieldDelivery::Eager),
        ]);
        assert!(crate::scan::deferred_encode::is_deferred_field(
            schema.field(0)
        ));
        assert!(!crate::scan::deferred_encode::is_deferred_field(
            schema.field(1)
        ));
    }

    /// The helper opens a segment's fast fields only when a value is actually read from that
    /// segment, and stays valid after its source reader is dropped. The fixture includes a
    /// mutable segment, where an open also materializes the segment from the heap; it must
    /// stay cold when only an immutable segment is read.
    #[pg_test]
    fn ffhelper_opens_only_the_segment_it_reads() {
        let (index_rel, _heap) = crate::index::reader::index::test_support::segmented_index_fixture(
            "ffhelper_lazy_test",
            2,
            /* with_mutable */ true,
        );
        let reader = SearchIndexReader::empty(&index_rel, MvccSatisfies::Snapshot).unwrap();
        assert_eq!(
            reader.segment_readers().len(),
            3,
            "two frozen batches plus one mutable segment"
        );
        // Segment ordering is not contractual: pick an immutable segment by its size (the
        // frozen batches hold 10 docs, the mutable segment 5).
        let immutable_ord = reader
            .segment_readers()
            .iter()
            .position(|r| r.num_docs() == 10)
            .expect("an immutable batch segment") as SegmentOrdinal;

        let helper = FFHelper::with_fields(
            &reader,
            &[WhichFastField::eager_scalar(
                "id",
                SearchFieldType::I64(pg_sys::INT8OID),
            )],
        );
        assert!(
            helper
                .caches()
                .iter()
                .all(|cache| cache.columns[0].get().is_none() && cache.ctid.get().is_none())
        );

        // Worker setup drops its source reader before the helper is used.
        drop(reader);
        let value = helper.value(0, DocAddress::new(immutable_ord, 0)).unwrap();
        assert!(i64::try_from(value).is_ok());

        let initialized: Vec<usize> = helper
            .caches()
            .iter()
            .enumerate()
            .filter(|(_, cache)| cache.columns[0].get().is_some() || cache.ctid.get().is_some())
            .map(|(ord, _)| ord)
            .collect();
        assert_eq!(
            initialized,
            vec![immutable_ord as usize],
            "only the segment actually read may open; the mutable segment must stay cold"
        );

        let first = helper.column(immutable_ord, 0) as *const FFType;
        let second = helper.column(immutable_ord, 0) as *const FFType;
        assert_eq!(first, second);
    }
}
