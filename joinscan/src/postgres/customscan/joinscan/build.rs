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
    clippy::not_unsafe_ptr_arg_deref,
    rustdoc::private_intra_doc_links,
    unsafe_op_in_unsafe_fn
)]

//! Data structures for JoinScan planning and serialization.
//!
//! See the [JoinScan README](README.md) for the full architecture overview.
//!
//! These structures are serialized to JSON and stored in CustomScan's custom_private
//! field, then deserialized during execution.
//!
//! Note: ORDER BY score pushdown is implemented via pathkeys on CustomPath at planning
//! time. See `pathkey_uses_scores_from_source()` in planning.rs.

use crate::api::{OrderByFeature, OrderByInfo, QueryVector};
use crate::index::fast_fields_helper::{FieldCardinality, WhichFastField};
use crate::nodecast;
use crate::postgres::customscan::pullup::{Access, ResTarget, SourceContext};
use crate::postgres::customscan::score_funcoids;
use crate::postgres::node::NodeExt;
use crate::postgres::utils::ExprContextGuard;
use crate::query::SearchQueryInput;
pub use crate::scan::ScanInfo;
use crate::schema::SearchFieldType;
use anyhow::anyhow;
use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use pgrx::{PgList, pg_sys};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::ptr::NonNull;
use std::sync::Arc;

/// DataFusion-facing relation alias helper.
///
/// JoinScan may reference the same PostgreSQL relation multiple times in one
/// DataFusion plan, so we centralize execution-time alias generation here.
#[derive(Debug, Clone, Copy)]
pub struct RelationAlias<'a> {
    name: Option<&'a str>,
}

impl<'a> RelationAlias<'a> {
    pub fn new(name: Option<&'a str>) -> Self {
        Self { name }
    }

    /// For EXPLAIN output, don't suffix the relation to make it more readable
    pub fn display(&self, index: usize) -> String {
        self.name
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("source_{}", index))
    }

    /// For DataFusion execution, suffix the relation with `index` to make it
    /// unique. PostgreSQL accepts quoted-identifier characters that
    /// DataFusion's `TableReference` bare-identifier syntax does not, so
    /// the alias is sanitized: lowercased, non-`[a-z0-9_]` characters
    /// replaced with `_`, and prefixed with `_` if the result would start
    /// with a digit. The raw alias is preserved for user-facing surfaces
    /// in [`Self::display`] and [`Self::warning_context`].
    /// See paradedb/paradedb#5525.
    pub fn execution(&self, index: usize) -> String {
        match self.name {
            Some(alias) => {
                let sanitized: String = alias
                    .chars()
                    .map(|c| {
                        if c.is_ascii_alphanumeric() || c == '_' {
                            c.to_ascii_lowercase()
                        } else {
                            '_'
                        }
                    })
                    .collect();
                let prefixed = if sanitized.chars().next().is_some_and(|c| c.is_ascii_digit()) {
                    format!("_{sanitized}")
                } else {
                    sanitized
                };
                format!("{}_{}", prefixed, index)
            }
            None => format!("source_{}", index),
        }
    }

    /// Returns a stable context label for planner warnings.
    ///
    /// Context labels should not depend on per-plan source ordering, otherwise
    /// failed exploratory paths cannot be cleared when a successful path is found.
    pub fn warning_context(&self, heaprelid: pg_sys::Oid) -> String {
        self.name
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("relid_{}", heaprelid))
    }
}

pub use ::scan::postgres::customscan::joinscan::{CtidColumn, ScoreColumn, VectorScoreColumn};

/// DataFusion/planning identity for the PostgreSQL planner root that produced a source.
///
/// We carry this through JoinScan planning so repeated RTIs from different
/// subquery roots can be disambiguated before building the DataFusion plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PlannerRootId(usize);

impl From<usize> for PlannerRootId {
    fn from(value: usize) -> Self {
        Self(value)
    }
}

impl From<*mut pg_sys::PlannerInfo> for PlannerRootId {
    fn from(value: *mut pg_sys::PlannerInfo) -> Self {
        Self(value as usize)
    }
}

/// Represents the join type for serialization.
///
/// The serde JSON shape of this enum (in particular, struct variant `Anti`)
/// is **intra-process only** - it flows leader -> worker via `custom_private`
/// within a single backend, never crosses a process or version boundary.
/// Changing the shape is safe as long as no cross-process persistence is added.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq)]
pub enum JoinType {
    #[default]
    Inner,
    Left,
    Full,
    Right,
    Semi,
    /// Anti join. `null_aware` carries the SQL `NOT IN` three-valued-logic
    /// requirement to DataFusion's `LogicalPlan::Join.null_aware`. The flag
    /// lives on the variant rather than as a separate field so the type
    /// system rejects `(Inner, null_aware: true)` at compile time instead
    /// of relying on a runtime guard.
    Anti {
        null_aware: bool,
    },
    /// LeftMark join: returns all left rows with an additional boolean "mark" column
    /// indicating whether a right-side match exists. Used to decorrelate
    /// `EXISTS` / `IN` subqueries inside disjunctive predicates such as
    /// `col IS NULL OR col IN (SELECT ...)`.
    LeftMark,
    /// RightMark join: mirror of LeftMark - returns all right rows with a
    /// boolean "mark" column indicating whether a left-side match exists.
    RightMark,
    RightSemi,
    RightAnti,
    UniqueOuter,
    UniqueInner,
}

impl fmt::Display for JoinType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            JoinType::Inner => "Inner",
            JoinType::Left => "Left",
            JoinType::Full => "Full",
            JoinType::Right => "Right",
            JoinType::Semi => "Semi",
            JoinType::Anti { .. } => "Anti",
            JoinType::LeftMark => "LeftMark",
            JoinType::RightMark => "RightMark",
            JoinType::RightSemi => "RightSemi",
            JoinType::RightAnti => "RightAnti",
            JoinType::UniqueOuter => "UniqueOuter",
            JoinType::UniqueInner => "UniqueInner",
        };
        write!(f, "{}", s)
    }
}

impl TryFrom<pg_sys::JoinType::Type> for JoinType {
    type Error = anyhow::Error;

    fn try_from(jt: pg_sys::JoinType::Type) -> Result<Self, Self::Error> {
        match jt {
            pg_sys::JoinType::JOIN_INNER => Ok(JoinType::Inner),
            pg_sys::JoinType::JOIN_LEFT => Ok(JoinType::Left),
            pg_sys::JoinType::JOIN_FULL => Ok(JoinType::Full),
            pg_sys::JoinType::JOIN_RIGHT => Ok(JoinType::Right),
            pg_sys::JoinType::JOIN_SEMI => Ok(JoinType::Semi),
            // PG only pulls up to JOIN_ANTI when the inner is non-nullable,
            // so three-valued logic doesn't apply at this entry point. The
            // null-aware case is constructed in `wrap_with_semi_anti` for
            // un-pulled-up `NOT IN`.
            pg_sys::JoinType::JOIN_ANTI => Ok(JoinType::Anti { null_aware: false }),
            #[cfg(not(feature = "pg15"))]
            pg_sys::JoinType::JOIN_RIGHT_ANTI => Ok(JoinType::RightAnti),
            #[cfg(not(any(feature = "pg15", feature = "pg16", feature = "pg17")))]
            pg_sys::JoinType::JOIN_RIGHT_SEMI => Ok(JoinType::RightSemi),
            pg_sys::JoinType::JOIN_UNIQUE_OUTER => Ok(JoinType::UniqueOuter),
            pg_sys::JoinType::JOIN_UNIQUE_INNER => Ok(JoinType::UniqueInner),
            other => Err(anyhow::anyhow!("JoinScan: unknown join type {}", other)),
        }
    }
}

/// Represents a join key column pair with type information.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JoinKeyPair {
    /// RTI of the outer (left) relation.
    pub outer_rti: pg_sys::Index,
    /// Attribute number from the outer relation.
    pub outer_attno: pg_sys::AttrNumber,
    pub outer_root_id: PlannerRootId,
    /// RTI of the inner (right) relation.
    pub inner_rti: pg_sys::Index,
    /// Attribute number from the inner relation.
    pub inner_attno: pg_sys::AttrNumber,
    pub inner_root_id: PlannerRootId,
    /// PostgreSQL type OID when both join-key columns share the same type (`None` for cross-type
    /// equalities such as `int4 = int8`).
    pub same_type_oid: Option<pg_sys::Oid>,
    /// Type length from pg_type.typlen (-1 for varlena, -2 for cstring).
    pub typlen: i16,
    /// Whether type is pass-by-value.
    pub typbyval: bool,
}

impl JoinKeyPair {
    /// Returns whether two join key pairs represent the same column equality (in either orientation).
    pub fn is_same_key(&self, other: &Self) -> bool {
        (self.outer_rti == other.outer_rti
            && self.outer_attno == other.outer_attno
            && self.inner_rti == other.inner_rti
            && self.inner_attno == other.inner_attno)
            || (self.outer_rti == other.inner_rti
                && self.outer_attno == other.inner_attno
                && self.inner_rti == other.outer_rti
                && self.inner_attno == other.outer_attno)
    }

    pub fn resolve_against<'a>(
        &self,
        left: &'a RelNode,
        right: &'a RelNode,
    ) -> Option<(JoinKeySide<'a>, JoinKeySide<'a>)> {
        if let (Some(left_source), Some(right_source)) = (
            left.source_for_rti_in_subtree(self.outer_rti, self.outer_root_id),
            right.source_for_rti_in_subtree(self.inner_rti, self.inner_root_id),
        ) {
            Some((
                (left_source, self.outer_attno),
                (right_source, self.inner_attno),
            ))
        } else if let (Some(left_source), Some(right_source)) = (
            left.source_for_rti_in_subtree(self.inner_rti, self.inner_root_id),
            right.source_for_rti_in_subtree(self.outer_rti, self.outer_root_id),
        ) {
            Some((
                (left_source, self.inner_attno),
                (right_source, self.outer_attno),
            ))
        } else {
            None
        }
    }

    /// Flip the outer/inner orientation of this key. Used when a join node's
    /// two children are swapped (e.g. canonicalizing `RightSemi` to `Semi` in
    /// [`JoinNode::canonicalize_orientation`]); the key still describes the same
    /// equality, just from the mirrored side. `same_type_oid`/`typlen`/`typbyval`
    /// describe the (single) key type and are unaffected by which side is outer.
    pub fn swap_sides(&mut self) {
        std::mem::swap(&mut self.outer_rti, &mut self.inner_rti);
        std::mem::swap(&mut self.outer_attno, &mut self.inner_attno);
    }
}

/// A join-level search predicate - a search query that applies to a specific relation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct JoinLevelSearchPredicate {
    /// The search query.
    pub query: Arc<SearchQueryInput>,
}

pub use crate::postgres::customscan::expr_eval::InputVarInfo;

/// Projection information for a child join.
/// Maps an output attribute (by index in the vector) to the source column.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ChildProjection {
    /// Simple column reference
    Column {
        rti: pg_sys::Index,
        attno: pg_sys::AttrNumber,
    },
    /// Score function
    Score { rti: pg_sys::Index },
    /// An indexed expression handled by existing fast field machinery
    IndexedExpression {
        rti: pg_sys::Index,
        field_name: String,
    },
    /// Arbitrary PG expression evaluated via PgExprUdf
    Expression {
        rti: pg_sys::Index,
        pg_expr_string: String,
        input_vars: Vec<InputVarInfo>,
        result_type_oid: pg_sys::Oid,
    },
    /// An unnested column from a LATERAL unnest join
    Unnested {
        function_rti: FunctionRti,
        source_rti: SourceRti,
        field_name: String,
    },
    /// A window function output column
    WindowAgg { agg_index: WindowAggIndex },
}

use crate::index::mvcc::MvccSatisfies;
use crate::index::reader::index::{SearchIndexManifest, SearchIndexReader};
use crate::postgres::customscan::limit_offset::LimitOffset;
use crate::postgres::customscan::range_table::get_rte;
use crate::postgres::rel::PgSearchRelation;
use crate::scan::info::RowEstimate;

use super::window_func::{WindowAgg, WindowAggIndex, WindowAggList};

/// Source information collected during planning.
///
/// This represents a relation before all required JoinScan invariants are verified.
/// Optional fields are progressively filled as planning discovers index metadata.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JoinSourceCandidate {
    pub root_id: PlannerRootId,
    pub heap_rti: pg_sys::Index,
    pub heaprelid: Option<pg_sys::Oid>,
    pub indexrelid: Option<pg_sys::Oid>,
    pub query: Option<Arc<SearchQueryInput>>,
    pub has_search_predicate: bool,
    pub alias: Option<String>,
    pub score_needed: bool,
    pub partition_by: Vec<crate::api::FieldName>,
    pub estimate: Option<RowEstimate>,
    pub estimate_from_total_docs: bool,
    pub segment_count: Option<usize>,
    pub rel_parallel_workers: Option<u32>,
}

impl JoinSourceCandidate {
    pub fn new(root_id: PlannerRootId, heap_rti: pg_sys::Index) -> Self {
        Self {
            root_id,
            heap_rti,
            heaprelid: None,
            indexrelid: None,
            query: None,
            has_search_predicate: false,
            alias: None,
            score_needed: false,
            partition_by: Vec::new(),
            estimate: None,
            estimate_from_total_docs: false,
            segment_count: None,
            rel_parallel_workers: None,
        }
    }

    pub fn with_heaprelid(mut self, oid: pg_sys::Oid) -> Self {
        self.heaprelid = Some(oid);
        self
    }

    pub fn with_alias(mut self, alias: String) -> Self {
        self.alias = Some(alias);
        self
    }

    pub fn with_index(mut self, index: &crate::postgres::rel::PgSearchRelation) -> Self {
        self.indexrelid = Some(index.oid());
        self.partition_by = index.options().partition_by();
        self
    }

    pub fn with_query(mut self, query: Arc<SearchQueryInput>) -> Self {
        self.query = Some(query);
        self
    }

    pub fn with_search_predicate(mut self) -> Self {
        self.has_search_predicate = true;
        self
    }

    pub fn has_paradedb_index(&self) -> bool {
        self.indexrelid.is_some()
    }

    pub fn has_search_predicate(&self) -> bool {
        self.has_search_predicate
    }

    pub fn alias(&self) -> Option<String> {
        self.alias.clone()
    }

    /// Check if this source contains the given RTI.
    pub fn contains_rti(&self, rti: pg_sys::Index) -> bool {
        self.heap_rti == rti
    }

