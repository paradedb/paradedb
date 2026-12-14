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

//! Pieces shared by the two halves of a deferred column lookup.
//!
//! A deferred string/bytes column moves through three states: a packed doc address
//! (State 0), a term ordinal in one segment's dictionary (State 1), and the decoded
//! `Utf8View` / `BinaryView` / `FixedSizeBinary` value. `TantivyFetchExec` takes State 0 to
//! State 1 and `TantivyDecodeExec` takes State 1 to the value. The two run as separate nodes because
//! a fast-field fetch wants doc order while a dictionary decode is random access either
//! way, so a planner can place each where it costs least. A list column skips State 1: one
//! row of it holds many terms, so `TantivyDecodeExec` reads it from its doc address.

use std::sync::Arc;

use crate::api::{HashMap, HashSet};
use crate::index::fast_fields_helper::{
    CanonicalColumn, FFHelper, FFIndex, FieldCardinality, TermKind, WhichFastField,
};
use crate::index::mvcc::MvccSatisfies;
use crate::index::reader::index::SearchIndexReader;
use crate::postgres::rel::PgSearchRelation;
use crate::query::SearchQueryInput;
use crate::scan::late_materialization::DeferredLookupRebuild;

use arrow_schema::{DataType, SchemaRef};
use datafusion::common::{DataFusionError, Result};
use datafusion::physical_expr::expressions::Column;
use datafusion::physical_expr::{
    EquivalenceProperties, LexOrdering, PhysicalExpr, PhysicalSortExpr,
};
use datafusion::physical_plan::ExecutionPlan;

/// Where inside an input batch column a deferred `UInt64` array sits.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    Hash,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    serde::Serialize,
    serde::Deserialize,
)]
pub enum DecodeTarget {
    /// A top-level column in the `RecordBatch`.
    #[default]
    Column,
    /// Field `usize` of the inner `StructArray` of a `List<Struct<...>>` column
    /// (used to decode deferred payload / ordering slots inside `topk_as_agg` state).
    ListStructField(usize),
}

/// Tracks a deferred column inside DataFusion's physical execution plan.
///
/// Unlike the logical `DeferredField` which uses the base column's string name, this struct
/// identifies the column strictly by its `usize` index within the physical `RecordBatch`.
/// This is necessary because DataFusion physical schemas (`arrow_schema::Schema`) drop
/// all relation qualifiers and names are no longer used for strict identity.
///
/// The `display_name` is preserved purely for `EXPLAIN` rendering and debugging; it should
/// never be used for matching columns in the physical plan.
#[derive(
    Clone, Debug, Hash, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub struct PhysicalDeferredField {
    /// The positional index of the column in the physical Arrow schema
    pub col_idx: usize,
    /// Where inside `col_idx` the deferred `UInt64` array lives.
    #[serde(default)]
    pub target: DecodeTarget,
    /// A human-readable name used purely for `EXPLAIN` formatting
    pub display_name: String,
    pub terms: TermKind,
    /// See [`DeferredField`].
    ///
    /// [`DeferredField`]: crate::scan::late_materialization::DeferredField
    pub cardinality: FieldCardinality,
    pub canonical: CanonicalColumn,
    /// The range table index of the scan this column comes from. See [`DeferredField`].
    ///
    /// [`DeferredField`]: crate::scan::late_materialization::DeferredField
    pub heap_rti: u32,
    #[serde(default)]
    pub rebuild: Option<DeferredLookupRebuild>,
}

impl PhysicalDeferredField {
    pub fn output_data_type(&self) -> DataType {
        decoded_data_type(self.terms, self.cardinality)
    }
}

/// The type a deferred column decodes to. The logical plan's view of a decoded column and
/// the decode node's output both read it here, because DataFusion requires an extension
/// node's physical schema to match its logical one, and a list type includes its item field.
pub fn decoded_data_type(terms: TermKind, cardinality: FieldCardinality) -> DataType {
    cardinality.wrap(terms.data_type())
}

/// The fast-field helper that reads a deferred column's index.
pub fn ffhelper_for<'a>(
    ffhelpers: &'a HashMap<u32, Arc<FFHelper>>,
    field: &PhysicalDeferredField,
) -> Result<&'a Arc<FFHelper>> {
    ffhelpers.get(&field.canonical.indexrelid).ok_or_else(|| {
        DataFusionError::Execution(format!(
            "missing FFHelper for relation ID {}",
            field.canonical.indexrelid
        ))
    })
}

