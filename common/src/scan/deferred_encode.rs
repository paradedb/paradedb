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

//! The encoding of deferred columns (strings/bytes and CTIDs).
//!
//! A deferred string/bytes column is a `UInt64` column. A row is a packed doc address (State 0) or a
//! packed term ordinal (State 1), told apart by the top bit, and a NULL is an Arrow NULL. A list
//! column only ever holds doc addresses, since one row of it holds many terms. So does a row
//! of a segment that stores the column with the plain codec, which has no term ordinals.
//! One primitive word per row is what makes the column cheap to carry: a join's `take`
//! copies one buffer and keeps a validity bitmap for the rows it null-extends, and the
//! fetch changes a row's state without changing the column's type, so it can run in the
//! scan or anywhere above it.
//!
//! A deferred CTID column is also a `UInt64` column represented by [`DeferredCtid`].
//! A row is either a resolved PostgreSQL tuple ID (bit 63 is 0) or an unresolved Tantivy
//! doc address (bit 63 is 1) for all-visible blocks whose fast-field read was deferred until
//! the top of the plan. This tag convention is intentionally inverted relative to deferred strings:
//! a PostgreSQL CTID uses at most 48 bits, so bit 63 is naturally 0 on a resolved tuple ID,
//! allowing downstream tuple fetching (`build_result_tuple`) to read the CTID directly without
//! a decode or unmasking step.

use arrow_array::{Array, ArrayRef, UInt64Array};
use arrow_buffer::{NullBuffer, ScalarBuffer};
use arrow_schema::{ArrowError, DataType, Field};
use std::collections::HashMap;
use std::sync::Arc;
use tantivy::termdict::TermOrdinal;
use tantivy::{DocAddress, DocId, SegmentOrdinal};

/// The Arrow extension name on a deferred column's field, which is how a schema tells one
/// apart from any other `UInt64` column.
pub const EXTENSION_NAME: &str = "tantivy_deferred";
const EXTENSION_KEY: &str = "ARROW:extension:name";

/// Set on a packed term ordinal, clear on a packed doc address.
const TERM_ORDINAL_BIT: u64 = 1 << 63;
/// A term ordinal keeps the low 40 bits of the word, and the 23 bits above them hold the
/// segment ordinal. A segment holds fewer than 2^32 documents, so no dictionary comes near
/// 2^40 terms.
const TERM_ORDINAL_BITS: u32 = 40;
const TERM_ORDINAL_MASK: u64 = (1 << TERM_ORDINAL_BITS) - 1;
const MAX_STATE1_SEGMENT_ORD: u64 = (1 << (63 - TERM_ORDINAL_BITS)) - 1;
/// A doc address keeps the doc id in the low 32 bits and the segment ordinal above it.
const MAX_STATE0_SEGMENT_ORD: u64 = (1 << 31) - 1;

pub fn deferred_data_type() -> DataType {
    DataType::UInt64
}

/// The metadata a deferred column's field carries.
pub fn deferred_metadata() -> HashMap<String, String> {
    [(EXTENSION_KEY.to_string(), EXTENSION_NAME.to_string())].into()
}

pub fn deferred_field(name: &str) -> Field {
    Field::new(name, deferred_data_type(), true).with_metadata(deferred_metadata())
}

pub fn is_deferred_field(field: &Field) -> bool {
    field.data_type() == &DataType::UInt64
        && field.metadata().get(EXTENSION_KEY).map(String::as_str) == Some(EXTENSION_NAME)
}

/// Packs a segment ordinal and a doc id into one word (State 0).
///
/// This preserves enough Tantivy row identity to resolve a surviving row back to a real
/// ctid or a term ordinal later, without paying for either up front.
pub fn pack_doc_address(segment_ord: SegmentOrdinal, doc_id: DocId) -> u64 {
    assert!(
        (segment_ord as u64) <= MAX_STATE0_SEGMENT_ORD,
        "segment ordinal {segment_ord} does not fit a packed doc address"
    );
    ((segment_ord as u64) << 32) | (doc_id as u64)
}

pub fn pack_doc_addresses(segment_ord: SegmentOrdinal, doc_ids: &[DocId]) -> UInt64Array {
    UInt64Array::from_iter_values(
        doc_ids
            .iter()
            .map(|doc_id| pack_doc_address(segment_ord, *doc_id)),
    )
}

/// Unpacks a packed doc address (State 0).
pub fn unpack_doc_address(packed: u64) -> DocAddress {
    debug_assert_eq!(packed & TERM_ORDINAL_BIT, 0, "not a doc address");
    DocAddress::new(
        (packed >> 32) as SegmentOrdinal,
        (packed & 0xFFFF_FFFF) as DocId,
    )
}