    /// Calculate and store the estimated number of rows matching the query.
    ///
    /// Uses [`SearchIndexReader::mvcc_for_estimation`] (`MvccSatisfies::Snapshot` when the
    /// query has predicates that can prune segments via `.stats`, or
    /// `MvccSatisfies::LargestSegment` otherwise) for cheap estimation. When the
    /// query has heap filters or `PostgresExpression`s (which need executor
    /// state we don't have at planning time), falls back to `total_docs` as
    /// an upper bound - looser estimate but avoids evaluating Param-bearing
    /// expressions during planning (would segfault on unbound PARAM_EXEC).
    pub fn estimate_rows(&mut self) {
        if !self.has_paradedb_index() {
            return;
        }

        let indexrelid = self.indexrelid.expect("Index relid missing");
        let heaprelid = self.heaprelid.expect("Heap relid missing");

        let index_rel = PgSearchRelation::open(indexrelid);
        let heap_rel = PgSearchRelation::open(heaprelid);
        self.rel_parallel_workers = heap_rel.parallel_workers();
        let query = self
            .query
            .clone()
            .unwrap_or(Arc::new(SearchQueryInput::All));
        let row_estimate = RowEstimate::from_reltuples(heap_rel.reltuples().map(|r| r as f64));

        if query.has_postgres_expressions() || query.has_heap_filters() {
            let reader = SearchIndexReader::empty(&index_rel, MvccSatisfies::LargestSegment)
                .expect("Failed to open index reader for estimation");
            self.segment_count = Some(reader.total_segment_count());
            self.estimate = Some(RowEstimate::Known(reader.total_docs()));
            self.estimate_from_total_docs = true;
            return;
        }

        let (segment_count, estimate) =
            estimate_resolved_query(&index_rel, None, row_estimate, query);
        self.segment_count = Some(segment_count);
        self.estimate = Some(estimate);
    }
}

/// Computes `(estimated_segment_count, RowEstimate::Known(matching_docs))` for a `query` that
/// contains no unresolved `PostgresExpression`s or heap filters, reusing `manifest` when already
/// captured at execution time (`JoinSource::reestimate_solved_rows`) or opening `index_rel` at
/// plan time (`JoinSourceCandidate::estimate_rows`).
fn estimate_resolved_query(
    index_rel: &PgSearchRelation,
    manifest: Option<&SearchIndexManifest>,
    row_estimate: RowEstimate,
    query: Arc<SearchQueryInput>,
) -> (usize, RowEstimate) {
    // `expr_context` only lives until the end of this function,
    // which is fine because it is only used to get estimates.
    let expr_context = ExprContextGuard::new();
    let needs_tokenizer_manager = query.needs_tokenizer();
    let reader = match manifest {
        Some(manifest) => SearchIndexReader::from_manifest(
            manifest,
            index_rel,
            query,
            false,
            NonNull::new(expr_context.as_ptr()),
            needs_tokenizer_manager,
        ),
        None => {
            let mvcc_style = SearchIndexReader::mvcc_for_estimation(index_rel, &query);
            SearchIndexReader::open_with_context(
                index_rel,
                query,
                false,
                mvcc_style,
                NonNull::new(expr_context.as_ptr()),
                None,
                needs_tokenizer_manager,
                None,
            )
        }
    }
    .expect("Failed to open index reader for estimation");

    let estimate = reader.estimate_docs(row_estimate);
    (
        reader.estimated_segment_count(),
        RowEstimate::Known(estimate.matching_docs as u64),
    )
}

/// Represents the validated source of data for a join side used during execution.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JoinSource {
    /// Stable zero-based position of this source in `RelNode::sources()` order.
    ///
    /// This is the DataFusion-facing identity for a join source. It is assigned
    /// once when the JoinScan plan is built and then used anywhere a source
    /// must stay distinguishable inside the plan:
    /// - synthetic ctid columns are named `ctid_<plan_position>`
    /// - deferred-visibility state is tracked per source
    /// - canonical segment IDs are keyed by it
    ///
    /// `indexrelid` is not sufficient here because the same underlying index can
    /// appear more than once in a single JoinScan plan (for example a self-join,
    /// or the same source appearing multiple times in the plan). `plan_position` is
    /// the per-source identity that keeps those otherwise-identical sources distinct
    /// inside the plan.
    pub plan_position: usize,
    /// Identity of the PlannerInfo root this source originated from.
    /// Only an Option for the Default impl and for tests. All real uses
    /// contain a value
    pub root_id: Option<PlannerRootId>,
    pub scan_info: ScanInfo,
}

impl JoinSource {
    pub fn to_source_context(&self) -> SourceContext {
        let indexrel = PgSearchRelation::open(self.scan_info.indexrelid);
        SourceContext {
            heap_rti: self.scan_info.heap_rti,
            heaprel: PgSearchRelation::open(self.scan_info.heaprelid),
            indexrel: Some(indexrel),
            alias: self.scan_info.alias.clone(),
        }
    }

    pub fn root_id(&self) -> PlannerRootId {
        self.root_id
            .expect("JoinSource.root_id should always exist by the time this is called")
    }

    pub unsafe fn contains_score(&self, node: *mut pg_sys::Node) -> bool {
        let funcoids = score_funcoids();
        node.any(|node| {
            if let Some(funcexpr) = nodecast!(FuncExpr, node)
                && funcoids.contains(&(*funcexpr).funcid)
            {
                let args = PgList::<pg_sys::Node>::from_pg((*funcexpr).args);
                return args.len() == 1
                    && nodecast!(Var, args.get_ptr(0).unwrap())
                        .is_some_and(|var| self.contains_rti((*var).varno as pg_sys::Index));
            }
            false
        })
    }

    /// Re-estimates `scan_info` once runtime `PostgresExpression`s (`Param` / `InitPlan`) have
    /// been solved into concrete `SearchQueryInput` predicates, reusing `manifest` when available
    /// so execution-time estimation and rescans do not re-open the index. Only runs when
    /// planning-time estimation fell back to `total_docs` (`estimate_from_total_docs == true`) and
    /// no residual `PostgresExpression` or heap filter remains.
    pub(super) fn reestimate_solved_rows(
        &mut self,
        manifest: Option<&SearchIndexManifest>,
    ) -> bool {
        if !self.scan_info.estimate_from_total_docs
            || self.scan_info.indexrelid == pg_sys::InvalidOid
        {
            return false;
        }
        let query = self.scan_info.mode.query().clone();
        if query.has_postgres_expressions() || query.has_heap_filters() {
            return false;
        }
        let index_rel = PgSearchRelation::open(self.scan_info.indexrelid);
        let heap_rel = PgSearchRelation::open(self.scan_info.heaprelid);
        let row_estimate = RowEstimate::from_reltuples(heap_rel.reltuples().map(|r| r as f64));
        let (segment_count, estimate) =
            estimate_resolved_query(&index_rel, manifest, row_estimate, query);
        self.scan_info.segment_count = segment_count;
        self.scan_info.estimate = estimate;
        self.scan_info.estimate_from_total_docs = false;
        true
    }

    /// Re-estimates `scan_info` after mutating this source's search query during
    /// planning (for example, pushing a disjunctive `LEFT JOIN` arm into the right
    /// side when lowering to `LeftMark`). Falls back to `total_docs` if the new
    /// query contains runtime `PostgresExpression`s or heap filters.
    pub(crate) fn reestimate_query_rows(&mut self) {
        if self.scan_info.indexrelid == pg_sys::InvalidOid {
            return;
        }
        let query = self.scan_info.mode.query().clone();
        let index_rel = PgSearchRelation::open(self.scan_info.indexrelid);
        let heap_rel = PgSearchRelation::open(self.scan_info.heaprelid);
        let row_estimate = RowEstimate::from_reltuples(heap_rel.reltuples().map(|r| r as f64));
        if query.has_postgres_expressions() || query.has_heap_filters() {
            let reader = SearchIndexReader::open(
                &index_rel,
                Arc::new(SearchQueryInput::All),
                false,
                MvccSatisfies::LargestSegment,
            )
            .expect("Failed to open index reader for estimation");
            self.scan_info.segment_count = reader.estimated_segment_count();
            self.scan_info.estimate =
                RowEstimate::Known(reader.estimate_docs(row_estimate).total_docs);
            self.scan_info.estimate_from_total_docs = true;
            return;
        }
        let (segment_count, estimate) =
            estimate_resolved_query(&index_rel, None, row_estimate, query);
        self.scan_info.segment_count = segment_count;
        self.scan_info.estimate = estimate;
        self.scan_info.estimate_from_total_docs = false;
    }

    /// Check if this source contains the given RTI.
    pub fn contains_rti(&self, rti: pg_sys::Index) -> bool {
        self.scan_info.heap_rti == rti
    }

    /// Check if this source has a search predicate.
    pub fn has_search_predicate(&self) -> bool {
        self.scan_info.has_search_predicate
    }

    /// Returns true when this source can reference the provided attribute number.
    pub fn has_attno(&self, attno: pg_sys::AttrNumber) -> bool {
        if attno == 0 {
            return true;
        }
        if attno < 0 {
            return attno > pg_sys::FirstLowInvalidHeapAttributeNumber as pg_sys::AttrNumber;
        }
        let heaprel = PgSearchRelation::open(self.scan_info.heaprelid);
        let tupdesc = heaprel.tuple_desc();
        (attno as usize) <= tupdesc.len()
    }

    /// Map a base relation variable to its position in this source's output.
    /// Since we flattened the join, this is just identity if RTI matches.
    pub fn map_var(
        &self,
        varno: pg_sys::Index,
        attno: pg_sys::AttrNumber,
    ) -> Option<pg_sys::AttrNumber> {
        if self.scan_info.heap_rti == varno {
            Some(attno)
        } else {
            None
        }
    }

    /// Resolve an attribute number to its DataFusion column name.
    pub fn column_name(&self, attno: pg_sys::AttrNumber) -> Option<String> {
        if attno == pg_sys::SelfItemPointerAttributeNumber as pg_sys::AttrNumber {
            return Some(CtidColumn::new(self.plan_position).to_string());
        }
        self.scan_info
            .fields
            .iter()
            .find(|f| f.attno == attno)
            .and_then(|f| {
                if f.field.is_score() || f.field.is_vector_score() {
                    None
                } else {
                    Some(f.field.name())
                }
            })
    }

    /// Resolve an attribute number to its field type if it is a scalar NUMERIC fast field.
    pub fn numeric_field_type(&self, attno: pg_sys::AttrNumber) -> Option<SearchFieldType> {
        let field_info = self.scan_info.fields.iter().find(|f| f.attno == attno)?;
        match &field_info.field {
            WhichFastField::Named {
                field_type,
                cardinality: FieldCardinality::Scalar,
                ..
            } if field_type.is_numeric() => Some(*field_type),
            _ => None,
        }
    }

    /// Recursively collect all base relations in this source.
    pub fn collect_base_relations(&self, acc: &mut Vec<ScanInfo>) {
        acc.push(self.scan_info.clone());
    }

    pub fn display_alias(&self) -> String {
        RelationAlias::new(self.scan_info.alias.as_deref()).display(self.plan_position)
    }

    pub fn execution_alias(&self) -> String {
        RelationAlias::new(self.scan_info.alias.as_deref()).execution(self.plan_position)
    }
}

impl TryFrom<JoinSourceCandidate> for JoinSource {
    type Error = anyhow::Error;

    fn try_from(candidate: JoinSourceCandidate) -> Result<Self, Self::Error> {
        Ok(JoinSource {
            plan_position: 0,
            root_id: Some(candidate.root_id),
            scan_info: ScanInfo {
                heap_rti: candidate.heap_rti,
                heaprelid: candidate.heaprelid.ok_or_else(|| {
                    anyhow!(
                        "cannot build JoinSource for RTI {}: heaprelid is missing",
                        candidate.heap_rti
                    )
                })?,
                indexrelid: candidate.indexrelid.ok_or_else(|| {
                    anyhow!(
                        "cannot build JoinSource for RTI {}: indexrelid is missing",
                        candidate.heap_rti
                    )
                })?,
                mode: crate::scan::ScanMode::standard(
                    candidate.query.unwrap_or(Arc::new(SearchQueryInput::All)),
                ),
                has_search_predicate: candidate.has_search_predicate,
                mvcc_visibility: crate::api::MvccVisibility::default(),
                alias: candidate.alias,
                score_needed: candidate.score_needed,
                fields: Vec::new(),
                partition_by: candidate.partition_by,
                estimate: candidate.estimate.ok_or_else(|| {
                    anyhow!(
                        "cannot build JoinSource for RTI {}: estimate is missing",
                        candidate.heap_rti
                    )
                })?,
                estimate_from_total_docs: candidate.estimate_from_total_docs,
                segment_count: candidate.segment_count.ok_or_else(|| {
                    anyhow!(
                        "cannot build JoinSource for RTI {}: segment_count is missing",
                        candidate.heap_rti
                    )
                })?,
                vector_order_by: None,
                rel_parallel_workers: candidate.rel_parallel_workers,
            },
        })
    }
}

/// A multi-table predicate - a condition that references columns from multiple
/// tables and must be evaluated at join time (not pushed to a single table's index).
///
/// These are cross-relation conditions like `a.price > b.min_value` that reference
/// columns from both sides of the join.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MultiTablePredicateInfo {
    /// Serialized PostgreSQL expression tree (via `nodeToString`).
    pub pg_node_string: String,
}

/// A boolean expression tree for join-level conditions.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum JoinLevelExpr {
    /// Leaf: single-table predicate, check if ctid is in the Tantivy result set.
    SingleTablePredicate {
        /// Plan position of the source (in the order yielded by `RelNode::sources()`) this predicate references.
        plan_position: usize,
        /// The search predicate to evaluate against Tantivy.
        predicate: Box<JoinLevelSearchPredicate>,
    },
    /// Leaf: multi-table or post-join predicate evaluated at runtime against the joined row pair.
    /// Also carries single-table post-join predicates (e.g. `o.name IS NULL` over a `LEFT JOIN`)
    /// that cannot be pushed down to a base scan and must be evaluated post-join to preserve NULL semantics.
    /// Rendered in `EXPLAIN` as `Multi-Table Filter`.
    MultiTablePredicate {
        predicate: Box<MultiTablePredicateInfo>,
    },
    /// Logical AND of child expressions.
    And(Vec<JoinLevelExpr>),
    /// Logical OR of child expressions.
    Or(Vec<JoinLevelExpr>),
    /// Logical NOT of a child expression.
    Not(Box<JoinLevelExpr>),
    /// Post-LeftMark-join filter: `mark = true OR col IS NULL` (or `mark = false OR col IS NULL`
    /// for the anti/NOT-IN variant). Used to implement `col IS NULL OR col IN (SELECT ...)`.
    MarkOrNull {
        /// True for NOT IN patterns (anti-join semantics).
        is_anti: bool,
        /// Varno of the outer column tested for IS NULL.
        null_test_varno: pgrx::pg_sys::Index,
        /// Attribute number of the outer column tested for IS NULL.
        null_test_attno: pgrx::pg_sys::AttrNumber,
    },
    /// Reference to the synthetic boolean mark column produced by a `LeftMark` / `RightMark`
    /// join.
    MarkColumn { name: String },
    /// A PostgreSQL expression serialized via `nodeToString`, evaluated as a
    /// Arbitrary PostgreSQL expression serialized to nodeToString format.
    /// Lowered at execution time via stringToNode and PredicateTranslator
    /// (Var nodes resolve via `CombinedMapper` against the join's sources).
    ///
    /// `input_vars` describes each Var dependency (RTI, attno, plus the type
    /// metadata captured at planning time so execution avoids catalog
    /// lookups). The projection pass uses `(rti, attno)` to register the
    /// required columns; the type metadata is also serialized through
    /// `JoinCSClause` and available to any future consumer.
    ///
    /// Used for non-equi join filters, outer join ON-clause filters, and
    /// Semi/Anti join filters (where the MultiTablePredicate / custom_exprs
    /// pipeline cannot be used because inner-side Vars are pruned from the tlist).
    PgExpression {
        pg_node_string: String,
        input_vars: Vec<InputVarInfo>,
        root_id: PlannerRootId,
    },
}

