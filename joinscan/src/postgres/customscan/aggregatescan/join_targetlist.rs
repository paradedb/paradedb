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
#![allow(clippy::missing_safety_doc, unsafe_op_in_unsafe_fn)]

//! Aggregate target list extraction for join aggregates.
//!
//! Parses `output_rel.reltarget.exprs` at the `UPPERREL_GROUP_AGG` stage to
//! produce a [`JoinAggregateTargetList`] that tracks which table each GROUP BY
//! column and aggregate argument belongs to. This is the join-aware counterpart
//! of [`super::targetlist::TargetList`] (which assumes a single base relation).

use super::datafusion_build::{
    FilterExprBuildContext, collect_join_agg_sources, resolve_source_field,
};
use super::groupby::validate_grouping_casts;
use super::pdb_agg::{PdbAggFieldRef, PdbAggRequest};
use super::privdat::FilterExpr;
use super::{CustomScanBuildError, GroupingShape};
use crate::api::{CountLimit, OrderByFeature, OrderByInfo, SortDirection, pdb_agg_spec};
use crate::nodecast;
use crate::postgres::customscan::CreateUpperPathsHookArgs;
use crate::postgres::customscan::collation_semantics::{CollationOperation, collation_supports};
use crate::postgres::customscan::datafusion::translator::PredicateTranslator;
use crate::postgres::customscan::joinscan::build::{
    JoinLevelSearchPredicate, RelNode, RelationAlias, VectorScoreColumn,
};
pub use crate::postgres::customscan::joinscan::window_func::SupportedWindowAggType;
use crate::postgres::customscan::orderby::{SortExpressionType, extract_vector_distance};
use crate::postgres::customscan::pullup::{Access, ResTarget, SourceContext};
use crate::postgres::customscan::qual_inspect::is_vector_not_null;
use crate::postgres::deparse::node_to_string_owned;
use crate::postgres::node::{NodeExt, WalkControl};
use crate::postgres::utils::{strip_relabel, strip_unnest_and_relabel};
use crate::postgres::var::{VarContext, find_one_fieldname, find_one_var};
use crate::schema::SearchFieldType;
use crate::vector::metric::VectorMetric;
use pgrx::PgList;
use pgrx::pg_sys;
use pgrx::pg_sys::{
    F_AVG_FLOAT4, F_AVG_FLOAT8, F_AVG_INT2, F_AVG_INT4, F_AVG_INT8, F_AVG_NUMERIC, F_COUNT_,
    F_COUNT_ANY, F_MAX_DATE, F_MAX_FLOAT4, F_MAX_FLOAT8, F_MAX_INT2, F_MAX_INT4, F_MAX_INT8,
    F_MAX_NUMERIC, F_MAX_TEXT, F_MAX_TIME, F_MAX_TIMESTAMP, F_MAX_TIMESTAMPTZ, F_MAX_TIMETZ,
    F_MIN_DATE, F_MIN_FLOAT4, F_MIN_FLOAT8, F_MIN_INT2, F_MIN_INT4, F_MIN_INT8, F_MIN_MONEY,
    F_MIN_NUMERIC, F_MIN_TEXT, F_MIN_TIME, F_MIN_TIMESTAMP, F_MIN_TIMESTAMPTZ, F_MIN_TIMETZ,
    F_SUM_FLOAT4, F_SUM_FLOAT8, F_SUM_INT2, F_SUM_INT4, F_SUM_INT8, F_SUM_NUMERIC, Node,
    RestrictInfo, find_base_rel,
};
use std::cell::Cell;

/// Look up a join source by RTI, returning a uniform error message that
/// names the calling context (e.g. "GROUP BY column", "aggregate argument").
///
/// The three sites that called `sources.iter().find(|s| s.rti == rti)` with
/// nearly-identical `ok_or_else(...)` formatters now share this helper so the
/// error wording stays consistent across the file.
fn find_source_by_rti<'a>(
    sources: &'a [SourceContext],
    rti: pg_sys::Index,
    context_label: &str,
) -> Result<&'a SourceContext, String> {
    sources.iter().find(|s| s.heap_rti == rti).ok_or_else(|| {
        format!("{context_label} references table at RTI {rti} which is not in the join")
    })
}

/// Simplified aggregate classification for the DataFusion backend.
/// Unlike `AggregateType` (Tantivy-oriented), this enum is lightweight and maps
/// directly to DataFusion aggregate expressions.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum AggKind {
    CountStar,
    Count,
    CountDistinct,
    Sum,
    Avg,
    Min,
    Max,
    StddevSamp,
    StddevPop,
    VarSamp,
    VarPop,
    BoolAnd,
    BoolOr,
    ArrayAgg,
    /// STRING_AGG(col, separator) - stores the separator string.
    StringAgg(String),
    /// `pdb.agg(jsonb)`, lowered to grouping sets and metric expressions.
    PdbAgg(Box<PdbAggRequest>),
    /// `MIN(vec <op> query)` under the distinct vector pushdown. Planned as `MAX` of the source's
    /// vector score, which picks the same row, and mapped to the distance on output.
    VectorDistance(VectorMetric),
}

impl std::fmt::Display for AggKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AggKind::CountStar => write!(f, "COUNT(*)"),
            AggKind::Count => write!(f, "COUNT"),
            AggKind::CountDistinct => write!(f, "COUNT(DISTINCT)"),
            AggKind::Sum => write!(f, "SUM"),
            AggKind::Avg => write!(f, "AVG"),
            AggKind::Min => write!(f, "MIN"),
            AggKind::Max => write!(f, "MAX"),
            AggKind::StddevSamp => write!(f, "STDDEV_SAMP"),
            AggKind::StddevPop => write!(f, "STDDEV_POP"),
            AggKind::VarSamp => write!(f, "VAR_SAMP"),
            AggKind::VarPop => write!(f, "VAR_POP"),
            AggKind::BoolAnd => write!(f, "BOOL_AND"),
            AggKind::BoolOr => write!(f, "BOOL_OR"),
            AggKind::ArrayAgg => write!(f, "ARRAY_AGG"),
            AggKind::StringAgg(_) => write!(f, "STRING_AGG"),
            AggKind::PdbAgg(request) => write!(f, "pdb.agg({})", request.agg_json),
            AggKind::VectorDistance(metric) => write!(f, "MIN({} distance)", metric.operator()),
        }
    }
}

/// A transformation applied to a fast-field value before DataFusion groups it.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, Default, Hash, PartialEq, Eq)]
pub enum GroupingTransform {
    /// Group by the fast field's stored value without changing it.
    #[default]
    Identity,

    /// Apply PostgreSQL's `date(timestamp)` semantics before grouping.
    TimestampToDate,

    /// Serialized PostgreSQL expression over this field and integer constants.
    Arithmetic(String),
}

/// A GROUP BY column reference in a join aggregate query.
///
/// `plan_position` is the unique DataFusion-facing source identity (used
/// for execution-time column binding). `attno` is load-bearing for
/// fast-field projection in `populate_required_fields`. `rti` is not
/// stored - recoverable via `source_at_plan_position(plan_position).rti`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct JoinGroupColumn {
    pub plan_position: usize,
    pub attno: pg_sys::AttrNumber,
    pub field_name: String,
    /// Declared scale when this is a NUMERIC field. Grouping itself works on
    /// the stored representation; the scale is needed to render group keys
    /// with the column's display scale.
    #[serde(default)]
    pub numeric_scale: Option<i16>,

    /// Set when the referenced field is NUMERIC (used by Stage 2 window aggregates).
    pub numeric: Option<SearchFieldType>,

    /// Transformation applied to the fast-field value before grouping.
    #[serde(default)]
    pub transform: GroupingTransform,

    /// A column that PostgreSQL does not group on. Its value comes from one row
    /// of the group, as in PostgreSQL's Agg node.
    #[serde(default)]
    pub row_value: bool,

    /// A row value that the group keys decide (they hold its table's primary
    /// key), so every row of the group has the same value and any of them
    /// will do. Only set for strings: carried as a deferred term rather than a
    /// group key, it is decoded once per output row instead of once per input row.
    #[serde(default)]
    pub dependent: bool,
}

/// The NUMERIC field type an aggregate has to handle, or `None` when the
/// aggregate needs no numeric-specific treatment.
///
/// COUNT variants work on the stored representation directly, since both
/// encodings are canonical and byte-distinct means value-distinct.
/// SUM/AVG/MIN/MAX need the declared scale to render their result, so an
/// unbounded NUMERIC declines. Everything else declines as well, which lands
/// the query on Postgres instead of failing when DataFusion rejects the
/// storage type.
fn numeric_agg_field_type(
    agg_kind: &AggKind,
    field_refs: &[JoinAggColRef],
    has_distinct: bool,
) -> Result<Option<SearchFieldType>, CustomScanBuildError> {
    let Some(field_type) = field_refs.iter().find_map(|r| r.numeric) else {
        return Ok(None);
    };

    match agg_kind {
        AggKind::CountStar | AggKind::Count | AggKind::CountDistinct => Ok(None),
        AggKind::Sum | AggKind::Avg | AggKind::Min | AggKind::Max => {
            if has_distinct {
                return Err(format!(
                    "{agg_kind} with DISTINCT is not supported on NUMERIC columns"
                )
                .into());
            }
            if field_type.numeric_scale().is_none() {
                return Err(CustomScanBuildError::Fixable(format!(
                    "{agg_kind} on an unbounded NUMERIC column is not supported; declare a \
                     precision and scale to enable aggregate pushdown"
                )));
            }
            Ok(Some(field_type))
        }
        _ => Err(format!("{agg_kind} is not supported on NUMERIC columns").into()),
    }
}

