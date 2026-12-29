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

//! Deferred Visibility Filter for JoinScan.
//!
//! When deferred visibility is enabled, the PgSearchScanPlan emits packed DocAddresses
//! instead of real ctids, and skips per-row visibility checking. This avoids paying
//! heap-access and MVCC visibility costs for rows that will be discarded by the join,
//! LIMIT, DISTINCT, or other downstream operators anyway. After the join (or at a
//! barrier), `VisibilityFilterExec` resolves the packed DocAddresses to real ctids
//! and performs batch visibility checking, filtering invisible rows and replacing ctids
//! with HOT-resolved values.
//!
//! Packed DocAddresses are used because they preserve Tantivy row identity without
//! opening the heap. Looking up a real ctid is exactly the expensive heap work we are
//! trying to defer until we know which joined rows survive.
//!
//! # Architecture
//!
//! 1. `VisibilityFilterOptimizerRule` (logical optimizer) — walks the logical plan
//!    bottom-up and inserts `VisibilityFilterNode` at barrier points (or the plan root).
//! 2. `VisibilityExtensionPlanner` (extension physical planner) — converts
//!    `VisibilityFilterNode` → `VisibilityFilterExec`, rebuilding any immediate
//!    `TantivyDecodeExec` / `TantivyFetchExec` chain above it so visibility runs
//!    before lookup work.
//! 3. `VisibilityCtidResolverRule` (physical optimizer) — wires FFHelper from
//!    `PgSearchScanPlan` into `VisibilityFilterExec` (and `SegmentedTopKExec`) so
//!    `VisibilityChecker` can resolve packed DocAddresses to real ctids.
//! 4. `VisibilityFilterExec` (physical execution) — opens heap relations, creates
//!    `VisibilityChecker` per relation equipped with the wired `FFHelper`, checks
//!    visibility in batch while deferring CTID fast-field reads for all-visible blocks,
//!    filtering invisible rows and tracking `ctids_fetched` vs `ctids_lazy` metrics.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex};

use arrow_array::{Array, ArrayRef, BooleanArray, RecordBatch, UInt64Array};
use arrow_schema::SchemaRef;
use async_trait::async_trait;
use datafusion::arrow::compute::kernels::boolean::and;
use datafusion::catalog::Session;
use datafusion::common::project_schema;
use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::common::{DFSchemaRef, DataFusionError, Result};
use datafusion::execution::{SendableRecordBatchStream, TaskContext};
use datafusion::logical_expr::physical_planning_context::PhysicalPlanningContext;
use datafusion::logical_expr::{Extension, LogicalPlan, UserDefinedLogicalNode};
use datafusion::optimizer::optimizer::ApplyOrder;
use datafusion::optimizer::{OptimizerConfig, OptimizerRule};
use datafusion::physical_expr::equivalence::ProjectionMapping;
use datafusion::physical_expr::expressions::Column;
use datafusion::physical_plan::ExecutionPlanProperties;
use datafusion::physical_plan::filter_pushdown::{
    ChildFilterDescription, FilterDescription, FilterPushdownPhase, FilterPushdownPropagation,
};
use datafusion::physical_plan::metrics::{
    BaselineMetrics, ExecutionPlanMetricsSet, MetricBuilder, MetricsSet, RecordOutput,
};
use datafusion::physical_plan::projection::{
    EmbeddedProjection, ProjectionExec, try_embed_projection,
};
use datafusion::physical_plan::{
    ChildrenPropertiesMode, DisplayAs, DisplayFormatType, ExecutionPlan, PlanProperties,
    ReplaceChildrenOptions,
};
use datafusion::physical_planner::{ExtensionPlanner, PhysicalPlanner};
use pgrx::pg_sys;

use crate::index::fast_fields_helper::for_each_segment;
use crate::index::mvcc::{MvccSatisfies, SegmentView, SegmentViewEntry};
use crate::postgres::customscan::joinscan::CtidColumn;
use crate::postgres::heap::{
    CoordinatorVisibilityMap, RemoteHeapVisibilityCallback, RemoteVisibilityCounters,
    VisibilityChecker,
};
use crate::postgres::rel::PgSearchRelation;
use crate::scan::CtidResolver;
use crate::scan::deferred_encode::DeferredCtid;
use crate::scan::deferred_lookup::{RelationOpenMode, open_rebuilt_ffhelper};
use crate::scan::execution_plan::UnsafeSendStream;
use crate::scan::late_materialization::is_reduction_node;
use crate::scan::table_provider::{VisibilitySourceMetadata, pg_search_provider_from_scan};
use crate::scan::tantivy_decode_exec::TantivyDecodeExec;
use crate::scan::tantivy_fetch_exec::TantivyFetchExec;
use arrow_select::filter::filter_record_batch;
use tantivy::DocId;

// ---------------------------------------------------------------------------
// Logical Node
// ---------------------------------------------------------------------------

/// A logical node indicating that visibility checking should be applied to the
/// specified plan positions' ctid columns.
#[derive(Debug, Clone)]
pub struct VisibilityFilterNode {
    pub input: LogicalPlan,
    /// (plan_position, heap_oid) pairs whose `ctid_{plan_position}` columns need visibility checking.
    pub plan_pos_oids: Vec<(usize, pg_sys::Oid)>,
    /// Table names for EXPLAIN display, parallel to plan_pos_oids.
    pub table_names: Vec<String>,
    schema: DFSchemaRef,
}

impl VisibilityFilterNode {
    pub fn new(
        input: LogicalPlan,
        plan_pos_oids: Vec<(usize, pg_sys::Oid)>,
        table_names: Vec<String>,
    ) -> Self {
        let schema = input.schema().clone();
        Self {
            input,
            plan_pos_oids,
            table_names,
            schema,
        }
    }
}

impl PartialEq for VisibilityFilterNode {
    fn eq(&self, other: &Self) -> bool {
        self.plan_pos_oids == other.plan_pos_oids && self.input == other.input
    }
}
impl Eq for VisibilityFilterNode {}

impl Hash for VisibilityFilterNode {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.plan_pos_oids.hash(state);
        self.input.hash(state);
    }
}

impl PartialOrd for VisibilityFilterNode {
    fn partial_cmp(&self, _other: &Self) -> Option<std::cmp::Ordering> {
        // Not meaningfully orderable; satisfy trait requirement.
        None
    }
}

impl datafusion::logical_expr::UserDefinedLogicalNodeCore for VisibilityFilterNode {
    fn name(&self) -> &str {
        "VisibilityFilter"
    }

    fn inputs(&self) -> Vec<&LogicalPlan> {
        vec![&self.input]
    }

    fn schema(&self) -> &DFSchemaRef {
        &self.schema
    }

    fn expressions(&self) -> Vec<datafusion::logical_expr::Expr> {
        vec![]
    }

    fn necessary_children_exprs(&self, output_columns: &[usize]) -> Option<Vec<Vec<usize>>> {
        let child_schema = self.input.schema();
        let mut needed_indices = BTreeSet::new();

        // Forward columns requested by parent:
        needed_indices.extend(
            output_columns
                .iter()
                .copied()
                .filter(|&idx| idx < child_schema.fields().len()),
        );

        // Add ctid columns required for visibility checking by this node:
        for &(plan_pos, _) in &self.plan_pos_oids {
            let ctid_name = CtidColumn::new(plan_pos).to_string();
            if let Some(idx) = child_schema.index_of_column_by_name(None, &ctid_name) {
                needed_indices.insert(idx);
            }
        }

        Some(vec![needed_indices.into_iter().collect()])
    }

    fn prevent_predicate_push_down_columns(&self) -> std::collections::HashSet<String> {
        // Prevent predicates on ctid columns from being pushed below this node.
        // This node filters invisible rows and HOT-corrects the ctids, so a predicate
        // on a ctid column must run above it, not against the pre-visibility values.
        self.plan_pos_oids
            .iter()
            .map(|(plan_pos, _)| CtidColumn::new(*plan_pos).to_string())
            .collect()
    }

    fn fmt_for_explain(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(
            f,
            "VisibilityFilter: tables=[{}]",
            self.table_names.join(", ")
        )
    }

    fn with_exprs_and_inputs(
        &self,
        _exprs: Vec<datafusion::logical_expr::Expr>,
        mut inputs: Vec<LogicalPlan>,
    ) -> Result<Self> {
        let input = inputs.pop().ok_or_else(|| {
            DataFusionError::Internal("VisibilityFilterNode requires exactly one input".into())
        })?;
        Ok(Self::new(
            input,
            self.plan_pos_oids.clone(),
            self.table_names.clone(),
        ))
    }

    fn supports_limit_pushdown(&self) -> bool {
        false
    }
}

// ---------------------------------------------------------------------------
// Optimizer Rule (Logical)
// ---------------------------------------------------------------------------

/// Logical optimizer rule that inserts `VisibilityFilterNode` below barrier
/// nodes and at lineage-drop points using per-relation verification state.
#[derive(Debug, Default)]
pub struct VisibilityFilterOptimizerRule;

impl VisibilityFilterOptimizerRule {
    pub fn new() -> Self {
        Self
    }
}

fn collect_visibility_source_metadata(
    plan: &LogicalPlan,
) -> Result<BTreeMap<usize, VisibilitySourceMetadata>> {
    let mut metadata = BTreeMap::new();

    plan.apply(|node| {
        if let LogicalPlan::TableScan(scan) = node
            && let Some(provider) = pg_search_provider_from_scan(scan)
            && let Some(source_metadata) = provider.visibility_source_metadata()
            && let Some(prev_metadata) =
                metadata.insert(source_metadata.plan_position, source_metadata.clone())
            && prev_metadata != source_metadata
        {
            return Err(DataFusionError::Internal(format!(
                "VisibilityFilterInjection: conflicting metadata for plan_position {}",
                source_metadata.plan_position,
            )));
        }

        Ok(TreeNodeRecursion::Continue)
    })?;

    Ok(metadata)
}

/// Recursively traverses `plan` tracking the ancestor chain down to each `TableScan`.
/// For each `TableScan` with configured deferred ctid plan position, checks if there is
/// any intermediate reduction node on the path between the scan and the first ancestor
/// that acts as a barrier (or the root).
fn collect_beneficial_deferred_visibility_inner<'a>(
    node: &'a LogicalPlan,
    ancestors: &mut Vec<(&'a LogicalPlan, usize)>,
    beneficial: &mut BTreeSet<usize>,
) {
    if let LogicalPlan::TableScan(scan) = node {
        if let Some(provider) = pg_search_provider_from_scan(scan)
            && let Some(plan_pos) = provider.configured_deferred_ctid_plan_position()
        {
            // Like `has_reduction_before_stop`, but a stopping barrier that
            // reduces rows counts for the side that continues past it: a semi,
            // anti, or outer join is the reduction that makes deferring the
            // preserved side's check worthwhile. The checked side's filter
            // lands below that join, so nothing reduces its rows first and it
            // stays eager unless something below already did.
            //
            // A Full barrier never credits itself: it keeps every check
            // below it, so its own reduction comes after the check. Without
            // a reduction under the barrier, the wrap would cost the same
            // rows as the in-scan check plus a node.
            let mut has_reduction = false;
            for (ancestor, from_child) in ancestors.iter().rev() {
                match barrier_status(ancestor) {
                    BarrierStatus::None => {
                        if is_reduction_node(ancestor) {
                            has_reduction = true;
                        }
                    }
                    BarrierStatus::Partial(checked) if *from_child == checked => break,
                    BarrierStatus::Partial(_) => {
                        has_reduction = has_reduction || is_reduction_node(ancestor);
                        break;
                    }
                    BarrierStatus::Full => break,
                }
            }
            if has_reduction {
                beneficial.insert(plan_pos);
            }
        }
        return;
    }

    for (idx, child) in node.inputs().into_iter().enumerate() {
        ancestors.push((node, idx));
        collect_beneficial_deferred_visibility_inner(child, ancestors, beneficial);
        ancestors.pop();
    }
}

fn collect_beneficial_deferred_visibility(plan: &LogicalPlan) -> BTreeSet<usize> {
    let mut beneficial = BTreeSet::new();
    let mut ancestors = Vec::new();
    collect_beneficial_deferred_visibility_inner(plan, &mut ancestors, &mut beneficial);
    beneficial
}