impl JoinLevelExpr {
    pub fn has_search_predicate(&self) -> bool {
        match self {
            Self::SingleTablePredicate { .. } => true,
            Self::MultiTablePredicate { .. } => false,
            Self::And(children) | Self::Or(children) => {
                children.iter().any(|c| c.has_search_predicate())
            }
            Self::Not(inner) => inner.has_search_predicate(),
            Self::MarkOrNull { .. } | Self::MarkColumn { .. } | Self::PgExpression { .. } => false,
        }
    }

    pub fn has_multi_table_predicate(&self) -> bool {
        match self {
            Self::SingleTablePredicate { .. } => false,
            Self::MultiTablePredicate { .. } => true,
            Self::And(children) | Self::Or(children) => {
                children.iter().any(|c| c.has_multi_table_predicate())
            }
            Self::Not(inner) => inner.has_multi_table_predicate(),
            Self::MarkOrNull { .. } | Self::MarkColumn { .. } | Self::PgExpression { .. } => false,
        }
    }

    pub fn offset_plan_positions(&mut self, offset: usize) {
        if offset == 0 {
            return;
        }
        match self {
            Self::SingleTablePredicate { plan_position, .. } => {
                *plan_position += offset;
            }
            Self::MultiTablePredicate { .. } => {}
            Self::And(children) | Self::Or(children) => {
                for c in children {
                    c.offset_plan_positions(offset);
                }
            }
            Self::Not(inner) => inner.offset_plan_positions(offset),
            Self::MarkOrNull { .. } | Self::MarkColumn { .. } | Self::PgExpression { .. } => {}
        }
    }

    pub fn remap_plan_positions(&mut self, mapping: &crate::api::HashMap<usize, usize>) {
        match self {
            Self::SingleTablePredicate { plan_position, .. } => {
                if let Some(&new_pos) = mapping.get(plan_position) {
                    *plan_position = new_pos;
                }
            }
            Self::And(children) | Self::Or(children) => {
                for c in children {
                    c.remap_plan_positions(mapping);
                }
            }
            Self::Not(inner) => inner.remap_plan_positions(mapping),
            Self::MultiTablePredicate { .. }
            | Self::MarkOrNull { .. }
            | Self::MarkColumn { .. }
            | Self::PgExpression { .. } => {}
        }
    }

    /// Collect all synthetic mark column names referenced by this expression.
    pub fn collect_mark_columns<'a>(&'a self, acc: &mut Vec<&'a str>) {
        match self {
            Self::MarkOrNull { .. } => acc.push("mark"),
            Self::MarkColumn { name, .. } => acc.push(name.as_str()),
            Self::And(children) | Self::Or(children) => {
                for c in children {
                    c.collect_mark_columns(acc);
                }
            }
            Self::Not(inner) => inner.collect_mark_columns(acc),
            Self::SingleTablePredicate { .. }
            | Self::MultiTablePredicate { .. }
            | Self::PgExpression { .. } => {}
        }
    }

    /// Collect all `(rti, attno, root_id)` variable dependencies of `PgExpression` and `MarkOrNull`
    /// leaves inside this expression tree.
    pub fn collect_input_vars(
        &self,
        acc: &mut Vec<(pg_sys::Index, pg_sys::AttrNumber, Option<PlannerRootId>)>,
    ) {
        match self {
            Self::PgExpression {
                input_vars,
                root_id,
                ..
            } => {
                acc.extend(input_vars.iter().map(|v| (v.rti, v.attno, Some(*root_id))));
            }
            Self::MarkOrNull {
                null_test_varno,
                null_test_attno,
                ..
            } => {
                acc.push((*null_test_varno, *null_test_attno, None));
            }
            Self::And(children) | Self::Or(children) => {
                for c in children {
                    c.collect_input_vars(acc);
                }
            }
            Self::Not(inner) => inner.collect_input_vars(acc),
            Self::SingleTablePredicate { .. }
            | Self::MultiTablePredicate { .. }
            | Self::MarkColumn { .. } => {}
        }
    }

    pub fn collect_search_predicates<'a>(
        &'a self,
        acc: &mut Vec<(usize, &'a JoinLevelSearchPredicate)>,
    ) {
        match self {
            Self::SingleTablePredicate {
                plan_position,
                predicate,
            } => {
                acc.push((*plan_position, predicate.as_ref()));
            }
            Self::And(children) | Self::Or(children) => {
                for c in children {
                    c.collect_search_predicates(acc);
                }
            }
            Self::Not(inner) => inner.collect_search_predicates(acc),
            Self::MultiTablePredicate { .. }
            | Self::MarkOrNull { .. }
            | Self::MarkColumn { .. }
            | Self::PgExpression { .. } => {}
        }
    }

    pub fn visit_queries_mut(&mut self, f: &mut impl FnMut(&mut SearchQueryInput)) {
        match self {
            Self::SingleTablePredicate { predicate, .. } => f(Arc::make_mut(&mut predicate.query)),
            Self::And(children) | Self::Or(children) => {
                for c in children {
                    c.visit_queries_mut(f);
                }
            }
            Self::Not(inner) => inner.visit_queries_mut(f),
            Self::MultiTablePredicate { .. }
            | Self::MarkOrNull { .. }
            | Self::MarkColumn { .. }
            | Self::PgExpression { .. } => {}
        }
    }

    pub fn visit_queries(&self, f: &mut impl FnMut(&SearchQueryInput)) {
        match self {
            Self::SingleTablePredicate { predicate, .. } => f(&predicate.query),
            Self::And(children) | Self::Or(children) => {
                for c in children {
                    c.visit_queries(f);
                }
            }
            Self::Not(inner) => inner.visit_queries(f),
            Self::MultiTablePredicate { .. }
            | Self::MarkOrNull { .. }
            | Self::MarkColumn { .. }
            | Self::PgExpression { .. } => {}
        }
    }

    pub fn collect_multi_table_predicates<'a>(
        &'a self,
        acc: &mut Vec<&'a MultiTablePredicateInfo>,
    ) {
        match self {
            Self::MultiTablePredicate { predicate } => {
                acc.push(predicate.as_ref());
            }
            Self::And(children) | Self::Or(children) => {
                for c in children {
                    c.collect_multi_table_predicates(acc);
                }
            }
            Self::Not(inner) => inner.collect_multi_table_predicates(acc),
            Self::SingleTablePredicate { .. }
            | Self::MarkOrNull { .. }
            | Self::MarkColumn { .. }
            | Self::PgExpression { .. } => {}
        }
    }

    /// Returns true if all RTI references in this expression are contained in `allowed_rtis`.
    pub fn references_only_rtis(&self, allowed_rtis: &[pg_sys::Index]) -> bool {
        match self {
            Self::SingleTablePredicate { .. }
            | Self::MultiTablePredicate { .. }
            | Self::MarkColumn { .. } => true,
            Self::And(children) | Self::Or(children) => children
                .iter()
                .all(|c| c.references_only_rtis(allowed_rtis)),
            Self::Not(inner) => inner.references_only_rtis(allowed_rtis),
            Self::MarkOrNull {
                null_test_varno, ..
            } => allowed_rtis.contains(null_test_varno),
            Self::PgExpression { input_vars, .. } => {
                input_vars.iter().all(|v| allowed_rtis.contains(&v.rti))
            }
        }
    }

    /// Collect all PostgreSQL expression nodes reachable from this `JoinLevelExpr` (`SearchQueryInput`
    /// expressions, `MultiTablePredicate`s, and `PgExpression` join filters) for MPP parallel-hazard
    /// checking.
    ///
    /// # Safety
    /// Must be called within a valid PostgreSQL memory context (may call `stringToNode`).
    pub unsafe fn collect_parallel_hazard_exprs(&self, out: &mut Vec<*mut pg_sys::Node>) {
        match self {
            Self::SingleTablePredicate { predicate, .. } => {
                predicate.query.collect_expression_nodes_into(out);
            }
            Self::MultiTablePredicate { predicate } => {
                unsafe { push_serialized_pg_node(&predicate.pg_node_string, out) };
            }
            Self::PgExpression { pg_node_string, .. } => {
                unsafe { push_serialized_pg_node(pg_node_string, out) };
            }
            Self::And(children) | Self::Or(children) => {
                for c in children {
                    unsafe { c.collect_parallel_hazard_exprs(out) };
                }
            }
            Self::Not(inner) => unsafe { inner.collect_parallel_hazard_exprs(out) },
            Self::MarkOrNull { .. } | Self::MarkColumn { .. } => {}
        }
    }
}

unsafe fn push_serialized_pg_node(expr_str: &str, out: &mut Vec<*mut pg_sys::Node>) {
    if let Ok(cstr) = std::ffi::CString::new(expr_str) {
        out.push(unsafe { pg_sys::stringToNode(cstr.as_ptr()).cast() });
    }
}

/// Represents a PostgreSQL RTI of a LATERAL unnest function RTE.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct FunctionRti(pub pg_sys::Index);

/// Represents a PostgreSQL RTI of the base table that supplies the array column to unnest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SourceRti(pub pg_sys::Index);

/// Metadata for a `LATERAL unnest(...)` join over a fast array field.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LateralUnnestInfo {
    pub function_rti: FunctionRti,
    pub source_rti: SourceRti,
    pub source_attno: pg_sys::AttrNumber,
    pub field_name: String,
    pub is_left_join: bool,
}

/// An unnest operation applied to a relational node.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnnestNode {
    pub input: RelNode,
    pub unnest_info: LateralUnnestInfo,
    #[serde(skip, default)]
    pub absorbed_clauses: Vec<*mut pg_sys::RestrictInfo>,
}
/// `RelNode` serves as the Intermediate Representation (IR) between PostgreSQL's C-based
/// planning structures and DataFusion's pure-Rust logical plan builder.
///
/// Using `RelNode` allows `JoinScan` to:
/// 1. Pre-validate query topology (e.g., separating equi-join keys from general filters)
///    prior to executing DataFusion.
/// 2. Implement DataFusion's `TreeNode` trait for plan rewrites
///    (e.g., hoisting subqueries into `SemiJoin` or `AntiJoin` nodes) via bottom-up
///    and top-down traversals.
/// 3. Lower PostgreSQL's execution plan (which frequently mixes boolean
///    predicates and hash/merge keys) into DataFusion's typed `Join` structures.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum RelNode {
    /// A base relation scan.
    Scan(Box<JoinSource>),
    /// A join between two relational nodes.
    Join(Box<JoinNode>),
    /// A filter applied to a relational node.
    Filter(Box<FilterNode>),
    /// An unnest operation applied to a relational node.
    Unnest(Box<UnnestNode>),
}

/// A join node in the relational plan tree.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JoinNode {
    pub join_type: JoinType,
    pub left: RelNode,
    pub right: RelNode,
    /// Explicitly separated equi-join keys for DataFusion's Hash/Merge joins.
    pub equi_keys: Vec<JoinKeyPair>,
    /// Any remaining non-equi join conditions.
    pub filter: Option<JoinLevelExpr>,
    /// The `plan_id`s of the PostgreSQL SubPlan(s) that this join was extracted
    /// from, if any. Set for Semi/Anti/LeftMark joins created by
    /// `wrap_with_semi_anti` and `wrap_with_mark_filter` (multiple IDs when
    /// PostgreSQL wrapped the subquery in an `AlternativeSubPlan`, e.g. PG19's
    /// `EXISTS` + `exists_to_any` pair); empty for joins from UPPERREL_FINAL or
    /// path reconstruction.
    #[serde(default)]
    pub subplan_ids: Vec<i32>,
    /// Synthetic output name for a `LeftMark` / `RightMark` join's boolean mark
    /// column (e.g. `"__mark_0"`). When `Some`, `build_join_df_with_filter`
    /// immediately renames DataFusion's trailing `"mark"` column so chained mark
    /// joins and user columns named `"mark"` do not collide.
    #[serde(default)]
    pub mark_column: Option<String>,
    /// Cross-table `@@@` predicates that PG placed on this sub-join's
    /// `joinrestrictinfo`. The reconstruction in
    /// `collect_join_sources_join_rel` parks them here.
    /// `#[serde(skip)]` because the pointers are valid only within this
    /// planning pass and never reach the serialized plan.
    #[serde(skip)]
    pub absorbed_search_clauses: Vec<*mut pg_sys::RestrictInfo>,
}

impl JoinNode {
    /// Rewrite a right-oriented semi/anti join into its left-oriented twin in
    /// place: swap the children, flip each equi-key, relabel (`RightSemi` ->
    /// `Semi`, `RightAnti` -> `Anti`). Non-recursive, so the children must
    /// already be canonical (reconstruction calls this per level, child-first).
    ///
    /// PG emits the right-oriented form (joinrels.c) when its hash-join cost
    /// model prefers to hash the preserved side -- a physical choice JoinScan
    /// discards, since it joins ParadeDB indexes in DataFusion rather than via PG's
    /// hash table. A right-semi is just a left-semi with the inputs swapped
    /// (same rows, same key). The swap restores the `left == preserved side`
    /// invariant that [`RelNode::output_sources`], visibility filtering, and
    /// parallel partitioning (forced to index 0) assume; without it the
    /// reconstructed join is rejected by [`RelNode::unsupported_join_types`].
    /// `RightMark` is left as-is -- it comes from disjunctive decorrelation,
    /// not a hash-orientation choice. See issue #4779.
    pub(crate) fn canonicalize_orientation(&mut self) {
        let canonical = match self.join_type {
            JoinType::RightSemi => JoinType::Semi,
            JoinType::RightAnti => JoinType::Anti { null_aware: false },
            _ => return,
        };
        std::mem::swap(&mut self.left, &mut self.right);
        for key in &mut self.equi_keys {
            key.swap_sides();
        }
        self.join_type = canonical;
    }
}

/// A filter node in the relational plan tree.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FilterNode {
    pub input: RelNode,
    pub predicate: JoinLevelExpr,
}

type JoinKeySide<'a> = (&'a JoinSource, pg_sys::AttrNumber);