/// Aggregate-argument column reference. Same identity model as
/// [`JoinGroupColumn`].
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct JoinAggColRef {
    pub plan_position: usize,
    pub attno: pg_sys::AttrNumber,
    pub field_name: String,
    #[serde(default)]
    pub arithmetic: Option<String>,
    /// Set when the referenced field is NUMERIC.
    #[serde(default)]
    pub numeric: Option<SearchFieldType>,
}

/// Aggregate ORDER BY entry (e.g. `STRING_AGG(col, ',' ORDER BY col2)`).
/// Same identity model as [`JoinGroupColumn`].
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct AggOrderByEntry {
    pub plan_position: usize,
    /// 1-based attribute number in the source relation's tuple descriptor.
    /// Load-bearing for fast-field projection.
    pub attno: pg_sys::AttrNumber,
    /// Resolved field name (from the ParadeDB index schema).
    pub field_name: String,
    /// Sort direction including NULLS FIRST/LAST.
    pub direction: crate::api::SortDirection,
}

/// An aggregate function in a join aggregate query.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct JoinAggregateEntry {
    /// Postgres aggregate function OID.
    pub func_oid: u32,
    /// Simplified classification.
    pub agg_kind: AggKind,
    /// Field references. Empty for COUNT(*), single entry for most
    /// aggregates, multiple for `COUNT(DISTINCT col1, col2)`.
    pub field_refs: Vec<JoinAggColRef>,
    /// Postgres result type OID (INT8OID for COUNT, FLOAT8OID for others).
    pub result_type_oid: pg_sys::Oid,
    /// Whether this aggregate uses DISTINCT (e.g., SUM(DISTINCT col)).
    /// For CountDistinct this is implicitly true via AggKind; for other
    /// aggregates this flag drives the DataFusion `distinct` parameter.
    #[serde(default)]
    pub distinct: bool,
    /// ORDER BY within the aggregate (e.g., `STRING_AGG(col, ',' ORDER BY col2)`).
    /// Empty for aggregates without internal ordering.
    #[serde(default)]
    pub order_by: Vec<AggOrderByEntry>,
    /// Per-aggregate FILTER clause (e.g., `COUNT(*) FILTER (WHERE price > 100)`).
    /// `None` when the aggregate has no FILTER.
    #[serde(default)]
    pub filter: Option<FilterExpr>,
    /// Set for SUM/AVG/MIN/MAX over a NUMERIC field. COUNT works on the
    /// stored representation and leaves this `None`.
    #[serde(default)]
    pub numeric: Option<SearchFieldType>,
}

/// What a post-grouping `OVER ()` window aggregate reads as its argument.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum WindowAggInput {
    /// Reads `group_columns[idx]`.
    GroupColumn(usize),
    /// Reads `aggregates[idx]` (e.g. `SUM(COUNT(*)) OVER ()` or `AVG(SUM(x)) OVER ()`).
    Aggregate(usize),
}

/// A window aggregate evaluated across all groups in Stage 2 (`OVER ()`).
///
/// TODO: Consolidate with [`crate::postgres::customscan::joinscan::window_func::WindowAggDef`]
/// once `AggregateScan` and `JoinScan` are unified and share a single targetlist
/// and input-resolution model.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum WindowAggKind {
    /// `pdb.combine_agg(pdb.agg(...)) OVER ()`
    CombinePdbAgg(Box<PdbAggRequest>),
    /// Standard SQL aggregate `OVER ()` (e.g. `COUNT(*) OVER ()`, `SUM(cnt) OVER ()`).
    SqlAgg {
        op: SupportedWindowAggType,
        input: Option<WindowAggInput>,
        numeric: Option<SearchFieldType>,
    },
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct WindowAggEntry {
    pub func_oid: u32,
    pub kind: WindowAggKind,
    pub result_type_oid: pg_sys::Oid,
}

/// The complete aggregate target list for a join aggregate query. Each
/// targetlist ref carries a resolved `plan_position` (an opaque, unique
/// per-`RelNode::Scan` identity), so execution-time column binding is a
/// straight lookup with no ambiguity from rti aliasing across sub-
/// PlannerInfos.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct JoinAggregateTargetList {
    pub group_columns: Vec<JoinGroupColumn>,
    pub aggregates: Vec<JoinAggregateEntry>,
    /// Post-grouping `OVER ()` window aggregates evaluated in Stage 2.
    pub window_aggregates: Vec<WindowAggEntry>,
    /// The query has a GROUP BY clause. With no key to group on, it still has
    /// no row when no row matches, unlike an aggregate with no GROUP BY.
    #[serde(default)]
    pub has_group_by: bool,
}

/// Planner-only aggregate extraction result.
///
/// `runtime` is serialized in `PrivateData` for execution. The expression
/// pointers live only during planning; [`Self::into_parts`] wraps them into
/// the raw tuple's `TargetEntry`s for PostgreSQL's setrefs pass.
pub struct ExtractedDataFusionTarget {
    runtime: JoinAggregateTargetList,
    /// The vector ordering a `MIN(vec <op> query)` aggregate asks of its source.
    vector_order_by: Option<SourceVectorOrdering>,
    group_exprs: Vec<*mut pg_sys::Node>,
    aggrefs: Vec<*mut pg_sys::Aggref>,
    window_funcs: Vec<*mut pg_sys::WindowFunc>,
}

impl ExtractedDataFusionTarget {
    pub fn targetlist(&self) -> &JoinAggregateTargetList {
        &self.runtime
    }

    /// The vector ordering a `MIN(vec <op> query)` aggregate asks of its source.
    pub fn vector_order_by(&self) -> Option<&SourceVectorOrdering> {
        self.vector_order_by.as_ref()
    }

    pub fn filter_predicates(&self) -> Vec<(usize, JoinLevelSearchPredicate)> {
        let mut found = Vec::new();
        for agg in &self.runtime.aggregates {
            if let Some(filter) = &agg.filter {
                filter.collect_search_predicates(&mut found);
            }
        }
        found.into_iter().map(|(pos, p)| (pos, p.clone())).collect()
    }

    /// The runtime metadata and the raw `TargetEntry`s it describes, listing
    /// groups first, aggregates second, and window functions third. The entries
    /// wrap the planner's own nodes; the caller copies them into the plan.
    #[must_use]
    pub unsafe fn into_parts(self) -> (JoinAggregateTargetList, PgList<pg_sys::TargetEntry>) {
        let exprs = self
            .group_exprs
            .iter()
            .copied()
            .chain(self.aggrefs.iter().map(|aggref| aggref.cast()))
            .chain(self.window_funcs.iter().map(|wf| wf.cast()));
        let mut scan_tlist = PgList::new();
        for (offset, expr) in exprs.enumerate() {
            scan_tlist.push(pg_sys::makeTargetEntry(
                expr.cast(),
                offset as pg_sys::AttrNumber + 1,
                std::ptr::null_mut(),
                false,
            ));
        }
        (self.runtime, scan_tlist)
    }

    /// Raw aggregate column whose `Aggref` is structurally equal to `expr`.
    pub unsafe fn aggregate_index(&self, expr: *mut pg_sys::Node) -> Option<usize> {
        position_equal(&self.aggrefs, expr)
    }

    /// Raw group column whose expression is structurally equal to `expr`.
    pub unsafe fn group_index(&self, expr: *mut pg_sys::Node) -> Option<usize> {
        position_equal(&self.group_exprs, expr)
    }
}

unsafe fn position_equal<T>(nodes: &[*mut T], node: *mut pg_sys::Node) -> Option<usize> {
    nodes
        .iter()
        .position(|known| pg_sys::equal((*known).cast(), node.cast()))
}

unsafe fn push_unique<T>(nodes: &mut Vec<*mut T>, node: *mut T) {
    if position_equal(nodes, node.cast()).is_none() {
        nodes.push(node);
    }
}

impl JoinAggregateTargetList {
    /// The columns that DataFusion groups on.
    pub fn grouping_keys(&self) -> impl Iterator<Item = &JoinGroupColumn> {
        self.group_columns.iter().filter(|gc| !gc.row_value)
    }

    pub(super) fn group_name(&self, idx: usize) -> String {
        format!("{}group_{idx}", self.internal_prefix())
    }

    /// The DataFusion name of the aggregate at `idx` in `aggregates`.
    pub fn aggregate_name(&self, idx: usize) -> String {
        format!("{}agg_{idx}", self.internal_prefix())
    }

