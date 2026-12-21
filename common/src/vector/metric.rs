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
#![allow(
    clippy::missing_safety_doc,
    rustdoc::private_intra_doc_links,
    unsafe_op_in_unsafe_fn
)]

//! Distance metric for indexed vector fields.
//!
//! The metric travels via the index attribute's operator class — pgvector
//! convention. CREATE INDEX uses one of:
//!
//!   embedding vector_l2_ops      -- <-> L2
//!   embedding vector_cosine_ops  -- <=> Cosine
//!   embedding vector_ip_ops      -- <#> InnerProduct
//!
//! At build time we read `pg_index.indclass[i]` for each vector attribute
//! and map the opclass name to a `VectorMetric` via
//! `metric_from_opclass_name`. The metric is then persisted in the
//! tantivy schema's `VectorOptions::metric`.

use crate::postgres::catalog::{is_vector_oid, lookup_opfamily_name};
use pgrx::{IntoDatum, pg_sys};
use serde::{Deserialize, Serialize};
use tantivy::schema::Metric as TantivyMetric;

#[derive(Debug, Copy, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum VectorMetric {
    #[default]
    L2,
    Cosine,
    InnerProduct,
}

impl VectorMetric {
    /// Map the pgvector-facing metric to Tantivy's vector metric.
    pub fn runtime_metric(self) -> TantivyMetric {
        match self {
            VectorMetric::L2 => TantivyMetric::L2,
            VectorMetric::Cosine => TantivyMetric::Cosine,
            VectorMetric::InnerProduct => TantivyMetric::Dot,
        }
    }

    /// pgvector opclass name (`vector_l2_ops`, `vector_cosine_ops`,
    /// `vector_ip_ops`). Inverse of [`Self::from_opfamily_name`].
    pub fn opclass_name(self) -> &'static str {
        match self {
            VectorMetric::L2 => "vector_l2_ops",
            VectorMetric::Cosine => "vector_cosine_ops",
            VectorMetric::InnerProduct => "vector_ip_ops",
        }
    }

    /// pgvector distance operator symbol (`<->`, `<=>`, `<#>`).
    pub fn operator(self) -> &'static str {
        match self {
            VectorMetric::L2 => "<->",
            VectorMetric::Cosine => "<=>",
            VectorMetric::InnerProduct => "<#>",
        }
    }

    /// The metric of a distance operator symbol. Inverse of [`Self::operator`].
    pub fn from_operator_name(name: &str) -> Option<Self> {
        match name {
            "<->" => Some(Self::L2),
            "<=>" => Some(Self::Cosine),
            "<#>" => Some(Self::InnerProduct),
            _ => None,
        }
    }

    /// What the distance operator computes, as said in planner warnings.
    pub fn description(self) -> &'static str {
        match self {
            VectorMetric::L2 => "L2 distance",
            VectorMetric::Cosine => "cosine distance",
            VectorMetric::InnerProduct => "negative inner product",
        }
    }

    /// The pgvector distance a tantivy similarity score stands for, as `float8`.
    ///
    /// Each mapping is strictly decreasing in the score, so the highest score is the nearest row.
    /// The score is the index's f32 value, so the result agrees with pgvector's own to about six
    /// significant digits rather than bit for bit. A NaN score maps to NaN.
    pub fn distance_from_score(self, score: f32) -> f64 {
        let score = f64::from(score);
        if score.is_nan() {
            return f64::NAN;
        }
        match self {
            // The score is the negated squared distance; rounding can leave it just above zero.
            VectorMetric::L2 => (-score).max(0.0).sqrt(),
            VectorMetric::Cosine => 1.0 - score.clamp(-1.0, 1.0),
            VectorMetric::InnerProduct => -score,
        }
    }

    /// Returns true if the metric represents an angular distance
    pub fn is_angular(&self) -> bool {
        !matches!(&self, VectorMetric::L2)
    }

    /// Recognize distance operators owned by either supported vector extension.
    pub fn from_opoid(opoid: pg_sys::Oid) -> Option<Self> {
        unsafe {
            let tuple = pg_sys::SearchSysCache1(
                pg_sys::SysCacheIdentifier::OPEROID as _,
                opoid.into_datum()?,
            );
            if tuple.is_null() {
                return None;
            }
            let operator = *pgrx::GETSTRUCT!(tuple)
                .get()
                .cast::<pg_sys::FormData_pg_operator>();
            pg_sys::ReleaseSysCache(tuple);
            if operator.oprleft != operator.oprright || !is_vector_oid(operator.oprleft) {
                return None;
            }
            let extension = pg_sys::getExtensionOfObject(pg_sys::TypeRelationId, operator.oprleft);
            if extension == pg_sys::InvalidOid
                || pg_sys::getExtensionOfObject(pg_sys::OperatorRelationId, opoid) != extension
            {
                return None;
            }
            Self::from_operator_name(pgrx::name_data_to_str(&operator.oprname))
        }
    }

    /// Map a pg_opfamily name (e.g. `vector_cosine_ops`) to its implied
    /// metric. Returns `None` for any name we don't recognise — callers
    /// then fall back to `VectorMetric::default()` (L2).
    ///
    /// Opfamily and opclass names match for the three vector opclasses
    /// we declare (CREATE OPERATOR CLASS without an explicit FAMILY
    /// clause makes Postgres invent a same-named family).
    fn from_opfamily_name(name: &str) -> Option<Self> {
        match name {
            "vector_l2_ops" => Some(Self::L2),
            "vector_cosine_ops" => Some(Self::Cosine),
            "vector_ip_ops" => Some(Self::InnerProduct),
            _ => None,
        }
    }

    /// Resolve the metric for a vector attribute by reading the
    /// opfamily OID cached in the index relation's `rd_opfamily[]`
    /// array and mapping the opfamily name.
    ///
    /// `attno` is the **0-based** index attribute position (matches
    /// `IndexInfo.ii_IndexAttrNumbers[attno]`). Returns `None` if the
    /// opfamily isn't one of our three vector opfamilies (e.g. the
    /// user fell back to the default `anyelement_bm25_ops`).
    pub unsafe fn from_index_attr(indexrel: pg_sys::Relation, attno: usize) -> Option<Self> {
        if indexrel.is_null() {
            return None;
        }
        let n = (*indexrel)
            .rd_att
            .as_ref()
            .map(|t| t.natts as usize)
            .unwrap_or(0);
        if attno >= n {
            return None;
        }
        let rd_opfamily = (*indexrel).rd_opfamily;
        if rd_opfamily.is_null() {
            return None;
        }
        let opfamily_oid = rd_opfamily.add(attno).read();
        let name = lookup_opfamily_name(opfamily_oid)?;
        Self::from_opfamily_name(&name)
    }
}