// `RelNode` implements DataFusion's `TreeNode` trait to enable functional, boilerplate-free
// tree walks and rewrites (`.apply()`, `.exists()`, `.transform_up()`, `.transform_down()`).
//
// TODO: Consider migrating additional manual tree-walking operations (such as
// `rewrite_pruned_join_keys`, `output_sources`, or subquery lifting) to use `TreeNode`
// methods.
impl TreeNode for RelNode {
    fn apply_children<'n, F: FnMut(&'n Self) -> datafusion::common::Result<TreeNodeRecursion>>(
        &'n self,
        mut f: F,
    ) -> datafusion::common::Result<TreeNodeRecursion> {
        match self {
            Self::Scan(_) => Ok(TreeNodeRecursion::Continue),
            Self::Filter(filter) => f(&filter.input),
            Self::Join(join) => f(&join.left)?.visit_sibling(|| f(&join.right)),
            Self::Unnest(unnest) => f(&unnest.input),
        }
    }

    fn map_children<F: FnMut(Self) -> datafusion::common::Result<Transformed<Self>>>(
        self,
        mut f: F,
    ) -> datafusion::common::Result<Transformed<Self>> {
        match self {
            Self::Scan(_) => Ok(Transformed::no(self)),
            Self::Filter(filter) => {
                let FilterNode { input, predicate } = *filter;
                let input = f(input)?;
                Ok(input
                    .update_data(|input| Self::Filter(Box::new(FilterNode { input, predicate }))))
            }
            Self::Join(mut join) => {
                let left = f(join.left)?;
                let right = f(join.right)?;
                let transformed = left.transformed || right.transformed;
                let tnr = left.tnr.visit_sibling(|| Ok(right.tnr))?;
                join.left = left.data;
                join.right = right.data;
                Ok(Transformed::new(Self::Join(join), transformed, tnr))
            }
            Self::Unnest(unnest) => {
                let UnnestNode {
                    input,
                    unnest_info,
                    absorbed_clauses,
                } = *unnest;
                let input = f(input)?;
                Ok(input.update_data(|input| {
                    Self::Unnest(Box::new(UnnestNode {
                        input,
                        unnest_info,
                        absorbed_clauses,
                    }))
                }))
            }
        }
    }
}

impl RelNode {
    /// Returns true if this node or any subtree contains a search predicate.
    pub fn has_search_predicate(&self) -> bool {
        self.exists(|node| {
            let has = match node {
                Self::Scan(s) => s.has_search_predicate(),
                Self::Filter(f) => f.predicate.has_search_predicate(),
                Self::Join(j) => {
                    !j.absorbed_search_clauses.is_empty()
                        || j.filter.as_ref().is_some_and(|f| f.has_search_predicate())
                }
                Self::Unnest(u) => !u.absorbed_clauses.is_empty(),
            };
            Ok(has)
        })
        .unwrap_or(false)
    }

    /// Returns true if this node or any subtree contains a multi-table predicate.
    pub fn has_multi_table_predicates(&self) -> bool {
        self.exists(|node| {
            let has = match node {
                Self::Filter(f) => f.predicate.has_multi_table_predicate(),
                Self::Join(j) => j
                    .filter
                    .as_ref()
                    .is_some_and(|f| f.has_multi_table_predicate()),
                Self::Scan(_) | Self::Unnest(_) => false,
            };
            Ok(has)
        })
        .unwrap_or(false)
    }

    /// Recursively collects all `(plan_position, predicate)` pairs in this tree.
    pub fn search_predicates(&self) -> Vec<(usize, JoinLevelSearchPredicate)> {
        let mut predicates = Vec::new();
        let _ = self.apply(|node| {
            if let Self::Filter(f) = node {
                f.predicate.collect_search_predicates(&mut predicates);
            }
            if let Self::Join(j) = node
                && let Some(ref f) = j.filter
            {
                f.collect_search_predicates(&mut predicates);
            }
            Ok(TreeNodeRecursion::Continue)
        });
        predicates
            .into_iter()
            .map(|(pos, p)| (pos, p.clone()))
            .collect()
    }

    /// Recursively collects all multi-table predicates in this tree.
    pub fn multi_table_predicates(&self) -> Vec<MultiTablePredicateInfo> {
        let mut predicates = Vec::new();
        let _ = self.apply(|node| {
            if let Self::Filter(f) = node {
                f.predicate.collect_multi_table_predicates(&mut predicates);
            }
            if let Self::Join(j) = node
                && let Some(ref f) = j.filter
            {
                f.collect_multi_table_predicates(&mut predicates);
            }
            Ok(TreeNodeRecursion::Continue)
        });
        predicates.into_iter().cloned().collect()
    }

    /// Offset plan_position on all Scan nodes and SingleTablePredicate expressions in this tree.
    pub fn offset_plan_positions(self, offset: usize) -> Self {
        if offset == 0 {
            return self;
        }
        self.transform_down(|mut node| {
            match &mut node {
                Self::Scan(s) => s.plan_position += offset,
                Self::Unnest(_) => {}
                Self::Filter(f) => f.predicate.offset_plan_positions(offset),
                Self::Join(j) => {
                    if let Some(ref mut filter) = j.filter {
                        filter.offset_plan_positions(offset);
                    }
                }
            }
            Ok(Transformed::yes(node))
        })
        .expect("infallible tree transformation")
        .data
    }

    /// Recursively collects all unsupported join types found in the tree.
    pub fn unsupported_join_types(&self) -> Vec<JoinType> {
        let mut unsupported = Vec::new();
        let _ = self.apply(|node| {
            if let Self::Join(j) = node
                && !matches!(
                    j.join_type,
                    JoinType::Inner
                        | JoinType::Left
                        | JoinType::Right
                        | JoinType::Full
                        | JoinType::Semi
                        | JoinType::Anti { .. }
                        | JoinType::LeftMark
                        | JoinType::RightMark
                )
            {
                unsupported.push(j.join_type);
            }
            Ok(TreeNodeRecursion::Continue)
        });
        unsupported.sort_by_key(|t| t.to_string());
        unsupported.dedup_by_key(|t| t.to_string());
        unsupported
    }

    /// Rewrites equi-join keys that reference columns pruned by child semi/anti
    /// joins so they instead reference output-visible equivalents.
    ///
    /// For example, given the tree `p SEMI (c SEMI d)` where the inner semi-join
    /// has key `c.id = d.company_id`, if the outer semi-join's key is
    /// `p.company_id = d.company_id` (derived by PostgreSQL's transitive closure),
    /// `d.company_id` is pruned by the inner semi-join. This method rewrites
    /// the outer key to `p.company_id = c.id` using the inner join's equivalence.
    ///
    /// Returns `true` if all keys are (or were made) valid. Returns `false` if
    /// a pruned reference cannot be resolved to an output-visible equivalent.
    pub fn rewrite_pruned_join_keys(&mut self, root: *mut pg_sys::PlannerInfo) -> bool {
        match self {
            RelNode::Scan(_) => true,
            RelNode::Join(j) => {
                if !j.left.rewrite_pruned_join_keys(root) || !j.right.rewrite_pruned_join_keys(root)
                {
                    return false;
                }

                let left_output_rtis = j.left.output_rtis();
                let right_output_rtis = j.right.output_rtis();

                let all_output_rtis: Vec<pg_sys::Index> = left_output_rtis
                    .iter()
                    .chain(right_output_rtis.iter())
                    .copied()
                    .collect();

                if let Some(ref filter) = j.filter
                    && !filter.references_only_rtis(&all_output_rtis)
                {
                    return false;
                }

                for jk in &mut j.equi_keys {
                    let forward_ok = left_output_rtis.contains(&jk.outer_rti)
                        && right_output_rtis.contains(&jk.inner_rti);
                    let reversed_ok = left_output_rtis.contains(&jk.inner_rti)
                        && right_output_rtis.contains(&jk.outer_rti);
                    if forward_ok || reversed_ok {
                        continue;
                    }

                    let outer_ok = left_output_rtis.contains(&jk.outer_rti)
                        || right_output_rtis.contains(&jk.outer_rti);
                    let inner_ok = left_output_rtis.contains(&jk.inner_rti)
                        || right_output_rtis.contains(&jk.inner_rti);

                    if !outer_ok
                        && !substitute_pruned_key_side(
                            root,
                            &all_output_rtis,
                            jk.outer_rti,
                            jk.outer_attno,
                            &mut jk.outer_rti,
                            &mut jk.outer_attno,
                        )
                    {
                        return false;
                    }
                    if !inner_ok
                        && !substitute_pruned_key_side(
                            root,
                            &all_output_rtis,
                            jk.inner_rti,
                            jk.inner_attno,
                            &mut jk.inner_rti,
                            &mut jk.inner_attno,
                        )
                    {
                        return false;
                    }
                }
                true
            }
            RelNode::Filter(f) => {
                if !f.input.rewrite_pruned_join_keys(root) {
                    return false;
                }
                let output_rtis = f.input.output_rtis();
                f.predicate.references_only_rtis(&output_rtis)
            }
            RelNode::Unnest(u) => u.input.rewrite_pruned_join_keys(root),
        }
    }

    /// Returns true if the query tree contains a SEMI or ANTI join at any level.
    pub fn has_semi_or_anti(&self) -> bool {
        self.exists(|node| {
            Ok(matches!(
                node,
                RelNode::Join(j)
                    if matches!(
                        j.join_type,
                        JoinType::Semi
                            | JoinType::Anti { .. }
                            | JoinType::LeftMark
                            | JoinType::RightMark
                    )
            ))
        })
        .unwrap_or(false)
    }

    pub fn contains_rti(&self, rti: pg_sys::Index) -> bool {
        self.exists(|node| {
            let matches = match node {
                RelNode::Scan(s) => s.scan_info.heap_rti == rti,
                RelNode::Unnest(u) => u.unnest_info.function_rti.0 == rti,
                _ => false,
            };
            Ok(matches)
        })
        .unwrap_or(false)
    }

    /// Returns true if `rti` belongs to an output-visible relation in this plan tree.
    /// Relations on pruned sides of Semi/Anti/Mark joins are not output-visible.
    pub fn contains_output_rti(&self, rti: pg_sys::Index) -> bool {
        match self {
            RelNode::Scan(s) => s.scan_info.heap_rti == rti,
            RelNode::Join(j) => match j.join_type {
                JoinType::Semi | JoinType::Anti { .. } | JoinType::LeftMark => {
                    j.left.contains_output_rti(rti)
                }
                JoinType::RightSemi | JoinType::RightAnti | JoinType::RightMark => {
                    j.right.contains_output_rti(rti)
                }
                _ => j.left.contains_output_rti(rti) || j.right.contains_output_rti(rti),
            },
            RelNode::Filter(f) => f.input.contains_output_rti(rti),
            RelNode::Unnest(u) => {
                u.unnest_info.function_rti.0 == rti || u.input.contains_output_rti(rti)
            }
        }
    }

    pub fn source_for_rti_in_subtree(
        &self,
        rti: pg_sys::Index,
        root_id: PlannerRootId,
    ) -> Option<&JoinSource> {
        self.sources()
            .into_iter()
            .find(|s| s.contains_rti(rti) && s.root_id == Some(root_id))
    }

    /// Locate the unique output-visible source identified by
    /// `(root_id, rti, attno)`. `root_id` disambiguates rtis that alias
    /// across sub-PlannerInfos (e.g. SubPlans lifted by
    /// `wrap_with_semi_anti`). Restricted to output-visible sources because
    /// callers (targetlist refs, group/aggregate columns) only see sources
    /// that survive join pruning. Use at construction time to capture
    /// `plan_position`; use [`Self::source_at_plan_position`] at execution.
    pub fn source_with(
        &self,
        root_id: PlannerRootId,
        rti: pg_sys::Index,
        attno: pg_sys::AttrNumber,
    ) -> Option<&JoinSource> {
        let mut matches = self
            .output_sources()
            .into_iter()
            .filter(|s| s.root_id == Some(root_id) && s.contains_rti(rti) && s.has_attno(attno));
        let first = matches.next()?;
        debug_assert!(
            matches.next().is_none(),
            "source_with: multiple output sources matched (root_id={root_id:?}, rti={rti}, attno={attno})"
        );
        Some(first)
    }

    /// Convenience: resolve `(root_id, rti, attno)` to the unique
    /// output-visible source's `plan_position`. Use at construction time
    /// to capture an opaque, misuse-resistant identity that survives
    /// serialization. JoinScan and AggregateScan both go through this.
    pub fn plan_position(
        &self,
        root_id: PlannerRootId,
        rti: pg_sys::Index,
        attno: pg_sys::AttrNumber,
    ) -> Option<usize> {
        self.source_with(root_id, rti, attno)
            .map(|s| s.plan_position)
    }

    pub(crate) fn is_standalone_vector_distinct(&self) -> bool {
        let Self::Scan(source) = self else {
            return false;
        };
        source
            .scan_info
            .vector_order_by
            .as_ref()
            .is_some_and(|order| {
                matches!(
                    order.feature,
                    OrderByFeature::VectorDistance {
                        distinct_by: Some(_),
                        ..
                    }
                )
            })
    }

    /// Look up a source by its previously-resolved `plan_position`. Use at
    /// execution time when the targetlist already carries plan_position
    /// captured during construction. Walks all sources (not just
    /// output-visible) because plan_position is unique across the tree
    /// regardless of join-type pruning.
    pub fn source_at_plan_position(&self, plan_position: usize) -> Option<&JoinSource> {
        self.sources()
            .into_iter()
            .find(|s| s.plan_position == plan_position)
    }

    /// Recursively collects all base join sources from this tree.
    pub fn sources(&self) -> Vec<&JoinSource> {
        let mut result = Vec::new();
        let _ = self.apply(|node| {
            if let RelNode::Scan(s) = node {
                result.push(&**s);
            }
            Ok(TreeNodeRecursion::Continue)
        });
        result
    }

    /// Recursively collects all mutable base join sources from this tree.
    pub fn sources_mut(&mut self) -> Vec<&mut JoinSource> {
        let mut result = Vec::new();
        self.collect_sources_mut(&mut result);
        result
    }

    /// Collect all raw `Expr*` nodes from `HeapFilter`s, `PostgresExpression`s, join-level
    /// `MultiTablePredicate` / `PgExpression` filters, and serialized vector `ORDER BY`
    /// expressions in this subtree for MPP parallel-hazard checking.
    ///
    /// # Safety
    /// Must be called within a valid PostgreSQL memory context (may call `stringToNode`).
    pub unsafe fn collect_parallel_hazard_exprs(&self, out: &mut Vec<*mut pg_sys::Node>) {
        match self {
            RelNode::Scan(source) => {
                for q in source.scan_info.mode.queries() {
                    q.collect_expression_nodes_into(out);
                }
                if let Some(ref vec_ob) = source.scan_info.vector_order_by
                    && let OrderByFeature::VectorDistance {
                        query_vector:
                            QueryVector::Expr(ref expr_str) | QueryVector::InitPlan(ref expr_str),
                        ..
                    } = vec_ob.feature
                {
                    unsafe { push_serialized_pg_node(expr_str, out) };
                }
            }
            RelNode::Join(j) => {
                unsafe { j.left.collect_parallel_hazard_exprs(out) };
                unsafe { j.right.collect_parallel_hazard_exprs(out) };
                if let Some(ref filter) = j.filter {
                    unsafe { filter.collect_parallel_hazard_exprs(out) };
                }
            }
            RelNode::Filter(f) => {
                unsafe { f.input.collect_parallel_hazard_exprs(out) };
                unsafe { f.predicate.collect_parallel_hazard_exprs(out) };
            }
            RelNode::Unnest(u) => unsafe { u.input.collect_parallel_hazard_exprs(out) },
        }
    }