    /// The DataFusion name of the window aggregate at `idx` in `window_aggregates`.
    pub fn window_aggregate_name(&self, idx: usize) -> String {
        format!("{}win_{idx}", self.internal_prefix())
    }

    /// The DataFusion name of the Stage 1 pre-combine state column at `idx` in `window_aggregates`.
    pub fn precombine_name(&self, idx: usize) -> String {
        format!("{}precombine_{idx}", self.internal_prefix())
    }

    /// The DataFusion name of the row value column at `gc_idx` in `group_columns`.
    pub fn row_value_name(&self, gc_idx: usize) -> String {
        format!("{}row_{gc_idx}", self.internal_prefix())
    }

    /// The DataFusion name of the constant key of a GROUP BY with no key left.
    pub fn one_group_key(&self) -> String {
        format!("{}__one_group", self.internal_prefix())
    }

    /// DataFusion rejects a schema with a qualified and an unqualified column of
    /// the same name, and its optimizer drops the qualifier of an aggregate
    /// alias. So the names above stay unqualified, and get a longer prefix while
    /// a GROUP BY column has one of them.
    fn internal_prefix(&self) -> String {
        let is_internal = |name: &str| {
            name == "__one_group"
                || ["agg_", "row_", "win_", "precombine_", "group_"]
                    .iter()
                    .any(|kind| {
                        name.strip_prefix(kind)
                            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
                    })
        };
        let mut prefix = String::new();
        while self.group_columns.iter().any(|gc| {
            gc.field_name
                .strip_prefix(prefix.as_str())
                .is_some_and(is_internal)
        }) {
            prefix.push('_');
        }
        prefix
    }

    /// The lowered `pdb.agg()` calls (including `pdb.combine_agg(pdb.agg(...))`), in target-list order.
    pub fn pdb_agg_requests(&self) -> impl Iterator<Item = &PdbAggRequest> {
        let per_group = self
            .aggregates
            .iter()
            .filter_map(|agg| match &agg.agg_kind {
                AggKind::PdbAgg(request) => Some(request.as_ref()),
                _ => None,
            });
        let across_groups = self
            .window_aggregates
            .iter()
            .filter_map(|win| match &win.kind {
                WindowAggKind::CombinePdbAgg(request) => Some(request.as_ref()),
                WindowAggKind::SqlAgg { .. } => None,
            });
        per_group.chain(across_groups)
    }

    /// Every fast field a `pdb.agg()` spec reads.
    pub fn pdb_agg_field_refs(&self) -> impl Iterator<Item = &PdbAggFieldRef> {
        self.pdb_agg_requests().flat_map(PdbAggRequest::fields)
    }
}

/// Classify an aggregate function OID into an [`AggKind`].
///
/// Returns `None` for unsupported or unknown OIDs. `pdb.agg()` is handled before
/// this is reached.
pub fn classify_aggregate_oid(aggfnoid: u32, aggstar: bool, has_distinct: bool) -> Option<AggKind> {
    if aggfnoid == F_COUNT_ && aggstar {
        return Some(AggKind::CountStar);
    }

    match aggfnoid {
        F_COUNT_ANY if has_distinct => Some(AggKind::CountDistinct),
        F_COUNT_ANY => Some(AggKind::Count),
        F_AVG_INT8 | F_AVG_INT4 | F_AVG_INT2 | F_AVG_NUMERIC | F_AVG_FLOAT4 | F_AVG_FLOAT8 => {
            Some(AggKind::Avg)
        }
        F_SUM_INT8 | F_SUM_INT4 | F_SUM_INT2 | F_SUM_FLOAT4 | F_SUM_FLOAT8 | F_SUM_NUMERIC => {
            Some(AggKind::Sum)
        }
        F_MAX_INT8 | F_MAX_INT4 | F_MAX_INT2 | F_MAX_FLOAT4 | F_MAX_FLOAT8 | F_MAX_DATE
        | F_MAX_TIME | F_MAX_TIMETZ | F_MAX_TIMESTAMP | F_MAX_TIMESTAMPTZ | F_MAX_NUMERIC
        | F_MAX_TEXT => Some(AggKind::Max),
        F_MIN_INT8 | F_MIN_INT4 | F_MIN_INT2 | F_MIN_FLOAT4 | F_MIN_FLOAT8 | F_MIN_DATE
        | F_MIN_TIME | F_MIN_TIMETZ | F_MIN_MONEY | F_MIN_TIMESTAMP | F_MIN_TIMESTAMPTZ
        | F_MIN_NUMERIC | F_MIN_TEXT => Some(AggKind::Min),
        _ => classify_aggregate_by_name(aggfnoid),
    }
}

/// Fallback classification by looking up the function name from the catalog.
/// Handles aggregate functions whose OIDs aren't exposed as constants in pg_sys
/// (e.g., STDDEV, VARIANCE and their variants).
fn classify_aggregate_by_name(aggfnoid: u32) -> Option<AggKind> {
    let name = crate::postgres::catalog::lookup_func_name(pg_sys::Oid::from(aggfnoid))?;
    match name.as_str() {
        "stddev" | "stddev_samp" => Some(AggKind::StddevSamp),
        "stddev_pop" => Some(AggKind::StddevPop),
        "variance" | "var_samp" => Some(AggKind::VarSamp),
        "var_pop" => Some(AggKind::VarPop),
        "bool_and" | "every" => Some(AggKind::BoolAnd),
        "bool_or" => Some(AggKind::BoolOr),
        "array_agg" => Some(AggKind::ArrayAgg),
        // STRING_AGG separator is extracted later in extract_aggregate_targetlist
        "string_agg" => Some(AggKind::StringAgg(",".into())),
        _ => None,
    }
}

fn extract_timestamp_to_date_var(
    expr: *mut pg_sys::Node,
) -> Result<Option<*mut pg_sys::Var>, String> {
    if expr.is_null() || unsafe { (*expr).type_ } != pg_sys::NodeTag::T_FuncExpr {
        return Ok(None);
    }

    let fun_expr = unsafe { &*expr.cast::<pg_sys::FuncExpr>() };

    match fun_expr.funcid.to_u32() {
        pg_sys::F_DATE_TIMESTAMP => {}
        pg_sys::F_DATE_TIMESTAMPTZ => {
            return Err(
                "DATE(timestamptz) grouping is not pushed down because it depends on the \
                 session TimeZone"
                    .into(),
            );
        }
        _ => return Ok(None),
    }

    let args = unsafe { PgList::<pg_sys::Node>::from_pg(fun_expr.args) };

    if args.len() != 1 {
        return Err("DATE(timestamp) grouping has an unexpected argument count".into());
    }

    let inner = args
        .get_ptr(0)
        .ok_or_else(|| "DATE(timestamp) grouping has a missing argument".to_string())?;

    if inner.is_null() || unsafe { (*inner).type_ } != pg_sys::NodeTag::T_Var {
        return Err("DATE(timestamp) grouping requires a bare timestamp column, casts and other expressions are not supported".into());
    }

    let var = inner.cast::<pg_sys::Var>();

    if unsafe { (*var).vartype } != pg_sys::TIMESTAMPOID {
        return Err(
            "DATE(timestamp) grouping requires a timestamp column, found a non-timestamp column"
                .into(),
        );
    }

    Ok(Some(var))
}

/// Collect the output Vars, Aggrefs, and WindowFuncs of `expr`.
///
/// GROUP BY expressions and aggregate arguments are boundaries: setrefs first
/// matches the former as whole expressions, while the latter are evaluated by
/// DataFusion. Every other Var is a column that PostgreSQL does not group on,
/// and it must be carried in the raw tuple.
unsafe fn collect_output_nodes(
    expr: *mut pg_sys::Node,
    combine_agg_funcoid: pg_sys::Oid,
    group_exprs: &mut Vec<*mut pg_sys::Node>,
    aggrefs: &mut Vec<*mut pg_sys::Aggref>,
    window_funcs: &mut Vec<*mut pg_sys::WindowFunc>,
) {
    expr.walk(|node| {
        if position_equal(group_exprs, node).is_some() {
            return WalkControl::SkipChildren;
        }
        match (*node).type_ {
            pg_sys::NodeTag::T_WindowFunc => {
                let wf = node.cast::<pg_sys::WindowFunc>();
                push_unique(window_funcs, wf);
                if combine_agg_funcoid != pg_sys::InvalidOid
                    && (*wf).winfnoid == combine_agg_funcoid
                {
                    return WalkControl::SkipChildren;
                }
            }
            pg_sys::NodeTag::T_Aggref => {
                push_unique(aggrefs, node.cast());
                return WalkControl::SkipChildren;
            }
            pg_sys::NodeTag::T_Var => {
                group_exprs.push(node);
                return WalkControl::SkipChildren;
            }
            _ => {}
        }
        WalkControl::Continue
    });
}

