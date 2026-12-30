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

//! Skips segments whose `.stats` prove that no row can pass the current dynamic filters.
//!
//! Backed by DataFusion's [`PruningPredicate`], modeled on `RowGroupPruner` in
//! `datafusion/datasource-parquet/src/push_decoder.rs`: this module only supplies segment
//! statistics through [`PruningStatistics`].

use std::cell::RefCell;
use std::collections::HashSet;
use std::sync::Arc;

use datafusion::arrow::array::{ArrayRef, BooleanArray, UInt64Array};
use datafusion::arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use datafusion::common::tree_node::{TreeNode, TreeNodeRecursion};
use datafusion::common::{Column, ScalarValue};
use datafusion::physical_expr::expressions::DynamicFilterPhysicalExpr;
use datafusion::physical_expr::utils::conjunction;
use datafusion::physical_expr::{DynamicFilterTracking, PhysicalExpr};
use datafusion::physical_expr_common::physical_expr::snapshot_physical_expr;
use datafusion::physical_optimizer::pruning::{
    MAX_IN_LIST_SIZE, PruningPredicate, PruningPredicateBuilder, PruningStatistics,
};
use datafusion::physical_plan::expressions::InListExpr;
use tantivy::SegmentOrdinal;

use crate::api::FieldName;
use crate::index::fast_fields_helper::{FieldCardinality, WhichFastField};
use crate::index::reader::index::SearchIndexReader;
use crate::postgres::pdb_owned_value::{PdbOwnedValue, PdbOwnedValueScalarExt};
use crate::schema::SearchField;

/// Producers must only tighten their filters during an execution: callers drop a rejected
/// segment for good, so a filter that loosened afterwards would lose rows. Unsupported
/// expressions, columns and values keep the segment; the row filters stay exact.
///
/// Holds no segment history: callers discard rejected segments and count skips.
pub struct DynamicSegmentPruner {
    /// AND of the original `DynamicFilterPhysicalExpr` sources, taken before
    /// `try_dynamic_filter_pushdown` rewrites the pushed copies to `lit(true)`.
    predicate: Arc<dyn PhysicalExpr>,
    /// Eager view of the scan schema, so deferred columns carry their decoded type.
    schema: SchemaRef,
    /// Index-aligned with `schema`: the indexed field whose `.stats` bound the column, if any.
    search_fields: Vec<Option<SearchField>>,
    tracking: DynamicFilterTracking,
    needs_initial_build: bool,
    /// Snapshot of the filters as of the last build. `None` keeps every segment.
    pruning_predicate: Option<Arc<PruningPredicate>>,
}

impl DynamicSegmentPruner {
    /// `fields` is the scan's `which_fast_fields`, index-aligned with `schema`.
    pub fn new(
        filters: &[Arc<dyn PhysicalExpr>],
        schema: &Schema,
        fields: &[WhichFastField],
        reader: &SearchIndexReader,
    ) -> Option<Self> {
        let sources: Vec<_> = filters
            .iter()
            .filter(|filter| filter.downcast_ref::<DynamicFilterPhysicalExpr>().is_some())
            .cloned()
            .collect();
        if sources.is_empty() || !crate::gucs::enable_segment_pruning() {
            return None;
        }
        let predicate = conjunction(sources);
        Some(Self {
            tracking: DynamicFilterTracking::classify(&predicate),
            predicate,
            schema: eager_schema(schema, fields),
            search_fields: fields
                .iter()
                .map(|field| stats_field(field, reader))
                .collect(),
            needs_initial_build: true,
            pruning_predicate: None,
        })
    }

    /// Rebuilds the snapshot on the first call or after a filter changed. Returns whether it
    /// rebuilt, so a caller knows to re-check the segment it is reading.
    pub fn refresh(&mut self) -> bool {
        let changed = self
            .tracking
            .watcher()
            .is_some_and(|tracker| tracker.changed());
        if !self.needs_initial_build && !changed {
            return false;
        }
        self.needs_initial_build = false;
        // Snapshot once, so the `IN` list cap is chosen for the filters that are built.
        self.pruning_predicate = snapshot_physical_expr(Arc::clone(&self.predicate))
            .ok()
            .and_then(|snapshot| {
                PruningPredicateBuilder::new()
                    .with_file_schema(Arc::clone(&self.schema))
                    .with_max_in_list_size(max_in_list_size(&snapshot, &self.schema))
                    .build(snapshot)
            });
        true
    }

    /// False proves that no row of `segment` can pass the filters of the last [`Self::refresh`].
    pub fn can_match(&self, reader: &SearchIndexReader, segment: SegmentOrdinal) -> bool {
        self.prune(reader, &[segment])
            .first()
            .copied()
            .unwrap_or(true)
    }