/// A transparent 64-bit word representing a deferred CTID column entry.
///
/// In a deferred CTID column (an Arrow `UInt64Array`), each row is either:
/// - A resolved PostgreSQL heap `ctid` (bit 63 is 0), or
/// - A packed Tantivy `DocAddress` (bit 63 is 1), indicating an all-visible block
///   whose fast-field CTID fetch was deferred until the top of the plan.
///
/// This tag convention is inverted relative to deferred string/bytes encoding (where
/// bit 63 indicates a resolved term ordinal): a PostgreSQL CTID uses at most 48 bits,
/// so bit 63 is naturally 0 on a resolved tuple ID, allowing downstream tuple fetching
/// (`build_result_tuple`) to read the CTID directly as a plain word without masking or decoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(transparent)]
pub struct DeferredCtid(pub u64);

impl DeferredCtid {
    pub const DOC_ADDRESS_TAG: u64 = 1 << 63;
    pub const MAX_SEGMENT_ORD: u64 = (1 << 31) - 1;

    #[inline(always)]
    pub fn from_doc_address(segment_ord: SegmentOrdinal, doc_id: DocId) -> Self {
        assert!(
            (segment_ord as u64) <= Self::MAX_SEGMENT_ORD,
            "segment ordinal {segment_ord} does not fit deferred ctid encoding"
        );
        Self(Self::DOC_ADDRESS_TAG | ((segment_ord as u64) << 32) | (doc_id as u64))
    }

    #[inline(always)]
    pub fn is_doc_address(self) -> bool {
        (self.0 & Self::DOC_ADDRESS_TAG) != 0
    }

    #[inline(always)]
    pub fn is_ctid(self) -> bool {
        (self.0 & Self::DOC_ADDRESS_TAG) == 0
    }

    #[inline(always)]
    pub fn doc_address(self) -> Option<DocAddress> {
        if self.is_doc_address() {
            Some(DocAddress::new(
                ((self.0 & !Self::DOC_ADDRESS_TAG) >> 32) as SegmentOrdinal,
                (self.0 & 0xFFFF_FFFF) as DocId,
            ))
        } else {
            None
        }
    }

    #[inline(always)]
    pub fn as_u64(self) -> u64 {
        self.0
    }
}

/// Packs document IDs for a single segment into an Arrow array of `DeferredCtid`s.
pub fn pack_deferred_ctid_doc_addresses(
    segment_ord: SegmentOrdinal,
    doc_ids: &[DocId],
) -> UInt64Array {
    UInt64Array::from_iter_values(
        doc_ids
            .iter()
            .map(|doc_id| DeferredCtid::from_doc_address(segment_ord, *doc_id).as_u64()),
    )
}

/// Packs a segment ordinal and a term ordinal in that segment's dictionary into one word
/// (State 1). Equal words name equal terms of one segment.
pub fn pack_term_ordinal(segment_ord: SegmentOrdinal, term_ord: TermOrdinal) -> u64 {
    assert!(
        (segment_ord as u64) <= MAX_STATE1_SEGMENT_ORD && term_ord <= TERM_ORDINAL_MASK,
        "segment ordinal {segment_ord} or term ordinal {term_ord} does not fit a packed term ordinal"
    );
    TERM_ORDINAL_BIT | ((segment_ord as u64) << TERM_ORDINAL_BITS) | term_ord
}

/// State 0 for one segment's rows.
pub fn build_state_doc_address(segment_ord: SegmentOrdinal, doc_ids: &[DocId]) -> ArrayRef {
    Arc::new(pack_doc_addresses(segment_ord, doc_ids))
}

/// State 0 for one segment's rows of a plain column. A plain column never gets a State 1 value,
/// so its NULL rows are set here.
pub fn build_state_doc_address_with_nulls(
    segment_ord: SegmentOrdinal,
    doc_ids: &[DocId],
    nulls: Option<NullBuffer>,
) -> ArrayRef {
    let (_, words, _) = pack_doc_addresses(segment_ord, doc_ids).into_parts();
    Arc::new(UInt64Array::new(words, nulls))
}

/// State 1 for one segment's rows, from their raw ordinals (NULL where the row has no value).
pub fn build_state_term_ordinals(segment_ord: SegmentOrdinal, ordinals: &UInt64Array) -> ArrayRef {
    Arc::new(UInt64Array::from_iter(
        ordinals
            .iter()
            .map(|ord| ord.map(|ord| pack_term_ordinal(segment_ord, ord))),
    ))
}