fn ensure_scan_projects_ctid(
    scan: &datafusion::logical_expr::TableScan,
    plan_pos: usize,
) -> Result<datafusion::logical_expr::TableScan> {
    let ctid_name = CtidColumn::new(plan_pos).to_string();
    if scan
        .projected_schema
        .index_of_column_by_name(None, &ctid_name)
        .is_some()
    {
        return Ok(scan.clone());
    }

    let source_schema = scan.source.schema();
    let Ok(ctid_source_idx) = source_schema.index_of(&ctid_name) else {
        return Ok(scan.clone());
    };

    let mut projected_indices: Vec<usize> = scan
        .projected_schema
        .fields()
        .iter()
        .map(|f| scan.source.schema().index_of(f.name()))
        .collect::<Result<Vec<_>, _>>()?;

    projected_indices.push(ctid_source_idx);

    let projected_arrow_schema = source_schema.project(&projected_indices)?;
    let mut new_qualified_fields = Vec::new();
    for (i, field) in projected_arrow_schema.fields().iter().enumerate() {
        let qualifier = if i < scan.projected_schema.fields().len() {
            let (q, _) = scan.projected_schema.qualified_field(i);
            q.cloned()
        } else if !scan.projected_schema.fields().is_empty() {
            let (q, _) = scan.projected_schema.qualified_field(0);
            q.cloned()
        } else {
            Some(scan.table_name.clone())
        };
        new_qualified_fields.push((qualifier, field.clone()));
    }

    let mut new_scan = scan.clone();
    new_scan.projection = Some(projected_indices);
    new_scan.projected_schema = Arc::new(datafusion::common::DFSchema::new_with_metadata(
        new_qualified_fields,
        scan.projected_schema.metadata().clone(),
    )?);

    Ok(new_scan)
}

/// Returns a copy of `proj` extended with any `ctid_<n>` column that its input
/// produces for a beneficial plan position but the projection does not yet
/// output, or `None` when it already forwards them all. A projection only emits
/// the columns it lists, so a ctid bubbling up from below has to be added here
/// explicitly to reach the barrier above.
fn projection_with_ctids_added(
    proj: &datafusion::logical_expr::Projection,
    beneficial: &BTreeSet<usize>,
) -> Result<Option<datafusion::logical_expr::Projection>> {
    let mut new_exprs = proj.expr.clone();
    let mut added = false;
    for (i, field) in proj.input.schema().fields().iter().enumerate() {
        let Ok(ctid_col) = CtidColumn::try_from(field.name().as_str()) else {
            continue;
        };
        if beneficial.contains(&ctid_col.plan_position())
            && proj
                .schema
                .index_of_column_by_name(None, field.name())
                .is_none()
        {
            let (qualifier, _) = proj.input.schema().qualified_field(i);
            new_exprs.push(datafusion::logical_expr::col(
                datafusion::common::Column::new(qualifier.cloned(), field.name().clone()),
            ));
            added = true;
        }
    }
    if added {
        Ok(Some(datafusion::logical_expr::Projection::try_new(
            new_exprs,
            proj.input.clone(),
        )?))
    } else {
        Ok(None)
    }
}

/// Returns the set of plan positions already verified by existing `VisibilityFilterNode`s
/// in `plan`. Used to ensure the optimizer rule is idempotent across repeated passes.
fn collect_already_verified_positions(plan: &LogicalPlan) -> BTreeSet<usize> {
    let mut verified = BTreeSet::new();
    let _ = plan.apply(|node| {
        if let LogicalPlan::Extension(ext) = node
            && let Some(vf) = ext.node.as_any().downcast_ref::<VisibilityFilterNode>()
        {
            for &(plan_pos, _) in &vf.plan_pos_oids {
                verified.insert(plan_pos);
            }
        }
        Ok(TreeNodeRecursion::Continue)
    });
    verified
}

/// Threads a ctid column produced below `node` up through it, so a deferred
/// scan's ctid survives every row-preserving node between the scan and the
/// barrier where `VisibilityFilterExec` reads it. The caller only invokes this
/// for non-barrier nodes.
///
/// An intermediate projection below a barrier gets the ctid added to its output.
/// A join is rebuilt with `Join::try_new` because `with_new_exprs` keeps the join's
/// cached schema; only `try_new` re-runs `build_join_schema` so the bubbled ctid
/// shows up. Every other node just recomputes its schema over the rewritten children.
fn carry_ctid_columns_upward(
    node: LogicalPlan,
    beneficial: &BTreeSet<usize>,
    has_barrier_above: bool,
) -> Result<Transformed<LogicalPlan>> {
    if let LogicalPlan::Projection(proj) = &node {
        // Only intermediate projections below a barrier should have missing beneficial
        // ctids added so they can bubble up to that barrier. Projections on the root
        // path without an intervening barrier define the intentional final query/subquery
        // output schema; adding ctids to them would change the plan's schema and violate
        // optimizer invariants. Any unprojected ctid will be caught as a lineage drop
        // by analyze_and_inject and verified below the projection.
        if !has_barrier_above {
            return Ok(Transformed::no(node));
        }
        if let Some(new_proj) = projection_with_ctids_added(proj, beneficial)? {
            return Ok(Transformed::yes(LogicalPlan::Projection(new_proj)));
        }
    }

    if let LogicalPlan::Join(join) = &node {
        let new_join = datafusion::logical_expr::logical_plan::Join::try_new(
            join.left.clone(),
            join.right.clone(),
            join.on.clone(),
            join.filter.clone(),
            join.join_type,
            join.join_constraint,
            join.null_equality,
            join.null_aware,
        )?;
        return Ok(Transformed::yes(LogicalPlan::Join(new_join)));
    }

    let new_node = node.with_new_exprs(
        node.expressions(),
        node.inputs().into_iter().cloned().collect(),
    )?;
    Ok(Transformed::yes(new_node.recompute_schema()?))
}

fn prepare_plan(
    plan: LogicalPlan,
    beneficial: &BTreeSet<usize>,
    has_barrier_above: bool,
) -> Result<Transformed<LogicalPlan>> {
    let barrier_stat = barrier_status(&plan);
    let children: Vec<LogicalPlan> = plan.inputs().into_iter().cloned().collect();
    let mut new_children = Vec::with_capacity(children.len());
    let mut any_modified = false;

    for (idx, child) in children.into_iter().enumerate() {
        let child_has_barrier = has_barrier_above
            || match barrier_stat {
                BarrierStatus::Full => true,
                BarrierStatus::Partial(checked_idx) => idx == checked_idx,
                BarrierStatus::None => false,
            };
        let res = prepare_plan(child, beneficial, child_has_barrier)?;
        any_modified |= res.transformed;
        new_children.push(res.data);
    }

    let node = if any_modified {
        plan.with_new_exprs(plan.expressions(), new_children)?
    } else {
        plan
    };

    if let LogicalPlan::TableScan(scan) = &node
        && let Some(provider) = pg_search_provider_from_scan(scan)
        && let Some(plan_pos) = provider.configured_deferred_ctid_plan_position()
        && beneficial.contains(&plan_pos)
    {
        provider.enable_deferred_visibility_schema();
        let updated_scan = ensure_scan_projects_ctid(scan, plan_pos)?;
        return Ok(Transformed::yes(LogicalPlan::TableScan(updated_scan)));
    }

    if matches!(barrier_stat, BarrierStatus::None) {
        let res = carry_ctid_columns_upward(node, beneficial, has_barrier_above)?;
        return Ok(Transformed::new_transformed(
            res.data,
            any_modified || res.transformed,
        ));
    }

    Ok(Transformed::new_transformed(node, any_modified))
}

impl OptimizerRule for VisibilityFilterOptimizerRule {
    fn name(&self) -> &str {
        "VisibilityFilterInjection"
    }

    fn apply_order(&self) -> Option<ApplyOrder> {
        // We handle the entire tree in one pass via `rewrite`.
        None
    }

    fn rewrite(
        &self,
        plan: LogicalPlan,
        _config: &dyn OptimizerConfig,
    ) -> Result<Transformed<LogicalPlan>> {
        let beneficial = collect_beneficial_deferred_visibility(&plan);
        if beneficial.is_empty() {
            return Ok(Transformed::no(plan));
        }

        let already_verified = collect_already_verified_positions(&plan);
        let unverified_beneficial: BTreeSet<usize> =
            beneficial.difference(&already_verified).copied().collect();
        if unverified_beneficial.is_empty() {
            return Ok(Transformed::no(plan));
        }

        let mut plan_pos_metadata = collect_visibility_source_metadata(&plan)?;
        plan_pos_metadata.retain(|pos, _| beneficial.contains(pos));

        if plan_pos_metadata.is_empty() {
            return Ok(Transformed::no(plan));
        }

        let prepared_plan = prepare_plan(plan, &unverified_beneficial, false)?;
        let (result, final_state) = analyze_and_inject(prepared_plan.data, &plan_pos_metadata)?;

        // Root boundary fallback: any plan_position still unverified must be checked here.
        let unverified: BTreeSet<usize> = final_state
            .iter()
            .filter(|(_, s)| **s == VisibilityStatus::Unverified)
            .map(|(plan_pos, _)| *plan_pos)
            .collect();

        if unverified.is_empty() {
            return Ok(Transformed::new_transformed(
                result.data,
                prepared_plan.transformed || result.transformed,
            ));
        }

        let wrapped = wrap_with_visibility_if_needed(result.data, &unverified, &plan_pos_metadata)?;
        Ok(Transformed::new_transformed(
            wrapped.data,
            prepared_plan.transformed || result.transformed || wrapped.transformed,
        ))
    }
}

// ---------------------------------------------------------------------------
// Barrier Detection & Visibility State Tracking
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VisibilityStatus {
    Unverified,
    Verified,
}

// Ordered containers are used throughout this file so plan_position iteration stays
// deterministic across optimizer rewrites, EXPLAIN output, and test assertions.
type RelationStates = BTreeMap<usize, VisibilityStatus>;

fn extract_ctid_lineage(schema: &DFSchemaRef) -> BTreeSet<usize> {
    schema
        .fields()
        .iter()
        .filter_map(|field| {
            // The `ctid_<n>` name is what identifies an internal ctid column
            // (a real ctid or a packed doc address); the type check only skips
            // columns that cannot be one. `oid`, `xid` and deferred string
            // columns are UInt64 as well.
            if field.data_type() == &arrow_schema::DataType::UInt64 {
                CtidColumn::try_from(field.name().as_str())
                    .ok()
                    .map(|c| c.plan_position())
            } else {
                None
            }
        })
        .collect()
}

fn wrap_with_visibility(
    input: LogicalPlan,
    plan_positions: &BTreeSet<usize>,
    plan_pos_metadata: &BTreeMap<usize, VisibilitySourceMetadata>,
) -> Result<LogicalPlan> {
    let mut plan_pos_oids = Vec::with_capacity(plan_positions.len());
    let mut table_names = Vec::with_capacity(plan_positions.len());
    for &plan_pos in plan_positions {
        let metadata = plan_pos_metadata.get(&plan_pos).ok_or_else(|| {
            DataFusionError::Internal(format!(
                "VisibilityFilterInjection: missing source metadata for plan_position {}",
                plan_pos
            ))
        })?;
        plan_pos_oids.push((plan_pos, metadata.heap_oid));
        table_names.push(metadata.table_name.clone());
    }

    Ok(LogicalPlan::Extension(Extension {
        node: Arc::new(VisibilityFilterNode::new(input, plan_pos_oids, table_names)),
    }))
}

fn wrap_with_visibility_if_needed(
    input: LogicalPlan,
    plan_positions: &BTreeSet<usize>,
    plan_pos_metadata: &BTreeMap<usize, VisibilitySourceMetadata>,
) -> Result<Transformed<LogicalPlan>> {
    if plan_positions.is_empty() {
        return Ok(Transformed::no(input));
    }

    if let LogicalPlan::Extension(ext) = &input
        && let Some(vf) = ext.node.as_any().downcast_ref::<VisibilityFilterNode>()
    {
        let existing: BTreeSet<usize> = vf.plan_pos_oids.iter().map(|(pp, _)| *pp).collect();
        let missing: BTreeSet<usize> = plan_positions.difference(&existing).copied().collect();
        if missing.is_empty() {
            return Ok(Transformed::no(input));
        }
        let all_positions: BTreeSet<usize> = existing.union(plan_positions).copied().collect();
        let wrapped = wrap_with_visibility(vf.input.clone(), &all_positions, plan_pos_metadata)?;
        return Ok(Transformed::yes(wrapped));
    }

    let wrapped = wrap_with_visibility(input, plan_positions, plan_pos_metadata)?;
    Ok(Transformed::yes(wrapped))
}