    fn collect_sources_mut<'a>(&'a mut self, acc: &mut Vec<&'a mut JoinSource>) {
        match self {
            RelNode::Scan(s) => acc.push(&mut **s),
            RelNode::Join(j) => {
                j.left.collect_sources_mut(acc);
                j.right.collect_sources_mut(acc);
            }
            RelNode::Filter(f) => f.input.collect_sources_mut(acc),
            RelNode::Unnest(u) => u.input.collect_sources_mut(acc),
        }
    }

    /// Recursively collects all output RTIs (ignoring pruned sides like the right side of SemiJoin).
    pub fn output_rtis(&self) -> Vec<pg_sys::Index> {
        let mut rtis: Vec<pg_sys::Index> = self
            .output_sources()
            .into_iter()
            .map(|s| s.scan_info.heap_rti)
            .collect();
        for u in self.lateral_unnests() {
            if !rtis.contains(&u.function_rti.0) {
                rtis.push(u.function_rti.0);
            }
        }
        rtis
    }

    /// Recursively collects output-visible base sources (ignoring pruned sides like the
    /// right side of SemiJoin).
    pub fn output_sources(&self) -> Vec<&JoinSource> {
        let mut result = Vec::new();
        self.collect_output_sources(&mut result);
        result
    }

    fn collect_output_sources<'a>(&'a self, acc: &mut Vec<&'a JoinSource>) {
        match self {
            RelNode::Scan(s) => acc.push(&**s),
            RelNode::Join(j) => match j.join_type {
                JoinType::Semi | JoinType::Anti { .. } | JoinType::LeftMark => {
                    j.left.collect_output_sources(acc);
                }
                JoinType::RightSemi | JoinType::RightAnti | JoinType::RightMark => {
                    j.right.collect_output_sources(acc);
                }
                _ => {
                    j.left.collect_output_sources(acc);
                    j.right.collect_output_sources(acc);
                }
            },
            RelNode::Filter(f) => f.input.collect_output_sources(acc),
            RelNode::Unnest(u) => u.input.collect_output_sources(acc),
        }
    }

    /// Recursively collects all equi-join keys from this tree.
    pub fn join_keys(&self) -> Vec<JoinKeyPair> {
        let mut result = Vec::new();
        self.collect_join_keys(&mut result);
        result
    }

    fn collect_join_keys(&self, acc: &mut Vec<JoinKeyPair>) {
        match self {
            RelNode::Scan(_) => {}
            RelNode::Join(j) => {
                acc.extend(j.equi_keys.iter().cloned());
                j.left.collect_join_keys(acc);
                j.right.collect_join_keys(acc);
            }
            RelNode::Filter(f) => f.input.collect_join_keys(acc),
            RelNode::Unnest(u) => u.input.collect_join_keys(acc),
        }
    }

    /// Resolve `(plan_position, attno)` pairs referenced by `JoinNode.filter`
    /// and `RelNode::Filter.predicate` structurally against each node's visible
    /// sources, avoiding RTI collisions with inner SubPlan scans. Used by
    /// `build_source_df` to keep referenced columns out of deferred-output
    /// promotion because filters run before the join emits rows.
    pub fn filter_input_vars(&self) -> Vec<(usize, pg_sys::AttrNumber)> {
        let mut result = Vec::new();
        self.collect_filter_input_vars(&mut result);
        result
    }

    /// Assign sequential zero-based `plan_position`s to every `RelNode::Scan` in
    /// `sources_mut()` order, remapping `SingleTablePredicate.plan_position` in
    /// every enclosing `RelNode::Filter` and `JoinNode.filter` to match.
    pub fn assign_plan_positions(&mut self) {
        let mut next_pos = 0usize;
        self.assign_plan_positions_inner(&mut next_pos);
    }

    fn assign_plan_positions_inner(
        &mut self,
        next_pos: &mut usize,
    ) -> crate::api::HashMap<usize, usize> {
        match self {
            RelNode::Scan(s) => {
                let old = s.plan_position;
                let new = *next_pos;
                *next_pos += 1;
                s.plan_position = new;
                let mut map = crate::api::HashMap::default();
                map.insert(old, new);
                map
            }
            RelNode::Join(j) => {
                let mut map = j.left.assign_plan_positions_inner(next_pos);
                let right_map = j.right.assign_plan_positions_inner(next_pos);
                map.extend(right_map);
                if let Some(filter) = &mut j.filter {
                    filter.remap_plan_positions(&map);
                }
                map
            }
            RelNode::Filter(f) => {
                let map = f.input.assign_plan_positions_inner(next_pos);
                f.predicate.remap_plan_positions(&map);
                map
            }
            RelNode::Unnest(u) => u.input.assign_plan_positions_inner(next_pos),
        }
    }

    fn collect_filter_input_vars(&self, acc: &mut Vec<(usize, pg_sys::AttrNumber)>) {
        match self {
            RelNode::Scan(_) => {}
            RelNode::Join(j) => {
                if let Some(filter) = &j.filter {
                    let mut raw = Vec::new();
                    filter.collect_input_vars(&mut raw);
                    let visible: Vec<&JoinSource> = j
                        .left
                        .output_sources()
                        .into_iter()
                        .chain(j.right.output_sources())
                        .collect();
                    for (rti, attno, root_id) in raw {
                        let source = match root_id {
                            Some(root_id) => j
                                .left
                                .source_for_rti_in_subtree(rti, root_id)
                                .or_else(|| j.right.source_for_rti_in_subtree(rti, root_id)),
                            None => visible.iter().copied().find(|s| s.contains_rti(rti)),
                        };
                        if let Some(src) = source {
                            acc.push((src.plan_position, attno));
                        }
                    }
                }
                j.left.collect_filter_input_vars(acc);
                j.right.collect_filter_input_vars(acc);
            }
            RelNode::Filter(f) => {
                let mut raw = Vec::new();
                f.predicate.collect_input_vars(&mut raw);
                let visible = f.input.output_sources();
                for (rti, attno, root_id) in raw {
                    let source = match root_id {
                        Some(root_id) => visible
                            .iter()
                            .copied()
                            .find(|s| s.contains_rti(rti) && s.root_id == Some(root_id)),
                        None => visible.iter().copied().find(|s| s.contains_rti(rti)),
                    };
                    if let Some(src) = source {
                        acc.push((src.plan_position, attno));
                    }
                }
                f.input.collect_filter_input_vars(acc);
            }
            RelNode::Unnest(u) => u.input.collect_filter_input_vars(acc),
        }
    }

    /// Resolve every equi-join key in this tree structurally against the
    /// specific join node that owns it, and return `(plan_position, attno)`
    /// pairs identifying the exact sources that must project each key column.
    ///
    /// A flat lookup keyed on `(rti, attno)` can pick the wrong source when a
    /// SubPlan's inner relation shares an RTI value with an outer relation
    /// (inner queries have their own RTI numbering). By resolving each key
    /// against its owning `JoinNode`'s own `left`/`right` subtrees with the
    /// same logic used at execution time (`JoinKeyPair::resolve_against`),
    /// we bind each key to the correct `JoinSource` unambiguously.
    pub fn join_key_projections(&self) -> Vec<(usize, pg_sys::AttrNumber)> {
        let mut result = Vec::new();
        self.collect_join_key_projections(&mut result);
        result
    }

    fn collect_join_key_projections(&self, acc: &mut Vec<(usize, pg_sys::AttrNumber)>) {
        match self {
            RelNode::Scan(_) => {}
            RelNode::Join(j) => {
                for jk in &j.equi_keys {
                    if let Some(((left_src, left_att), (right_src, right_att))) =
                        jk.resolve_against(&j.left, &j.right)
                    {
                        acc.push((left_src.plan_position, left_att));
                        acc.push((right_src.plan_position, right_att));
                    }
                }
                if let Some(filter) = &j.filter {
                    let mut vars = Vec::new();
                    filter.collect_input_vars(&mut vars);
                    let visible: Vec<&JoinSource> = j
                        .left
                        .output_sources()
                        .into_iter()
                        .chain(j.right.output_sources())
                        .collect();
                    for (rti, attno, root_id) in vars {
                        let source = match root_id {
                            Some(root_id) => j
                                .left
                                .source_for_rti_in_subtree(rti, root_id)
                                .or_else(|| j.right.source_for_rti_in_subtree(rti, root_id)),
                            None => visible.iter().copied().find(|s| s.contains_rti(rti)),
                        };
                        if let Some(source) = source {
                            acc.push((source.plan_position, attno));
                        }
                    }
                }
                j.left.collect_join_key_projections(acc);
                j.right.collect_join_key_projections(acc);
            }
            RelNode::Filter(f) => {
                let mut vars = Vec::new();
                f.predicate.collect_input_vars(&mut vars);
                let visible = f.input.output_sources();
                for (rti, attno, root_id) in vars {
                    let source = match root_id {
                        Some(root_id) => visible
                            .iter()
                            .copied()
                            .find(|s| s.contains_rti(rti) && s.root_id == Some(root_id)),
                        None => visible.iter().copied().find(|s| s.contains_rti(rti)),
                    };
                    if let Some(source) = source {
                        acc.push((source.plan_position, attno));
                    }
                }
                f.input.collect_join_key_projections(acc);
            }
            RelNode::Unnest(u) => u.input.collect_join_key_projections(acc),
        }
    }

    /// Distribute equi-join keys to the correct join level in the tree.
    ///
    /// For 2-table joins all keys land on the single JoinNode. For 3+ table
    /// joins each key is placed at the deepest JoinNode where one RTI is in the
    /// left subtree and the other is in the right. This prevents
    /// `resolve_against` failures caused by both RTIs being in the same subtree.
    ///
    /// **Why both scans need this:** JoinScan and AggregateScan reconstruct
    /// the join tree from the parse tree. For implicit joins
    /// (`FROM a, b, c WHERE ...`) all equi-keys land in a flat WHERE clause,
    /// not distributed across join nodes, and a chain rebuilt in the
    /// planner's estimated order starts with no keys at all, so this method
    /// places each key at the correct level.
    pub fn inject_equi_keys(&mut self, keys: Vec<JoinKeyPair>) {
        for key in keys {
            self.inject_single_equi_key(key);
        }
    }

    /// Place a single equi-key at the correct join level.
    /// Returns `true` if the key was successfully placed.
    fn inject_single_equi_key(&mut self, key: JoinKeyPair) -> bool {
        match self {
            RelNode::Join(join_node) => {
                let outer_in_left = join_node
                    .left
                    .source_for_rti_in_subtree(key.outer_rti, key.outer_root_id)
                    .is_some();
                let outer_in_right = join_node
                    .right
                    .source_for_rti_in_subtree(key.outer_rti, key.outer_root_id)
                    .is_some();
                let inner_in_left = join_node
                    .left
                    .source_for_rti_in_subtree(key.inner_rti, key.inner_root_id)
                    .is_some();
                let inner_in_right = join_node
                    .right
                    .source_for_rti_in_subtree(key.inner_rti, key.inner_root_id)
                    .is_some();

                // Key spans the two sides of this join - place it here
                if (outer_in_left && inner_in_right) || (outer_in_right && inner_in_left) {
                    let dup = join_node.equi_keys.iter().any(|k| {
                        (k.outer_rti == key.outer_rti
                            && k.outer_attno == key.outer_attno
                            && k.inner_rti == key.inner_rti
                            && k.inner_attno == key.inner_attno)
                            || (k.outer_rti == key.inner_rti
                                && k.outer_attno == key.inner_attno
                                && k.inner_rti == key.outer_rti
                                && k.inner_attno == key.outer_attno)
                    });
                    if !dup {
                        join_node.equi_keys.push(key);
                    }
                    return true;
                }

                // Both RTIs in left subtree - recurse left
                if outer_in_left && inner_in_left {
                    return join_node.left.inject_single_equi_key(key);
                }

                // Both RTIs in right subtree - recurse right
                if outer_in_right && inner_in_right {
                    return join_node.right.inject_single_equi_key(key);
                }

                false
            }
            RelNode::Filter(filter) => filter.input.inject_single_equi_key(key),
            RelNode::Unnest(unnest) => unnest.input.inject_single_equi_key(key),
            RelNode::Scan(_) => false,
        }
    }

    /// Returns true if any `JoinNode` in the tree has neither equi-keys nor a join filter.
    /// Used to identify unconstrained joins that have no join conditions.
    pub fn has_unconstrained_join(&self) -> bool {
        match self {
            RelNode::Scan(_) => false,
            RelNode::Join(j) => {
                (j.equi_keys.is_empty() && j.filter.is_none())
                    || j.left.has_unconstrained_join()
                    || j.right.has_unconstrained_join()
            }
            RelNode::Filter(f) => f.input.has_unconstrained_join(),
            RelNode::Unnest(u) => u.input.has_unconstrained_join(),
        }
    }

    /// Prune redundant const equi-keys throughout the plan tree.
    pub unsafe fn prune_redundant_const_equi_keys(&mut self, root: *mut pg_sys::PlannerInfo) {
        match self {
            RelNode::Join(join_node) => {
                join_node.left.prune_redundant_const_equi_keys(root);
                join_node.right.prune_redundant_const_equi_keys(root);
                prune_redundant_const_equi_keys(root, &mut join_node.equi_keys);
            }
            RelNode::Filter(filter) => filter.input.prune_redundant_const_equi_keys(root),
            RelNode::Unnest(unnest) => unnest.input.prune_redundant_const_equi_keys(root),
            RelNode::Scan(_) => {}
        }
    }

    /// Prune duplicate and transitively redundant equi-keys bottom-up throughout the plan tree.
    ///
    /// When PostgreSQL's `EquivalenceClass` machinery reorders a shared-key chain such as
    /// `users.k = products.k AND products.k = orders.k` into `(users INNER orders) INNER products`,
    /// it attaches both `users.k = products.k` and `orders.k = products.k` to the outer join even
    /// though the child `INNER` join already guarantees non-null equality `users.k = orders.k` on
    /// every row emitted by its side. Dropping the redundant key avoids duplicate hash-table key
    /// columns and allows downstream rules like `RankJoinRule` to route outer join keys to a single
    /// child of the inner join.
    pub fn prune_redundant_transitive_equi_keys(&mut self) {
        match self {
            RelNode::Join(join_node) => {
                join_node.left.prune_redundant_transitive_equi_keys();
                join_node.right.prune_redundant_transitive_equi_keys();
                join_node.prune_redundant_transitive_equi_keys();
            }
            RelNode::Filter(filter) => filter.input.prune_redundant_transitive_equi_keys(),
            RelNode::Unnest(unnest) => unnest.input.prune_redundant_transitive_equi_keys(),
            RelNode::Scan(_) => {}
        }
    }

    /// Find metadata for a LATERAL unnest function RTI if present in this plan tree.
    pub fn find_lateral_unnest(&self, function_rti: pg_sys::Index) -> Option<&LateralUnnestInfo> {
        match self {
            RelNode::Scan(_) => None,
            RelNode::Join(j) => match j.join_type {
                JoinType::Semi | JoinType::Anti { .. } | JoinType::LeftMark => {
                    j.left.find_lateral_unnest(function_rti)
                }
                JoinType::RightSemi | JoinType::RightAnti | JoinType::RightMark => {
                    j.right.find_lateral_unnest(function_rti)
                }
                _ => j
                    .left
                    .find_lateral_unnest(function_rti)
                    .or_else(|| j.right.find_lateral_unnest(function_rti)),
            },
            RelNode::Filter(f) => f.input.find_lateral_unnest(function_rti),
            RelNode::Unnest(u) => {
                if u.unnest_info.function_rti.0 == function_rti {
                    Some(&u.unnest_info)
                } else {
                    u.input.find_lateral_unnest(function_rti)
                }
            }
        }
    }

    /// Recursively collects all lateral unnest infos in this plan tree.
    pub fn lateral_unnests(&self) -> Vec<&LateralUnnestInfo> {
        let mut result = Vec::new();
        self.collect_lateral_unnests(&mut result);
        result
    }

    fn collect_lateral_unnests<'a>(&'a self, acc: &mut Vec<&'a LateralUnnestInfo>) {
        match self {
            RelNode::Scan(_) => {}
            RelNode::Join(j) => match j.join_type {
                JoinType::Semi | JoinType::Anti { .. } | JoinType::LeftMark => {
                    j.left.collect_lateral_unnests(acc);
                }
                JoinType::RightSemi | JoinType::RightAnti | JoinType::RightMark => {
                    j.right.collect_lateral_unnests(acc);
                }
                _ => {
                    j.left.collect_lateral_unnests(acc);
                    j.right.collect_lateral_unnests(acc);
                }
            },
            RelNode::Filter(f) => f.input.collect_lateral_unnests(acc),
            RelNode::Unnest(u) => {
                acc.push(&u.unnest_info);
                u.input.collect_lateral_unnests(acc);
            }
        }
    }

    /// Recursively collects all absorbed RTIs belonging to `outer_root_id` (base
    /// sources whose `root_id` is `None` or matches `outer_root_id`, plus lateral
    /// unnest function RTIs), excluding inner SubPlan scans that share RTIs from a
    /// different `PlannerInfo`.
    pub fn absorbed_rtis_for_root(&self, outer_root_id: PlannerRootId) -> Vec<pg_sys::Index> {
        let mut rtis: Vec<pg_sys::Index> = self
            .sources()
            .into_iter()
            .filter(|s| s.root_id.is_none() || s.root_id == Some(outer_root_id))
            .map(|s| s.scan_info.heap_rti)
            .collect();
        for u in self.lateral_unnests() {
            if !rtis.contains(&u.function_rti.0) {
                rtis.push(u.function_rti.0);
            }
        }
        rtis
    }

    /// Extract the top-level join_level_expr if present.
    pub fn join_level_expr(&self) -> Option<&JoinLevelExpr> {
        match self {
            RelNode::Filter(f) => Some(&f.predicate),
            RelNode::Unnest(u) => u.input.join_level_expr(),
            _ => None,
        }
    }

    /// Returns true if `target_rti` is reachable through a branch of `Inner`, `Semi` (when in
    /// `left`), and `RightSemi` (when in `right`) equi-joins (plus optional `Filter` nodes), with
    /// no `Unnest`, outer, anti, mark, or keyless joins along that branch, and no keyless `Inner`
    /// or outer join on a sibling branch of an enclosing `Inner` join that DataFusion's
    /// `EliminateCrossJoin` / `EliminateOuterJoin` could flatten and lift above `target_rti`.
    pub fn supports_vector_order_by(&self, target_rti: pg_sys::Index) -> bool {
        match self {
            RelNode::Scan(s) => s.contains_rti(target_rti),
            RelNode::Filter(f) => f.input.supports_vector_order_by(target_rti),
            RelNode::Unnest(_) => false,
            RelNode::Join(j) => {
                if j.equi_keys.is_empty() {
                    return false;
                }
                match j.join_type {
                    JoinType::Inner => {
                        if j.left.contains_rti(target_rti) {
                            j.left.supports_vector_order_by(target_rti)
                                && !j.right.has_keyless_flattenable_join()
                        } else if j.right.contains_rti(target_rti) {
                            j.right.supports_vector_order_by(target_rti)
                                && !j.left.has_keyless_flattenable_join()
                        } else {
                            false
                        }
                    }
                    JoinType::Semi => {
                        j.left.contains_rti(target_rti)
                            && j.left.supports_vector_order_by(target_rti)
                    }
                    JoinType::RightSemi => {
                        j.right.contains_rti(target_rti)
                            && j.right.supports_vector_order_by(target_rti)
                    }
                    _ => false,
                }
            }
        }
    }

    /// Returns true if any `Inner` or outer (`Left`, `Right`, `Full`) join reachable through
    /// `Inner`, outer, or `Filter` nodes has no equi-join keys.
    ///
    /// DataFusion's `EliminateCrossJoin` flattens contiguous `Inner` joins (including outer joins
    /// reduced to `Inner` by `EliminateOuterJoin`) and moves keyless joins above equi-joins,
    /// which would place a `NestedLoopJoinExec` or `CrossJoinExec` above the vector-ordered scan.
    fn has_keyless_flattenable_join(&self) -> bool {
        match self {
            RelNode::Scan(_) | RelNode::Unnest(_) => false,
            RelNode::Filter(f) => f.input.has_keyless_flattenable_join(),
            RelNode::Join(j) => match j.join_type {
                JoinType::Inner | JoinType::Left | JoinType::Right | JoinType::Full => {
                    j.equi_keys.is_empty()
                        || j.left.has_keyless_flattenable_join()
                        || j.right.has_keyless_flattenable_join()
                }
                // Semi, Anti, and Mark joins are never flattened into an enclosing `Inner` join.
                _ => false,
            },
        }
    }

    /// Recursively renders a human-readable representation of the join tree.
    pub fn explain(&self) -> String {
        self.explain_internal(true)
    }

    fn explain_internal(&self, is_root: bool) -> String {
        match self {
            RelNode::Scan(s) => {
                if let Some(alias) = &s.scan_info.alias {
                    alias.clone()
                } else {
                    PgSearchRelation::open(s.scan_info.heaprelid)
                        .name()
                        .to_string()
                }
            }
            RelNode::Join(j) => {
                let join_type_str = j.join_type.to_string().to_uppercase();
                let inner = format!(
                    "{} {} {}",
                    j.left.explain_internal(false),
                    join_type_str,
                    j.right.explain_internal(false)
                );

                if is_root {
                    inner
                } else {
                    format!("({})", inner)
                }
            }
            RelNode::Filter(f) => f.input.explain_internal(is_root),
            RelNode::Unnest(u) => {
                let join_str = if u.unnest_info.is_left_join {
                    "LEFT JOIN LATERAL UNNEST"
                } else {
                    "CROSS JOIN LATERAL UNNEST"
                };
                let inner = format!(
                    "{} {} ({})",
                    u.input.explain_internal(false),
                    join_str,
                    u.unnest_info.field_name
                );
                if is_root {
                    inner
                } else {
                    format!("({})", inner)
                }
            }
        }
    }
    /// Visit every `SearchQueryInput` reachable from this subtree (`Scan`, `Join.filter`, and
    /// `Filter.predicate` nodes). Does not include `JoinCSClause::window_aggs`, which live
    /// outside `RelNode` and are visited by `JoinCSClause::visit_queries_mut`.
    pub fn visit_queries_mut(&mut self, f: &mut impl FnMut(&mut SearchQueryInput)) {
        match self {
            RelNode::Scan(source) => source.scan_info.mode.queries_mut().for_each(f),
            RelNode::Join(j) => {
                j.left.visit_queries_mut(f);
                j.right.visit_queries_mut(f);
                if let Some(ref mut filter) = j.filter {
                    filter.visit_queries_mut(f);
                }
            }
            RelNode::Filter(filt) => {
                filt.input.visit_queries_mut(f);
                filt.predicate.visit_queries_mut(f);
            }
            RelNode::Unnest(u) => u.input.visit_queries_mut(f),
        }
    }

    /// Read-only counterpart of `visit_queries_mut`, for callers (e.g. EXPLAIN) that only
    /// have a `&JoinCSClause`/`&RelNode` and want to inspect queries without cloning them
    /// just to satisfy a `&mut` receiver.
    pub fn visit_queries(&self, f: &mut impl FnMut(&SearchQueryInput)) {
        match self {
            RelNode::Scan(source) => source.scan_info.mode.queries().for_each(f),
            RelNode::Join(j) => {
                j.left.visit_queries(f);
                j.right.visit_queries(f);
                if let Some(ref filter) = j.filter {
                    filter.visit_queries(f);
                }
            }
            RelNode::Filter(filt) => {
                filt.input.visit_queries(f);
                filt.predicate.visit_queries(f);
            }
            RelNode::Unnest(u) => u.input.visit_queries(f),
        }
    }
}

