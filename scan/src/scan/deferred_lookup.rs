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
use crate::index::mvcc::{MvccSatisfies, SegmentView, SegmentViewEntry};
use crate::index::reader::index::SearchIndexReader;
use crate::postgres::rel::PgSearchRelation;
use crate::query::SearchQueryInput;
use crate::scan::late_materialization::DeferredLookupRebuild;

use arrow_schema::{DataType, SchemaRef};
use datafusion::common::{DataFusionError, Result};
use datafusion::physical_expr::equivalence::EquivalenceGroup;
use datafusion::physical_expr::expressions::Column;
use datafusion::physical_expr::{EquivalenceProperties, LexOrdering, PhysicalSortExpr};
use datafusion::physical_plan::{ExecutionPlan, ExecutionPlanProperties};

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

/// How a rebuilt fast-field or scan relation is opened on the executing backend.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RelationOpenMode {
    /// Local backend or Postgres parallel worker that already holds a relation lock from the query.
    LocalOpen,
    /// Persistent remote worker in an independent transaction that must acquire `AccessShareLock`.
    RemoteAccessShareLock,
}

impl RelationOpenMode {
    pub fn open_relation(self, oid: pgrx::pg_sys::Oid) -> PgSearchRelation {
        match self {
            Self::LocalOpen => PgSearchRelation::open(oid),
            Self::RemoteAccessShareLock => PgSearchRelation::with_lock(
                oid,
                pgrx::pg_sys::AccessShareLock as pgrx::pg_sys::LOCKMODE,
            ),
        }
    }
}

/// Source of segment views passed from the physical plan codec into deferred lookup nodes on decode.
#[derive(Clone, Copy)]
pub enum LookupDecodeSource<'a> {
    /// Local DSM parallel scan (or serial/standalone fallback when `None`).
    LocalDsm(Option<*mut crate::postgres::ParallelScanState>),
    /// Coordinator `worker-0` in remote TCP mode: opens locally with full segment views
    /// (including mutable segments) via `MvccSatisfies::ParallelWorker`.
    CoordinatorLocal(&'a [SegmentView]),
    /// Remote TCP worker: opens with `AccessShareLock` and `MvccSatisfies::RemoteWorker`
    /// using wire-carried immutable-only segment views from the node's dispatch payload.
    RemoteWorker,
}

/// Collects the immutable-only wire segment views required by `fields` from `remote_source_views`.
/// Returns an empty vector when `remote_source_views` is empty (local DSM MPP mode).
pub fn wire_views_for_fields(
    fields: &[PhysicalDeferredField],
    remote_source_views: &[SegmentView],
) -> Vec<(usize, Vec<SegmentViewEntry>)> {
    if remote_source_views.is_empty() {
        return Vec::new();
    }
    let mut seen = HashSet::default();
    let mut views = Vec::new();
    for field in fields {
        let Some(source_idx) = field.rebuild.as_ref().and_then(|rb| rb.source_idx) else {
            continue;
        };
        if seen.insert(source_idx) {
            let view = &remote_source_views[source_idx % remote_source_views.len()];
            views.push((source_idx, view.entries().to_vec()));
        }
    }
    views
}

/// Which snapshot a rebuilt fast-field reader reads. All decode paths reach the same segments
/// in the same order the addresses were packed against, they just resolve the set differently.
#[derive(Clone, Copy)]
pub enum LookupRebuildContext<'a> {
    LocalDsm {
        parallel_state: Option<*mut crate::postgres::ParallelScanState>,
    },
    CoordinatorLocal {
        source_views: &'a [SegmentView],
    },
    RemoteWorker {
        wire_views: &'a [(usize, Vec<SegmentViewEntry>)],
    },
}

impl<'a> LookupRebuildContext<'a> {
    pub fn from_decode_source(
        source: LookupDecodeSource<'a>,
        wire_views: &'a [(usize, Vec<SegmentViewEntry>)],
    ) -> Self {
        match source {
            LookupDecodeSource::LocalDsm(parallel_state) => Self::LocalDsm { parallel_state },
            LookupDecodeSource::CoordinatorLocal(source_views) => {
                Self::CoordinatorLocal { source_views }
            }
            LookupDecodeSource::RemoteWorker => Self::RemoteWorker { wire_views },
        }
    }

    pub fn open_mode(self) -> RelationOpenMode {
        match self {
            Self::LocalDsm { .. } | Self::CoordinatorLocal { .. } => RelationOpenMode::LocalOpen,
            Self::RemoteWorker { .. } => RelationOpenMode::RemoteAccessShareLock,
        }
    }
}

pub fn rebuild_mvcc(
    context: LookupRebuildContext<'_>,
    rebuild: &DeferredLookupRebuild,
) -> Result<MvccSatisfies> {
    match (context, rebuild.source_idx) {
        (LookupRebuildContext::LocalDsm { parallel_state }, Some(source_idx)) => {
            let ps = parallel_state.ok_or_else(|| {
                DataFusionError::Internal(
                    "ffhelper rebuild: parallel scan requires a ParallelScanState".into(),
                )
            })?;
            Ok(MvccSatisfies::ParallelWorker(unsafe {
                (*ps).segment_view_for_source(source_idx)
            }))
        }
        (LookupRebuildContext::CoordinatorLocal { source_views }, Some(source_idx)) => {
            if source_views.is_empty() {
                return Err(DataFusionError::Internal(
                    "ffhelper rebuild: coordinator decode has no source segment views".into(),
                ));
            }
            let view = &source_views[source_idx % source_views.len()];
            Ok(MvccSatisfies::ParallelWorker(view.clone()))
        }
        (LookupRebuildContext::RemoteWorker { wire_views }, Some(source_idx)) => {
            let (_, entries) = wire_views
                .iter()
                .find(|(idx, _)| *idx == source_idx)
                .ok_or_else(|| {
                    DataFusionError::Internal(format!(
                        "ffhelper rebuild: remote dispatch payload missing segment view for source {source_idx}"
                    ))
                })?;
            Ok(MvccSatisfies::RemoteWorker(SegmentView::new(
                entries.clone(),
            )))
        }
        (LookupRebuildContext::RemoteWorker { .. }, None) => Err(DataFusionError::Internal(
            "ffhelper rebuild: remote worker requires an explicit source_idx segment view".into(),
        )),
        (_, None) => Ok(MvccSatisfies::Snapshot),
    }
}

