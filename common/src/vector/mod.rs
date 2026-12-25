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

pub mod distance;
pub mod metric;

use crate::postgres::catalog::lookup_typoid;
use pgrx::callconv::{Arg, ArgAbi, BoxRet, FcInfo};
use pgrx::datum::Datum;
use pgrx::pgrx_sql_entity_graph::metadata::{
    ArgumentError, ReturnsError, ReturnsRef, SqlMappingRef, SqlTranslatable, TypeOrigin,
};
use pgrx::{FromDatum, IntoDatum, PgSqlErrorCode, ereport, pg_sys};
use std::ffi::c_void;
use std::slice::from_raw_parts;

pub const MAX_VECTOR_DIMENSIONS: usize = 16_000;
const VECTOR_METADATA_SIZE: usize = 2 * size_of::<i16>();
const VECTOR_HEADER_SIZE: usize = size_of::<i32>() + VECTOR_METADATA_SIZE;
const DOT_PRODUCT_LANES: usize = 8;

/// An owned vector using the binary-compatible `pdb.vector` / pgvector datum layout:
/// varlena header, int16 dimensions, int16 reserved (zero), then float32 elements.
#[derive(Debug, Clone, PartialEq)]
pub struct PgVector(pub Vec<f32>);

/// A read-only function argument borrowing PostgreSQL's aligned vector storage.
pub struct PgVectorRef<'a> {
    values: &'a [f32],
    _detoasted: Option<DetoastedVector>,
}

struct DetoastedVector(*mut pg_sys::varlena);

crate::impl_safe_drop!(DetoastedVector, |self| {
    unsafe { pg_sys::pfree(self.0.cast::<c_void>()) };
});

impl PgVectorRef<'_> {
    /// # Safety
    ///
    /// `datum` is a non-null vector datum whose storage outlives the returned borrow.
    pub unsafe fn from_datum(datum: pg_sys::Datum) -> Self {
        let original = datum.cast_mut_ptr::<pg_sys::varlena>();
        let detoasted = if pgrx::VARATT_IS_EXTENDED!(original) {
            pg_sys::pg_detoast_datum(original)
        } else {
            original
        };
        let data = detoasted.cast::<u8>().add(size_of::<i32>());
        let dimensions = *data.cast::<i16>() as usize;
        let values = from_raw_parts(data.add(VECTOR_METADATA_SIZE).cast::<f32>(), dimensions);
        Self {
            values,
            _detoasted: if detoasted != original {
                Some(DetoastedVector(detoasted))
            } else {
                None
            },
        }
    }

    #[inline]
    pub fn as_slice(&self) -> &[f32] {
        self.values
    }
}

pub fn invalid_vector(message: impl Into<String>) -> ! {
    ereport!(
        ERROR,
        PgSqlErrorCode::ERRCODE_DATA_EXCEPTION,
        message.into()
    );
}

/// Leaves non-cosine vectors unchanged. Returns false without modifying the vector
/// when cosine normalization is undefined (zero or non-finite norm).
#[must_use]
pub fn normalize_for_metric(vector: &mut [f32], metric: metric::VectorMetric) -> bool {
    if metric != metric::VectorMetric::Cosine {
        return true;
    }
    let norm = vector
        .iter()
        .map(|&v| f64::from(v).powi(2))
        .sum::<f64>()
        .sqrt();
    if norm == 0.0 || !norm.is_finite() {
        return false;
    }
    for value in vector {
        *value = (f64::from(*value) / norm) as f32;
    }
    true
}

impl PgVector {
    pub fn validate(&self, typmod: i32) {
        if self.0.is_empty() || self.0.len() > MAX_VECTOR_DIMENSIONS {
            invalid_vector(format!(
                "vector must have between 1 and {MAX_VECTOR_DIMENSIONS} dimensions"
            ));
        }
        if typmod >= 0 && self.0.len() != typmod as usize {
            invalid_vector(format!(
                "expected {typmod} dimensions, not {}",
                self.0.len()
            ));
        }
        if self.0.iter().any(|value| !value.is_finite()) {
            invalid_vector("vector elements must be finite");
        }
    }