/// One row of a deferred column, as read through [`DeferredColumn`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeferredValue {
    /// State 0: the row still names a Tantivy document, not a value.
    DocAddress(DocAddress),
    /// State 1: the row's term ordinal in `segment_ord`'s dictionary.
    TermOrdinal {
        segment_ord: SegmentOrdinal,
        term_ord: TermOrdinal,
    },
    /// The row's value is NULL, or the row was null-extended by an outer join.
    Null,
}

/// Typed read access to a deferred column, so the fetch, the decode and the segmented
/// Top-K share one reading of the encoding.
pub struct DeferredColumn<'a> {
    values: &'a UInt64Array,
}

impl<'a> DeferredColumn<'a> {
    pub fn try_new(array: &'a dyn Array) -> Result<Self, ArrowError> {
        let values = array
            .as_any()
            .downcast_ref::<UInt64Array>()
            .ok_or_else(|| {
                ArrowError::InvalidArgumentError(format!(
                    "expected a deferred UInt64 column, found {:?}",
                    array.data_type()
                ))
            })?;
        Ok(Self { values })
    }

    pub fn value(&self, row: usize) -> DeferredValue {
        if self.values.is_null(row) {
            return DeferredValue::Null;
        }
        let packed = self.values.value(row);
        if packed & TERM_ORDINAL_BIT == 0 {
            DeferredValue::DocAddress(unpack_doc_address(packed))
        } else {
            DeferredValue::TermOrdinal {
                segment_ord: ((packed & !TERM_ORDINAL_BIT) >> TERM_ORDINAL_BITS) as u32,
                term_ord: packed & TERM_ORDINAL_MASK,
            }
        }
    }