/// Which snapshot a rebuilt fast-field reader reads. Both decode paths reach the same segments
/// in the same order the addresses were packed against, they just resolve the set differently.
#[derive(Clone, Copy)]
pub struct LookupRebuildContext {
    pub parallel_state: Option<*mut crate::postgres::ParallelScanState>,
}

pub fn rebuild_mvcc(
    context: LookupRebuildContext,
    rebuild: &DeferredLookupRebuild,
) -> Result<MvccSatisfies> {
    if let Some(source_idx) = rebuild.source_idx {
        let ps = context.parallel_state.ok_or_else(|| {
            DataFusionError::Internal(
                "ffhelper rebuild: parallel scan requires a ParallelScanState".into(),
            )
        })?;
        Ok(MvccSatisfies::ParallelWorker(unsafe {
            (*ps).segment_view_for_source(source_idx)
        }))
    } else {
        Ok(MvccSatisfies::Snapshot)
    }
}

/// Open a fast-field helper for `indexrelid` with each rebuild entry laid out at its original
/// `ff_index` (`Junk` fills the gaps), over the segment view `mvcc` picks.
pub fn open_rebuilt_ffhelper(
    indexrelid: u32,
    entries: &[(usize, &DeferredLookupRebuild)],
    mvcc: MvccSatisfies,
) -> Result<Arc<FFHelper>> {
    let index_rel = PgSearchRelation::open(pgrx::pg_sys::Oid::from(indexrelid));
    let reader = SearchIndexReader::open_with_context(
        &index_rel,
        Arc::new(SearchQueryInput::All),
        /* need_scores */ false,
        mvcc,
        None,
        None,
        /* needs_tokenizer_manager */ false,
        None,
    )
    .map_err(|e| DataFusionError::Internal(format!("ffhelper rebuild: open reader: {e}")))?;

    Ok(Arc::new(
        FFHelper::with_fields(&reader, &[]).with_more_fields(&rebuilt_columns(entries)),
    ))
}

/// Each rebuild entry as the fast field it lays out, at its `ff_index`.
fn rebuilt_columns(entries: &[(usize, &DeferredLookupRebuild)]) -> Vec<(FFIndex, WhichFastField)> {
    entries
        .iter()
        .map(|(ff_index, rb)| {
            (
                *ff_index,
                WhichFastField::eager_scalar(rb.field_name.clone(), rb.field_type),
            )
        })
        .collect()
}

/// Rebuild the fast-field readers for deferred columns whose scan lives in a different plan
/// fragment (a lookup above a network shuffle finds no scan in its decoded subtree). The
/// `context` picks how the segment set is resolved; either way the reader's segment ordering
/// matches the ordering the addresses were packed against.
pub fn rebuild_missing_ffhelpers(
    deferred_fields: &[PhysicalDeferredField],
    ffhelpers: &mut HashMap<u32, Arc<FFHelper>>,
    context: LookupRebuildContext,
) -> Result<()> {
    // Ordinal-typed columns keep a scan's helper when one decoded in this fragment (its layout
    // lines up by construction); they rebuild on a worker whose fragment has that scan behind
    // a network boundary. A helper a fetch below already rebuilt lays out only the columns the
    // fetch reads (never a list), so a column it lacks is added to it.
    let mut rebuild_indexes: HashSet<u32> = Default::default();
    for f in deferred_fields {
        if f.rebuild.is_none() {
            continue;
        }
        let has_column = ffhelpers
            .get(&f.canonical.indexrelid)
            .is_some_and(|helper| helper.lays_out(f.canonical.ff_index));
        if !has_column {
            rebuild_indexes.insert(f.canonical.indexrelid);
        }
    }

    // Group by index so two columns of the same index share one reader, and lay out every
    // rebuildable column of a rebuilding index, not just the ones that triggered it: the
    // rebuilt helper replaces the map entry, so it has to serve all of them.
    let mut per_index: HashMap<u32, Vec<&PhysicalDeferredField>> = HashMap::default();
    for f in deferred_fields {
        if f.rebuild.is_some() && rebuild_indexes.contains(&f.canonical.indexrelid) {
            per_index.entry(f.canonical.indexrelid).or_default().push(f);
        }
    }

    for (indexrelid, fields) in per_index {
        // Multiple decode targets (e.g. a topk_as_agg payload slot and ordering slot for the
        // same column) can reference the same fast-field index; lay out each ff_index once.
        let mut seen_ff: HashSet<usize> = HashSet::default();
        let entries: Vec<(usize, &DeferredLookupRebuild)> = fields
            .iter()
            .filter(|f| seen_ff.insert(f.canonical.ff_index))
            .map(|f| (f.canonical.ff_index, f.rebuild.as_ref().unwrap()))
            .collect();
        // A helper already open for the index is widened over its own reader rather than
        // replaced by a second open: the columns the nodes below read stay laid out, and the
        // segment ordering is the one the addresses were packed against.
        let helper = match ffhelpers.get(&indexrelid) {
            Some(existing) => Arc::new(existing.with_more_fields(&rebuilt_columns(&entries))),
            None => {
                let mvcc = rebuild_mvcc(context, fields[0].rebuild.as_ref().unwrap())?;
                open_rebuilt_ffhelper(indexrelid, &entries, mvcc)?
            }
        };
        ffhelpers.insert(indexrelid, helper);
    }
    Ok(())
}