fn analyze_and_inject(
    plan: LogicalPlan,
    plan_pos_metadata: &BTreeMap<usize, VisibilitySourceMetadata>,
) -> Result<(Transformed<LogicalPlan>, RelationStates)> {
    let children: Vec<LogicalPlan> = plan.inputs().into_iter().cloned().collect();
    let mut new_children = Vec::with_capacity(children.len());
    let mut child_states = Vec::with_capacity(children.len());
    let mut any_modified = false;

    for child in children {
        let (result, state) = analyze_and_inject(child, plan_pos_metadata)?;
        any_modified |= result.transformed;
        new_children.push(result.data);
        child_states.push(state);
    }

    if new_children.is_empty() {
        let mut leaf_state = RelationStates::new();
        for plan_pos in extract_ctid_lineage(plan.schema()) {
            if plan_pos_metadata.contains_key(&plan_pos) {
                leaf_state.insert(plan_pos, VisibilityStatus::Unverified);
            }
        }
        return Ok((Transformed::new_transformed(plan, any_modified), leaf_state));
    }

    // Plan positions are unique per source, so child states never overlap.
    let mut merged = RelationStates::new();
    for child_state in &child_states {
        for (&plan_pos, &status) in child_state {
            let entry = merged.entry(plan_pos).or_insert(status);
            if status == VisibilityStatus::Unverified {
                *entry = VisibilityStatus::Unverified;
            }
        }
    }

    // Treat existing visibility nodes as already verified so repeated optimizer
    // passes do not keep re-wrapping.
    if let LogicalPlan::Extension(ext) = &plan
        && let Some(vf) = ext.node.as_any().downcast_ref::<VisibilityFilterNode>()
    {
        for &(plan_pos, _) in &vf.plan_pos_oids {
            merged.insert(plan_pos, VisibilityStatus::Verified);
        }
    }

    let parent_lineage: BTreeSet<usize> = extract_ctid_lineage(plan.schema())
        .into_iter()
        .filter(|plan_pos| plan_pos_metadata.contains_key(plan_pos))
        .collect();

    // If lineage appears first at this node, mark it unverified.
    for &plan_pos in &parent_lineage {
        merged
            .entry(plan_pos)
            .or_insert(VisibilityStatus::Unverified);
    }

    // Fetching the barrier status for this plan & the plan positions to force visibility checks for based on barrier status
    let barrier_status = barrier_status(&plan);
    let force_positions =
        get_force_positions(barrier_status, &merged, &child_states, &parent_lineage);

    if !force_positions.is_empty() {
        // Only wrap children that still carry one of the forced plan positions.
        let wrapped_children: Vec<Transformed<LogicalPlan>> = new_children
            .into_iter()
            .enumerate()
            .map(|(i, child)| {
                let child_lineage: BTreeSet<usize> = child_states
                    .get(i)
                    .map(|cs| cs.keys().copied().collect())
                    .unwrap_or_default();
                let to_check: BTreeSet<usize> = force_positions
                    .iter()
                    .filter(|plan_pos| child_lineage.contains(plan_pos))
                    .copied()
                    .collect();
                if to_check.is_empty() {
                    Ok(Transformed::no(child))
                } else {
                    wrap_with_visibility_if_needed(child, &to_check, plan_pos_metadata)
                }
            })
            .collect::<Result<Vec<_>>>()?;
        let wrapped_any = wrapped_children.iter().any(|child| child.transformed);
        let wrapped_children: Vec<LogicalPlan> = wrapped_children
            .into_iter()
            .map(|child| child.data)
            .collect();

        for plan_pos in &force_positions {
            merged.insert(*plan_pos, VisibilityStatus::Verified);
        }

        if wrapped_any || any_modified {
            let new_plan = plan.with_new_exprs(plan.expressions(), wrapped_children)?;
            return Ok((Transformed::yes(new_plan), merged));
        }
        return Ok((Transformed::no(plan), merged));
    }

    if any_modified {
        let new_plan = plan.with_new_exprs(plan.expressions(), new_children)?;
        Ok((Transformed::yes(new_plan), merged))
    } else {
        Ok((Transformed::no(plan), merged))
    }
}

// Returning a BTreeSet of plan positions that need to visibility checks
// Barrier nodes and lineage drops both force visibility injection here.
fn get_force_positions(
    barrier_status: BarrierStatus,
    merged: &BTreeMap<usize, VisibilityStatus>,
    child_states: &[BTreeMap<usize, VisibilityStatus>],
    parent_lineage: &BTreeSet<usize>,
) -> BTreeSet<usize> {
    match barrier_status {
        // For a Full barrier, any plan with an unverified status needs to be visibility checked
        BarrierStatus::Full => merged
            .iter()
            .filter(|(_, status)| **status == VisibilityStatus::Unverified)
            .map(|(plan_pos, _)| *plan_pos)
            .collect(),
        BarrierStatus::Partial(barrier_child) => {
            // For a Partial barrier, only the plan positions in the child specified need to be visibility checked
            merged
                .iter()
                .filter(|(_, status)| **status == VisibilityStatus::Unverified)
                .map(|(plan_pos, _)| *plan_pos)
                .filter(|plan_pos| {
                    child_states
                        .get(barrier_child)
                        .is_some_and(|cs| cs.contains_key(plan_pos))
                })
                .collect()
        }
        BarrierStatus::None => {
            // For no barrier, any plan with an unverified status that's not in any node above needs to be checked
            merged
                .iter()
                .filter(|(plan_pos, status)| {
                    **status == VisibilityStatus::Unverified && !parent_lineage.contains(plan_pos)
                })
                .map(|(plan_pos, _)| *plan_pos)
                .collect()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BarrierStatus {
    None,
    Partial(usize), // a barrier only on plan positions for the child specified
    Full,
}
/// Returns the "barrier status" of the given plan node (either full, partial, or no barrier) — a point where visibility
/// must be checked before proceeding.
///
/// Partial Barriers include left/left semi/left anti and right/right semi/right anti joins - the null-supplying child must have visibility checked, while
/// the preserved side should remain deferred
///
/// A consumed or null-supplying side cannot check above its join: a dead row
/// that reaches the join fabricates a semi match, suppresses an anti row, or
/// replaces a null-extension, and its ctid never reaches the plan top anyway.
/// Null support in the check is what lets the preserved side defer past the
/// join, but it is not enough to move the other side's check up: the filter
/// can skip a NULL ctid, yet it cannot re-extend the preserved row that a
/// dead match displaced.
///
/// Full Barriers include all other non-inner joins (outer, etc),
/// aggregates, distinct, window functions, and sort-with-limit.
///
/// A plain `Sort` is not a barrier because it only reorders rows; deferred ctids can
/// safely flow through it unchanged. `Sort` with `fetch` is a full barrier because Top-N
/// semantics can discard rows permanently, so visibility must be resolved first.
fn barrier_status(plan: &LogicalPlan) -> BarrierStatus {
    match plan {
        LogicalPlan::Sort(sort) => {
            if sort.fetch.is_some() {
                BarrierStatus::Full
            } else {
                BarrierStatus::None
            }
        }
        LogicalPlan::Join(join) => match join.join_type {
            datafusion::common::JoinType::Inner => BarrierStatus::None,
            // specifying that for a left/left semi/left anti join, we want to visiblity-check the right side only and vice-versa
            // note that the ordering here comes from DataFusion's `inputs` method, which returns left then right children
            datafusion::common::JoinType::Left => BarrierStatus::Partial(1),
            datafusion::common::JoinType::LeftSemi => BarrierStatus::Partial(1),
            datafusion::common::JoinType::LeftAnti => BarrierStatus::Partial(1),
            datafusion::common::JoinType::Right => BarrierStatus::Partial(0),
            datafusion::common::JoinType::RightSemi => BarrierStatus::Partial(0),
            datafusion::common::JoinType::RightAnti => BarrierStatus::Partial(0),
            _ => BarrierStatus::Full,
        },
        LogicalPlan::Limit(_) => BarrierStatus::Full,
        LogicalPlan::Aggregate(_) => BarrierStatus::Full,
        LogicalPlan::Distinct(_) => BarrierStatus::Full,
        LogicalPlan::Window(_) => BarrierStatus::Full,
        _ => BarrierStatus::None,
    }
}

// ---------------------------------------------------------------------------
// Extension Planner (Logical → Physical)
// ---------------------------------------------------------------------------

/// Converts `VisibilityFilterNode` into `VisibilityFilterExec`.
#[derive(Default)]
pub struct VisibilityExtensionPlanner {}

impl VisibilityExtensionPlanner {
    pub fn new() -> Self {
        Self {}
    }
}

fn wrap_visibility_below_lookup_chain(
    input: Arc<dyn ExecutionPlan>,
    plan_pos_oids: Vec<(usize, pg_sys::Oid)>,
    table_names: Vec<String>,
) -> Result<Arc<dyn ExecutionPlan>> {
    let mut lookups = Vec::new();
    let mut current = input;

    while current.is::<TantivyDecodeExec>() || current.is::<TantivyFetchExec>() {
        let child = Arc::clone(current.children()[0]);
        lookups.push(current);
        current = child;
    }

    let mut result = Arc::new(VisibilityFilterExec::new(
        current,
        plan_pos_oids,
        table_names,
    )?) as Arc<dyn ExecutionPlan>;
    for lookup in lookups.into_iter().rev() {
        result = lookup.replace_children(
            vec![result],
            ReplaceChildrenOptions::new(ChildrenPropertiesMode::Recompute),
        )?;
    }
    Ok(result)
}

impl fmt::Debug for VisibilityExtensionPlanner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VisibilityExtensionPlanner").finish()
    }
}

#[async_trait]
impl ExtensionPlanner for VisibilityExtensionPlanner {
    async fn plan_extension(
        &self,
        _planner: &dyn PhysicalPlanner,
        node: &dyn UserDefinedLogicalNode,
        _logical_inputs: &[&LogicalPlan],
        physical_inputs: &[Arc<dyn ExecutionPlan>],
        _session: &dyn Session,
        _planning_context: &PhysicalPlanningContext,
    ) -> Result<Option<Arc<dyn ExecutionPlan>>> {
        let Some(vis_node) = node.as_any().downcast_ref::<VisibilityFilterNode>() else {
            return Ok(None);
        };

        let input = physical_inputs.first().ok_or_else(|| {
            DataFusionError::Internal("VisibilityFilterExec requires exactly one input".into())
        })?;
        let exec = wrap_visibility_below_lookup_chain(
            input.clone(),
            vis_node.plan_pos_oids.clone(),
            vis_node.table_names.clone(),
        )?;
        Ok(Some(exec))
    }
}

// ---------------------------------------------------------------------------
// Physical Execution Plan
// ---------------------------------------------------------------------------

/// Remote execution visibility placement chosen by `prepare_remote_plan` on the coordinator.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum RemoteVisibilityFilterMode {
    /// Mode A (default): pin this `VisibilityFilterExec` (and its stage task) to the coordinator
    /// so visibility checks run against local Postgres heap/snapshot with zero RPCs.
    #[default]
    CoordinatorPinned,
    /// Fast-path: every checked source is 100% immutable and proven all-visible; executes remotely
    /// (and locally) without opening heap relations or making RPCs.
    AllVisibleBypass,
    /// Mode B: every checked source is 100% immutable, with at least one dirty segment. Carries
    /// per-`plan_position` [`CoordinatorVisibilityMap`] snapshots so remote workers filter clean
    /// blocks via `.ctid_map` and batch dirty-block CTIDs to `CoordinatorVisibilityService`.
    RemoteCoordinatorVm(Vec<(usize, CoordinatorVisibilityMap)>),
}

/// How `VisibilityFilterExec::decode_for_dispatch` rebuilds resolvers for the executing backend.
#[derive(Clone)]
pub enum VisibilityDecodeMode<'a> {
    /// Local DSM worker or coordinator `worker-0`: opens locally with full segment views.
    Local(&'a [SegmentView]),
    /// Remote TCP worker: supports `AllVisibleBypass` and Mode B (`RemoteCoordinatorVm`).
    RemoteWorker {
        callback: Arc<dyn RemoteHeapVisibilityCallback>,
    },
}

#[derive(serde::Serialize, serde::Deserialize)]
struct VisibilityDispatchDescriptor {
    plan_pos_oids: Vec<(usize, pg_sys::Oid)>,
    table_names: Vec<String>,
    projection: Option<Vec<usize>>,
    resolver_indexes: Vec<(usize, u32)>,
    remote_mode: RemoteVisibilityFilterMode,
    /// Immutable-only segment views per `plan_position` for Mode B remote workers that must
    /// rebuild an `FFHelper` whose scan sits behind a network boundary.
    #[serde(default)]
    remote_resolver_views: Vec<(usize, Vec<SegmentViewEntry>)>,
}