    pub fn values(&self) -> impl Iterator<Item = DeferredValue> + '_ {
        (0..self.values.len()).map(|row| self.value(row))
    }

    /// A copy of the column with `resolved` rows written as term ordinals. A row resolved to
    /// no ordinal becomes NULL; every other row keeps its value.
    pub fn with_term_ordinals(
        &self,
        resolved: impl IntoIterator<Item = (usize, SegmentOrdinal, Option<TermOrdinal>)>,
    ) -> ArrayRef {
        let mut words: Vec<u64> = self.values.values().to_vec();
        let mut valid: Vec<bool> = (0..words.len())
            .map(|row| self.values.is_valid(row))
            .collect();
        let mut has_nulls = self.values.null_count() > 0;
        for (row, segment_ord, term_ord) in resolved {
            match term_ord {
                Some(term_ord) => {
                    words[row] = pack_term_ordinal(segment_ord, term_ord);
                    valid[row] = true;
                }
                None => {
                    valid[row] = false;
                    has_nulls = true;
                }
            }
        }
        // A missing bitmap reads as all valid, so a column without NULLs skips the
        // bit-packing pass.
        let nulls = has_nulls.then(|| NullBuffer::from(valid));
        Arc::new(UInt64Array::new(ScalarBuffer::from(words), nulls))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_unpack_roundtrip() {
        let packed = pack_doc_addresses(3, &[10, 20, 30]);
        assert_eq!(packed.len(), 3);
        assert_eq!(unpack_doc_address(packed.value(0)), DocAddress::new(3, 10));
        assert_eq!(unpack_doc_address(packed.value(1)), DocAddress::new(3, 20));
        assert_eq!(unpack_doc_address(packed.value(2)), DocAddress::new(3, 30));
    }

    #[test]
    fn pack_unpack_boundary_values() {
        let packed_max = pack_doc_address(MAX_STATE0_SEGMENT_ORD as u32, u32::MAX);
        assert_eq!(
            unpack_doc_address(packed_max),
            DocAddress::new(MAX_STATE0_SEGMENT_ORD as u32, u32::MAX)
        );
        assert_eq!(unpack_doc_address(0), DocAddress::new(0, 0));
    }

    #[test]
    fn pack_doc_addresses_empty() {
        let packed = pack_doc_addresses(0, &[]);
        assert_eq!(packed.len(), 0);
    }

    #[test]
    fn a_term_ordinal_keeps_its_segment_and_ordinal() {
        let packed = pack_term_ordinal(MAX_STATE1_SEGMENT_ORD as u32, TERM_ORDINAL_MASK);
        let array = UInt64Array::from(vec![packed]);
        let column = DeferredColumn::try_new(&array).unwrap();
        assert_eq!(
            column.value(0),
            DeferredValue::TermOrdinal {
                segment_ord: MAX_STATE1_SEGMENT_ORD as u32,
                term_ord: TERM_ORDINAL_MASK,
            }
        );
    }

    #[test]
    fn the_two_states_never_collide() {
        let doc = pack_doc_address(7, 8);
        let ord = pack_term_ordinal(7, 8);
        assert_ne!(doc, ord);
        assert_eq!(doc & TERM_ORDINAL_BIT, 0);
        assert_ne!(ord & TERM_ORDINAL_BIT, 0);
    }

    #[test]
    fn a_deferred_field_is_told_apart_from_a_plain_integer() {
        assert!(is_deferred_field(&deferred_field("category")));
        assert!(!is_deferred_field(&Field::new(
            "id",
            DataType::UInt64,
            true
        )));
        assert!(!is_deferred_field(
            &Field::new("category", DataType::Utf8View, true).with_metadata(deferred_metadata())
        ));
    }

    #[test]
    fn deferred_column_reads_both_states_and_nulls() {
        let state_0 = build_state_doc_address(3, &[7, 8]);
        let view = DeferredColumn::try_new(state_0.as_ref()).unwrap();
        assert_eq!(view.values().count(), 2);
        assert_eq!(
            view.value(0),
            DeferredValue::DocAddress(DocAddress::new(3, 7))
        );

        let ordinals = UInt64Array::from(vec![Some(5), None]);
        let state_1 = build_state_term_ordinals(1, &ordinals);
        let view = DeferredColumn::try_new(state_1.as_ref()).unwrap();
        assert_eq!(
            view.values().collect::<Vec<_>>(),
            vec![
                DeferredValue::TermOrdinal {
                    segment_ord: 1,
                    term_ord: 5
                },
                DeferredValue::Null,
            ]
        );

        let not_deferred = arrow_array::Int64Array::from(vec![1]);
        assert!(DeferredColumn::try_new(&not_deferred).is_err());
    }

    #[test]
    fn resolving_rows_keeps_the_others_and_nulls_the_missing() {
        let state_0 = build_state_doc_address(2, &[1, 2, 3]);
        let view = DeferredColumn::try_new(state_0.as_ref()).unwrap();
        let resolved = view.with_term_ordinals([(0, 2, Some(40)), (2, 2, None)]);
        let view = DeferredColumn::try_new(resolved.as_ref()).unwrap();
        assert_eq!(
            view.values().collect::<Vec<_>>(),
            vec![
                DeferredValue::TermOrdinal {
                    segment_ord: 2,
                    term_ord: 40
                },
                DeferredValue::DocAddress(DocAddress::new(2, 2)),
                DeferredValue::Null,
            ]
        );
    }

    #[test]
    fn deferred_ctid_doc_address_roundtrip() {
        let deferred = DeferredCtid::from_doc_address(5, 42);
        assert!(deferred.is_doc_address());
        assert!(!deferred.is_ctid());
        assert_eq!(deferred.doc_address(), Some(DocAddress::new(5, 42)));
    }

    #[test]
    fn deferred_ctid_real_ctid_roundtrip() {
        let ctid_val = ((1234_u64) << 16) | 56_u64;
        let deferred = DeferredCtid(ctid_val);
        assert!(deferred.is_ctid());
        assert!(!deferred.is_doc_address());
        assert_eq!(deferred.doc_address(), None);
        assert_eq!(deferred.as_u64(), ctid_val);
    }

    #[test]
    fn deferred_ctid_boundary_values() {
        // Max segment ord and max doc id
        let max_doc = DeferredCtid::from_doc_address(
            DeferredCtid::MAX_SEGMENT_ORD as SegmentOrdinal,
            u32::MAX,
        );
        assert_eq!(
            max_doc.doc_address(),
            Some(DocAddress::new(
                DeferredCtid::MAX_SEGMENT_ORD as SegmentOrdinal,
                u32::MAX
            ))
        );

        // Max 48-bit ctid (block = u32::MAX, offset = u16::MAX)
        let max_ctid = ((u32::MAX as u64) << 16) | (u16::MAX as u64);
        let deferred_max_ctid = DeferredCtid(max_ctid);
        assert!(deferred_max_ctid.is_ctid());
        assert_eq!(deferred_max_ctid.as_u64(), max_ctid);

        // Zero values
        let zero_doc = DeferredCtid::from_doc_address(0, 0);
        let zero_ctid = DeferredCtid(0);
        assert_ne!(zero_doc, zero_ctid);
        assert!(zero_doc.is_doc_address());
        assert!(zero_ctid.is_ctid());
    }

    #[test]
    fn pack_deferred_ctid_doc_addresses_array() {
        let array = pack_deferred_ctid_doc_addresses(2, &[10, 20]);
        assert_eq!(array.len(), 2);
        let p0 = DeferredCtid(array.value(0));
        let p1 = DeferredCtid(array.value(1));
        assert_eq!(p0.doc_address(), Some(DocAddress::new(2, 10)));
        assert_eq!(p1.doc_address(), Some(DocAddress::new(2, 20)));
    }
}