/// Extract the DataFusion runtime metadata and raw tuple description for a
/// join aggregate query from its grouping/DISTINCT output.
///
/// Group expressions and aggregates are resolved to unique plan positions at
/// extraction time, so execution-time binding is immune to RTI aliasing across
/// sub-PlannerInfos.
///
/// With `vector_distinct`, a `MIN(vec <op> query)` over an indexed vector column is extracted
/// as [`AggKind::VectorDistance`] with the vector ordering it asks of its source.
///
/// # Errors
///
/// Returns an error when an expression cannot be resolved to a supported
/// grouping input or aggregate, including unsupported aggregate OIDs, missing
/// indexed fields, and ambiguous plan positions.
pub unsafe fn extract_aggregate_targetlist(
    args: &CreateUpperPathsHookArgs,
    sources: &[SourceContext],
    plan: &RelNode,
    shape: GroupingShape,
    mut pdb_route: Option<PdbAggRoute>,
    vector_distinct: bool,
) -> Result<ExtractedDataFusionTarget, CustomScanBuildError> {
    let target_exprs = shape.target_exprs();
    if target_exprs.is_empty() {
        return Err("target list is empty".into());
    }
    let parse = (*args.root).parse;
    if parse.is_null() {
        return Err("query parse tree is missing".into());
    }
    let outer_root_id =
        crate::postgres::customscan::joinscan::build::PlannerRootId::from(args.root);

    let mut group_exprs: Vec<*mut pg_sys::Node> = Vec::new();
    // 1-based positions of the grouping items as written, parallel to the
    // leading entries of `group_exprs`. The functionally dependent Vars
    // collected below have no position.
    let mut clause_positions: Vec<usize> = Vec::new();
    // `extract_raw_group_column` resolves an expression down to the fast field
    // it reads, which holds the column value and not the expression value. The
    // two agree only when the expression is the identity, so a JSON container
    // would dedup on its elements and a type-changing cast would hand the slot
    // the wrong Arrow type. Postgres deduplicates the expression itself, so
    // DISTINCT takes plain columns and nothing else.
    if shape.is_distinct() {
        for (idx, expr) in target_exprs.iter_ptr().enumerate() {
            if expr.contains_aggref() {
                continue;
            }
            if (*expr).type_ != pg_sys::NodeTag::T_Var {
                return Err(format!(
                    "DISTINCT column {} is an expression; only plain columns are pushed down",
                    idx + 1
                )
                .into());
            }
            if position_equal(&group_exprs, expr.cast()).is_none() {
                group_exprs.push(expr.cast());
                clause_positions.push(idx + 1);
            }
        }
    } else {
        // Group on the keys that PostgreSQL's Agg node groups on. It leaves out
        // a key that the WHERE clause pins to a constant, and a key that a
        // unique key decides. Every GROUP BY item is also a target-list entry,
        // resjunk when it is not selected, so such a key comes back through the
        // output walk below and is read from one row of the group.
        let written = PgList::<pg_sys::SortGroupClause>::from_pg((*parse).groupClause);
        for clause in agg_group_clauses(args.root).iter_ptr() {
            let expr = pg_sys::get_sortgroupclause_expr(clause, (*parse).targetList);
            if position_equal(&group_exprs, expr).is_none() {
                let position = written
                    .iter_ptr()
                    .position(|item| (*item).tleSortGroupRef == (*clause).tleSortGroupRef)
                    .expect("a processed GROUP BY clause is in the written GROUP BY")
                    + 1;
                group_exprs.push(expr);
                clause_positions.push(position);
            }
        }
    }

    let mut aggrefs: Vec<*mut pg_sys::Aggref> = Vec::new();
    let mut window_funcs: Vec<*mut pg_sys::WindowFunc> = Vec::new();
    let having = (*parse).havingQual;
    let sort_exprs: Vec<*mut pg_sys::Node> = if args.stage
        == pg_sys::UpperRelationKind::UPPERREL_FINAL
        && !(*parse).sortClause.is_null()
    {
        PgList::<pg_sys::SortGroupClause>::from_pg((*parse).sortClause)
            .iter_ptr()
            .map(|sc| pg_sys::get_sortgroupclause_expr(sc, (*parse).targetList))
            .filter(|expr| !expr.is_null())
            .collect()
    } else {
        Vec::new()
    };
    let combine_agg_funcoid = if (*parse).hasWindowFuncs {
        crate::api::combine_agg_funcoid()
    } else {
        pg_sys::InvalidOid
    };
    let output_exprs = target_exprs
        .iter_ptr()
        .map(|expr| expr.cast::<pg_sys::Node>())
        .chain(sort_exprs)
        .chain((!having.is_null()).then_some(having));
    for expr in output_exprs {
        collect_output_nodes(
            expr,
            combine_agg_funcoid,
            &mut group_exprs,
            &mut aggrefs,
            &mut window_funcs,
        );
    }

    // DataFusion averages integers in f64. Keep mixed queries exact.
    let has_integer_avg = aggrefs.iter().any(|&agg| {
        matches!(
            (*agg).aggfnoid.to_u32(),
            F_AVG_INT2 | F_AVG_INT4 | F_AVG_INT8
        )
    });
    let context = RawColumnContext {
        root: args.root,
        sources,
        plan,
        outer_root_id,
        shape,
        allow_arithmetic: matches!(plan, RelNode::Scan(_))
            && pdb_route.is_none()
            && window_funcs.is_empty()
            && !vector_distinct
            && !has_integer_avg,
        pdb_agg_funcoids: crate::api::agg_funcoids(),
        combine_agg_funcoid,
    };
    let keys = &group_exprs[..clause_positions.len()];
    let mut group_columns = Vec::with_capacity(group_exprs.len());
    for (idx, expr) in group_exprs.iter().enumerate() {
        let origin = match clause_positions.get(idx) {
            Some(&position) => GroupColumnOrigin::Clause { position },
            None if keys_decide_column(parse, keys, *expr) => GroupColumnOrigin::Dependent,
            None => GroupColumnOrigin::RowValue,
        };
        group_columns.push(extract_raw_group_column(&context, *expr, origin)?);
    }
    let mut aggregates = Vec::with_capacity(aggrefs.len());
    let mut vector_order_by = None;
    for aggref in &aggrefs {
        if vector_distinct
            && let Some((entry, order_by)) = extract_vector_distance_aggregate(&context, *aggref)?
        {
            aggregates.push(entry);
            vector_order_by = Some(order_by);
            continue;
        }
        let pdb_request = pdb_route
            .as_mut()
            .and_then(|route| route.take_request(*aggref));
        aggregates.push(extract_raw_aggregate_entry(&context, *aggref, pdb_request)?);
    }
    let mut window_aggregates = Vec::with_capacity(window_funcs.len());
    for wf in &window_funcs {
        window_aggregates.push(extract_raw_window_entry(
            &context,
            parse,
            *wf,
            &group_exprs,
            &group_columns,
            &aggrefs,
            &aggregates,
        )?);
    }
    // Per-group `pdb.agg()` lowers Stage 1 to `GROUPING SETS` (emitting internal
    // bucket rows assembled in Rust after the plan finishes), whereas
    // `pdb.combine_agg()` adds a Stage 2 ungrouped `Aggregate` inside the
    // DataFusion plan that expects Stage 1 to emit one row per SQL group.
    if !window_aggregates.is_empty()
        && aggregates
            .iter()
            .any(|agg| matches!(agg.agg_kind, AggKind::PdbAgg(_)))
    {
        return Err(
            "cannot mix per-group `pdb.agg()` with `pdb.combine_agg()` in the same query".into(),
        );
    }

    let has_group_by = !shape.is_distinct() && !(*parse).groupClause.is_null();
    if has_group_by
        && aggregates
            .iter()
            .any(|agg| matches!(&agg.agg_kind, AggKind::PdbAgg(request) if request.is_count()))
    {
        return Err(CustomScanBuildError::Fixable(
            CountLimit::WITH_GROUP_BY.into(),
        ));
    }

    if group_columns.is_empty() && aggregates.is_empty() && window_aggregates.is_empty() {
        return Err(format!(
            "{} target contains no supported grouping columns or aggregates",
            shape.clause_name()
        )
        .into());
    }
    Ok(ExtractedDataFusionTarget {
        runtime: JoinAggregateTargetList {
            group_columns,
            aggregates,
            window_aggregates,
            has_group_by,
        },
        vector_order_by,
        group_exprs,
        aggrefs,
        window_funcs,
    })
}

/// The vector ordering a source is asked for, before a distinct key is attached.
#[derive(Debug, Clone)]
pub struct SourceVectorOrdering {
    pub plan_position: usize,
    pub order_by: OrderByInfo,
    pub ann_null_tests: Vec<*mut Node>,
}