/// Physical plan node that checks heap visibility and lazily resolves packed DocAddresses.
///
/// For each `(plan_position, heap_oid)` in `plan_pos_oids`, it:
/// 1. Reads the `ctid_{plan_position}` column containing packed DocAddresses.
/// 2. Uses [`VisibilityChecker::check_segment_docs_mask`] (if pruned) or
///    [`VisibilityChecker::check_segment_docs_lazy`] (if retaining ctids) to determine visibility.
///    For all-visible segments and blocks, fast-field CTID reads are deferred without accessing
///    heap buffers, emitting a tagged `DocAddress` ([`DeferredCtid`]). For dirty blocks,
///    fast-field CTIDs are read and verified against the heap via MVCC.
/// 3. Filters the batch to only visible rows.
/// 4. For retained ctid columns, passes through the deferred CTIDs (real CTIDs for dirty blocks,
///    packed doc-addresses for all-visible blocks). Downstream at the top of the plan,
///    `JoinScan::resolve_batch_ctids` resolves any surviving doc-addresses in batch, and
///    `JoinScanState::build_result_tuple` resolves HOT redirects via `table_index_fetch_tuple`
///    (`exec_if_visible`) for the final surviving output rows only.
/// 5. Applies an optional embedded projection to prune columns (including ctid columns).
pub struct VisibilityFilterExec {
    input: Arc<dyn ExecutionPlan>,
    /// (plan_position, heap_oid) pairs for visibility checking.
    plan_pos_oids: Vec<(usize, pg_sys::Oid)>,
    /// Table names for EXPLAIN display, parallel to plan_pos_oids.
    table_names: Vec<String>,
    projection: Option<Vec<usize>>,
    properties: Arc<PlanProperties>,
    metrics: ExecutionPlanMetricsSet,
    /// Per-plan_position FFHelpers for resolving packed DocAddresses to real ctids.
    /// Wired by `VisibilityCtidResolverRule` after plan construction.
    ctid_resolvers: Mutex<Vec<Option<CtidResolver>>>,
    /// Placement mode stamped by `prepare_remote_plan` for remote TCP MPP execution.
    remote_mode: Arc<Mutex<RemoteVisibilityFilterMode>>,
    /// Present only on remote TCP workers decoded in Mode B (`RemoteCoordinatorVm`). Always
    /// `None` on coordinator head stage, coordinator `worker-0`, and local DSM workers.
    remote_visibility_callback: Option<Arc<dyn RemoteHeapVisibilityCallback>>,
}

impl fmt::Debug for VisibilityFilterExec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VisibilityFilterExec")
            .field(
                "plan_positions",
                &self
                    .plan_pos_oids
                    .iter()
                    .map(|(p, _)| *p)
                    .collect::<Vec<_>>(),
            )
            .field("projection", &self.projection)
            .finish()
    }
}

impl VisibilityFilterExec {
    pub fn try_new(
        input: Arc<dyn ExecutionPlan>,
        plan_pos_oids: Vec<(usize, pg_sys::Oid)>,
        table_names: Vec<String>,
        projection: Option<Vec<usize>>,
    ) -> Result<Self> {
        let mut eq_properties = input.properties().equivalence_properties().clone();
        let mut output_partitioning = input.properties().output_partitioning().clone();

        if let Some(ref proj) = projection {
            let schema = eq_properties.schema();
            let projection_mapping = ProjectionMapping::from_indices(proj, schema)?;
            let out_schema = project_schema(schema, Some(proj))?;
            output_partitioning = output_partitioning.project(&projection_mapping, &eq_properties);
            eq_properties = eq_properties.project(&projection_mapping, out_schema);
        }

        let properties = Arc::new(PlanProperties::new(
            eq_properties,
            output_partitioning,
            input.pipeline_behavior(),
            input.boundedness(),
        ));
        let resolver_len = plan_pos_oids
            .iter()
            .map(|(p, _)| *p)
            .max()
            .map_or(0, |m| m + 1);
        Ok(Self {
            input,
            plan_pos_oids,
            table_names,
            projection,
            properties,
            metrics: ExecutionPlanMetricsSet::new(),
            ctid_resolvers: Mutex::new(vec![None; resolver_len]),
            remote_mode: Arc::new(Mutex::new(RemoteVisibilityFilterMode::CoordinatorPinned)),
            remote_visibility_callback: None,
        })
    }

    pub fn new(
        input: Arc<dyn ExecutionPlan>,
        plan_pos_oids: Vec<(usize, pg_sys::Oid)>,
        table_names: Vec<String>,
    ) -> Result<Self> {
        Self::try_new(input, plan_pos_oids, table_names, None)
    }

    pub fn with_projection(&self, projection: Option<Vec<usize>>) -> Result<Self> {
        let combined = match (self.projection.as_ref(), projection) {
            (Some(existing), Some(new_proj)) => {
                let max_len = existing.len();
                let mut combined = Vec::with_capacity(new_proj.len());
                for idx in new_proj {
                    if idx >= max_len {
                        return Err(DataFusionError::Internal(format!(
                            "VisibilityFilterExec: projection index {idx} out of bounds {max_len}"
                        )));
                    }
                    combined.push(existing[idx]);
                }
                Some(combined)
            }
            (Some(existing), None) => Some(existing.clone()),
            (None, Some(new_proj)) => {
                let max_len = self.input.schema().fields().len();
                for &idx in &new_proj {
                    if idx >= max_len {
                        return Err(DataFusionError::Internal(format!(
                            "VisibilityFilterExec: projection index {idx} out of bounds {max_len}"
                        )));
                    }
                }
                Some(new_proj)
            }
            (None, None) => None,
        };
        let new_node = Self::try_new(
            Arc::clone(&self.input),
            self.plan_pos_oids.clone(),
            self.table_names.clone(),
            combined,
        )?;
        let resolvers = self
            .ctid_resolvers
            .lock()
            .expect("VisibilityFilterExec ctid_resolvers lock poisoned")
            .clone();
        *new_node
            .ctid_resolvers
            .lock()
            .expect("VisibilityFilterExec ctid_resolvers lock poisoned") = resolvers;
        new_node.set_remote_mode(self.remote_mode());
        let mut new_node = new_node;
        new_node.remote_visibility_callback = self.remote_visibility_callback.clone();
        Ok(new_node)
    }

    pub fn projection(&self) -> Option<&[usize]> {
        self.projection.as_deref()
    }

    pub fn plan_pos_oids(&self) -> &[(usize, pg_sys::Oid)] {
        &self.plan_pos_oids
    }

    /// Table names corresponding 1:1 with [`Self::plan_pos_oids`].
    pub fn table_names(&self) -> &[String] {
        &self.table_names
    }

    /// Sets the ctid resolver (FFHelper and its index relation OID) for
    /// the given plan_position. Called by `VisibilityCtidResolverRule`.
    pub fn set_ctid_resolver(&self, plan_pos: usize, resolver: CtidResolver) {
        let mut resolvers = self
            .ctid_resolvers
            .lock()
            .expect("VisibilityFilterExec ctid_resolvers lock poisoned");
        if plan_pos >= resolvers.len() {
            resolvers.resize(plan_pos + 1, None);
        }
        resolvers[plan_pos] = Some(resolver);
    }

    /// Configures how this node executes under remote TCP MPP (Mode A coordinator-pinned,
    /// all-visible bypass, or Mode B remote coordinator VM + batched RPC).
    pub fn set_remote_mode(&self, mode: RemoteVisibilityFilterMode) {
        *self
            .remote_mode
            .lock()
            .expect("VisibilityFilterExec remote_mode lock poisoned") = mode;
    }

    pub fn remote_mode(&self) -> RemoteVisibilityFilterMode {
        self.remote_mode
            .lock()
            .expect("VisibilityFilterExec remote_mode lock poisoned")
            .clone()
    }

    pub fn is_remote_all_visible_bypass(&self) -> bool {
        matches!(
            self.remote_mode(),
            RemoteVisibilityFilterMode::AllVisibleBypass
        )
    }

    /// True when this node must run on the coordinator (Mode A) rather than on remote workers.
    pub fn requires_coordinator(&self) -> bool {
        matches!(
            self.remote_mode(),
            RemoteVisibilityFilterMode::CoordinatorPinned
        )
    }

    /// Serialize for leader dispatch. The `ctid_resolvers` are live and don't travel; the worker
    /// pulls them from the scans in its decoded subtree, keyed by plan_position.
    pub fn encode_for_dispatch(&self, remote_encode_views: &[SegmentView]) -> Result<Vec<u8>> {
        let resolver_indexes: Vec<(usize, u32)> = self
            .ctid_resolvers
            .lock()
            .expect("VisibilityFilterExec ctid_resolvers lock poisoned")
            .iter()
            .enumerate()
            .filter_map(|(pos, r)| r.as_ref().map(|res| (pos, res.indexrelid)))
            .collect();
        let remote_mode = self.remote_mode();
        let remote_resolver_views = if matches!(
            remote_mode,
            RemoteVisibilityFilterMode::RemoteCoordinatorVm(_)
        ) {
            resolver_indexes
                .iter()
                .filter_map(|&(pos, _)| {
                    remote_encode_views
                        .get(pos)
                        .map(|view| (pos, view.entries().to_vec()))
                })
                .collect()
        } else {
            Vec::new()
        };
        let descriptor = VisibilityDispatchDescriptor {
            plan_pos_oids: self.plan_pos_oids.clone(),
            table_names: self.table_names.clone(),
            projection: self.projection.clone(),
            resolver_indexes,
            remote_mode,
            remote_resolver_views,
        };
        serde_json::to_vec(&descriptor).map_err(|e| {
            DataFusionError::Internal(format!("VisibilityFilterExec dispatch: serialize: {e}"))
        })
    }

    /// Rebuild from a dispatch descriptor and wire live resolvers from the decoded subtree.
    pub fn decode_for_dispatch(
        buf: &[u8],
        input: Arc<dyn ExecutionPlan>,
        ctid_resolvers: Vec<(usize, CtidResolver)>,
        decode_mode: VisibilityDecodeMode<'_>,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        let descriptor: VisibilityDispatchDescriptor =
            serde_json::from_slice(buf).map_err(|e| {
                DataFusionError::Internal(format!(
                    "VisibilityFilterExec dispatch: deserialize: {e}"
                ))
            })?;
        let mut exec = VisibilityFilterExec::try_new(
            input,
            descriptor.plan_pos_oids,
            descriptor.table_names,
            descriptor.projection,
        )?;
        exec.set_remote_mode(descriptor.remote_mode.clone());
        match decode_mode {
            VisibilityDecodeMode::RemoteWorker { callback } => match descriptor.remote_mode {
                RemoteVisibilityFilterMode::CoordinatorPinned => {
                    return Err(DataFusionError::Internal(
                        "VisibilityFilterExec dispatch: coordinator-only visibility filter \
                         was routed to a remote worker"
                            .into(),
                    ));
                }
                RemoteVisibilityFilterMode::AllVisibleBypass => {
                    for (plan_pos, resolver) in ctid_resolvers {
                        exec.set_ctid_resolver(plan_pos, resolver);
                    }
                    return Ok(Arc::new(exec));
                }
                RemoteVisibilityFilterMode::RemoteCoordinatorVm(_) => {
                    for (plan_pos, resolver) in ctid_resolvers {
                        exec.set_ctid_resolver(plan_pos, resolver);
                    }
                    for (plan_pos, indexrelid) in descriptor.resolver_indexes {
                        if exec
                            .ctid_resolvers
                            .lock()
                            .expect("VisibilityFilterExec ctid_resolvers lock poisoned")
                            .get(plan_pos)
                            .and_then(|r| r.as_ref())
                            .is_some()
                        {
                            continue;
                        }
                        let view_entries = descriptor
                            .remote_resolver_views
                            .iter()
                            .find_map(|(p, entries)| (*p == plan_pos).then(|| entries.clone()))
                            .ok_or_else(|| {
                                DataFusionError::Internal(format!(
                                    "VisibilityFilterExec dispatch: missing remote segment view \
                                     for plan_position {plan_pos}"
                                ))
                            })?;
                        let ffhelper = open_rebuilt_ffhelper(
                            indexrelid,
                            &[],
                            MvccSatisfies::RemoteWorker(SegmentView::new(view_entries)),
                            RelationOpenMode::RemoteAccessShareLock,
                        )?;
                        exec.set_ctid_resolver(
                            plan_pos,
                            CtidResolver::new(indexrelid, ffhelper, None),
                        );
                    }
                    exec.remote_visibility_callback = Some(callback);
                    return Ok(Arc::new(exec));
                }
            },
            VisibilityDecodeMode::Local(index_segment_views) => {
                for (plan_pos, resolver) in ctid_resolvers {
                    exec.set_ctid_resolver(plan_pos, resolver);
                }
                for (plan_pos, indexrelid) in descriptor.resolver_indexes {
                    if exec
                        .ctid_resolvers
                        .lock()
                        .expect("VisibilityFilterExec ctid_resolvers lock poisoned")
                        .get(plan_pos)
                        .and_then(|r| r.as_ref())
                        .is_some()
                    {
                        continue;
                    }
                    let view = index_segment_views.get(plan_pos).cloned().ok_or_else(|| {
                        DataFusionError::Internal(format!(
                            "VisibilityFilterExec dispatch: missing segment view for plan_position {plan_pos}"
                        ))
                    })?;
                    let ffhelper = open_rebuilt_ffhelper(
                        indexrelid,
                        &[],
                        MvccSatisfies::ParallelWorker(view),
                        RelationOpenMode::LocalOpen,
                    )?;
                    exec.set_ctid_resolver(plan_pos, CtidResolver::new(indexrelid, ffhelper, None));
                }
            }
        }
        Ok(Arc::new(exec))
    }
}

impl EmbeddedProjection for VisibilityFilterExec {
    fn with_projection(&self, projection: Option<Vec<usize>>) -> Result<Self> {
        self.with_projection(projection)
    }
}