/// Finds an output-visible equivalent for `(pruned_rti, pruned_attno)` by
/// searching PostgreSQL planner equivalence classes and writes it into
/// `out_rti` and `out_attno`. Returns `true` on success.
#[inline]
fn substitute_pruned_key_side(
    root: *mut pg_sys::PlannerInfo,
    output_rtis: &[pg_sys::Index],
    pruned_rti: pg_sys::Index,
    pruned_attno: pg_sys::AttrNumber,
    out_rti: &mut pg_sys::Index,
    out_attno: &mut pg_sys::AttrNumber,
) -> bool {
    if root.is_null() {
        return false;
    }
    let root = unsafe { &*root };

    let eq_classes = unsafe { PgList::<pg_sys::EquivalenceClass>::from_pg(root.eq_classes) };
    for eqc in eq_classes.iter_ptr() {
        let eqc = unsafe { &*eqc };
        let members = unsafe { PgList::<pg_sys::EquivalenceMember>::from_pg(eqc.ec_members) };
        let mut contains_pruned = false;
        let mut replacement: Option<(pg_sys::Index, pg_sys::AttrNumber)> = None;

        for member in members.iter_ptr() {
            let mut node = unsafe { (*member).em_expr.cast::<pg_sys::Node>() };
            while !node.is_null() {
                match unsafe { (*node).type_ } {
                    pg_sys::NodeTag::T_RelabelType => {
                        node = unsafe { (*(node as *mut pg_sys::RelabelType)).arg.cast() };
                    }
                    pg_sys::NodeTag::T_PlaceHolderVar => {
                        node = unsafe { (*(node as *mut pg_sys::PlaceHolderVar)).phexpr.cast() };
                    }
                    _ => break,
                }
            }

            if node.is_null() || unsafe { (*node).type_ } != pg_sys::NodeTag::T_Var {
                continue;
            }

            let var = unsafe { &*(node as *mut pg_sys::Var) };
            let rti = var.varno as pg_sys::Index;
            let attno = var.varattno;

            if rti == pruned_rti && attno == pruned_attno {
                contains_pruned = true;
                continue;
            }

            if output_rtis.contains(&rti) && replacement.is_none() {
                replacement = Some((rti, attno));
            }
        }

        if contains_pruned && let Some((rti, attno)) = replacement {
            *out_rti = rti;
            *out_attno = attno;
            return true;
        }
    }

    false
}

impl Default for RelNode {
    fn default() -> Self {
        RelNode::Scan(Box::new(JoinSource {
            plan_position: 0,
            root_id: None,
            scan_info: ScanInfo::new(
                0,
                pgrx::pg_sys::InvalidOid,
                pgrx::pg_sys::InvalidOid,
                crate::scan::ScanMode::all(),
            ),
        }))
    }
}

/// Whether `JoinScan` replaces PostgreSQL's `Limit` node or sits beneath one.
///
/// Paths added at `UPPERREL_FINAL` replace PostgreSQL's `Limit` node and must apply
/// both `OFFSET` and `LIMIT` inside DataFusion. Paths added at `RELOPT_BASEREL`
/// (from `try_create_subplan_join_paths`) sit beneath PostgreSQL's `Limit` node, so
/// DataFusion must emit `offset + limit` rows with `skip = 0` to avoid applying
/// `OFFSET` twice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum LimitOwnership {
    #[default]
    OwnedByScan,
    OuterLimitNode,
}

impl LimitOwnership {
    /// Converts `(offset, limit)` into the `(skip, fetch)` pair that DataFusion's
    /// `Limit` node should enforce.
    pub fn datafusion_skip_fetch(self, offset: usize, limit: usize) -> (usize, usize) {
        match self {
            Self::OwnedByScan => (offset, limit),
            Self::OuterLimitNode => (0, offset.saturating_add(limit)),
        }
    }
}

/// The clause information for a Join Custom Scan.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct JoinCSClause {
    /// The root of the relational execution tree.
    pub plan: RelNode,
    /// The LIMIT and OFFSET value from the query, if any. Held in
    /// `LimitOffset` form so parameterized values are resolved at execution
    /// time rather than dropped at planning time.
    pub limit_offset: Option<LimitOffset>,
    /// Whether this scan replaces PostgreSQL's `Limit` node or sits beneath it.
    pub limit_ownership: LimitOwnership,
    /// ORDER BY clause to be applied to the DataFusion plan.
    pub order_by: Vec<OrderByInfo>,
    /// Projection of output columns for this join.
    pub output_projection: Option<Vec<ChildProjection>>,
    /// Whether the join has DISTINCT specified.
    pub has_distinct: bool,
    /// List of window aggregates taken by the scan
    pub window_aggs: WindowAggList,
    /// The positions of projections Postgres will evaluate after datafusion
    pub pg_projected_resnos: Vec<pg_sys::AttrNumber>,
}

impl JoinCSClause {
    pub fn new(plan: RelNode) -> Self {
        let mut clause = Self {
            plan,
            limit_offset: None,
            limit_ownership: LimitOwnership::OwnedByScan,
            order_by: Vec::new(),
            output_projection: None,
            has_distinct: false,
            window_aggs: WindowAggList::new(Vec::new()),
            pg_projected_resnos: Vec::new(),
        };
        clause.plan.assign_plan_positions();
        clause
    }