/// `MIN(vec <op> query)` over an indexed vector column. Returns the aggregate entry, reading the source's vector score, and the vector ordering the
/// source is asked for. `None` leaves the aggregate to the general extraction.
unsafe fn extract_vector_distance_aggregate(
    context: &RawColumnContext<'_>,
    aggref: *mut pg_sys::Aggref,
) -> Result<Option<(JoinAggregateEntry, SourceVectorOrdering)>, String> {
    if (*aggref).aggfnoid.to_u32() != F_MIN_FLOAT8
        || !(*aggref).aggdistinct.is_null()
        || !(*aggref).aggorder.is_null()
        || !(*aggref).aggfilter.is_null()
    {
        return Ok(None);
    }
    let args = PgList::<pg_sys::TargetEntry>::from_pg((*aggref).args);
    let [arg] = args.iter_ptr().collect::<Vec<_>>()[..] else {
        return Ok(None);
    };
    let expr = (*arg).expr.cast::<pg_sys::Node>();
    for source in context.sources {
        let Some((
            var,
            SortExpressionType::VectorDistance {
                query_vector,
                metric,
            },
        )) = extract_vector_distance(expr, VarContext::from_planner(context.root), source)
        else {
            continue;
        };
        if (*var).varno as pg_sys::Index != source.heap_rti {
            continue;
        }
        let Some(name) = source.get_attname((*var).varattno) else {
            continue;
        };
        let plan_position = context
            .plan
            .plan_position(context.outer_root_id, source.heap_rti, (*var).varattno)
            .ok_or("vector distance column does not resolve to a unique source in the plan tree")?;
        let score = VectorScoreColumn::new(
            RelationAlias::new(source.alias.as_deref()).display(plan_position),
        );
        let entry = JoinAggregateEntry {
            func_oid: (*aggref).aggfnoid.to_u32(),
            agg_kind: AggKind::VectorDistance(metric),
            field_refs: vec![JoinAggColRef {
                plan_position,
                attno: (*var).varattno,
                field_name: score.to_string(),
                arithmetic: None,
                numeric: None,
            }],
            result_type_oid: (*aggref).aggtype,
            distinct: false,
            order_by: Vec::new(),
            filter: None,
            numeric: None,
        };
        let order_by = OrderByInfo {
            feature: OrderByFeature::VectorDistance {
                name,
                rti: source.heap_rti,
                query_vector,
                metric,
                distinct_by: None,
            },
            direction: SortDirection::AscNullsLast,
        };
        let ann_null_tests = unsafe {
            let rel = find_base_rel(context.root, source.heap_rti as i32);
            PgList::<RestrictInfo>::from_pg((*rel).baserestrictinfo)
                .iter_ptr()
                .filter(|&ri| {
                    is_vector_not_null(ri, context.root, source.heap_rti, (*var).varattno)
                })
                .map(|ri| (*ri).clause.cast())
                .collect()
        };
        return Ok(Some((
            entry,
            SourceVectorOrdering {
                plan_position,
                order_by,
                ann_null_tests,
            },
        )));
    }
    Ok(None)
}

/// Where a raw group column came from, which decides how a decline names it.
enum GroupColumnOrigin {
    /// The 1-based GROUP BY or DISTINCT item as the user wrote it.
    Clause { position: usize },
    /// An output Var that the keys decide: they have the primary key of its
    /// table. Grouping on it leaves the groups as they are, and it costs less
    /// than reading it from a row of the group. Always a plain column.
    Dependent,
    /// Any other output Var that PostgreSQL does not group on. Always a plain
    /// column.
    RowValue,
}

/// Returns true if the keys decide `expr`: it is a column, and the keys have
/// the primary key of its table (`check_functional_grouping` in
/// `pg_constraint.c`).
unsafe fn keys_decide_column(
    parse: *mut pg_sys::Query,
    keys: &[*mut pg_sys::Node],
    expr: *mut pg_sys::Node,
) -> bool {
    let Some(var) = nodecast!(Var, strip_relabel(expr)) else {
        return false;
    };
    let rte = pgrx::rt_fetch!((*var).varno as pg_sys::Index, (*parse).rtable).get();
    if (*rte).rtekind != pg_sys::RTEKind::RTE_RELATION || (*var).varlevelsup != 0 {
        return false;
    };
    let mut key_vars = PgList::<pg_sys::Var>::new();
    for key in keys {
        if let Some(key_var) = nodecast!(Var, strip_relabel(*key)) {
            key_vars.push(key_var);
        }
    }
    // `check_functional_grouping` writes the primary key's OID through this
    // pointer without a null check.
    let mut constraint_deps: *mut pg_sys::List = std::ptr::null_mut();

    pg_sys::submodules::ffi::pg_guard_ffi_boundary(|| {
        #[allow(improper_ctypes)]
        #[rustfmt::skip]
        unsafe extern "C-unwind" {
            fn check_functional_grouping(relid: pg_sys::Oid, varno: pg_sys::Index, varlevelsup: pg_sys::Index, grouping_columns: *mut pg_sys::List, constraintDeps: *mut *mut pg_sys::List) -> bool;
        }

        check_functional_grouping(
            (*rte).relid,
            (*var).varno as pg_sys::Index,
            0,
            key_vars.as_ptr(),
            &mut constraint_deps,
        )
    })
}

/// The GROUP BY clauses that PostgreSQL's Agg node groups on.
unsafe fn agg_group_clauses(root: *mut pg_sys::PlannerInfo) -> PgList<pg_sys::SortGroupClause> {
    // PG15 has no `processed_groupClause`: `remove_useless_groupby_columns`
    // edits `parse.groupClause`, and the Agg node groups on a pinned key too.
    #[cfg(feature = "pg15")]
    let clauses = (*(*root).parse).groupClause;
    #[cfg(not(feature = "pg15"))]
    let clauses = (*root).processed_groupClause;
    PgList::from_pg(clauses)
}

struct RawColumnContext<'a> {
    root: *mut pg_sys::PlannerInfo,
    sources: &'a [SourceContext],
    plan: &'a RelNode,
    outer_root_id: crate::postgres::customscan::joinscan::build::PlannerRootId,
    shape: GroupingShape,
    allow_arithmetic: bool,
    pdb_agg_funcoids: [u32; 3],
    combine_agg_funcoid: pg_sys::Oid,
}

struct ResolvedVar<'a> {
    source: &'a SourceContext,
    attno: pg_sys::AttrNumber,
    field_name: String,
    plan_position: usize,
}

/// Resolve a Var, or the source column behind a lateral `unnest()` Var, to the
/// join source and plan position DataFusion binds it to.
unsafe fn resolve_var_source<'a>(
    context: &RawColumnContext<'a>,
    rti: pg_sys::Index,
    attno: pg_sys::AttrNumber,
    what: &str,
) -> Result<ResolvedVar<'a>, CustomScanBuildError> {
    let (source_rti, attno, unnest_field) = match context.plan.find_lateral_unnest(rti) {
        Some(unnest) => (
            unnest.source_rti.0,
            unnest.source_attno,
            Some(unnest.field_name.clone()),
        ),
        None => (rti, attno, None),
    };
    let source = find_source_by_rti(context.sources, source_rti, what)?;

    let field_name = match unnest_field {
        Some(field_name) => field_name,
        None => source
            .resolve_fast_field(ResTarget::Attno(attno), Access::Any)
            .map(|r| r.field.name())
            .ok_or_else(|| {
                let alias =
                    RelationAlias::new(source.alias.as_deref()).display(source.heap_rti as usize);
                let what = format!("{what} {}", source.get_attname_for_display(attno, &alias));
                match source.lacks_columnar(what.clone(), ResTarget::Attno(attno)) {
                    Some(field) => CustomScanBuildError::NotColumnar(field),
                    None => source.unreadable(
                        ResTarget::Attno(attno),
                        format!("{what} is not columnar indexed"),
                    ),
                }
            })?,
    };
    let plan_position = context
        .plan
        .plan_position(context.outer_root_id, source_rti, attno)
        .ok_or_else(|| {
            format!(
                "{what} (RTI={source_rti}, attno={attno}) does not resolve to a unique \
                 output-visible source in the plan tree"
            )
        })?;
    Ok(ResolvedVar {
        source,
        attno,
        field_name,
        plan_position,
    })
}

pub(super) unsafe fn arithmetic_var(expr: *mut Node) -> Option<*mut pg_sys::Var> {
    if !PredicateTranslator::is_integer_arithmetic(expr) {
        return None;
    }
    expr.find_single_node::<pg_sys::Var>()
}