    /// [`Self::can_match`] for each of `segments`, evaluated as one batch.
    pub fn prune(&self, reader: &SearchIndexReader, segments: &[SegmentOrdinal]) -> Vec<bool> {
        self.pruning_predicate
            .as_ref()
            .and_then(|predicate| {
                predicate
                    .prune(&SegmentStatistics {
                        reader,
                        segments,
                        schema: &self.schema,
                        search_fields: &self.search_fields,
                        bounds: RefCell::default(),
                    })
                    .ok()
            })
            .unwrap_or_else(|| vec![true; segments.len()])
    }
}

/// Only a real scalar column has `.stats`. A synthetic column (a deferred ctid, a match tag, ...)
/// may share its name with an indexed column, so it must not be looked up by name.
fn stats_field(field: &WhichFastField, reader: &SearchIndexReader) -> Option<SearchField> {
    let WhichFastField::Named {
        name,
        cardinality: FieldCardinality::Scalar,
        ..
    } = field
    else {
        return None;
    };
    if FieldName::from(name.as_str()).path().is_some() {
        return None;
    }
    reader
        .schema()
        .search_field(name)
        .filter(SearchField::stats_order_matches_values)
}

fn eager_schema(schema: &Schema, fields: &[WhichFastField]) -> SchemaRef {
    Arc::new(Schema::new(
        schema
            .fields()
            .iter()
            .enumerate()
            .map(|(index, field)| match fields.get(index) {
                Some(which) => {
                    Field::clone(field).with_data_type(which.to_eager().arrow_data_type())
                }
                None => Field::clone(field),
            })
            .collect::<Vec<_>>(),
    ))
}

/// The fork rewrites long `IN` lists compactly only for integer, decimal, temporal, string and
/// binary columns; on any other column a long list expands to one check per value. Keep
/// DataFusion's default cap when such a list is present, and lift it otherwise.
///
/// `snapshot` must hold no dynamic filters: their current expressions are not visited.
fn max_in_list_size(snapshot: &Arc<dyn PhysicalExpr>, schema: &Schema) -> usize {
    let mut expands = false;
    let _ = snapshot.apply(|expr| {
        if let Some(in_list) = expr.downcast_ref::<InListExpr>()
            && in_list.list().len() > MAX_IN_LIST_SIZE
        {
            if in_list
                .expr()
                .data_type(schema)
                .is_ok_and(|t| compact_in_list(&t))
            {
                return Ok(TreeNodeRecursion::Jump);
            }
            expands = true;
            return Ok(TreeNodeRecursion::Stop);
        }
        Ok(TreeNodeRecursion::Continue)
    });
    if expands {
        MAX_IN_LIST_SIZE
    } else {
        usize::MAX
    }
}

fn compact_in_list(data_type: &DataType) -> bool {
    use DataType::*;
    let data_type = match data_type {
        Dictionary(_, value) => value.as_ref(),
        other => other,
    };
    data_type.is_string()
        || matches!(
            data_type,
            Int8 | Int16
                | Int32
                | Int64
                | UInt8
                | UInt16
                | UInt32
                | UInt64
                | Decimal32(..)
                | Decimal64(..)
                | Decimal128(..)
                | Decimal256(..)
                | Date32
                | Date64
                | Time32(_)
                | Time64(_)
                | Timestamp(..)
                | Duration(_)
                | Binary
                | LargeBinary
                | BinaryView
        )
}

/// One segment's bounds for one column, in the column's Arrow type.
struct Bounds {
    min: ScalarValue,
    max: ScalarValue,
    nullable: bool,
}

/// One column's bounds, one entry per segment.
type ColumnBounds = Arc<[Option<Bounds>]>;

/// `.stats` of a set of segments, one container per segment.
struct SegmentStatistics<'a> {
    reader: &'a SearchIndexReader,
    segments: &'a [SegmentOrdinal],
    schema: &'a Schema,
    search_fields: &'a [Option<SearchField>],
    /// Decoded once per column: `min_values`, `max_values` and `null_counts` share it.
    bounds: RefCell<Vec<(usize, ColumnBounds)>>,
}

impl SegmentStatistics<'_> {
    fn bounds(&self, column: &Column) -> Option<(&Field, ColumnBounds)> {
        let index = self.schema.index_of(&column.name).ok()?;
        let field = self.schema.field(index);
        if let Some((_, bounds)) = self.bounds.borrow().iter().find(|(i, _)| *i == index) {
            return Some((field, Arc::clone(bounds)));
        }
        let search_field = self.search_fields.get(index)?.as_ref()?;
        let bounds: ColumnBounds = self
            .segments
            .iter()
            .map(|segment| segment_bounds(self.reader, *segment, field, search_field))
            .collect();
        self.bounds.borrow_mut().push((index, Arc::clone(&bounds)));
        Some((field, bounds))
    }

    fn values(&self, column: &Column, pick: fn(&Bounds) -> &ScalarValue) -> Option<ArrayRef> {
        let (field, bounds) = self.bounds(column)?;
        let null = ScalarValue::try_from(field.data_type()).ok()?;
        ScalarValue::iter_to_array(
            bounds
                .iter()
                .map(|b| b.as_ref().map_or_else(|| null.clone(), |b| pick(b).clone())),
        )
        .ok()
    }
}