    pub fn dot(&self, other: &[f32]) -> f32 {
        assert_eq!(self.0.len(), other.len(), "vector dimension mismatch");
        let mut sums = [0.0; DOT_PRODUCT_LANES];
        let (rows, row_tail) = self.0.as_chunks::<DOT_PRODUCT_LANES>();
        let (others, other_tail) = other.as_chunks::<DOT_PRODUCT_LANES>();
        for (row, other) in rows.iter().zip(others) {
            for lane in 0..DOT_PRODUCT_LANES {
                sums[lane] += row[lane] * other[lane];
            }
        }
        let tail: f32 = row_tail.iter().zip(other_tail).map(|(a, b)| a * b).sum();
        sums.iter().sum::<f32>() + tail
    }
}

impl FromDatum for PgVector {
    unsafe fn from_polymorphic_datum(
        datum: pg_sys::Datum,
        is_null: bool,
        _typoid: pg_sys::Oid,
    ) -> Option<Self> {
        if is_null {
            return None;
        }
        let vector = PgVectorRef::from_datum(datum);
        Some(Self(vector.as_slice().to_vec()))
    }
}

impl IntoDatum for PgVector {
    fn into_datum(self) -> Option<pg_sys::Datum> {
        self.validate(-1);
        unsafe {
            let size = VECTOR_HEADER_SIZE + self.0.len() * size_of::<f32>();
            let ptr = pg_sys::palloc0(size).cast::<pg_sys::varlena>();
            pgrx::SET_VARSIZE_4B!(ptr, size as i32);
            let data = pgrx::VARDATA_ANY!(ptr).get();
            data.cast::<i16>().write(self.0.len() as i16);
            data.add(VECTOR_METADATA_SIZE)
                .cast::<f32>()
                .copy_from_nonoverlapping(self.0.as_ptr(), self.0.len());
            Some(pg_sys::Datum::from(ptr))
        }
    }

    fn type_oid() -> pg_sys::Oid {
        lookup_typoid(c"pdb", c"vector").expect("pdb.vector must exist")
    }
}

unsafe impl SqlTranslatable for PgVector {
    const TYPE_IDENT: &'static str = pgrx::pgrx_resolved_type!(PgVector);
    const TYPE_ORIGIN: TypeOrigin = TypeOrigin::ThisExtension;
    const ARGUMENT_SQL: Result<SqlMappingRef, ArgumentError> =
        Ok(SqlMappingRef::literal("pdb.vector"));
    const RETURN_SQL: Result<ReturnsRef, ReturnsError> =
        Ok(ReturnsRef::One(SqlMappingRef::literal("pdb.vector")));
}

unsafe impl<'fcx> ArgAbi<'fcx> for PgVector {
    unsafe fn unbox_arg_unchecked(arg: Arg<'_, 'fcx>) -> Self {
        arg.unbox_arg_using_from_datum()
            .expect("vector must not be NULL")
    }
}

unsafe impl SqlTranslatable for PgVectorRef<'_> {
    const TYPE_IDENT: &'static str = PgVector::TYPE_IDENT;
    const TYPE_ORIGIN: TypeOrigin = PgVector::TYPE_ORIGIN;
    const ARGUMENT_SQL: Result<SqlMappingRef, ArgumentError> = PgVector::ARGUMENT_SQL;
    const RETURN_SQL: Result<ReturnsRef, ReturnsError> = PgVector::RETURN_SQL;
}

unsafe impl<'fcx> ArgAbi<'fcx> for PgVectorRef<'fcx> {
    unsafe fn unbox_arg_unchecked(arg: Arg<'_, 'fcx>) -> Self {
        let datum = arg
            .unbox_arg_using_from_datum::<pg_sys::Datum>()
            .expect("vector must not be NULL");
        Self::from_datum(datum)
    }
}