impl DisplayAs for VisibilityFilterExec {
    fn fmt_as(&self, _t: DisplayFormatType, f: &mut fmt::Formatter) -> fmt::Result {
        let mut pruned_tables = Vec::new();
        if let Some(ref proj) = self.projection {
            let input_schema = self.input.schema();
            for (&(plan_pos, _), table_name) in self.plan_pos_oids.iter().zip(&self.table_names) {
                let ctid_col = CtidColumn::new(plan_pos).to_string();
                if let Some((idx, _)) = input_schema.column_with_name(&ctid_col)
                    && !proj.contains(&idx)
                {
                    pruned_tables.push(table_name.as_str());
                }
            }
        }
        if pruned_tables.is_empty() {
            write!(
                f,
                "VisibilityFilterExec: tables=[{}]",
                self.table_names.join(", ")
            )
        } else {
            write!(
                f,
                "VisibilityFilterExec: tables=[{}], pruned=[{}]",
                self.table_names.join(", "),
                pruned_tables.join(", ")
            )
        }
    }
}

impl ExecutionPlan for VisibilityFilterExec {
    fn name(&self) -> &str {
        "VisibilityFilterExec"
    }

    fn metrics(&self) -> Option<MetricsSet> {
        Some(self.metrics.clone_inner())
    }

    fn properties(&self) -> &Arc<PlanProperties> {
        &self.properties
    }

    fn children(&self) -> Vec<&Arc<dyn ExecutionPlan>> {
        vec![&self.input]
    }

    // Invisible rows are dropped batch by batch and the rest keep their order, as the
    // equivalence properties copied from the input already claim. Without this, a `SortExec`
    // below this node looks unnecessary to `EnforceSorting` and is removed.
    fn maintains_input_order(&self) -> Vec<bool> {
        vec![true]
    }

    fn apply_expressions(
        &self,
        _f: &mut dyn FnMut(
            &Arc<dyn datafusion::physical_plan::PhysicalExpr>,
        ) -> Result<TreeNodeRecursion>,
    ) -> Result<TreeNodeRecursion> {
        Ok(TreeNodeRecursion::Continue)
    }

    fn with_new_children(
        self: Arc<Self>,
        mut children: Vec<Arc<dyn ExecutionPlan>>,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        if children.len() != 1 {
            return Err(DataFusionError::Internal(format!(
                "VisibilityFilterExec requires exactly 1 child, got {}",
                children.len()
            )));
        }
        let resolvers = self
            .ctid_resolvers
            .lock()
            .expect("VisibilityFilterExec ctid_resolvers lock poisoned")
            .clone();
        let mut new_node = VisibilityFilterExec::try_new(
            children.remove(0),
            self.plan_pos_oids.clone(),
            self.table_names.clone(),
            self.projection.clone(),
        )?;
        *new_node
            .ctid_resolvers
            .lock()
            .expect("VisibilityFilterExec ctid_resolvers lock poisoned") = resolvers;
        new_node.set_remote_mode(self.remote_mode());
        new_node.remote_visibility_callback = self.remote_visibility_callback.clone();
        Ok(Arc::new(new_node))
    }

    fn try_swapping_with_projection(
        &self,
        projection: &ProjectionExec,
    ) -> Result<Option<Arc<dyn ExecutionPlan>>> {
        try_embed_projection(projection, self)
    }

    fn gather_filters_for_pushdown(
        &self,
        phase: FilterPushdownPhase,
        parent_filters: Vec<Arc<dyn datafusion::physical_expr::PhysicalExpr>>,
        _config: &datafusion::common::config::ConfigOptions,
    ) -> Result<FilterDescription> {
        if !matches!(phase, FilterPushdownPhase::Post) {
            return Ok(FilterDescription::all_unsupported(
                &parent_filters,
                &self.children(),
            ));
        }
        // VisibilityFilterExec blocks ctid_* columns (this node still filters dead rows
        // and HOT-corrects them) and allows all other columns through for filter pushdown.
        let schema = self.input.schema();
        let parent_filters = if let Some(ref proj) = self.projection {
            parent_filters
                .into_iter()
                .map(|expr| {
                    expr.transform_down(|e| {
                        if let Some(col) = e.downcast_ref::<Column>()
                            && let Some(&input_idx) = proj.get(col.index())
                            && input_idx < schema.fields().len()
                        {
                            let field = schema.field(input_idx);
                            return Ok(Transformed::yes(Arc::new(Column::new(
                                field.name(),
                                input_idx,
                            ))));
                        }
                        Ok(Transformed::no(e))
                    })
                    .map(|t| t.data)
                })
                .collect::<Result<Vec<_>>>()?
        } else {
            parent_filters
        };
        let blocked_ctid_names: std::collections::HashSet<String> = self
            .plan_pos_oids
            .iter()
            .map(|(plan_pos, _)| CtidColumn::new(*plan_pos).to_string())
            .collect();
        // Identity mapping over every column except the blocked ctids: columns absent from the
        // mapping keep their filters from being pushed down.
        let column_mapping: std::collections::HashMap<usize, usize> = schema
            .fields()
            .iter()
            .enumerate()
            .filter(|(_, f)| !blocked_ctid_names.contains(f.name()))
            .map(|(i, _)| (i, i))
            .collect();
        let child_desc = ChildFilterDescription::from_child_with_column_mapping(
            &parent_filters,
            column_mapping,
            &self.input,
        )?;
        Ok(FilterDescription::new().with_child(child_desc))
    }

    fn handle_child_pushdown_result(
        &self,
        _phase: FilterPushdownPhase,
        child_pushdown_result: datafusion::physical_plan::filter_pushdown::ChildPushdownResult,
        _config: &datafusion::common::config::ConfigOptions,
    ) -> Result<FilterPushdownPropagation<Arc<dyn ExecutionPlan>>> {
        Ok(FilterPushdownPropagation::if_all(child_pushdown_result))
    }

    fn execute(
        &self,
        partition: usize,
        context: Arc<TaskContext>,
    ) -> Result<SendableRecordBatchStream> {
        let mut input_stream = self.input.execute(partition, context)?;
        let input_schema = self.input.schema();

        if self.is_remote_all_visible_bypass() {
            let mut checked_cols: Vec<(usize, bool)> = Vec::with_capacity(self.plan_pos_oids.len());
            for &(plan_pos, _) in &self.plan_pos_oids {
                let col_name = CtidColumn::new(plan_pos).to_string();
                let (col_idx, _) = input_schema.column_with_name(&col_name).ok_or_else(|| {
                    DataFusionError::Execution(format!(
                        "VisibilityFilterExec: missing ctid column '{col_name}'"
                    ))
                })?;
                let is_pruned = self
                    .projection
                    .as_ref()
                    .is_some_and(|proj| !proj.contains(&col_idx));
                checked_cols.push((col_idx, is_pruned));
            }
            let baseline_metrics = BaselineMetrics::new(&self.metrics, partition);
            let ctids_lazy = MetricBuilder::new(&self.metrics).counter("ctids_lazy", partition);
            let projection = self.projection.clone();
            let stream_gen = async_stream::try_stream! {
                use futures::StreamExt;
                while let Some(batch_res) = input_stream.next().await {
                    let timer = baseline_metrics.elapsed_compute().timer();
                    let result = match batch_res {
                        Ok(batch) => {
                            let num_rows = batch.num_rows();
                            let mut visible_mask: Option<BooleanArray> = None;
                            if num_rows > 0 {
                                for &(col_idx, is_pruned) in &checked_cols {
                                    let ctid_array = batch
                                        .column(col_idx)
                                        .as_any()
                                        .downcast_ref::<UInt64Array>()
                                        .ok_or_else(|| {
                                            DataFusionError::Execution(format!(
                                                "VisibilityFilterExec: ctid column (idx {col_idx}) \
                                                 is not UInt64 during all-visible bypass"
                                            ))
                                        })?;
                                    let nulls = ctid_array.null_count();
                                    if !is_pruned {
                                        ctids_lazy.add(num_rows - nulls);
                                    }
                                    if nulls > 0 {
                                        let non_null = BooleanArray::from_iter(
                                            (0..num_rows).map(|i| Some(!ctid_array.is_null(i))),
                                        );
                                        visible_mask = Some(match visible_mask.take() {
                                            None => non_null,
                                            Some(prev) => and(&prev, &non_null).map_err(|e| {
                                                DataFusionError::ArrowError(Box::new(e), None)
                                            })?,
                                        });
                                    }
                                }
                            }
                            let filtered = match visible_mask {
                                Some(mask) => filter_record_batch(&batch, &mask).map_err(|e| {
                                    DataFusionError::ArrowError(Box::new(e), None)
                                })?,
                                None => batch,
                            };
                            match &projection {
                                Some(proj) => filtered
                                    .project(proj)
                                    .map_err(|e| DataFusionError::ArrowError(Box::new(e), None)),
                                None => Ok(filtered),
                            }
                        }
                        Err(e) => Err(e),
                    };
                    timer.done();
                    yield result.record_output(&baseline_metrics)?;
                }
                baseline_metrics.done();
            };
            let stream = unsafe { UnsafeSendStream::new(stream_gen, self.schema()) };
            return Ok(Box::pin(stream));
        }

        let resolvers = self
            .ctid_resolvers
            .lock()
            .expect("VisibilityFilterExec ctid_resolvers lock poisoned")
            .clone();
        let remote_mode = self.remote_mode();
        let remote_callback = self.remote_visibility_callback.clone();
        let mut checkers = crate::postgres::customscan::mpp::MainThread::new(
            crate::postgres::customscan::mpp::try_run_on_main_thread(|_| -> Result<_> {
                match (&remote_mode, &remote_callback) {
                    (RemoteVisibilityFilterMode::RemoteCoordinatorVm(maps), Some(callback)) => {
                        let mut checkers = Vec::with_capacity(self.plan_pos_oids.len());
                        for &(plan_pos, heap_oid) in &self.plan_pos_oids {
                            let col_name = CtidColumn::new(plan_pos).to_string();
                            let (col_idx, _) =
                                input_schema.column_with_name(&col_name).ok_or_else(|| {
                                    DataFusionError::Execution(format!(
                                        "VisibilityFilterExec: missing ctid column '{}'",
                                        col_name
                                    ))
                                })?;
                            let resolver = resolvers
                                .get(plan_pos)
                                .and_then(|r| r.as_ref())
                                .ok_or_else(|| {
                                    DataFusionError::Execution(format!(
                                        "VisibilityFilterExec: no ctid resolver wired for \
                                         plan_position {plan_pos}."
                                    ))
                                })?;
                            let coord_vm = maps
                                .iter()
                                .find_map(|(pos, vm)| (*pos == plan_pos).then(|| vm.clone()))
                                .unwrap_or_default();
                            let mut visibility = VisibilityChecker::remote(
                                heap_oid.to_u32(),
                                coord_vm,
                                Arc::clone(callback),
                            )
                            .with_ffhelper(Arc::clone(&resolver.ffhelper));
                            visibility.set_topk_retry_state(resolver.topk_retry_state.clone());
                            let is_pruned = self
                                .projection
                                .as_ref()
                                .is_some_and(|proj| !proj.contains(&col_idx));
                            checkers.push(CtidCheckerEntry {
                                col_idx,
                                checker: visibility,
                                state: DeferredCtidMaterializationState::default(),
                                is_pruned,
                            });
                        }
                        Ok(checkers)
                    }
                    _ => {
                        let snapshot = unsafe { pg_sys::GetActiveSnapshot() };
                        if snapshot.is_null() {
                            panic!("VisibilityFilterExec requires an active Postgres snapshot");
                        }
                        let mut checkers = Vec::with_capacity(self.plan_pos_oids.len());
                        for &(plan_pos, heap_oid) in &self.plan_pos_oids {
                            let col_name = CtidColumn::new(plan_pos).to_string();
                            let (col_idx, _) =
                                input_schema.column_with_name(&col_name).ok_or_else(|| {
                                    DataFusionError::Execution(format!(
                                        "VisibilityFilterExec: missing ctid column '{}'",
                                        col_name
                                    ))
                                })?;
                            let heaprel = PgSearchRelation::open(heap_oid);
                            let resolver = resolvers
                                .get(plan_pos)
                                .and_then(|r| r.as_ref())
                                .ok_or_else(|| {
                                    DataFusionError::Execution(format!(
                                        "VisibilityFilterExec: no ctid resolver wired for \
                                         plan_position {plan_pos}. \
                                         VisibilityCtidResolverRule must run before execute."
                                    ))
                                })?;
                            let mut visibility =
                                VisibilityChecker::with_rel_and_snap(&heaprel, snapshot)
                                    .with_ffhelper(Arc::clone(&resolver.ffhelper));
                            visibility.set_topk_retry_state(resolver.topk_retry_state.clone());
                            let is_pruned = self
                                .projection
                                .as_ref()
                                .is_some_and(|proj| !proj.contains(&col_idx));
                            checkers.push(CtidCheckerEntry {
                                col_idx,
                                checker: visibility,
                                state: DeferredCtidMaterializationState::default(),
                                is_pruned,
                            });
                        }
                        Ok(checkers)
                    }
                }
            })?,
        );

        let baseline_metrics = BaselineMetrics::new(&self.metrics, partition);
        let ctids_fetched = MetricBuilder::new(&self.metrics).counter("ctids_fetched", partition);
        let ctids_lazy = MetricBuilder::new(&self.metrics).counter("ctids_lazy", partition);
        let plan_metrics = self.metrics.clone();
        let mut remote_vis_flusher = crate::scan::execution_plan::RemoteVisMetricFlusher::default();
        let stream_input_schema = Arc::clone(&input_schema);
        let projection = self.projection.clone();
        let stream_gen = async_stream::try_stream! {
            use futures::StreamExt;
            while let Some(batch_res) = input_stream.next().await {
                let timer = baseline_metrics.elapsed_compute().timer();
                let result = match batch_res {
                    Ok(batch) => {
                        let (filtered, stats, remote_totals) =
                            crate::postgres::customscan::mpp::try_run_on_main_thread(|token| {
                                let entries = checkers.get_mut(token);
                                let (filtered, stats) =
                                    filter_batch(&stream_input_schema, entries, batch)?;
                                let mut totals = RemoteVisibilityCounters::default();
                                for entry in entries.iter() {
                                    let c = entry.checker.remote_visibility_counters();
                                    totals.rpc_calls += c.rpc_calls;
                                    totals.rpc_blocks += c.rpc_blocks;
                                    totals.rpc_ctids += c.rpc_ctids;
                                    totals.cache_hits += c.cache_hits;
                                }
                                Ok((filtered, stats, totals))
                            })?;
                        ctids_fetched.add(stats.fetched);
                        ctids_lazy.add(stats.lazy);
                        remote_vis_flusher.flush(&plan_metrics, partition, remote_totals);
                        match &projection {
                            Some(proj) => filtered
                                .project(proj)
                                .map_err(|e| DataFusionError::ArrowError(Box::new(e), None)),
                            None => Ok(filtered),
                        }
                    }
                    Err(e) => Err(e),
                };
                timer.done();

                yield result.record_output(&baseline_metrics)?;
            }
            baseline_metrics.done();
        };

        // SAFETY: `checkers` is wrapped in `MainThread`, and all `VisibilityChecker`
        // accesses and stream destruction run on the Postgres main thread via
        // `run_on_main_thread` / `drop_on_main_thread`.
        let stream = unsafe { UnsafeSendStream::new(stream_gen, self.schema()) };
        Ok(Box::pin(stream))
    }
}