unsafe fn extract_raw_group_column(
    context: &RawColumnContext<'_>,
    expr: *mut pg_sys::Node,
    origin: GroupColumnOrigin,
) -> Result<JoinGroupColumn, CustomScanBuildError> {
    let label = match origin {
        GroupColumnOrigin::Clause { .. } => format!("{} column", context.shape.clause_name()),
        GroupColumnOrigin::Dependent => "functionally dependent output column".to_string(),
        GroupColumnOrigin::RowValue => "output column".to_string(),
    };
    let dependent = matches!(origin, GroupColumnOrigin::Dependent)
        && nodecast!(Var, strip_relabel(expr)).is_some_and(|var| {
            matches!(
                pg_sys::getBaseType((*var).vartype),
                pg_sys::TEXTOID | pg_sys::VARCHAROID
            )
        });
    let row_value = dependent || matches!(origin, GroupColumnOrigin::RowValue);
    let mut node = expr;
    let mut transform = GroupingTransform::Identity;
    if !context.shape.is_distinct()
        && let Some(var) = extract_timestamp_to_date_var(node)?
    {
        node = var.cast();
        transform = GroupingTransform::TimestampToDate;
    }
    let (var, attno, field_name, plan_position, numeric_source) =
        if (*node).type_ == pg_sys::NodeTag::T_Var {
            let var = node.cast::<pg_sys::Var>();
            let resolved = resolve_var_source(
                context,
                (*var).varno as pg_sys::Index,
                (*var).varattno,
                &label,
            )?;
            (
                var,
                resolved.attno,
                resolved.field_name,
                resolved.plan_position,
                Some(resolved.source),
            )
        } else {
            let GroupColumnOrigin::Clause { position } = origin else {
                unreachable!("output columns that are not keys are plain Vars by construction");
            };
            assert!(
                !context.shape.is_distinct(),
                "DISTINCT group expressions are plain columns by construction"
            );
            // The field holds the column's value, not the value of a cast of it. Only an
            // indexed expression holds the value of the cast. A cast directly over a column
            // declines before the lookup, because the scan reads the column, not the
            // indexed expression.
            let (stripped, _) = strip_unnest_and_relabel(expr);
            let is_cast = validate_grouping_casts(expr, stripped, |_, _| false).is_err();
            let cast = || {
                format!(
                    "GROUP BY item {position} is a cast; only plain columns and indexed \
                 expressions are pushed down"
                )
            };
            if is_cast && nodecast!(Var, stripped).is_some() {
                return Err(cast().into());
            }
            let unsupported = || {
                format!(
                    "GROUP BY item {position} is an unsupported expression; only plain columns \
                 and indexed expressions are pushed down"
                )
            };
            let var_context = VarContext::from_planner(context.root);
            let var = find_one_var(var_context, expr).ok_or_else(unsupported)?;
            let rti = (*var).varno as pg_sys::Index;
            let attno = (*var).varattno;
            let plan_position = context
                .plan
                .plan_position(context.outer_root_id, rti, attno)
                .ok_or_else(|| {
                    format!(
                        "GROUP BY expression at RTI {rti} (attno={attno}) does not resolve to a \
                     unique output-visible source in the plan tree"
                    )
                })?;

            if let Ok(source) = find_source_by_rti(context.sources, rti, "GROUP BY expression") {
                let field_name =
                    match source.resolve_fast_field(ResTarget::Expr(expr), Access::Scalar) {
                        Some(resolved) => resolved.field.name(),
                        None if context.allow_arithmetic
                            && PredicateTranslator::is_integer_arithmetic(expr) =>
                        {
                            transform = GroupingTransform::Arithmetic(node_to_string_owned(expr));
                            resolve_var_source(context, rti, attno, &label)?.field_name
                        }
                        None if is_cast => return Err(cast().into()),
                        None => find_one_fieldname(var_context, expr)
                            .map(|f| f.into_inner())
                            .ok_or_else(unsupported)?,
                    };
                (
                    var,
                    attno,
                    field_name,
                    plan_position,
                    find_source_by_rti(context.sources, rti, "GROUP BY expression").ok(),
                )
            } else {
                if is_cast {
                    return Err(cast().into());
                }
                let field_name = find_one_fieldname(var_context, expr)
                    .map(|f| f.into_inner())
                    .ok_or_else(unsupported)?;
                (var, attno, field_name, plan_position, None)
            }
        };
    // A columnar read of an array cannot tell an empty array from NULL, and
    // it has no NULL elements. Check the underlying Var for both plain keys
    // and expressions: an array subscript can have a scalar result type.
    // PostgreSQL must evaluate and group these values from the heap.
    if pg_sys::get_element_type(pg_sys::getBaseType((*var).vartype)) != pg_sys::InvalidOid {
        return Err(
            format!("{label} {field_name} is an array, which is not read from the index").into(),
        );
    }
    let numeric_info = numeric_source
        .and_then(|source| source.resolve_heap_field(ResTarget::Field(&field_name)))
        .filter(|hf| hf.field.numeric_field_type().is_some())
        .map(|hf| {
            let field_type = hf.field.field_type();
            let scale = field_type.numeric_scale().ok_or_else(|| {
                CustomScanBuildError::Fixable(format!(
                    "{label} {field_name} is an unbounded NUMERIC; declare a precision and \
                     scale to enable aggregate pushdown"
                ))
            })?;
            Ok::<_, CustomScanBuildError>((field_type, scale))
        })
        .transpose()?;
    let (numeric, numeric_scale) = match numeric_info {
        Some((field_type, scale)) => (Some(field_type), Some(scale)),
        None => (None, None),
    };
    Ok(JoinGroupColumn {
        plan_position,
        attno,
        field_name,
        numeric_scale,
        numeric,
        transform,
        row_value,
        dependent,
    })
}

/// Extracts a Stage 2 `OVER ()` window aggregate for a **grouped** query (`AggregateScan`),
/// resolving its input against Stage 1 `GROUP BY` columns (`group_exprs`), Stage 1
/// per-group `Aggref`s (`aggrefs`), or `pdb.combine_agg(pdb.agg(...)) OVER ()`.
///
/// For the **ungrouped** counterpart (`JoinScan`), where `OVER ()` window functions
/// resolve directly against base-table `Var`s or `pdb.agg(...) OVER ()`, see
/// [`crate::postgres::customscan::joinscan::window_func::extract_window_agg`].
unsafe fn extract_raw_window_entry(
    context: &RawColumnContext<'_>,
    parse: *mut pg_sys::Query,
    wf: *mut pg_sys::WindowFunc,
    group_exprs: &[*mut pg_sys::Node],
    group_columns: &[JoinGroupColumn],
    aggrefs: &[*mut pg_sys::Aggref],
    aggregates: &[JoinAggregateEntry],
) -> Result<WindowAggEntry, CustomScanBuildError> {
    if !crate::postgres::customscan::joinscan::window_func::has_empty_over_clause(
        parse,
        (*wf).winref,
    ) {
        return Err(
            "window aggregate pushdown in GROUP BY only supports an empty OVER () specification"
                .into(),
        );
    }
    if !(*wf).aggfilter.is_null() {
        return Err("FILTER on a window function is not supported in GROUP BY pushdown".into());
    }

    let winfnoid = (*wf).winfnoid.to_u32();
    if context.combine_agg_funcoid != pg_sys::InvalidOid
        && (*wf).winfnoid == context.combine_agg_funcoid
    {
        let args = PgList::<pg_sys::Node>::from_pg((*wf).args);
        if args.len() != 1 {
            return Err(CustomScanBuildError::Fixable(
                "`pdb.combine_agg()` requires a single `pdb.agg()` argument".into(),
            ));
        }
        let arg = strip_relabel(args.get_ptr(0).unwrap());
        let Some(inner_aggref) = nodecast!(Aggref, arg) else {
            return Err(CustomScanBuildError::Fixable(
                "`pdb.combine_agg()` argument must be a direct `pdb.agg()` call".into(),
            ));
        };
        if !context
            .pdb_agg_funcoids
            .contains(&(*inner_aggref).aggfnoid.to_u32())
        {
            return Err(CustomScanBuildError::Fixable(
                "`pdb.combine_agg()` argument must be a direct `pdb.agg()` call".into(),
            ));
        }
        if !(*inner_aggref).aggdistinct.is_null() || !(*inner_aggref).aggorder.is_null() {
            return Err(
                "`pdb.agg()` inside `pdb.combine_agg()` does not accept `DISTINCT` or `ORDER BY`"
                    .into(),
            );
        }
        if !(*inner_aggref).aggfilter.is_null() {
            return Err(
                "`FILTER` on `pdb.agg()` inside `pdb.combine_agg()` is not supported".into(),
            );
        }
        let mut request = lower_pdb_agg(inner_aggref, context.sources)?;
        if request.is_count() {
            return Err(
                "`count` is not supported inside `pdb.combine_agg()`: call `pdb.agg()` with it \
                 directly"
                    .into(),
            );
        }
        request.assign_plan_positions(|field| {
            context
                .plan
                .plan_position(context.outer_root_id, field.rti, field.attno)
        })?;
        return Ok(WindowAggEntry {
            func_oid: winfnoid,
            kind: WindowAggKind::CombinePdbAgg(Box::new(request)),
            result_type_oid: (*wf).wintype,
        });
    }

    let op =
        SupportedWindowAggType::from_funcoid((*wf).winfnoid, (*wf).winstar).ok_or_else(|| {
            crate::postgres::catalog::lookup_fully_qualified_func_name((*wf).winfnoid)
                .map(|name| format!("unsupported window function in GROUP BY: {name}"))
                .unwrap_or_else(|| {
                    format!("unsupported window function OID in GROUP BY: {winfnoid}")
                })
        })?;
    if matches!(
        op,
        SupportedWindowAggType::Min | SupportedWindowAggType::Max
    ) && !collation_supports((*wf).inputcollid, CollationOperation::Ordering)
    {
        return Err(
            format!("{op} OVER () uses a collation whose ordering cannot be pushed down").into(),
        );
    }
    if op == SupportedWindowAggType::CountStar {
        return Ok(WindowAggEntry {
            func_oid: winfnoid,
            kind: WindowAggKind::SqlAgg {
                op,
                input: None,
                numeric: None,
            },
            result_type_oid: (*wf).wintype,
        });
    }

    let args = PgList::<pg_sys::Node>::from_pg((*wf).args);
    if args.len() != 1 {
        return Err(format!("{op} OVER () requires a single argument").into());
    }
    let raw_arg = args.get_ptr(0).unwrap();
    let stripped_arg = strip_relabel(raw_arg);
    let (input, numeric) = if let Some(agg_idx) =
        position_equal(aggrefs, raw_arg).or_else(|| position_equal(aggrefs, stripped_arg))
    {
        let agg = &aggregates[agg_idx];
        if matches!(agg.agg_kind, AggKind::PdbAgg(_)) {
            return Err(format!("`{op} OVER ()` cannot aggregate over `pdb.agg()`").into());
        }
        if agg.numeric.is_some()
            || (matches!(agg.agg_kind, AggKind::Avg) && op != SupportedWindowAggType::Count)
        {
            return Err(format!(
                "{op} OVER () on a NUMERIC or AVG aggregate is not supported in GROUP BY \
                 pushdown"
            )
            .into());
        }
        (WindowAggInput::Aggregate(agg_idx), None)
    } else if let Some(gc_idx) =
        position_equal(group_exprs, raw_arg).or_else(|| position_equal(group_exprs, stripped_arg))
    {
        let gc = &group_columns[gc_idx];
        let numeric = match op {
            SupportedWindowAggType::Count | SupportedWindowAggType::CountStar => None,
            SupportedWindowAggType::Sum
            | SupportedWindowAggType::Avg
            | SupportedWindowAggType::Min
            | SupportedWindowAggType::Max => gc.numeric,
        };
        (WindowAggInput::GroupColumn(gc_idx), numeric)
    } else {
        return Err(format!(
            "{op} OVER () argument in GROUP BY must be a direct GROUP BY expression or \
             aggregate"
        )
        .into());
    };
    Ok(WindowAggEntry {
        func_oid: winfnoid,
        kind: WindowAggKind::SqlAgg {
            op,
            input: Some(input),
            numeric,
        },
        result_type_oid: (*wf).wintype,
    })
}