/// Carries the input's orderings onto `output_schema` for a node that keeps row order and
/// only changes column types, so DataFusion does not add a sort above it.
///
/// The result has no equivalence classes, so each ordering is carried under every name the
/// input's classes give its columns. Otherwise an ordering kept only as `a` is lost when a
/// projection above keeps `b`, an equal column of the input, and drops `a` (#7994). Every
/// ordering of the input is carried, not only the concatenation `output_ordering()` returns:
/// a node above copies them all in turn.
pub fn preserved_ordering(
    input: &Arc<dyn ExecutionPlan>,
    output_schema: SchemaRef,
) -> EquivalenceProperties {
    use datafusion::common::tree_node::{TreeNode, TreeNodeRecursion};

    let input_schema = input.schema();
    let input_eq = input.properties().equivalence_properties();
    let same_type = |index: usize| {
        index < output_schema.fields().len()
            && index < input_schema.fields().len()
            && output_schema.field(index).data_type() == input_schema.field(index).data_type()
    };

    // The expression a sort keeps on the output, if any.
    let carry = |sort_expr: &PhysicalSortExpr| -> Option<PhysicalSortExpr> {
        if let Some(col) = sort_expr.expr.downcast_ref::<Column>() {
            if col.index() >= output_schema.fields().len() {
                return None;
            }
            return Some(PhysicalSortExpr {
                expr: Arc::new(Column::new(col.name(), col.index())) as Arc<dyn PhysicalExpr>,
                options: sort_expr.options,
            });
        }
        // For composite sort expressions (such as `score_a + score_b` from
        // `RankJoinExec`), preserve the expression when every referenced column
        // remains in bounds and keeps the same `DataType` in `output_schema`.
        let mut valid = true;
        let _ = sort_expr.expr.apply(|node| {
            if let Some(col) = node.downcast_ref::<Column>()
                && !same_type(col.index())
            {
                valid = false;
                return Ok(TreeNodeRecursion::Stop);
            }
            Ok(TreeNodeRecursion::Continue)
        });
        valid.then(|| sort_expr.clone())
    };

    // `carried` and the columns the input knows to be equal to it, each one a sort the
    // output can be said to follow at that position.
    let alternatives = |original: &PhysicalSortExpr, carried: PhysicalSortExpr| {
        let mut slot = vec![carried];
        if let Some(class) = input_eq.eq_group().get_equivalence_class(&original.expr) {
            for member in class.iter() {
                if let Some(col) = member.downcast_ref::<Column>()
                    && same_type(col.index())
                    && slot.iter().all(|s| s.expr.as_ref() != member.as_ref())
                {
                    slot.push(PhysicalSortExpr {
                        expr: Arc::new(Column::new(col.name(), col.index()))
                            as Arc<dyn PhysicalExpr>,
                        options: original.options,
                    });
                }
            }
        }
        slot
    };

    let mut eq_props = EquivalenceProperties::new(output_schema.clone());
    let mut orderings: Vec<Vec<PhysicalSortExpr>> = Vec::new();
    for input_ordering in input_eq.oeq_class().iter() {
        // A prefix of an ordering is an ordering, so stop at the first sort the output
        // cannot keep rather than dropping the whole ordering.
        let slots: Vec<Vec<PhysicalSortExpr>> = input_ordering
            .iter()
            .map_while(|sort_expr| carry(sort_expr).map(|kept| alternatives(sort_expr, kept)))
            .collect();
        let mut variants: Vec<Vec<PhysicalSortExpr>> = vec![Vec::new()];
        for slot in &slots {
            variants = variants
                .iter()
                .flat_map(|prefix| {
                    slot.iter().map(move |choice| {
                        let mut ordering = prefix.clone();
                        ordering.push(choice.clone());
                        ordering
                    })
                })
                .take(MAX_PRESERVED_ORDERING_VARIANTS)
                .collect();
        }
        orderings.extend(variants);
    }
    for ordering in orderings {
        if let Some(lex) = LexOrdering::new(ordering) {
            eq_props.add_ordering(lex);
        }
    }
    eq_props
}