// ---------------------------------------------------------------------------
// Deferred ctid materialization
// ---------------------------------------------------------------------------

/// Reusable buffers for per-segment ctid materialization.
#[derive(Default)]
pub struct DeferredCtidMaterializationState {
    resolved_ctids: Vec<Option<u64>>,
    visible_mask: Vec<bool>,
    segment_doc_ids: Vec<DocId>,
    segment_ctids: Vec<Option<u64>>,
    segment_mask: Vec<bool>,
}

/// Statistics tracking how many ctids were fetched vs stayed lazy during visibility checking.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CtidVisibilityStats {
    pub fetched: usize,
    pub lazy: usize,
}

impl std::ops::AddAssign for CtidVisibilityStats {
    fn add_assign(&mut self, other: Self) {
        self.fetched += other.fetched;
        self.lazy += other.lazy;
    }
}

/// Checks visibility of packed DocAddresses via [`VisibilityChecker::check_segment_docs_mask`] and
/// [`VisibilityChecker::check_segment_docs_lazy`].
///
/// For all-visible segments and blocks, visibility is confirmed via the visibility map fast-path without
/// reading the `ctid` fast field or accessing heap buffers.
/// For dirty blocks, fast-field CTIDs are read and verified against the heap via MVCC.
/// When `is_pruned` is false, returns `(visible_mask, Some(ctids_array), stats)` where `ctids_array`
/// contains deferred CTIDs (a mix of real CTIDs and packed DocAddresses). Downstream tuple
/// fetching in `JoinScan` resolves remaining DocAddresses in batch before calling `build_result_tuple`.
/// When `is_pruned` is true, returns `(visible_mask, None, stats)`, skipping CTID array materialization.
pub fn materialize_and_check_deferred_ctid(
    checker: &mut VisibilityChecker,
    doc_addr_array: &UInt64Array,
    state: &mut DeferredCtidMaterializationState,
    is_pruned: bool,
) -> Result<(BooleanArray, Option<ArrayRef>, CtidVisibilityStats)> {
    let num_rows = doc_addr_array.len();
    let doc_addresses = (0..num_rows)
        .filter(|&i| !doc_addr_array.is_null(i))
        .map(|i| {
            let val = doc_addr_array.value(i);
            let doc_addr = DeferredCtid(val)
                .doc_address()
                .expect("expected tagged doc address in deferred ctid column");
            (i, doc_addr)
        });

    state.visible_mask.clear();
    state.visible_mask.resize(num_rows, false);

    if !is_pruned {
        state.resolved_ctids.clear();
        state.resolved_ctids.resize(num_rows, None);
    }

    let mut stats = CtidVisibilityStats::default();
    let num_segments = checker
        .ffhelper()
        .expect("FFHelper must be configured on VisibilityChecker")
        .num_segments();
    for_each_segment(num_segments, doc_addresses, |seg_ord, rows| {
        state.segment_doc_ids.clear();
        state.segment_doc_ids.extend(rows.iter().map(|(_, id)| *id));

        if is_pruned {
            let mask = checker.check_segment_docs_mask(
                seg_ord,
                &state.segment_doc_ids,
                &mut state.segment_mask,
            );
            if let Some(err) = checker.take_remote_error() {
                return Err(DataFusionError::Execution(err).into());
            }
            mask.for_each_visible(|i| {
                state.visible_mask[rows[i].0] = true;
            });
        } else {
            let ctids = checker.check_segment_docs_lazy(
                seg_ord,
                &state.segment_doc_ids,
                &mut state.segment_ctids,
            );
            if let Some(err) = checker.take_remote_error() {
                return Err(DataFusionError::Execution(err).into());
            }
            ctids.for_each_visible(|i, ctid| {
                let row_idx = rows[i].0;
                state.visible_mask[row_idx] = true;
                state.resolved_ctids[row_idx] = Some(ctid);
            });
            for ctid_opt in &state.segment_ctids {
                match ctid_opt {
                    Some(val) if DeferredCtid(*val).is_doc_address() => {
                        stats.lazy += 1;
                    }
                    _ => {
                        stats.fetched += 1;
                    }
                }
            }
        }
        Ok(())
    })?;

    let mask = BooleanArray::from(state.visible_mask.clone());
    let maybe_resolved = if is_pruned {
        None
    } else {
        Some(uint64_array_from_options(&state.resolved_ctids))
    };
    Ok((mask, maybe_resolved, stats))
}

fn uint64_array_from_options(values: &[Option<u64>]) -> ArrayRef {
    Arc::new(UInt64Array::from_iter(values.iter().copied())) as ArrayRef
}

// ---------------------------------------------------------------------------
// Stream implementation
// ---------------------------------------------------------------------------

/// Per-plan_position state for ctid resolution and visibility checking.
struct CtidCheckerEntry {
    /// Index of the `ctid_{plan_position}` column in the batch.
    col_idx: usize,
    /// Checks heap visibility for this relation.
    checker: VisibilityChecker,
    state: DeferredCtidMaterializationState,
    /// Whether this column will be pruned by the downstream projection.
    is_pruned: bool,
}

/// Runs visibility check for a single relation's ctid column via [`materialize_and_check_deferred_ctid`].
///
/// Uses the visibility map fast-path to confirm visibility, returning `(visible_mask, maybe_resolved_ctids, stats)`.
/// For pruned columns, `maybe_resolved_ctids` is `None` to skip unnecessary Arrow array materialization.
fn check_column_visibility(
    entry: &mut CtidCheckerEntry,
    ctid_array: &UInt64Array,
) -> Result<(BooleanArray, Option<ArrayRef>, CtidVisibilityStats)> {
    materialize_and_check_deferred_ctid(
        &mut entry.checker,
        ctid_array,
        &mut entry.state,
        entry.is_pruned,
    )
}