    pub fn with_limit_offset(mut self, lo: Option<LimitOffset>) -> Self {
        self.limit_offset = lo;
        self
    }

    pub fn with_limit_ownership(mut self, ownership: LimitOwnership) -> Self {
        self.limit_ownership = ownership;
        self
    }

    pub fn with_order_by(mut self, order_by: Vec<OrderByInfo>) -> Self {
        self.order_by = order_by;
        self
    }

    pub fn with_distinct(mut self, has_distinct: bool) -> Self {
        self.has_distinct = has_distinct;
        self
    }

    pub fn with_output_projection(mut self, projection: Vec<ChildProjection>) -> Self {
        self.output_projection = Some(projection);
        self
    }

    /// Returns true if there are heap conditions to evaluate.
    pub fn has_multi_table_predicates(&self) -> bool {
        self.plan.has_multi_table_predicates()
    }

    /// Set the join-level expression tree by wrapping the current plan in a FilterNode.
    pub fn with_join_level_expr(mut self, expr: JoinLevelExpr) -> Self {
        let current_plan = self.plan.clone();
        self.plan = RelNode::Filter(Box::new(FilterNode {
            input: current_plan,
            predicate: expr,
        }));
        self
    }

    pub fn with_window_aggs(mut self, window_aggs: Vec<WindowAgg>) -> Self {
        self.window_aggs = WindowAggList::new(window_aggs);
        self
    }

    pub fn with_pg_projected_resnos(
        mut self,
        pg_projected_resnos: Vec<pg_sys::AttrNumber>,
    ) -> Self {
        self.pg_projected_resnos = pg_projected_resnos;
        self
    }

    pub fn collect_source_contexts(&self, acc: &mut Vec<SourceContext>) {
        for source in self.plan.sources() {
            acc.push(source.to_source_context());
        }
    }

    /// Recursively collect all base relations in this join tree.
    pub fn collect_base_relations(&self, acc: &mut Vec<ScanInfo>) {
        for source in self.plan.sources() {
            source.collect_base_relations(acc);
        }
    }

    /// Resolve an output Var to a unique source index using output-visible
    /// sources. Thin delegate to [`RelNode::plan_position`] so JoinScan and
    /// AggregateScan share a single resolution implementation.
    pub fn plan_position(
        &self,
        root_id: PlannerRootId,
        rti: pg_sys::Index,
        attno: pg_sys::AttrNumber,
    ) -> Option<usize> {
        self.plan.plan_position(root_id, rti, attno)
    }

    pub fn source_for_var(
        &self,
        rti: pg_sys::Index,
        attno: pg_sys::AttrNumber,
    ) -> Option<&JoinSource> {
        let mut root_ids = self
            .plan
            .sources()
            .into_iter()
            .filter(|s| s.contains_rti(rti))
            .filter_map(|s| s.root_id);
        let root_id = root_ids.next()?;
        if !root_ids.all(|id| id == root_id) {
            return None;
        }

        let mut matches =
            self.plan.sources().into_iter().filter(|s| {
                s.root_id == Some(root_id) && s.contains_rti(rti) && s.has_attno(attno)
            });

        let first = matches.next()?;
        if matches.next().is_none() {
            Some(first)
        } else {
            None
        }
    }
    /// Visit every `SearchQueryInput` in this clause: those in `plan`, and the
    /// copies in window aggregate FILTER clauses. A FILTER's search predicate
    /// finds its tag column by comparing its query with the scan's tagged copy,
    /// so both copies must be solved alike.
    pub fn visit_queries_mut(&mut self, f: &mut impl FnMut(&mut SearchQueryInput)) {
        self.plan.visit_queries_mut(f);
        for window_agg in self.window_aggs.iter_mut() {
            if let Some(filter) = window_agg.filter.as_mut() {
                filter.visit_queries_mut(f);
            }
        }
    }

    /// Read-only counterpart of `visit_queries_mut`, for callers (e.g. EXPLAIN) that only
    /// have a `&JoinCSClause` and want to inspect queries without cloning the clause just
    /// to satisfy a `&mut` receiver.
    pub fn visit_queries(&self, f: &mut impl FnMut(&SearchQueryInput)) {
        self.plan.visit_queries(f);
        for window_agg in self.window_aggs.iter() {
            if let Some(filter) = window_agg.filter.as_ref() {
                filter.visit_queries(f);
            }
        }
    }

    /// Collect all raw `Expr*` nodes reachable from this `JoinCSClause` (`plan` queries,
    /// `window_aggs` `FILTER` queries, vector `ORDER BY` expressions, and DataFusion-projected
    /// `ChildProjection::Expression`s) for PostgreSQL `is_parallel_safe` checking.
    ///
    /// # Safety
    /// Must be called within a valid PostgreSQL memory context (may call `stringToNode`).
    pub unsafe fn collect_parallel_hazard_exprs(&self, out: &mut Vec<*mut pg_sys::Node>) {
        unsafe { self.plan.collect_parallel_hazard_exprs(out) };
        for window_agg in self.window_aggs.iter() {
            if let Some(ref filter) = window_agg.filter {
                filter.visit_queries(&mut |q| q.collect_expression_nodes_into(out));
            }
        }
        for ob in &self.order_by {
            if let OrderByFeature::VectorDistance {
                query_vector: QueryVector::Expr(ref expr_str) | QueryVector::InitPlan(ref expr_str),
                ..
            } = ob.feature
            {
                unsafe { push_serialized_pg_node(expr_str, out) };
            }
        }
        if let Some(ref projections) = self.output_projection {
            for proj in projections {
                if let ChildProjection::Expression { pg_expr_string, .. } = proj {
                    unsafe { push_serialized_pg_node(pg_expr_string, out) };
                }
            }
        }
    }

    pub fn has_postgres_expressions(&self) -> bool {
        let mut found = self.order_by.iter().any(|ob| {
            matches!(
                ob.feature,
                OrderByFeature::VectorDistance {
                    query_vector: QueryVector::Expr(_) | QueryVector::InitPlan(_),
                    ..
                }
            )
        });
        if !found {
            self.visit_queries(&mut |q| {
                if q.has_postgres_expressions() {
                    found = true;
                }
            });
        }
        found
    }

    pub fn has_parameters(&self) -> bool {
        let mut found = self.order_by.iter().any(|ob| {
            matches!(
                ob.feature,
                crate::api::OrderByFeature::VectorDistance {
                    query_vector: crate::api::QueryVector::Param(_),
                    ..
                }
            )
        });
        if !found {
            self.visit_queries(&mut |q| {
                if q.has_parameters() {
                    found = true;
                }
            });
        }
        found
    }

    pub fn init_postgres_expressions(&mut self, planstate: *mut pg_sys::PlanState) {
        self.visit_queries_mut(&mut |q| {
            q.init_postgres_expressions(planstate);
        });
    }

    /// Solves every `SearchQueryInput` reachable from this clause against `expr_context`.
    /// Resets `ecxt_per_tuple_memory` exactly once for the whole clause, then solves each
    /// query with the no-reset variant, so a later source's solve doesn't free the rewritten
    /// expression tree an earlier source's solve just built (see
    /// `SearchQueryInput::solve_postgres_expressions_no_reset`). Both must stay alive through
    /// `rebake_logical_plan`, which is why the whole clause resets only up front.
    pub fn solve_postgres_expressions(&mut self, expr_context: *mut pg_sys::ExprContext) {
        assert!(
            !expr_context.is_null(),
            "expr_context was never initialized"
        );
        unsafe {
            pg_sys::MemoryContextReset((*expr_context).ecxt_per_tuple_memory);
        }
        self.visit_queries_mut(&mut |q| {
            q.solve_postgres_expressions_no_reset(expr_context);
        });
    }

    pub fn window_agg_filter_predicates(&self) -> Vec<(usize, JoinLevelSearchPredicate)> {
        let mut predicates = Vec::new();
        for w in self.window_aggs.iter() {
            if let Some(filter) = w.filter.as_ref() {
                filter.collect_search_predicates(&mut predicates);
            }
        }
        predicates
            .into_iter()
            .map(|(i, p)| (i, p.clone()))
            .collect()
    }
}

// ---------------------------------------------------------------------------
// Shared utilities used by both JoinScan and AggregateScan
// ---------------------------------------------------------------------------

/// Configures `ScanMode::Tagged` on each join source that participates in `predicates`.
pub fn assign_tagged_queries<'a>(
    sources: impl IntoIterator<Item = &'a mut JoinSource>,
    predicates: &[(usize, JoinLevelSearchPredicate)],
) {
    if predicates.is_empty() {
        return;
    }
    for source in sources {
        let alias =
            RelationAlias::new(source.scan_info.alias.as_deref()).execution(source.plan_position);
        // Deduplicate by `p.query` per source: tag columns resolve by query equality,
        // so a duplicate is never referenced and scores twice.
        let mut unique_queries: Vec<(usize, Arc<SearchQueryInput>)> = Vec::new();
        for (global_idx, (plan_pos, p)) in predicates.iter().enumerate() {
            if *plan_pos == source.plan_position
                && !unique_queries.iter().any(|(_, q)| *q == p.query)
            {
                unique_queries.push((global_idx, p.query.clone()));
            }
        }
        let local_queries: Vec<crate::scan::TaggedQuery> = unique_queries
            .into_iter()
            .enumerate()
            .map(
                |(local_idx, (global_idx, query))| crate::scan::TaggedQuery {
                    tag_name: format!("__{alias}_tag_{local_idx}"),
                    tag_idx: crate::scan::TagIndex(local_idx),
                    predicate_idx: crate::scan::GlobalPredicateIndex(global_idx),
                    query,
                },
            )
            .collect();
        if !local_queries.is_empty() {
            source.scan_info.has_search_predicate = true;
            let base_query = source.scan_info.mode.query().clone();
            source.scan_info.mode = crate::scan::ScanMode::tagged(base_query, local_queries);
        }
    }
}

/// Strip expression wrappers (`RelabelType`, `PlaceHolderVar`) to get the
/// underlying node. Used when extracting `Var` nodes from join conditions
/// that may have implicit type casts.
///
/// # Safety
/// `node` and each child followed through a wrapper must be null or point to
/// a live PostgreSQL node whose layout matches its tag.
pub unsafe fn strip_node_wrappers(mut node: *mut pg_sys::Node) -> *mut pg_sys::Node {
    loop {
        if node.is_null() {
            return node;
        }
        match unsafe { (*node).type_ } {
            pg_sys::NodeTag::T_RelabelType => {
                node = unsafe { (*(node as *mut pg_sys::RelabelType)).arg.cast() };
            }
            pg_sys::NodeTag::T_PlaceHolderVar => {
                node = unsafe { (*(node as *mut pg_sys::PlaceHolderVar)).phexpr.cast() };
            }
            _ => break,
        }
    }
    node
}

/// Try to extract a [`JoinKeyPair`] from an `OpExpr` node.
///
/// Returns `Some(JoinKeyPair)` if the expression is `var1 = var2` where both
/// variables reference different tables within `valid_rtis`. Uses
/// `op_mergejoinable` as the canonical equality check (more correct than
/// string-comparing operator names).
///
/// Shared between JoinScan (`extract_join_conditions_from_list`) and
/// AggregateScan (`extract_equi_keys_from_expr`).
pub unsafe fn try_extract_equi_key(
    op: *mut pg_sys::OpExpr,
    valid_rtis: &[pg_sys::Index],
    root_id: PlannerRootId,
) -> Option<JoinKeyPair> {
    let args = PgList::<pg_sys::Node>::from_pg((*op).args);
    if args.len() != 2 {
        return None;
    }

    let left_arg = args.get_ptr(0)?;
    let left_var = nodecast!(Var, strip_node_wrappers(left_arg))?;
    let right_var = nodecast!(Var, strip_node_wrappers(args.get_ptr(1)?))?;

    // For `array_eq` and `record_eq`, `op_mergejoinable` looks up the type
    // cache with the input type, so it needs the original operand type.
    if !pg_sys::op_mergejoinable((*op).opno, pg_sys::exprType(left_arg)) {
        return None;
    }

    let left_rti = (*left_var).varno as pg_sys::Index;
    let right_rti = (*right_var).varno as pg_sys::Index;

    // Must reference different tables, both within scope
    if left_rti == right_rti {
        return None;
    }
    if !valid_rtis.contains(&left_rti) || !valid_rtis.contains(&right_rti) {
        return None;
    }

    let mut typlen: i16 = 0;
    let mut typbyval: bool = false;
    pg_sys::get_typlenbyval(
        (*left_var).vartype,
        &mut typlen as *mut _,
        &mut typbyval as *mut _,
    );

    Some(JoinKeyPair {
        outer_rti: left_rti,
        outer_attno: (*left_var).varattno,
        outer_root_id: root_id,
        inner_rti: right_rti,
        inner_attno: (*right_var).varattno,
        inner_root_id: root_id,
        same_type_oid: ((*left_var).vartype == (*right_var).vartype).then_some((*left_var).vartype),
        typlen,
        typbyval,
    })
}

/// Check if a given `(rti, attno)` participates in an `EquivalenceClass` that has a constant.
///
/// When an equivalence class contains a constant (`ec_has_const == true`), PostgreSQL's
/// optimizer generates a `var = const` restriction for the base relation, pushing it down
/// to the scan level (see `generate_base_implied_equalities_const` in `equivclass.c`).
///
/// # Safety
/// A non-null `root` must point to a live planner with valid equivalence classes.
unsafe fn var_in_const_ec(
    root: *mut pg_sys::PlannerInfo,
    target_rti: pg_sys::Index,
    target_attno: pg_sys::AttrNumber,
) -> Option<(*mut pg_sys::EquivalenceClass, *mut pg_sys::Node)> {
    if root.is_null() || unsafe { (*root).eq_classes.is_null() } {
        return None;
    }
    let root = unsafe { &*root };
    let eq_classes = unsafe { PgList::<pg_sys::EquivalenceClass>::from_pg(root.eq_classes) };
    for eqc in eq_classes.iter_ptr() {
        let mut canonical = eqc;
        while !canonical.is_null() && unsafe { !(*canonical).ec_merged.is_null() } {
            canonical = unsafe { (*canonical).ec_merged };
        }
        if canonical.is_null() || unsafe { (*canonical).ec_broken || !(*canonical).ec_has_const } {
            continue;
        }
        let members =
            unsafe { PgList::<pg_sys::EquivalenceMember>::from_pg((*canonical).ec_members) };
        let mut var_matched = false;
        let mut const_expr: *mut pg_sys::Node = std::ptr::null_mut();
        for member in members.iter_ptr() {
            let member = unsafe { &*member };
            if member.em_is_child {
                continue;
            }
            if member.em_is_const && const_expr.is_null() {
                const_expr = member.em_expr.cast();
            }
            let node = strip_node_wrappers(member.em_expr.cast());
            if node.is_null() || unsafe { (*node).type_ } != pg_sys::NodeTag::T_Var {
                continue;
            }
            let var = unsafe { &*(node as *mut pg_sys::Var) };
            if var.varno as pg_sys::Index == target_rti && var.varattno == target_attno {
                var_matched = true;
            }
        }
        if var_matched && !const_expr.is_null() {
            return Some((canonical, const_expr));
        }
    }
    None
}