unsafe fn extract_raw_aggregate_entry(
    context: &RawColumnContext<'_>,
    aggref: *mut pg_sys::Aggref,
    pdb_request: Option<PdbAggRequest>,
) -> Result<JoinAggregateEntry, CustomScanBuildError> {
    let aggfnoid = (*aggref).aggfnoid.to_u32();
    let has_distinct = !(*aggref).aggdistinct.is_null();
    let filter = (!(*aggref).aggfilter.is_null())
        .then(|| {
            FilterExpr::from_pg_node(
                (*aggref).aggfilter as *mut pg_sys::Node,
                &FilterExprBuildContext::Filter {
                    root: context.root,
                    sources: context.sources,
                    plan: context.plan,
                    outer_root_id: context.outer_root_id,
                },
            )
            .ok_or_else(|| {
                "aggregate FILTER cannot be translated for aggregate-on-join".to_string()
            })
        })
        .transpose()?;
    if context.pdb_agg_funcoids.contains(&aggfnoid) {
        if has_distinct || !(*aggref).aggorder.is_null() {
            return Err("pdb.agg() does not accept DISTINCT or ORDER BY".into());
        }
        let mut request = match pdb_request {
            Some(request) => request,
            None => lower_pdb_agg(aggref, context.sources)?,
        };
        request.assign_plan_positions(|field| {
            context
                .plan
                .plan_position(context.outer_root_id, field.rti, field.attno)
        })?;
        return Ok(JoinAggregateEntry {
            func_oid: aggfnoid,
            agg_kind: AggKind::PdbAgg(Box::new(request)),
            field_refs: Vec::new(),
            result_type_oid: (*aggref).aggtype,
            filter,
            distinct: false,
            order_by: Vec::new(),
            numeric: None,
        });
    }
    let mut agg_kind = classify_aggregate_oid(aggfnoid, (*aggref).aggstar, has_distinct)
        .ok_or_else(|| {
            crate::postgres::catalog::lookup_fully_qualified_func_name(pg_sys::Oid::from(aggfnoid))
                .map(|name| format!("unsupported aggregate function: {name}"))
                .unwrap_or_else(|| format!("unsupported aggregate function OID: {aggfnoid}"))
        })?;
    if matches!(agg_kind, AggKind::Min | AggKind::Max)
        && !collation_supports((*aggref).inputcollid, CollationOperation::Ordering)
    {
        return Err(
            format!("{agg_kind} uses a collation whose ordering cannot be pushed down").into(),
        );
    }

    // PostgreSQL's group pathkeys can include sort keys from one aggregate.
    // Check each aggregate's DISTINCT keys directly.
    for clause in PgList::<pg_sys::SortGroupClause>::from_pg((*aggref).aggdistinct).iter_ptr() {
        let expr = pg_sys::get_sortgroupclause_expr(clause, (*aggref).args);
        if !collation_supports(pg_sys::exprCollation(expr), CollationOperation::Equality) {
            return Err(
                "aggregate DISTINCT uses a collation whose equality cannot be pushed down".into(),
            );
        }
    }

    let is_string_agg = matches!(agg_kind, AggKind::StringAgg(_));
    if is_string_agg {
        agg_kind = AggKind::StringAgg(extract_string_agg_separator(aggref).ok_or(
            "string_agg with a non-constant separator is not supported for aggregate-on-join",
        )?);
    }
    let field_refs = extract_aggref_field_refs(context, aggref, &agg_kind)?;
    // Only these aggregates use the ORDER BY keys during DataFusion execution.
    let uses_ordering = is_string_agg || matches!(agg_kind, AggKind::ArrayAgg);
    let order_by = extract_aggref_order_by(
        aggref,
        context.sources,
        context.plan,
        context.outer_root_id,
        uses_ordering,
    )?;
    let numeric = numeric_agg_field_type(&agg_kind, &field_refs, has_distinct)?;
    Ok(JoinAggregateEntry {
        func_oid: aggfnoid,
        agg_kind,
        field_refs,
        result_type_oid: (*aggref).aggtype,
        filter,
        distinct: has_distinct,
        order_by,
        numeric,
    })
}

/// The `pdb.agg()` calls of the grouping output, lowered to decide the route.
pub struct PdbAggRoute {
    requests: Vec<(*mut pg_sys::Aggref, PdbAggRequest)>,
}

impl PdbAggRoute {
    /// A spec reads a NUMERIC field, which only the DataFusion backend can
    /// aggregate.
    pub fn references_numeric(&self) -> bool {
        self.requests
            .iter()
            .flat_map(|(_, request)| request.fields())
            .any(|field| field.field_type.is_numeric())
    }

    pub fn references_uuid_bytes(&self) -> bool {
        self.requests
            .iter()
            .flat_map(|(_, request)| request.fields())
            .any(|field| field.field_type.is_uuid_bytes())
    }

    /// A spec reads an array field, which on a single table is handled natively
    /// by Tantivy.
    pub fn references_array(&self) -> bool {
        self.requests
            .iter()
            .flat_map(|(_, request)| request.fields())
            .any(|field| field.is_array)
    }

    /// Matched by `equal`, since planner copies break pointer identity.
    unsafe fn position(&self, aggref: *mut pg_sys::Aggref) -> Option<usize> {
        self.requests
            .iter()
            .position(|(known, _)| pg_sys::equal((*known).cast(), aggref.cast()))
    }

    unsafe fn take_request(&mut self, aggref: *mut pg_sys::Aggref) -> Option<PdbAggRequest> {
        let index = self.position(aggref)?;
        Some(self.requests.swap_remove(index).1)
    }
}

/// Lower every `pdb.agg()` in the grouping output, fields included, to decide
/// the route. `None` when a spec does not lower: a single-table query then stays
/// on the Tantivy path, which runs every Tantivy aggregation, so the user never
/// sees an error for a query the index can answer.
pub unsafe fn pdb_agg_route(
    root: *mut pg_sys::PlannerInfo,
    input_rel: &pg_sys::RelOptInfo,
    shape: GroupingShape,
) -> Option<PdbAggRoute> {
    let sources = collect_join_agg_sources(root, input_rel);
    let agg_funcoids = crate::api::agg_funcoids();
    let mut route = PdbAggRoute {
        requests: Vec::new(),
    };
    for expr in shape.target_exprs().iter_ptr() {
        for aggref in expr.collect_nodes::<pg_sys::Aggref>() {
            if agg_funcoids.contains(&(*aggref).aggfnoid.to_u32())
                && route.position(aggref).is_none()
            {
                route
                    .requests
                    .push((aggref, lower_pdb_agg(aggref, &sources).ok()?));
            }
        }
    }
    Some(route)
}