/// Open a fast-field helper for `indexrelid` with each rebuild entry laid out at its original
/// `ff_index` (`Junk` fills the gaps), over the segment view `mvcc` picks.
pub fn open_rebuilt_ffhelper(
    indexrelid: u32,
    entries: &[(usize, &DeferredLookupRebuild)],
    mvcc: MvccSatisfies,
    open_mode: RelationOpenMode,
) -> Result<Arc<FFHelper>> {
    let index_rel = open_mode.open_relation(pgrx::pg_sys::Oid::from(indexrelid));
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
    context: LookupRebuildContext<'_>,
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
                open_rebuilt_ffhelper(indexrelid, &entries, mvcc, context.open_mode())?
            }
        };
        ffhelpers.insert(indexrelid, helper);
    }
    Ok(())
}

/// The maximum number of equivalent orderings that can be added to the equivalence properties
/// returned by `preservered_ordering`
const MAX_EQUIVALENT_ORDERINGS: usize = 32;

/// Carries the input's output ordering onto `output_schema` for a node that keeps row order
/// and only changes column types, so DataFusion does not add a sort above it.
pub fn preserved_ordering(
    input: &Arc<dyn ExecutionPlan>,
    output_schema: SchemaRef,
) -> EquivalenceProperties {
    let input_schema = input.schema();
    let mut eq_props = EquivalenceProperties::new(output_schema.clone());
    let input_eq = input.equivalence_properties();
    for ordering in input_eq.oeq_class().iter() {
        if !can_carry_ordering(ordering, &input_schema, &output_schema) {
            continue;
        }
        eq_props.add_orderings(with_equal_columns(
            ordering,
            input_eq.eq_group(),
            &input_schema,
            &output_schema,
        ));
    }
    eq_props
}

/// `ordering`, plus a copy for each column that an equivalence class makes equal to one of its
/// keys.
fn with_equal_columns(
    ordering: &LexOrdering,
    eq_group: &EquivalenceGroup,
    input_schema: &SchemaRef,
    output_schema: &SchemaRef,
) -> Vec<LexOrdering> {
    let mut orderings = vec![ordering.to_vec()];
    for (i, sort_expr) in ordering.iter().enumerate() {
        let Some(class) = eq_group.get_equivalence_class(&sort_expr.expr) else {
            continue;
        };
        let eq_members = class
            .iter()
            // get class member column expressions that are not `sort_expr` and are the same type in both
            // the input and output schemas
            .filter(|m| {
                *m != &sort_expr.expr
                    && m.downcast_ref::<Column>().is_some_and(|c| {
                        c.index() < output_schema.fields().len()
                            && c.index() < input_schema.fields().len()
                            && output_schema.field(c.index()).data_type()
                                == input_schema.field(c.index()).data_type()
                    })
            });

        let mut grow = Vec::new();
        'members: for member in eq_members {
            for base in orderings.iter() {
                if orderings.len() + grow.len() >= MAX_EQUIVALENT_ORDERINGS {
                    break 'members;
                }
                let mut alt = base.to_vec();
                alt[i] = PhysicalSortExpr {
                    expr: Arc::clone(member),
                    options: sort_expr.options,
                };
                grow.push(alt);
            }
        }
        orderings.extend(grow);
    }
    orderings.into_iter().filter_map(LexOrdering::new).collect()
}

/// Whether `ordering` can be carried from the `input_schema` to the `output_schema`.
fn can_carry_ordering(
    ordering: &LexOrdering,
    input_schema: &SchemaRef,
    output_schema: &SchemaRef,
) -> bool {
    use datafusion::common::tree_node::{TreeNode, TreeNodeRecursion};

    ordering.iter().all(|sort_expr| {
        // If this is a single column expression, just confirm that that column is in bounds for
        // the output schema
        if let Some(col) = sort_expr.expr.downcast_ref::<Column>() {
            return col.index() < output_schema.fields().len();
        }
        // For composite sort expressions (such as `score_a + score_b` from
        // `RankJoinExec`), preserve the expression when every referenced column
        // remains in bounds and keeps the same `DataType` in `output_schema`.
        let mut valid = true;
        let _ = sort_expr.expr.apply(|node| {
            if let Some(col) = node.downcast_ref::<Column>()
                && (col.index() >= output_schema.fields().len()
                    || col.index() >= input_schema.fields().len()
                    || output_schema.field(col.index()).data_type()
                        != input_schema.field(col.index()).data_type())
            {
                valid = false;
                return Ok(TreeNodeRecursion::Stop);
            }
            Ok(TreeNodeRecursion::Continue)
        });
        valid
    })
}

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
        let context = LookupRebuildContext::LocalDsm {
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