impl From<TantivyMetric> for VectorMetric {
    fn from(m: TantivyMetric) -> Self {
        match m {
            TantivyMetric::L2 => Self::L2,
            TantivyMetric::Cosine => Self::Cosine,
            TantivyMetric::Dot => Self::InnerProduct,
        }
    }
}

impl From<VectorMetric> for TantivyMetric {
    fn from(m: VectorMetric) -> Self {
        match m {
            VectorMetric::L2 => TantivyMetric::L2,
            VectorMetric::Cosine => TantivyMetric::Cosine,
            VectorMetric::InnerProduct => TantivyMetric::Dot,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::VectorMetric;

    #[test]
    fn distance_from_score_matches_each_metric() {
        assert_eq!(VectorMetric::L2.distance_from_score(-9.0), 3.0);
        assert_eq!(
            VectorMetric::L2.distance_from_score(1e-7),
            0.0,
            "clamped at zero"
        );
        assert_eq!(VectorMetric::Cosine.distance_from_score(0.25), 0.75);
        assert_eq!(VectorMetric::Cosine.distance_from_score(1.0000001), 0.0);
        assert_eq!(VectorMetric::Cosine.distance_from_score(-1.5), 2.0);
        assert_eq!(VectorMetric::InnerProduct.distance_from_score(2.5), -2.5);
        for metric in [
            VectorMetric::L2,
            VectorMetric::Cosine,
            VectorMetric::InnerProduct,
        ] {
            assert!(metric.distance_from_score(f32::NAN).is_nan());
            let (near, far) = (
                metric.distance_from_score(-0.5),
                metric.distance_from_score(-0.75),
            );
            assert!(near < far, "{metric:?} decreases in the score");
        }
    }
}