unsafe impl BoxRet for PgVector {
    unsafe fn box_into<'fcx>(self, fcinfo: &mut FcInfo<'fcx>) -> Datum<'fcx> {
        fcinfo.return_raw_datum(self.into_datum().expect("vector must not be NULL"))
    }
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    #[cfg(test)]
    use super::metric::VectorMetric;
    use super::*;
    use pgrx::pg_test;

    #[pg_test]
    fn borrowed_vector_reuses_inline_storage() {
        let values = vec![1.0, 2.0, 3.0];
        let datum = PgVector(values.clone()).into_datum().unwrap();
        unsafe {
            let original = datum.cast_mut_ptr::<pg_sys::varlena>();
            let expected = pgrx::VARDATA_ANY!(original)
                .get()
                .add(VECTOR_METADATA_SIZE)
                .cast::<f32>();
            let vector = PgVectorRef::from_datum(datum);
            assert_eq!(vector.as_slice().as_ptr(), expected);
            assert_eq!(vector.as_slice(), values);
            assert!(vector._detoasted.is_none());
            drop(vector);
            assert_eq!(PgVector::from_datum(datum, false).unwrap().0, values);
        }
    }

    #[pg_test]
    fn borrowed_vector_expands_short_headers() {
        let values = vec![1.0, 2.0, 3.0];
        let datum = PgVector(values.clone()).into_datum().unwrap();
        unsafe {
            let payload_size = VECTOR_METADATA_SIZE + values.len() * size_of::<f32>();
            let size = pg_sys::VARHDRSZ_SHORT + payload_size;
            let packed = pg_sys::palloc(size).cast::<pg_sys::varlena>();
            pg_sys::SET_VARSIZE_SHORT!(packed, size as i32).get();
            pgrx::VARDATA_ANY!(packed).get().copy_from_nonoverlapping(
                pgrx::VARDATA_ANY!(datum.cast_mut_ptr::<pg_sys::varlena>()).get(),
                payload_size,
            );
            let packed = pg_sys::Datum::from(packed);
            let vector = PgVectorRef::from_datum(packed);
            assert!(vector._detoasted.is_some());
            assert!(vector.as_slice().as_ptr().is_aligned());
            assert_eq!(vector.as_slice(), values);
            drop(vector);
            assert_eq!(PgVector::from_datum(packed, false).unwrap().0, values);
        }
    }

    #[test]
    fn cosine_normalization_handles_extreme_finite_values() {
        for scale in [1.0, f32::MAX / 4.0, f32::MIN_POSITIVE, f32::from_bits(1)] {
            let mut vector = PgVector(vec![3.0 * scale, -4.0 * scale]);
            assert!(normalize_for_metric(&mut vector.0, VectorMetric::Cosine));
            assert!((vector.0[0] - 0.6).abs() < 1e-6);
            assert!((vector.0[1] + 0.8).abs() < 1e-6);
        }
    }

    #[test]
    fn undefined_cosine_normalization_preserves_input() {
        for values in [
            vec![],
            vec![0.0, -0.0],
            vec![1.0, f32::INFINITY],
            vec![f32::NAN],
        ] {
            let original: Vec<_> = values.iter().map(|v| v.to_bits()).collect();
            let mut vector = PgVector(values);
            assert!(!normalize_for_metric(&mut vector.0, VectorMetric::Cosine));
            assert_eq!(
                vector.0.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
                original
            );
        }
    }

    #[test]
    fn non_cosine_metrics_preserve_magnitude_and_zero_vectors() {
        for metric in [VectorMetric::L2, VectorMetric::InnerProduct] {
            for values in [vec![3.0, 4.0], vec![0.0, 0.0]] {
                let mut vector = PgVector(values.clone());
                assert!(normalize_for_metric(&mut vector.0, metric));
                assert_eq!(vector.0, values);
            }
        }
    }

    #[test]
    fn dot_covers_chunk_boundaries() {
        for len in [0, 1, 7, 8, 9, 16, 19] {
            let vector = PgVector((0..len).map(|i| i as f32 - 5.0).collect());
            let other: Vec<_> = (0..len).map(|i| 2.0 * i as f32 + 1.0).collect();
            let expected: f32 = vector.0.iter().zip(&other).map(|(a, b)| a * b).sum();
            assert_eq!(vector.dot(&other), expected, "length {len}");
        }
    }

    #[test]
    #[should_panic(expected = "vector dimension mismatch")]
    fn dot_rejects_mismatched_dimensions() {
        PgVector(vec![1.0, 2.0]).dot(&[3.0]);
    }
}