/// Returns true if both sides of the equi-join key participate in an `EquivalenceClass` that has
/// a constant (`ec_has_const == true`), and both sides are constrained to the same constant value.
///
/// # Strategy
/// When an EquivalenceClass contains a constant, PostgreSQL's equivalence class machinery pushes
/// down `col = const` restrictions to the base scan level of each member relation
/// (`generate_base_implied_equalities_const` in `equivclass.c`). As a result, all tuples surviving
/// the scan on both sides are already constrained to the constant value, making the join-level
/// equality condition `outer.col = inner.col` mathematically redundant.
///
/// Core PostgreSQL explicitly skips generating or enforcing merge join clauses for such equivalence
/// classes (`EC_MUST_BE_REDUNDANT`, `equivclass.c:1608`, `joinpath.c:2589`). In ParadeDB, we prune
/// such redundant equi-join keys when other valid equi-keys exist, preventing columns without columnar
/// fast fields from triggering unnecessary JoinScan / AggregateScan declines.
///
/// If both sides belong to the same canonical equivalence class, or if each side belongs to an
/// equivalence class (such as across an outer/anti join domain boundary) that carries the identical
/// constant value, the equality condition is redundant.
pub unsafe fn is_equi_key_redundant_const(
    root: *mut pg_sys::PlannerInfo,
    key: &JoinKeyPair,
) -> bool {
    match (
        var_in_const_ec(root, key.outer_rti, key.outer_attno),
        var_in_const_ec(root, key.inner_rti, key.inner_attno),
    ) {
        (Some((outer_ec, outer_const)), Some((inner_ec, inner_const))) => {
            if outer_ec == inner_ec {
                return true;
            }
            if pg_sys::equal(outer_const.cast(), inner_const.cast()) {
                return true;
            }
            let stripped_outer = strip_node_wrappers(outer_const);
            let stripped_inner = strip_node_wrappers(inner_const);
            !stripped_outer.is_null()
                && !stripped_inner.is_null()
                && pg_sys::equal(stripped_outer.cast(), stripped_inner.cast())
        }
        _ => false,
    }
}

/// When multiple equi-join keys exist and some are redundant because both sides
/// are already constrained to a constant in the same equivalence class,
/// prune the redundant keys so they do not mandate columnar fast fields or
/// induce redundant hash table lookups (matching PostgreSQL's `EC_MUST_BE_REDUNDANT`).
pub unsafe fn prune_redundant_const_equi_keys(
    root: *mut pg_sys::PlannerInfo,
    equi_keys: &mut Vec<JoinKeyPair>,
) {
    if equi_keys.len() > 1
        && equi_keys
            .iter()
            .any(|k| !is_equi_key_redundant_const(root, k))
    {
        equi_keys.retain(|k| !is_equi_key_redundant_const(root, k));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct EquiKeyCol {
    rti: pg_sys::Index,
    attno: pg_sys::AttrNumber,
}

/// Disjoint-set map over `(rti, attno)` pairs guaranteed to be non-null and equal on every row
/// emitted by a [`RelNode`] subtree.
#[derive(Default)]
struct EquiColSets {
    parent: HashMap<EquiKeyCol, EquiKeyCol>,
}

impl EquiColSets {
    fn find(&self, mut col: EquiKeyCol) -> EquiKeyCol {
        while let Some(&p) = self.parent.get(&col) {
            if p == col {
                break;
            }
            col = p;
        }
        col
    }

    fn union(&mut self, a: EquiKeyCol, b: EquiKeyCol) {
        let ra = self.find(a);
        let rb = self.find(b);
        if ra != rb {
            self.parent.insert(rb, ra);
        }
    }

    /// Collects column equalities guaranteed to hold (with both columns non-null, since SQL `=` is
    /// strict) on every row emitted by `node`. Never propagates equalities across null-extending
    /// outer-join sides.
    fn collect_from_subtree(&mut self, node: &RelNode) {
        match node {
            RelNode::Scan(_) => {}
            RelNode::Filter(f) => self.collect_from_subtree(&f.input),
            RelNode::Unnest(u) => self.collect_from_subtree(&u.input),
            RelNode::Join(j) => match j.join_type {
                JoinType::Inner => {
                    self.collect_from_subtree(&j.left);
                    self.collect_from_subtree(&j.right);
                    for jk in &j.equi_keys {
                        if jk.same_type_oid.is_some() {
                            self.union(
                                EquiKeyCol {
                                    rti: jk.outer_rti,
                                    attno: jk.outer_attno,
                                },
                                EquiKeyCol {
                                    rti: jk.inner_rti,
                                    attno: jk.inner_attno,
                                },
                            );
                        }
                    }
                }
                JoinType::Left | JoinType::Semi | JoinType::Anti { .. } | JoinType::LeftMark => {
                    self.collect_from_subtree(&j.left);
                }
                JoinType::Right
                | JoinType::RightSemi
                | JoinType::RightAnti
                | JoinType::RightMark => {
                    self.collect_from_subtree(&j.right);
                }
                JoinType::Full | JoinType::UniqueOuter | JoinType::UniqueInner => {}
            },
        }
    }
}

impl JoinNode {
    fn orient_equi_key(
        left: &RelNode,
        right: &RelNode,
        jk: &JoinKeyPair,
    ) -> Option<(EquiKeyCol, EquiKeyCol)> {
        if left.contains_output_rti(jk.outer_rti) && right.contains_output_rti(jk.inner_rti) {
            Some((
                EquiKeyCol {
                    rti: jk.outer_rti,
                    attno: jk.outer_attno,
                },
                EquiKeyCol {
                    rti: jk.inner_rti,
                    attno: jk.inner_attno,
                },
            ))
        } else if left.contains_output_rti(jk.inner_rti) && right.contains_output_rti(jk.outer_rti)
        {
            Some((
                EquiKeyCol {
                    rti: jk.inner_rti,
                    attno: jk.inner_attno,
                },
                EquiKeyCol {
                    rti: jk.outer_rti,
                    attno: jk.outer_attno,
                },
            ))
        } else {
            None
        }
    }

    fn prune_redundant_transitive_equi_keys(&mut self) {
        if self.equi_keys.len() <= 1 {
            return;
        }

        let mut left_equivs = EquiColSets::default();
        left_equivs.collect_from_subtree(&self.left);
        let mut right_equivs = EquiColSets::default();
        right_equivs.collect_from_subtree(&self.right);

        let left = &self.left;
        let right = &self.right;
        let mut seen = HashSet::new();
        self.equi_keys.retain(|jk| {
            let (Some(type_oid), Some((left_col, right_col))) =
                (jk.same_type_oid, Self::orient_equi_key(left, right, jk))
            else {
                return true;
            };
            seen.insert((
                left_equivs.find(left_col),
                right_equivs.find(right_col),
                type_oid,
            ))
        });
    }
}

pub use planner::postgres::customscan::joinscan::build::lookup_base_rel_info;

/// Inspect an RTE to determine if it represents a LATERAL unnest function call
/// over an array fast field on an indexed base table.
pub unsafe fn try_extract_lateral_unnest_from_rte(
    root: *mut pg_sys::PlannerInfo,
    function_rti: FunctionRti,
    rte: *mut pg_sys::RangeTblEntry,
) -> Option<LateralUnnestInfo> {
    if rte.is_null() || (*rte).rtekind != pg_sys::RTEKind::RTE_FUNCTION {
        return None;
    }

    let funcs = PgList::<pg_sys::RangeTblFunction>::from_pg((*rte).functions);
    if funcs.len() != 1 {
        return None;
    }
    let rtfunc = funcs.get_ptr(0)?;
    let funcexpr = (*rtfunc).funcexpr;
    if funcexpr.is_null() {
        return None;
    }

    let (stripped, found_unnest) = crate::postgres::utils::strip_unnest_and_relabel(funcexpr);
    if !found_unnest || stripped.is_null() || (*stripped).type_ != pg_sys::NodeTag::T_Var {
        return None;
    }

    let var = stripped as *mut pg_sys::Var;
    let source_rti = SourceRti((*var).varno as pg_sys::Index);
    let source_attno = (*var).varattno;

    if source_attno <= 0 {
        return None;
    }

    let (source_relid, alias, paradedb_index) = lookup_base_rel_info(root, source_rti.0)?;
    let context = SourceContext::new(
        source_rti.0,
        PgSearchRelation::open(source_relid),
        paradedb_index,
        alias,
    );
    let resolved = context.resolve_fast_field(ResTarget::Attno(source_attno), Access::List)?;

    Some(LateralUnnestInfo {
        function_rti,
        source_rti,
        source_attno,
        field_name: resolved.field.name(),
        is_left_join: false,
    })
}

/// Convenience helper to extract lateral unnest info by RTI.
pub unsafe fn try_extract_lateral_unnest(
    root: *mut pg_sys::PlannerInfo,
    candidate_rti: FunctionRti,
) -> Option<LateralUnnestInfo> {
    let rte = get_rte(
        (*root).simple_rel_array_size as usize,
        (*root).simple_rte_array,
        candidate_rti.0,
    )?;
    try_extract_lateral_unnest_from_rte(root, candidate_rti, rte)
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use super::*;
    use crate::scan::info::ScanInfo;
    use pgrx::prelude::*;

    /// A bare base-relation scan identified only by its RTI; enough to verify
    /// child ordering after a swap.
    fn scan(rti: pg_sys::Index) -> RelNode {
        RelNode::Scan(Box::new(JoinSource {
            plan_position: rti as usize,
            root_id: None,
            scan_info: ScanInfo::new(
                rti,
                pg_sys::InvalidOid,
                pg_sys::InvalidOid,
                crate::scan::ScanMode::all(),
            ),
        }))
    }

    /// An equi-key `outer.attno1 == inner.attno2` (distinct attnos so the
    /// orientation flip is observable).
    fn key(outer_rti: pg_sys::Index, inner_rti: pg_sys::Index) -> JoinKeyPair {
        JoinKeyPair {
            outer_rti,
            outer_attno: 1,
            outer_root_id: PlannerRootId(1),
            inner_rti,
            inner_attno: 2,
            inner_root_id: PlannerRootId(2),
            same_type_oid: Some(pg_sys::Oid::INVALID),
            typlen: 4,
            typbyval: true,
        }
    }

    /// Build a `JoinNode` directly -- canonicalization operates per node, the
    /// same primitive reconstruction calls bottom-up.
    fn jnode(jt: JoinType, left: RelNode, right: RelNode, keys: Vec<JoinKeyPair>) -> JoinNode {
        JoinNode {
            join_type: jt,
            left,
            right,
            equi_keys: keys,
            filter: None,
            subplan_ids: Vec::new(),
            mark_column: None,
            absorbed_search_clauses: Vec::new(),
        }
    }

    fn rti_of(node: &RelNode) -> pg_sys::Index {
        match node {
            RelNode::Scan(s) => s.scan_info.heap_rti,
            _ => panic!("expected a Scan node"),
        }
    }

    #[pg_test]
    fn swap_sides_flips_only_orientation() {
        let mut k = key(2, 1);
        k.swap_sides();
        assert_eq!(k.outer_rti, 1);
        assert_eq!(k.outer_attno, 2);
        assert_eq!(k.inner_rti, 2);
        assert_eq!(k.inner_attno, 1);
        // Type metadata is a property of the key, not of which side is outer.
        assert_eq!(k.typlen, 4);
        assert!(k.typbyval);
    }

    #[pg_test]
    fn right_semi_becomes_semi_with_preserved_side_on_left() {
        // PG hands us RightSemi(outer=a/rti2, inner=m/rti1); the preserved side
        // (the rows that survive) is m, on the *right*.
        let mut j = jnode(JoinType::RightSemi, scan(2), scan(1), vec![key(2, 1)]);
        j.canonicalize_orientation();
        assert!(matches!(j.join_type, JoinType::Semi));
        assert_eq!(rti_of(&j.left), 1); // preserved side (m) now on the left
        assert_eq!(rti_of(&j.right), 2);
        // equi-key orientation flipped to match the swap
        let k = &j.equi_keys[0];
        assert_eq!((k.outer_rti, k.outer_attno), (1, 2));
        assert_eq!((k.inner_rti, k.inner_attno), (2, 1));
    }

    #[pg_test]
    fn right_anti_becomes_non_null_aware_anti() {
        let mut j = jnode(JoinType::RightAnti, scan(2), scan(1), vec![key(2, 1)]);
        j.canonicalize_orientation();
        assert!(matches!(j.join_type, JoinType::Anti { null_aware: false }));
        assert_eq!(rti_of(&j.left), 1);
        assert_eq!(rti_of(&j.right), 2);
        let k = &j.equi_keys[0];
        assert_eq!((k.outer_rti, k.outer_attno), (1, 2));
        assert_eq!((k.inner_rti, k.inner_attno), (2, 1));
    }

    #[pg_test]
    fn canonicalizes_a_nested_right_semi_child_bottom_up() {
        // Mirror how reconstruction canonicalizes: each level as it is built,
        // children first. Semi( RightSemi(a, m), b ) must become
        // Semi( Semi(m, a), b ) so the whole tree is left-preserved.
        let mut inner = jnode(JoinType::RightSemi, scan(2), scan(1), vec![key(2, 1)]);
        inner.canonicalize_orientation();
        let mut top = jnode(
            JoinType::Semi,
            RelNode::Join(Box::new(inner)),
            scan(3),
            vec![key(1, 3)],
        );
        top.canonicalize_orientation();
        let plan = RelNode::Join(Box::new(top));

        let RelNode::Join(t) = &plan else {
            panic!("expected top Join")
        };
        assert!(matches!(t.join_type, JoinType::Semi));
        assert_eq!(rti_of(&t.right), 3);
        let RelNode::Join(child) = &t.left else {
            panic!("expected inner Join")
        };
        assert!(matches!(child.join_type, JoinType::Semi));
        assert_eq!(rti_of(&child.left), 1);
        assert_eq!(rti_of(&child.right), 2);
        // No right-oriented join may survive anywhere in the tree.
        assert!(plan.unsupported_join_types().is_empty());
    }

    #[pg_test]
    fn leaves_left_oriented_joins_untouched() {
        let mut j = jnode(JoinType::Semi, scan(1), scan(2), vec![key(1, 2)]);
        j.canonicalize_orientation();
        assert!(matches!(j.join_type, JoinType::Semi));
        assert_eq!(rti_of(&j.left), 1);
        assert_eq!(rti_of(&j.right), 2);
        assert_eq!((j.equi_keys[0].outer_rti, j.equi_keys[0].inner_rti), (1, 2));
    }
}