/// Upper bound on the orderings `preserved_ordering` carries for one input ordering.
const MAX_PRESERVED_ORDERING_VARIANTS: usize = 16;

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use super::*;
    use arrow_array::{Array, ListArray, StringViewArray};
    use pgrx::prelude::*;

    /// A fetch below a decode rebuilds its helper for the columns it fetches, and a list is
    /// never one of them. A decode that also reads a list must not take that helper as it is,
    /// or the list reads as a column the segment does not have and every row comes back NULL.
    /// Nor may it reopen the index for its own columns alone: that drops the fetch's column
    /// from the helper the nodes above collect, and opens a second reader for one index.
    #[pg_test]
    fn a_reused_helper_that_misses_a_column_is_widened() {
        Spi::run(
            "CREATE TABLE lookup_rebuild (id bigint PRIMARY KEY, title text, tags text[]);
             CREATE INDEX lookup_rebuild_idx ON lookup_rebuild
             USING paradedb (id, (title::pdb.literal), (tags::pdb.literal));
             SET paradedb.global_mutable_segment_rows = 0;
             INSERT INTO lookup_rebuild VALUES (1, 'a', ARRAY['x', 'y']);
             RESET paradedb.global_mutable_segment_rows;",
        )
        .unwrap();
        let index_rel = crate::index::reader::index::test_support::open_index("lookup_rebuild_idx");
        let indexrelid = index_rel.oid().to_u32();
        let schema = index_rel.schema().unwrap();
        let field = |ff_index: usize, name: &str, cardinality| PhysicalDeferredField {
            col_idx: ff_index,
            target: DecodeTarget::Column,
            display_name: name.into(),
            terms: TermKind::Str,
            cardinality,
            canonical: CanonicalColumn {
                indexrelid,
                ff_index,
            },
            heap_rti: 1,
            rebuild: Some(DeferredLookupRebuild {
                field_name: name.into(),
                field_type: schema.search_field(name).unwrap().field_type(),
                source_idx: None,
            }),
        };
        let title = field(1, "title", FieldCardinality::Scalar);
        let tags = field(2, "tags", FieldCardinality::List);
        let context = LookupRebuildContext {
            parallel_state: None,
        };

        let mut ffhelpers = HashMap::default();
        rebuild_missing_ffhelpers(std::slice::from_ref(&title), &mut ffhelpers, context).unwrap();
        let fetch_helper = Arc::clone(&ffhelpers[&indexrelid]);
        assert!(fetch_helper.lays_out(1) && !fetch_helper.lays_out(2));

        // The decode names only the list; the fetch's column stays, over the fetch's reader.
        rebuild_missing_ffhelpers(std::slice::from_ref(&tags), &mut ffhelpers, context).unwrap();
        let decode_helper = &ffhelpers[&indexrelid];
        assert!(decode_helper.lays_out(1) && decode_helper.lays_out(2));
        assert!(!Arc::ptr_eq(decode_helper, &fetch_helper));
        assert!(decode_helper.shares_reader_with(&fetch_helper));

        let lists = decode_helper
            .list_values(0, 2, &[0])
            .unwrap()
            .expect("the segment has the column");
        let list = lists.as_any().downcast_ref::<ListArray>().unwrap();
        let terms = list.value(0);
        let terms = terms.as_any().downcast_ref::<StringViewArray>().unwrap();
        assert_eq!(terms.iter().flatten().collect::<Vec<_>>(), ["x", "y"]);
    }
}