fn filter_batch(
    schema: &SchemaRef,
    checkers: &mut [CtidCheckerEntry],
    batch: RecordBatch,
) -> Result<(RecordBatch, CtidVisibilityStats)> {
    if batch.num_rows() == 0 {
        return Ok((batch, CtidVisibilityStats::default()));
    }

    let num_rows = batch.num_rows();

    // The ctid columns arrive as packed DocAddresses and are resolved to real ctids
    // and visibility-checked by VisibilityChecker.
    let mut columns: Vec<ArrayRef> = batch.columns().to_vec();
    let mut batch_stats = CtidVisibilityStats::default();

    let mut visible_mask = None;
    for entry in checkers.iter_mut() {
        let ctid_array = columns[entry.col_idx]
            .as_any()
            .downcast_ref::<UInt64Array>()
            .ok_or_else(|| {
                DataFusionError::Execution(format!(
                    "VisibilityFilterExec: ctid column (idx {}) is not UInt64 \
                     during visibility checking",
                    entry.col_idx
                ))
            })?;

        let (current_mask, maybe_resolved, stats) = check_column_visibility(entry, ctid_array)?;
        batch_stats += stats;
        visible_mask = Some(match visible_mask.take() {
            None => current_mask,
            Some(mask) => and(&mask, &current_mask)
                .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?,
        });
        if let Some(resolved) = maybe_resolved {
            columns[entry.col_idx] = resolved;
        }
    }

    let visible_mask = visible_mask.unwrap_or_else(|| BooleanArray::from(vec![true; num_rows]));
    let visible_count = visible_mask
        .iter()
        .filter(|visible| matches!(visible, Some(true)))
        .count();
    let resolved_batch = RecordBatch::try_new(schema.clone(), columns)
        .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
    if visible_count == num_rows {
        return Ok((resolved_batch, batch_stats));
    }
    let filtered_batch = filter_record_batch(&resolved_batch, &visible_mask)
        .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
    Ok((filtered_batch, batch_stats))
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use std::collections::BTreeSet;
    use std::sync::Arc;

    use datafusion::catalog::default_table_source::DefaultTableSource;
    use datafusion::common::Result;
    use datafusion::logical_expr::{LogicalPlan, LogicalPlanBuilder, col};
    use datafusion::optimizer::OptimizerRule;
    use datafusion::optimizer::optimizer::OptimizerContext;
    use pgrx::pg_sys;
    use pgrx::prelude::*;

    use crate::index::fast_fields_helper::WhichFastField;
    use crate::postgres::customscan::joinscan::CtidColumn;
    use crate::postgres::customscan::joinscan::visibility_filter::{
        VisibilityFilterNode, VisibilityFilterOptimizerRule,
    };
    use crate::scan::{PgSearchTableProvider, ScanInfo, VisibilityMode};

    const TEST_PLAN_POS: usize = 0;

    fn make_rule() -> VisibilityFilterOptimizerRule {
        VisibilityFilterOptimizerRule::new()
    }

    fn make_ctid_plan(
        plan_position: usize,
        heap_oid: pg_sys::Oid,
        alias: Option<&str>,
    ) -> Result<LogicalPlan> {
        let mut scan_info = ScanInfo::new(
            1,
            heap_oid,
            pgrx::pg_sys::InvalidOid,
            crate::scan::ScanMode::all(),
        );
        if let Some(alias) = alias {
            scan_info = scan_info.with_alias(alias);
        }
        let mut provider = PgSearchTableProvider::new(scan_info, vec![WhichFastField::Ctid], None);
        provider.configure_deferred_outputs(
            &crate::api::HashSet::default(),
            VisibilityMode::Deferred { plan_position },
        );

        LogicalPlanBuilder::scan(
            alias.unwrap_or("test_table"),
            Arc::new(DefaultTableSource::new(Arc::new(provider))),
            None,
        )?
        .build()
    }

    fn count_visibility_nodes(plan: &LogicalPlan) -> usize {
        let current = match plan {
            LogicalPlan::Extension(ext)
                if ext
                    .node
                    .as_any()
                    .downcast_ref::<VisibilityFilterNode>()
                    .is_some() =>
            {
                1
            }
            _ => 0,
        };
        current
            + plan
                .inputs()
                .iter()
                .map(|child| count_visibility_nodes(child))
                .sum::<usize>()
    }

    fn limit_child_is_visibility(plan: &LogicalPlan) -> bool {
        let LogicalPlan::Limit(limit) = plan else {
            return false;
        };
        let LogicalPlan::Extension(ext) = limit.input.as_ref() else {
            return false;
        };
        ext.node
            .as_any()
            .downcast_ref::<VisibilityFilterNode>()
            .is_some()
    }

    /// Returns true if the first child of a barrier node is a VisibilityFilterNode.
    fn first_child_is_visibility(plan: &LogicalPlan) -> bool {
        let children = plan.inputs();
        let Some(child) = children.first() else {
            return false;
        };
        let LogicalPlan::Extension(ext) = child else {
            return false;
        };
        ext.node
            .as_any()
            .downcast_ref::<VisibilityFilterNode>()
            .is_some()
    }

    /// Helper to assert barrier injection + idempotency.
    fn assert_barrier_injection(plan: LogicalPlan) -> Result<()> {
        let config = OptimizerContext::new();
        let rule = make_rule();

        let first = rule.rewrite(plan, &config)?;
        assert!(first.transformed, "first pass should transform");
        assert_eq!(count_visibility_nodes(&first.data), 1);
        assert!(
            first_child_is_visibility(&first.data),
            "visibility should be inserted below barrier"
        );

        let second = rule.rewrite(first.data.clone(), &config)?;
        assert!(!second.transformed, "second pass should be idempotent");
        assert_eq!(count_visibility_nodes(&second.data), 1);
        assert_eq!(first.data, second.data);
        Ok(())
    }

    #[pg_test]
    fn single_scan_without_reduction_is_not_transformed() -> Result<()> {
        let config = OptimizerContext::new();
        let rule = make_rule();
        let plan = make_ctid_plan(TEST_PLAN_POS, pg_sys::Oid::from(42), Some("test_table"))?;

        let result = rule.rewrite(plan, &config)?;
        assert!(!result.transformed);
        assert_eq!(count_visibility_nodes(&result.data), 0);
        Ok(())
    }

    #[pg_test]
    fn root_injection_is_idempotent() -> Result<()> {
        let config = OptimizerContext::new();
        let rule = make_rule();
        let plan = LogicalPlanBuilder::from(make_ctid_plan(
            TEST_PLAN_POS,
            pg_sys::Oid::from(42),
            Some("test_table"),
        )?)
        .filter(
            col(CtidColumn::new(TEST_PLAN_POS).to_string()).gt(datafusion::logical_expr::lit(10)),
        )?
        .build()?;

        let first = rule.rewrite(plan, &config)?;
        assert!(first.transformed);
        assert_eq!(count_visibility_nodes(&first.data), 1);

        let second = rule.rewrite(first.data.clone(), &config)?;
        assert!(!second.transformed);
        assert_eq!(count_visibility_nodes(&second.data), 1);
        assert_eq!(first.data, second.data);
        Ok(())
    }

    /// Builds a barrier plan, asserts injection + idempotency.
    fn assert_barrier(build: impl FnOnce(LogicalPlanBuilder) -> Result<LogicalPlan>) -> Result<()> {
        let plan = build(
            LogicalPlanBuilder::from(make_ctid_plan(
                TEST_PLAN_POS,
                pg_sys::Oid::from(42),
                Some("test_table"),
            )?)
            .filter(
                col(CtidColumn::new(TEST_PLAN_POS).to_string())
                    .gt(datafusion::logical_expr::lit(10)),
            )?,
        )?;
        assert_barrier_injection(plan)
    }

    #[pg_test]
    fn inserts_visibility_below_limit_barrier() -> Result<()> {
        let config = OptimizerContext::new();
        let rule = make_rule();
        let plan = LogicalPlanBuilder::from(make_ctid_plan(
            TEST_PLAN_POS,
            pg_sys::Oid::from(42),
            Some("test_table"),
        )?)
        .filter(
            col(CtidColumn::new(TEST_PLAN_POS).to_string()).gt(datafusion::logical_expr::lit(10)),
        )?
        .limit(0, Some(5))?
        .build()?;

        let first = rule.rewrite(plan, &config)?;
        assert!(first.transformed);
        assert!(limit_child_is_visibility(&first.data));
        assert_eq!(count_visibility_nodes(&first.data), 1);

        let second = rule.rewrite(first.data.clone(), &config)?;
        assert!(!second.transformed);
        assert_eq!(first.data, second.data);
        Ok(())
    }

    #[pg_test]
    fn inserts_visibility_below_aggregate_barrier() -> Result<()> {
        use datafusion::functions_aggregate::count::count;
        assert_barrier(|b| {
            b.aggregate(
                Vec::<datafusion::logical_expr::Expr>::new(),
                vec![count(col(CtidColumn::new(TEST_PLAN_POS).to_string()))],
            )?
            .build()
        })
    }

    #[pg_test]
    fn inserts_visibility_below_distinct_barrier() -> Result<()> {
        assert_barrier(|b| b.distinct()?.build())
    }

    #[pg_test]
    fn inserts_visibility_below_sort_with_fetch_barrier() -> Result<()> {
        assert_barrier(|b| {
            b.sort_with_limit(
                vec![col(CtidColumn::new(TEST_PLAN_POS).to_string()).sort(true, false)],
                Some(10),
            )?
            .build()
        })
    }

    #[pg_test]
    fn sort_without_fetch_is_not_barrier() -> Result<()> {
        let config = OptimizerContext::new();
        let rule = make_rule();
        let plan = LogicalPlanBuilder::from(make_ctid_plan(
            TEST_PLAN_POS,
            pg_sys::Oid::from(42),
            Some("test_table"),
        )?)
        .filter(
            col(CtidColumn::new(TEST_PLAN_POS).to_string()).gt(datafusion::logical_expr::lit(10)),
        )?
        .sort(vec![
            col(CtidColumn::new(TEST_PLAN_POS).to_string()).sort(true, false),
        ])?
        .build()?;

        let result = rule.rewrite(plan, &config)?;
        assert!(result.transformed);
        assert_eq!(count_visibility_nodes(&result.data), 1);
        assert!(!first_child_is_visibility(&result.data));
        Ok(())
    }

    #[pg_test]
    fn multi_relation_join() -> Result<()> {
        let config = OptimizerContext::new();

        const POS_A: usize = 0;
        const POS_B: usize = 1;
        let oid_a = pg_sys::Oid::from(42);
        let oid_b = pg_sys::Oid::from(43);

        let rule = VisibilityFilterOptimizerRule::new();

        // Build two leaf scans and join them (inner join = not a barrier).
        let left = make_ctid_plan(POS_A, oid_a, Some("a"))?;
        let right = make_ctid_plan(POS_B, oid_b, Some("b"))?;

        let plan = LogicalPlanBuilder::from(left).cross_join(right)?.build()?;

        let first = rule.rewrite(plan, &config)?;
        assert!(first.transformed);
        // Both plan_positions should get visibility — single node at root covers both.
        assert_eq!(count_visibility_nodes(&first.data), 1);

        // Extract the VisibilityFilterNode and check it covers both plan_positions.
        if let LogicalPlan::Extension(ext) = &first.data {
            let vf = ext
                .node
                .as_any()
                .downcast_ref::<VisibilityFilterNode>()
                .expect("root should be VisibilityFilterNode");
            let positions: BTreeSet<usize> = vf.plan_pos_oids.iter().map(|(p, _)| *p).collect();
            assert!(positions.contains(&POS_A));
            assert!(positions.contains(&POS_B));
        } else {
            panic!("expected root to be VisibilityFilterNode");
        }

        let second = rule.rewrite(first.data.clone(), &config)?;
        assert!(!second.transformed);
        assert_eq!(count_visibility_nodes(&second.data), 1);
        Ok(())
    }

    /// Helper: builds a two-table join of the given type, runs the optimizer,
    /// and asserts partial-barrier structure: the forced child (index
    /// `forced_child`, 0=left, 1=right) is wrapped with visibility at the
    /// join, the preserved child is deferred to the root.
    fn assert_partial_barrier_join(
        join_type: datafusion::common::JoinType,
        forced_child: usize,
    ) -> Result<()> {
        let config = OptimizerContext::new();

        const POS_A: usize = 0;
        const POS_B: usize = 1;
        let oid_a = pg_sys::Oid::from(42);
        let oid_b = pg_sys::Oid::from(43);

        let (preserved_pos, preserved_oid, forced_pos, forced_oid) = if forced_child == 1 {
            (POS_A, oid_a, POS_B, oid_b)
        } else {
            (POS_B, oid_b, POS_A, oid_a)
        };

        let rule = VisibilityFilterOptimizerRule::new();

        let left = make_ctid_plan(POS_A, oid_a, Some("a"))?;
        let right = make_ctid_plan(POS_B, oid_b, Some("b"))?;

        let plan = LogicalPlanBuilder::from(left)
            .join_on(
                right,
                join_type,
                vec![
                    col(CtidColumn::new(POS_A).to_string())
                        .eq(col(CtidColumn::new(POS_B).to_string())),
                ],
            )?
            .build()?;

        let first = rule.rewrite(plan, &config)?;
        assert!(
            first.transformed,
            "{join_type:?}: first pass should transform"
        );
        // The checked side's filter would sit right below the join, where
        // nothing has reduced its rows yet, so it stays eager and only the
        // preserved side defers.
        assert_eq!(
            count_visibility_nodes(&first.data),
            1,
            "{join_type:?}: expected 1 visibility node"
        );

        // Root should be a VisibilityFilterNode covering the preserved side.
        let LogicalPlan::Extension(root_ext) = &first.data else {
            panic!("{join_type:?}: expected root to be VisibilityFilterNode");
        };
        let root_vf = root_ext
            .node
            .as_any()
            .downcast_ref::<VisibilityFilterNode>()
            .expect("root should be VisibilityFilterNode");
        assert_eq!(
            root_vf.plan_pos_oids,
            vec![(preserved_pos, preserved_oid)],
            "{join_type:?}: root visibility should cover preserved side"
        );

        // Under the root visibility node should be the join.
        let LogicalPlan::Join(join) = &root_vf.input else {
            panic!("{join_type:?}: expected child of root visibility to be Join");
        };

        let (forced_plan, preserved_plan) = if forced_child == 1 {
            (join.right.as_ref(), join.left.as_ref())
        } else {
            (join.left.as_ref(), join.right.as_ref())
        };

        let _ = (forced_pos, forced_oid);
        for (side, child) in [("forced", forced_plan), ("preserved", preserved_plan)] {
            assert!(
                !matches!(child, LogicalPlan::Extension(ext)
                    if ext.node.as_any().downcast_ref::<VisibilityFilterNode>().is_some()),
                "{join_type:?}: {side} child should NOT be wrapped with VisibilityFilterNode"
            );
        }

        let second = rule.rewrite(first.data.clone(), &config)?;
        assert!(
            !second.transformed,
            "{join_type:?}: second pass should be idempotent"
        );
        assert_eq!(count_visibility_nodes(&second.data), 1);
        Ok(())
    }

    /// A reduction below the checked side changes the answer: deferring past
    /// that reduction pays, so the partial barrier forces the check below the
    /// join.
    #[pg_test]
    fn left_join_reduced_checked_side_forces_visibility_below_join() -> Result<()> {
        let config = OptimizerContext::new();

        const POS_A: usize = 0;
        const POS_B: usize = 1;
        let oid_a = pg_sys::Oid::from(42);
        let oid_b = pg_sys::Oid::from(43);

        let rule = VisibilityFilterOptimizerRule::new();

        let left = make_ctid_plan(POS_A, oid_a, Some("a"))?;
        let right = LogicalPlanBuilder::from(make_ctid_plan(POS_B, oid_b, Some("b"))?)
            .filter(col(CtidColumn::new(POS_B).to_string()).gt(datafusion::logical_expr::lit(10)))?
            .build()?;

        let plan = LogicalPlanBuilder::from(left)
            .join_on(
                right,
                datafusion::common::JoinType::Left,
                vec![
                    col(CtidColumn::new(POS_A).to_string())
                        .eq(col(CtidColumn::new(POS_B).to_string())),
                ],
            )?
            .build()?;

        let first = rule.rewrite(plan, &config)?;
        assert!(first.transformed, "first pass should transform");
        assert_eq!(count_visibility_nodes(&first.data), 2);

        let LogicalPlan::Extension(root_ext) = &first.data else {
            panic!("expected root to be VisibilityFilterNode");
        };
        let root_vf = root_ext
            .node
            .as_any()
            .downcast_ref::<VisibilityFilterNode>()
            .expect("root should be VisibilityFilterNode");
        assert_eq!(
            root_vf.plan_pos_oids,
            vec![(POS_A, oid_a)],
            "root visibility should cover the preserved side"
        );

        let LogicalPlan::Join(join) = &root_vf.input else {
            panic!("expected child of root visibility to be Join");
        };
        let LogicalPlan::Extension(forced_ext) = join.right.as_ref() else {
            panic!("expected checked child to be wrapped with VisibilityFilterNode");
        };
        let forced_vf = forced_ext
            .node
            .as_any()
            .downcast_ref::<VisibilityFilterNode>()
            .expect("checked child should be VisibilityFilterNode");
        assert_eq!(forced_vf.plan_pos_oids, vec![(POS_B, oid_b)]);

        let second = rule.rewrite(first.data.clone(), &config)?;
        assert!(!second.transformed, "second pass should be idempotent");
        Ok(())
    }

    #[pg_test]
    fn left_join_forces_right_side_visibility_at_join() -> Result<()> {
        assert_partial_barrier_join(datafusion::common::JoinType::Left, 1)
    }

    #[pg_test]
    fn right_join_forces_left_side_visibility_at_join() -> Result<()> {
        assert_partial_barrier_join(datafusion::common::JoinType::Right, 0)
    }

    #[pg_test]
    fn left_semi_join_defers_preserved_side() -> Result<()> {
        assert_partial_barrier_join(datafusion::common::JoinType::LeftSemi, 1)
    }

    #[pg_test]
    fn left_anti_join_defers_preserved_side() -> Result<()> {
        assert_partial_barrier_join(datafusion::common::JoinType::LeftAnti, 1)
    }

    #[pg_test]
    fn right_semi_join_defers_preserved_side() -> Result<()> {
        assert_partial_barrier_join(datafusion::common::JoinType::RightSemi, 0)
    }

    #[pg_test]
    fn right_anti_join_defers_preserved_side() -> Result<()> {
        assert_partial_barrier_join(datafusion::common::JoinType::RightAnti, 0)
    }

    /// A Full barrier holds every check below it, so with nothing reducing
    /// under the join both scans keep their in-scan checks.
    #[pg_test]
    fn full_join_without_reduction_keeps_in_scan_checks() -> Result<()> {
        let config = OptimizerContext::new();

        const POS_A: usize = 0;
        const POS_B: usize = 1;

        let rule = VisibilityFilterOptimizerRule::new();

        let left = make_ctid_plan(POS_A, pg_sys::Oid::from(42), Some("a"))?;
        let right = make_ctid_plan(POS_B, pg_sys::Oid::from(43), Some("b"))?;

        let plan = LogicalPlanBuilder::from(left)
            .join_on(
                right,
                datafusion::common::JoinType::Full,
                vec![
                    col(CtidColumn::new(POS_A).to_string())
                        .eq(col(CtidColumn::new(POS_B).to_string())),
                ],
            )?
            .build()?;

        let result = rule.rewrite(plan, &config)?;
        assert!(!result.transformed);
        assert_eq!(count_visibility_nodes(&result.data), 0);
        Ok(())
    }

    /// A reduction under one side of a Full barrier makes deferring that
    /// side pay; the other side keeps its in-scan check.
    #[pg_test]
    fn full_join_reduced_side_checks_below_join() -> Result<()> {
        let config = OptimizerContext::new();

        const POS_A: usize = 0;
        const POS_B: usize = 1;
        let oid_b = pg_sys::Oid::from(43);

        let rule = VisibilityFilterOptimizerRule::new();

        let left = make_ctid_plan(POS_A, pg_sys::Oid::from(42), Some("a"))?;
        let right = LogicalPlanBuilder::from(make_ctid_plan(POS_B, oid_b, Some("b"))?)
            .filter(col(CtidColumn::new(POS_B).to_string()).gt(datafusion::logical_expr::lit(10)))?
            .build()?;

        let plan = LogicalPlanBuilder::from(left)
            .join_on(
                right,
                datafusion::common::JoinType::Full,
                vec![
                    col(CtidColumn::new(POS_A).to_string())
                        .eq(col(CtidColumn::new(POS_B).to_string())),
                ],
            )?
            .build()?;

        let first = rule.rewrite(plan, &config)?;
        assert!(first.transformed, "first pass should transform");
        assert_eq!(count_visibility_nodes(&first.data), 1);

        let LogicalPlan::Join(join) = &first.data else {
            panic!("expected root to be Join");
        };
        let LogicalPlan::Extension(ext) = join.right.as_ref() else {
            panic!("expected reduced child to be wrapped with VisibilityFilterNode");
        };
        let vf = ext
            .node
            .as_any()
            .downcast_ref::<VisibilityFilterNode>()
            .expect("reduced child should be VisibilityFilterNode");
        assert_eq!(vf.plan_pos_oids, vec![(POS_B, oid_b)]);

        let second = rule.rewrite(first.data.clone(), &config)?;
        assert!(!second.transformed, "second pass should be idempotent");
        Ok(())
    }

    #[pg_test]
    fn visibility_node_necessary_children_exprs_preserves_required_ctids() -> Result<()> {
        use datafusion::logical_expr::UserDefinedLogicalNodeCore;

        const POS_A: usize = 0;
        const POS_B: usize = 1;
        let left = make_ctid_plan(POS_A, pg_sys::Oid::from(42), Some("a"))?;
        let right = make_ctid_plan(POS_B, pg_sys::Oid::from(43), Some("b"))?;
        let joined = LogicalPlanBuilder::from(left).cross_join(right)?.build()?;

        let ctid_a_idx = joined
            .schema()
            .index_of_column_by_name(None, "ctid_0")
            .unwrap();
        let ctid_b_idx = joined
            .schema()
            .index_of_column_by_name(None, "ctid_1")
            .unwrap();

        let vf = VisibilityFilterNode::new(
            joined,
            vec![
                (POS_A, pg_sys::Oid::from(42)),
                (POS_B, pg_sys::Oid::from(43)),
            ],
            vec!["a".to_string(), "b".to_string()],
        );

        let needed_by_parent = vec![ctid_a_idx];
        let children_exprs = vf.necessary_children_exprs(&needed_by_parent).unwrap();

        assert_eq!(children_exprs.len(), 1);
        let requested_indices: BTreeSet<usize> = children_exprs[0].iter().copied().collect();
        assert!(requested_indices.contains(&ctid_a_idx));
        assert!(requested_indices.contains(&ctid_b_idx));

        let vf_only_a = VisibilityFilterNode::new(
            vf.input.clone(),
            vec![(POS_A, pg_sys::Oid::from(42))],
            vec!["a".to_string()],
        );
        let children_exprs_only_a = vf_only_a
            .necessary_children_exprs(&needed_by_parent)
            .unwrap();
        let requested_indices_only_a: BTreeSet<usize> =
            children_exprs_only_a[0].iter().copied().collect();
        assert!(requested_indices_only_a.contains(&ctid_a_idx));
        assert!(!requested_indices_only_a.contains(&ctid_b_idx));

        Ok(())
    }

    #[pg_test]
    fn wrap_with_visibility_merges_existing_node() -> Result<()> {
        use super::{wrap_with_visibility, wrap_with_visibility_if_needed};
        use crate::scan::table_provider::VisibilitySourceMetadata;
        use std::collections::BTreeMap;

        const POS_A: usize = 0;
        const POS_B: usize = 1;
        let left = make_ctid_plan(POS_A, pg_sys::Oid::from(42), Some("a"))?;
        let right = make_ctid_plan(POS_B, pg_sys::Oid::from(43), Some("b"))?;
        let joined = LogicalPlanBuilder::from(left).cross_join(right)?.build()?;

        let mut metadata = BTreeMap::new();
        metadata.insert(
            POS_A,
            VisibilitySourceMetadata {
                plan_position: POS_A,
                heap_oid: pg_sys::Oid::from(42),
                table_name: "a".to_string(),
            },
        );
        metadata.insert(
            POS_B,
            VisibilitySourceMetadata {
                plan_position: POS_B,
                heap_oid: pg_sys::Oid::from(43),
                table_name: "b".to_string(),
            },
        );

        let wrapped_a = wrap_with_visibility(joined, &BTreeSet::from([POS_A]), &metadata)?;
        let wrapped_both =
            wrap_with_visibility_if_needed(wrapped_a, &BTreeSet::from([POS_A, POS_B]), &metadata)?;
        assert!(wrapped_both.transformed);

        // There should only be 1 VisibilityFilterNode, not 2 nested ones:
        assert_eq!(count_visibility_nodes(&wrapped_both.data), 1);
        let LogicalPlan::Extension(ext) = &wrapped_both.data else {
            panic!("expected Extension");
        };
        let vf = ext
            .node
            .as_any()
            .downcast_ref::<VisibilityFilterNode>()
            .unwrap();
        assert_eq!(
            vf.plan_pos_oids,
            vec![
                (POS_A, pg_sys::Oid::from(42)),
                (POS_B, pg_sys::Oid::from(43)),
            ]
        );

        Ok(())
    }

    #[pg_test]
    fn visibility_filter_exec_projection_and_explain() -> Result<()> {
        use super::VisibilityFilterExec;
        use arrow_schema::{DataType, Field, Schema};
        use datafusion::physical_plan::empty::EmptyExec;

        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("ctid_0", DataType::UInt64, false),
            Field::new("score", DataType::Float32, false),
            Field::new("ctid_1", DataType::UInt64, false),
        ]));
        let child = Arc::new(EmptyExec::new(schema));
        let plan_pos_oids = vec![(0, pg_sys::Oid::from(100)), (1, pg_sys::Oid::from(101))];
        let table_names = vec!["c".to_string(), "p".to_string()];

        // No projection:
        let vf =
            VisibilityFilterExec::new(child.clone(), plan_pos_oids.clone(), table_names.clone())?;
        assert_eq!(vf.projection(), None);
        assert_eq!(
            datafusion::physical_plan::displayable(&vf)
                .one_line()
                .to_string()
                .trim(),
            "VisibilityFilterExec: tables=[c, p]"
        );

        // Projection keeping both ctids:
        let vf_both = vf.with_projection(Some(vec![0, 1, 3]))?;
        assert_eq!(vf_both.projection(), Some(&[0, 1, 3][..]));
        assert_eq!(
            datafusion::physical_plan::displayable(&vf_both)
                .one_line()
                .to_string()
                .trim(),
            "VisibilityFilterExec: tables=[c, p]"
        );

        // Projection pruning table p (ctid_1 at index 3):
        let vf_pruned_p = vf.with_projection(Some(vec![0, 1, 2]))?;
        assert_eq!(vf_pruned_p.projection(), Some(&[0, 1, 2][..]));
        assert_eq!(
            datafusion::physical_plan::displayable(&vf_pruned_p)
                .one_line()
                .to_string()
                .trim(),
            "VisibilityFilterExec: tables=[c, p], pruned=[p]"
        );

        // Projection pruning both tables (keeping only id and score):
        let vf_pruned_both = vf.with_projection(Some(vec![0, 2]))?;
        assert_eq!(vf_pruned_both.projection(), Some(&[0, 2][..]));
        assert_eq!(
            datafusion::physical_plan::displayable(&vf_pruned_both)
                .one_line()
                .to_string()
                .trim(),
            "VisibilityFilterExec: tables=[c, p], pruned=[c, p]"
        );

        Ok(())
    }

    #[pg_test]
    fn visibility_filter_exec_try_swapping_with_projection() -> Result<()> {
        use super::VisibilityFilterExec;
        use arrow_schema::{DataType, Field, Schema};
        use datafusion::physical_expr::expressions::Column;
        use datafusion::physical_plan::ExecutionPlan;
        use datafusion::physical_plan::empty::EmptyExec;
        use datafusion::physical_plan::projection::ProjectionExec;

        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("ctid_0", DataType::UInt64, false),
            Field::new("score", DataType::Float32, false),
            Field::new("ctid_1", DataType::UInt64, false),
        ]));
        let child = Arc::new(EmptyExec::new(schema));
        let vf = Arc::new(VisibilityFilterExec::new(
            child,
            vec![(0, pg_sys::Oid::from(100)), (1, pg_sys::Oid::from(101))],
            vec!["c".to_string(), "p".to_string()],
        )?);

        // Projection above VisibilityFilterExec: keep id (0), ctid_0 (1), score (2), drop ctid_1 (3)
        let proj_exprs = vec![
            (
                Arc::new(Column::new("id", 0)) as Arc<dyn datafusion::physical_plan::PhysicalExpr>,
                "id".to_string(),
            ),
            (
                Arc::new(Column::new("ctid_0", 1))
                    as Arc<dyn datafusion::physical_plan::PhysicalExpr>,
                "ctid_0".to_string(),
            ),
            (
                Arc::new(Column::new("score", 2))
                    as Arc<dyn datafusion::physical_plan::PhysicalExpr>,
                "score".to_string(),
            ),
        ];
        let projection = ProjectionExec::try_new(proj_exprs, vf.clone())?;

        let swapped = vf.try_swapping_with_projection(&projection)?;
        assert!(swapped.is_some());
        let new_plan = swapped.unwrap();

        let new_vf = new_plan
            .downcast_ref::<VisibilityFilterExec>()
            .expect("should be VisibilityFilterExec");
        assert_eq!(new_vf.projection(), Some(&[0, 1, 2][..]));
        assert_eq!(
            datafusion::physical_plan::displayable(new_vf)
                .one_line()
                .to_string()
                .trim(),
            "VisibilityFilterExec: tables=[c, p], pruned=[p]"
        );

        Ok(())
    }
}