/// Lower a `pdb.agg()` call into its DataFusion request. The spec must be a
/// constant: field validation and the grouping-set layout both need it at plan
/// time, the same as on the Tantivy backend.
unsafe fn lower_pdb_agg(
    aggref: *mut pg_sys::Aggref,
    sources: &[SourceContext],
) -> Result<PdbAggRequest, CustomScanBuildError> {
    let args = PgList::<pg_sys::TargetEntry>::from_pg((*aggref).args);
    let arg_expr = |i: usize| args.get_ptr(i).map(|arg| (*arg).expr as *mut pg_sys::Node);
    lower_pdb_agg_call(
        (*aggref).aggfnoid.to_u32(),
        arg_expr(0),
        arg_expr(1),
        sources,
    )
}

/// Lower the arguments of a `pdb.agg()` call, as an aggregate or as a window
/// function, into its DataFusion request.
///
/// # Safety
/// The caller must ensure `spec_arg` and `visibility_arg`, when present, are
/// valid `Node` pointers.
pub unsafe fn lower_pdb_agg_call(
    funcoid: u32,
    spec_arg: Option<*mut pg_sys::Node>,
    visibility_arg: Option<*mut pg_sys::Node>,
    sources: &[SourceContext],
) -> Result<PdbAggRequest, CustomScanBuildError> {
    let (spec, visibility) = spec_arg
        .and_then(|spec_arg| pdb_agg_spec(funcoid, spec_arg, visibility_arg))
        .ok_or("pdb.agg argument must be a constant for aggregate pushdown")?;
    // The lowering stops at the first field that doesn't resolve.
    let unresolved = Cell::new(None);
    PdbAggRequest::lower(spec, visibility, &|field| {
        let resolved = resolve_source_field(sources, field).map_err(|error| {
            unresolved.set(Some(error));
            format!("could not resolve field '{field}'")
        })?;
        Ok(PdbAggFieldRef {
            rti: resolved.source_rti,
            attno: resolved.attno,
            field_name: resolved.field_name,
            field_type: resolved.field_type,
            plan_position: 0,
            is_array: resolved.is_array,
        })
    })
    .map_err(|reason| unresolved.take().unwrap_or_else(|| reason.into()))
}

/// Extract the separator string from a STRING_AGG's second argument.
///
/// STRING_AGG(col, separator) stores the separator as the second TargetEntry.
/// Returns `None` if the separator cannot be extracted (non-const, missing).
unsafe fn extract_string_agg_separator(aggref: *mut pg_sys::Aggref) -> Option<String> {
    let args = PgList::<pg_sys::TargetEntry>::from_pg((*aggref).args);
    if args.len() < 2 {
        return None;
    }
    let second_arg = args.get_ptr(1)?;
    let expr = (*second_arg).expr as *mut pg_sys::Node;
    if expr.is_null() || (*expr).type_ != pg_sys::NodeTag::T_Const {
        return None;
    }
    let konst = expr as *mut pg_sys::Const;
    if (*konst).constisnull {
        return Some(String::new());
    }
    let datum = (*konst).constvalue;
    let text_ptr = datum.cast_mut_ptr::<pg_sys::varlena>();
    let cstr = pg_sys::text_to_cstring(text_ptr);
    if cstr.is_null() {
        return None;
    }
    let s = std::ffi::CStr::from_ptr(cstr).to_str().ok()?.to_owned();
    Some(s)
}

/// Extract the field reference from an `Aggref`'s arguments.
///
/// For `COUNT(*)`: returns empty (no field).
/// For `COUNT(col)`, `SUM(col)`, etc.: returns the column reference.
/// For `STRING_AGG(col, sep)`: only processes the first arg (column),
/// skipping the separator which is handled by `extract_string_agg_separator`.
unsafe fn extract_aggref_field_refs(
    context: &RawColumnContext<'_>,
    aggref: *mut pg_sys::Aggref,
    kind: &AggKind,
) -> Result<Vec<JoinAggColRef>, CustomScanBuildError> {
    // COUNT(*) has no arguments
    if (*aggref).aggstar {
        return Ok(Vec::new());
    }

    let args = PgList::<pg_sys::TargetEntry>::from_pg((*aggref).args);
    if args.is_empty() {
        return Err("aggregate function has no arguments".into());
    }

    // For STRING_AGG, only the first arg is the column reference;
    // the second arg is the separator constant.
    let num_field_args = if matches!(kind, AggKind::StringAgg(_)) {
        1
    } else {
        args.len()
    };

    let mut refs = Vec::with_capacity(num_field_args);
    for (arg_idx, arg_ptr) in args.iter_ptr().enumerate() {
        if arg_idx >= num_field_args {
            break;
        }
        let expr = (*arg_ptr).expr.cast();
        let (var, arithmetic) = if let Some(var) = unwrap_to_var(expr) {
            (var, None)
        } else if context.allow_arithmetic
            && let Some(var) = arithmetic_var(expr)
        {
            if !(*aggref).aggfilter.is_null() {
                return Err("aggregate arithmetic can overflow on rows skipped by FILTER".into());
            }
            if !(*aggref).aggorder.is_null()
                || !(*aggref).aggdistinct.is_null()
                || !matches!(
                    kind,
                    AggKind::Count | AggKind::Sum | AggKind::Min | AggKind::Max
                )
            {
                return Err("arithmetic requires plain COUNT, SUM, MIN or MAX".into());
            }
            (var, Some(node_to_string_owned(expr)))
        } else {
            return Err("aggregate argument must be a direct column reference; \
                     wrapped expressions (COALESCE, casts) are not supported for aggregate-on-join"
                .into());
        };

        let resolved = resolve_var_source(
            context,
            (*var).varno as pg_sys::Index,
            (*var).varattno,
            "aggregate argument",
        )?;
        let numeric = resolved
            .source
            .resolve_heap_field(ResTarget::Field(&resolved.field_name))
            .and_then(|hf| hf.field.numeric_field_type());

        refs.push(JoinAggColRef {
            arithmetic,
            plan_position: resolved.plan_position,
            attno: resolved.attno,
            field_name: resolved.field_name,
            numeric,
        });
    }

    Ok(refs)
}

/// Extract ORDER BY entries from an aggregate's `aggorder` clause.
///
/// `aggorder` is a `List` of `SortGroupClause`. Each clause's `tleSortGroupRef`
/// matches a `TargetEntry.ressortgroupref` in the aggref's `args` list, identifying
/// which column to sort by.
///
/// Returns an empty Vec for aggregates without ORDER BY (the common case).
unsafe fn extract_aggref_order_by(
    aggref: *mut pg_sys::Aggref,
    sources: &[SourceContext],
    plan: &RelNode,
    outer_root_id: crate::postgres::customscan::joinscan::build::PlannerRootId,
    uses_ordering: bool,
) -> Result<Vec<AggOrderByEntry>, String> {
    if (*aggref).aggorder.is_null() {
        return Ok(Vec::new());
    }

    let order_clauses = PgList::<pg_sys::SortGroupClause>::from_pg((*aggref).aggorder);
    if order_clauses.is_empty() {
        return Ok(Vec::new());
    }

    let args = PgList::<pg_sys::TargetEntry>::from_pg((*aggref).args);
    let mut entries = Vec::with_capacity(order_clauses.len());

    for clause_ptr in order_clauses.iter_ptr() {
        let sort_ref = (*clause_ptr).tleSortGroupRef;

        // Find the TargetEntry in aggref.args whose ressortgroupref matches
        let te = args
            .iter_ptr()
            .find(|te| (*(*te)).ressortgroupref == sort_ref)
            .ok_or_else(|| {
                format!(
                    "aggorder references ressortgroupref {} but no matching arg found",
                    sort_ref
                )
            })?;

        let var = unwrap_to_var((*te).expr as *mut pg_sys::Node)
            .ok_or("ORDER BY within aggregate must reference a direct column")?;

        if uses_ordering
            && !collation_supports(
                pg_sys::exprCollation((*te).expr.cast()),
                CollationOperation::Ordering,
            )
        {
            return Err(
                "aggregate ORDER BY uses a collation whose ordering cannot be pushed down".into(),
            );
        }

        let rti = (*var).varno as pg_sys::Index;
        let attno = (*var).varattno;

        let source = find_source_by_rti(sources, rti, "aggregate ORDER BY")?;

        let field_name = source
            .resolve_fast_field(ResTarget::Attno(attno), Access::Any)
            .map(|r| r.field.name())
            .ok_or_else(|| {
                format!(
                    "could not resolve field name for aggregate ORDER BY (RTI={}, attno={})",
                    rti, attno
                )
            })?;

        let direction =
            SortDirection::from_sort_op((*clause_ptr).sortop, (*clause_ptr).nulls_first)
                .ok_or_else(|| {
                    format!(
                        "could not determine sort direction for aggregate ORDER BY (sortop={})",
                        (*clause_ptr).sortop.to_u32()
                    )
                })?;

        let plan_position = plan
            .plan_position(outer_root_id, rti, attno)
            .ok_or_else(|| {
                format!(
                    "aggregate ORDER BY column (RTI={rti}, attno={attno}) does not resolve to a \
                     unique output-visible source in the plan tree"
                )
            })?;

        entries.push(AggOrderByEntry {
            plan_position,
            attno,
            field_name,
            direction,
        });
    }

    Ok(entries)
}

pub use planner::postgres::customscan::aggregatescan::join_targetlist::unwrap_to_var;