fn segment_bounds(
    reader: &SearchIndexReader,
    segment: SegmentOrdinal,
    field: &Field,
    search_field: &SearchField,
) -> Option<Bounds> {
    let stats = reader
        .segment_stats_snapshot()
        .empirical(segment as usize, search_field)?;
    Some(Bounds {
        min: bound(&stats.min, field.data_type(), false)?,
        max: bound(&stats.max, field.data_type(), true)?,
        nullable: stats.nullable,
    })
}

/// NaN decides nothing. A zero bound widens to cover both signed zeros, which SQL treats as
/// equal but Arrow's total order does not.
fn bound(value: &PdbOwnedValue, data_type: &DataType, upper: bool) -> Option<ScalarValue> {
    let zero = if upper { 0.0 } else { -0.0 };
    match value.to_scalar(data_type)? {
        ScalarValue::Float64(Some(v)) if v.is_nan() => None,
        ScalarValue::Float32(Some(v)) if v.is_nan() => None,
        ScalarValue::Float64(Some(0.0)) => Some(ScalarValue::Float64(Some(zero))),
        ScalarValue::Float32(Some(0.0)) => Some(ScalarValue::Float32(Some(zero as f32))),
        other => Some(other),
    }
}

impl PruningStatistics for SegmentStatistics<'_> {
    fn min_values(&self, column: &Column) -> Option<ArrayRef> {
        self.values(column, |b| &b.min)
    }

    fn max_values(&self, column: &Column) -> Option<ArrayRef> {
        self.values(column, |b| &b.max)
    }

    fn num_containers(&self) -> usize {
        self.segments.len()
    }

    /// `.stats` records only whether a column may hold NULLs: 0 when it cannot, unknown otherwise.
    fn null_counts(&self, column: &Column) -> Option<ArrayRef> {
        let (_, bounds) = self.bounds(column)?;
        Some(Arc::new(UInt64Array::from_iter(
            bounds
                .iter()
                .map(|b| b.as_ref().filter(|b| !b.nullable).map(|_| 0)),
        )))
    }

    fn row_counts(&self) -> Option<ArrayRef> {
        None
    }

    fn contained(&self, _: &Column, _: &HashSet<ScalarValue>) -> Option<BooleanArray> {
        None
    }
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use datafusion::logical_expr::Operator;
    use datafusion::physical_expr::expressions::{BinaryExpr, Column, lit};
    use pgrx::prelude::*;

    use super::*;
    use crate::index::mvcc::MvccSatisfies;
    use crate::postgres::rel::PgSearchRelation;
    use crate::query::SearchQueryInput;
    use crate::schema::SearchFieldType;

    /// A synthetic column must not be bounded by an indexed column of the same name.
    #[pg_test]
    fn synthetic_column_ignores_same_named_index_column() {
        Spi::run(
            "CREATE TABLE dsp_synthetic (id bigint, ctid_0 bigint);
             INSERT INTO dsp_synthetic SELECT g, g FROM generate_series(1, 10) g;
             CREATE INDEX dsp_synthetic_idx ON dsp_synthetic USING paradedb (id, ctid_0);",
        )
        .unwrap();
        let index_oid = Spi::get_one::<pg_sys::Oid>("SELECT 'dsp_synthetic_idx'::regclass::oid")
            .unwrap()
            .unwrap();
        let reader = SearchIndexReader::open(
            &PgSearchRelation::open(index_oid),
            Arc::new(SearchQueryInput::All),
            false,
            MvccSatisfies::Snapshot,
        )
        .unwrap();

        let keeps_every_segment = |field: WhichFastField, value: ScalarValue| {
            let schema = Schema::new(vec![Field::new("ctid_0", field.arrow_data_type(), true)]);
            let column: Arc<dyn PhysicalExpr> = Arc::new(Column::new("ctid_0", 0));
            let filter: Arc<dyn PhysicalExpr> = Arc::new(DynamicFilterPhysicalExpr::new(
                vec![Arc::clone(&column)],
                Arc::new(BinaryExpr::new(column, Operator::Gt, lit(value))),
            ));
            let mut pruner =
                DynamicSegmentPruner::new(&[filter], &schema, &[field], &reader).unwrap();
            pruner.refresh();
            let segments: Vec<_> = (0..reader.segment_readers().len() as SegmentOrdinal).collect();
            assert!(!segments.is_empty());
            pruner
                .prune(&reader, &segments)
                .into_iter()
                .all(|keep| keep)
        };

        assert!(!keeps_every_segment(
            WhichFastField::eager_scalar("ctid_0", SearchFieldType::I64(pg_sys::INT8OID)),
            ScalarValue::Int64(Some(1000)),
        ));
        assert!(keeps_every_segment(
            WhichFastField::DeferredCtid("ctid_0".into()),
            ScalarValue::UInt64(Some(1000)),
        ));
    }
}
