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
    unsafe_op_in_unsafe_fn
)]

//! Window Function Support for Top K Queries (Faceting)
//!
//! This module implements window function support for Top K queries, enabling
//! Elasticsearch-style faceting patterns where result sets and aggregates are
//! computed in a single pass.
//!
//! # Architecture
//!
//! The implementation uses an early replacement strategy at the `planner_hook` stage:
//!
//! 1. **Detection**: Identify queries with window functions and `@@@` operator or `pdb.agg()`
//! 2. **Extraction**: Parse `WindowFunc` AST nodes and extract aggregate definitions into `TargetList`
//! 3. **Replacement**: Replace `WindowFunc` nodes with `paradedb.window_agg(json)` placeholders
//! 4. **Execution**: Execute aggregations via Tantivy's `MultiCollector` in Top K scan
//! 5. **Injection**: Inject aggregate results as constant values in each output row
//!
//! # Why Early Replacement?
//!
//! We replace window functions at `planner_hook` (before path generation) rather than at
//! `create_upper_paths_hook` with `UPPERREL_WINDOW` because:
//!
//! - **Simpler Integration**: Reuses existing `BaseScan` infrastructure without nested scans
//! - **Avoids Complexity**: No need for `WindowCustomScan` wrapping `BaseScan`
//! - **Single Scan**: Allows Top K + aggregation in one scan pass
//!
//! Note: `AggregateCustomScan` uses `create_upper_paths_hook` with `UPPERREL_GROUP_AGG`,
//! not `planner_hook`. The approaches differ because:
//! - GROUP BY aggregates: Need to replace the entire Aggregate node (upper path)
//! - Window functions: Can replace individual function calls in target list (planner hook)
//!
//! **Tradeoff**: This approach requires duplicating some detection logic between planner_hook
//! and create_custom_path (see comments in hook.rs about duplication with extract_quals).
//! See GitHub issue #3455 for potential unification.
//!
//! # Example Usage
//!
//! ```sql
//! -- Simple count facet
//! SELECT *, COUNT(*) OVER () AS total_count
//! FROM products
//! WHERE description @@@ 'laptop'
//! ORDER BY rating DESC
//! LIMIT 10;
//!
//! -- Custom Tantivy aggregation
//! SELECT *, pdb.agg('{"terms": {"field": "brand"}}') OVER () AS brand_facets
//! FROM products
//! WHERE description @@@ 'smartphone'
//! ORDER BY rating DESC
//! LIMIT 10;
//! ```

use crate::api::window_aggregate::window_agg_oid;
use crate::api::{FieldName, HashSet, is_agg_funcoid, pdb_agg_spec};
use crate::gucs;
use crate::nodecast;
use crate::postgres::customscan::aggregatescan::aggregate_type::{
    AggregateType, ParsedAggregateField, extract_fields_from_agg_json,
};
use crate::postgres::customscan::aggregatescan::targetlist::TargetList;
use crate::postgres::customscan::builders::custom_path::RestrictInfoType;
use crate::postgres::customscan::node::CustomScanNodeExt;
use crate::postgres::customscan::qual_inspect::{PlannerContext, QualExtractState, extract_quals};
use crate::postgres::index::{is_partitioned_index, leaf_partition_indexes};
use crate::postgres::node::NodeExt;
use crate::postgres::var::VarContext;
use crate::postgres::{PgSearchRelation, rel_get_paradedb_index};
use crate::query::{PostgresExpression, SearchQueryInput};
use pgrx::{PgList, pg_sys};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;

/// Feature flags for window functions.
///
/// These constants control the enablement of experimental or incomplete window function features.
/// They are used during the planning phase to determine if a custom scan can handle
/// a particular window function construct.
///
/// When a feature is fully implemented and stable, its flag should be set to `true`.
pub mod window_aggregates {
    /// Only allow window function replacement in Top K queries (with ORDER BY and LIMIT).
    /// When true, window functions are only replaced with window_agg in Top K execution context.
    /// When false, window functions can be replaced in any query context.
    pub const ONLY_ALLOW_TOP_K: bool = true;

    /// Enable support for window functions in queries with HAVING clauses.
    pub const HAVING_SUPPORT: bool = false;

    /// Enable support for `FILTER` clause in window functions.
    ///
    /// SECURITY: before enabling, gate the FILTER on `expr_is_securely_promotable`.
    pub const WINDOW_AGG_FILTER_CLAUSE: bool = false;
}

/// Information about a window aggregate to compute during Top K execution
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WindowAggregateInfo {
    /// Target entry index where this aggregate should be projected
    pub target_entry_index: usize,
    /// Target list containing the aggregate (shared structure with aggregatescan)
    pub targetlist: TargetList,
}

impl WindowAggregateInfo {
    pub fn result_type_oid(&self) -> pg_sys::Oid {
        self.targetlist.singleton_result_type_oid()
    }

    /// Check if we can handle this aggregation specification
    ///
    /// This is primarily used by window functions to check feature flag support.
    /// Execution capability is determined by feature flags.
    ///
    /// Important: If we're rejecting a window function due to unsupported features (e.g., FILTER),
    /// and it uses pdb.agg() (Custom aggregate), we must error out because PostgreSQL
    /// cannot handle pdb.agg() - it's a placeholder that only we can execute.
    pub fn is_supported(targetlist: &Option<TargetList>) -> bool {
        if targetlist.is_none() {
            return false;
        }
        let tlist = targetlist.as_ref().unwrap();

        // Check if all aggregate functions are supported
        for agg_type in tlist.aggregates() {
            // Check if this aggregate has a filter
            let has_filter = agg_type.has_filter();
            if has_filter && !window_aggregates::WINDOW_AGG_FILTER_CLAUSE {
                // If we're rejecting due to FILTER not being supported, check if this is
                // a Custom aggregate (pdb.agg()). If so, we must error out because
                // PostgreSQL cannot handle it.
                if matches!(agg_type, AggregateType::Custom { .. }) {
                    pgrx::error!(
                        "pdb.agg() with FILTER clause is not currently supported. \
                         FILTER with window functions requires the '{}' feature flag to be enabled. \
                         Try removing the FILTER clause or use a standard aggregate function instead. \
                         See https://github.com/paradedb/paradedb/issues for more information.",
                        "WINDOW_AGG_FILTER_CLAUSE"
                    );
                }
                return false;
            }
        }

        // Note: PARTITION BY and ORDER BY in OVER clauses are not supported in our use case,
        // because we compute facets over the entire result set, not partitioned subsets.
        // If grouping_columns is non-empty, we reject the query.
        if !tlist.grouping_columns().is_empty() {
            // Check if any aggregate is Custom (pdb.agg()) - if so, error out
            for agg_type in tlist.aggregates() {
                if matches!(agg_type, AggregateType::Custom { .. }) {
                    pgrx::error!(
                        "pdb.agg() with PARTITION BY or ORDER BY in OVER clause is not currently supported. \
                         These features require the '{}' feature flag to be enabled. \
                         Try removing PARTITION BY/ORDER BY or use a standard aggregate function instead. \
                         See https://github.com/paradedb/paradedb/issues for more information.",
                        "WINDOW_AGG_PARTITION_BY / WINDOW_AGG_ORDER_BY"
                    );
                }
            }
            return false;
        }

        // All required features are supported
        true
    }
}

/// Extract window functions from a query and convert them to our internal TargetList representation
///
/// This is the main entry point for window function processing at planner hook time.
/// It scans the query's target list for WindowFunc nodes, validates they use supported features,
/// converts them to our internal AggregateType/TargetList format, and returns a map of
/// target entry index → TargetList for later replacement with placeholder functions.
///
/// Returns: HashMap mapping target entry indices to their corresponding TargetList
///          Empty HashMap if query has unsupported features or no window functions
pub unsafe fn extract_and_convert_window_functions(
    parse: *mut pg_sys::Query,
) -> HashMap<usize, TargetList> {
    // Check Top K context requirement if enabled
    if window_aggregates::ONLY_ALLOW_TOP_K && !has_plain_limit(parse) {
        // No plain count LIMIT clause - return empty map so PostgreSQL handles all window functions
        return HashMap::new();
    }

    // Check query context features
    // Check HAVING clause support
    if !window_aggregates::HAVING_SUPPORT && !(*parse).havingQual.is_null() {
        // Query has HAVING clause but we don't support it - return empty map
        return HashMap::new();
    }

    // Is this likely to be a join? Joinscan will handle the window functions directly, so don't
    // insert placeholders.
    let rtable = PgList::<pg_sys::RangeTblEntry>::from_pg((*parse).rtable);
    let mut relations = rtable
        .iter_ptr()
        .filter(|rte| (**rte).rtekind == pg_sys::RTEKind::RTE_RELATION)
        .map(|rte| (*rte).relid);
    let heaprelid = relations.next();
    if relations.next().is_some() {
        // Query has multiple relations (likely JOINs) but we don't support it
        return HashMap::new();
    }

    // The Join Scan computes the windows of this query.
    if heaprelid.is_some_and(|heaprelid| uuid_bytes_window_field(parse, heaprelid).is_some()) {
        return HashMap::new();
    }

    let mut window_aggs = HashMap::new();
    let tlist = PgList::<pg_sys::TargetEntry>::from_pg((*parse).targetList);

    // Extract all window functions and check if they're supported
    // Use expression_tree_walker to find WindowFunc nodes even when wrapped in other functions
    for (idx, te) in tlist.iter_ptr().enumerate() {
        let window_funcs = (*te).expr.collect_nodes::<pg_sys::WindowFunc>();

        // Process each WindowFunc found in this target entry
        // Note: We only support one WindowFunc per target entry for now
        if !window_funcs.is_empty() {
            if window_funcs.len() > 1 {
                // Multiple window functions in one target entry - not supported
                return HashMap::new();
            }

            let window_agg = window_funcs[0];

            // Extract the aggregate function and its details first
            if let Some(agg_type) = convert_window_func_to_aggregate_type(parse, window_agg) {
                // Build TargetList and validate OVER clause
                let agg_tl = validate_and_build_target_list(parse, agg_type, window_agg);

                // Only include supported window functions
                if WindowAggregateInfo::is_supported(&agg_tl) {
                    window_aggs.insert(idx, agg_tl.unwrap());
                } else {
                    // Found an unsupported window function - abort and return empty map
                    // so PostgreSQL handles ALL window functions in this query
                    return HashMap::new();
                }
            } else {
                // Couldn't convert this window function - abort and return empty map
                // so PostgreSQL handles ALL window functions in this query
                return HashMap::new();
            }
        }
    }

    window_aggs
}

/// Only a Top K query gets its window functions replaced.
unsafe fn has_plain_limit(parse: *mut pg_sys::Query) -> bool {
    !(*parse).limitCount.is_null()
        && (*parse).limitOption != pg_sys::LimitOption::LIMIT_OPTION_WITH_TIES
}

/// Convert a PostgreSQL WindowFunc node to our internal AggregateType representation
/// Uses OID-based approach (same as aggregatescan) to identify the aggregate function
/// and extract its field name, missing value, and FILTER clause
///
/// Returns: AggregateType (COUNT, SUM, AVG, MIN, MAX, or Custom for pdb.agg)
unsafe fn convert_window_func_to_aggregate_type(
    parse: *mut pg_sys::Query,
    window_agg: *mut pg_sys::WindowFunc,
) -> Option<AggregateType> {
    use crate::postgres::customscan::pullup::{Access, ResTarget, SourceContext};
    use pg_sys::*;

    let aggfnoid = (*window_agg).winfnoid.to_u32();
    let args = PgList::<pg_sys::Node>::from_pg((*window_agg).args);

    // Extract FILTER clause if present
    let filter = if !(*window_agg).aggfilter.is_null() {
        convert_filter_expr_to_search_query((*window_agg).aggfilter).map(Arc::new)
    } else {
        None
    };

    // Handle custom agg function pdb.agg() (any overload)
    if is_agg_funcoid(aggfnoid) {
        if args.is_empty() {
            return None;
        }

        let (json_value, mvcc_visibility) =
            pdb_agg_spec(aggfnoid, args.get_ptr(0)?, args.get_ptr(1))?;

        // Validate that the JSON is a valid Tantivy aggregation
        // It should be a single aggregation definition (e.g., {"terms": {...}}, {"avg": {...}})
        // NOT wrapped in a "buckets" key (that's for the old pdb.aggregate function)
        if json_value.get("buckets").is_some() {
            pgrx::error!(
                "pdb.agg() received JSON with 'buckets' key. \
                 Remove the 'buckets' wrapper - pdb.agg() expects a single aggregation definition. \
                 Example: {{\"terms\": {{\"field\": \"country\"}}}} instead of {{\"buckets\": {{\"terms\": {{\"field\": \"country\"}}}}}}"
            );
        }

        // Validate it's an object
        if !json_value.is_object() {
            pgrx::error!(
                "pdb.agg() expects a JSON object representing a Tantivy aggregation. \
                 Example: {{\"terms\": {{\"field\": \"country\"}}}}"
            );
        }

        return Some(AggregateType::Custom {
            agg_json: json_value,
            filter,
            indexrelid: pg_sys::InvalidOid, // Will be filled in during planning
            mvcc_visibility,
        });
    }

    // Handle COUNT(*) special case - same logic as aggregatescan
    if aggfnoid == F_COUNT_ && args.is_empty() {
        return Some(AggregateType::CountAny {
            filter,
            indexrelid: pg_sys::InvalidOid, // Will be filled in during planning
        });
    }

    // For other aggregates, we need a field name
    if args.is_empty() {
        return None;
    }

    let first_arg = args.get_ptr(0)?;

    let context = VarContext::from_query(parse);
    let aggregate_field = ParsedAggregateField::from_query(first_arg, context).ok()?;
    // A subquery can reorder columns, and an alias can reuse another column's name.
    let field_name = if aggfnoid == F_COUNT_ANY
        && let Some(var) = nodecast!(Var, first_arg)
        && (*var).varlevelsup == 0
        && let (relid, attno) = context.var_relation(var)
        && let Some((heap, index)) = rel_get_paradedb_index(relid)
        && !is_partitioned_index(index.oid())
    {
        let source = SourceContext::new((*var).varno as pg_sys::Index, heap, Some(index), None);
        let resolved = source.resolve_fast_field(ResTarget::Attno(attno), Access::Scalar)?;
        resolved.field.name().into()
    } else {
        aggregate_field.field_name().clone()
    };
    // Tantivy aggregations do not read a `uuid` stored as bytes, so PostgreSQL runs the window.
    if is_uuid_bytes_field(aggregate_field.heaprelid(context), &field_name) {
        return None;
    }
    let missing = aggregate_field
        .missing_for(aggfnoid, || {
            let (_, paradedb_index) = rel_get_paradedb_index(aggregate_field.heaprelid(context)?)?;
            // A partitioned index has no storage to read the schema from.
            if get_rel_relkind(paradedb_index.oid()) as u8 == RELKIND_PARTITIONED_INDEX {
                return None;
            }
            paradedb_index.schema().ok()
        })
        .ok()?;

    let agg_type = AggregateType::from_oid(
        aggfnoid,
        field_name,
        missing,
        filter,
        pg_sys::InvalidOid, // Will be filled in during planning
    )?;
    Some(agg_type)
}

/// A `uuid` field stored as bytes that a window `pdb.agg()` of the Top K query `parse` reads.
/// Tantivy aggregations do not read it, so the Join Scan computes the windows of the query.
pub unsafe fn uuid_bytes_window_field(
    parse: *mut pg_sys::Query,
    heaprelid: pg_sys::Oid,
) -> Option<String> {
    if !gucs::enable_join_custom_scan() || !has_plain_limit(parse) {
        return None;
    }
    let windows = (*parse).targetList.collect_nodes::<pg_sys::WindowFunc>();
    // No ParadeDB scan computes a window with a `PARTITION BY`, an `ORDER BY` or a non-default
    // frame, so the query fails the same way as on a text field.
    if !windows
        .iter()
        .all(|window| window_has_empty_over_clause(parse, *window))
    {
        return None;
    }
    let field = windows.into_iter().find_map(|window| {
        let funcoid = (*window).winfnoid.to_u32();
        if !is_agg_funcoid(funcoid) {
            return None;
        }
        let args = PgList::<pg_sys::Node>::from_pg((*window).args);
        let (spec, _) = pdb_agg_spec(funcoid, args.get_ptr(0)?, args.get_ptr(1))?;
        uuid_bytes_field(heaprelid, &spec)
    })?;
    // TODO(#7171): The Join Scan does not compute snippets.
    (!(*parse).targetList.contains_snippet()).then_some(field)
}

/// A `uuid` field of `agg_json` that the index of `heaprelid` stores as bytes.
fn uuid_bytes_field(heaprelid: pg_sys::Oid, agg_json: &serde_json::Value) -> Option<String> {
    let mut fields = HashSet::default();
    extract_fields_from_agg_json(agg_json, &mut fields);
    fields
        .into_iter()
        .filter(|field| is_uuid_bytes_field(Some(heaprelid), &FieldName::from(field)))
        .min()
}

fn is_uuid_bytes_field(heaprelid: Option<pg_sys::Oid>, field: &FieldName) -> bool {
    let Some((_, index)) = heaprelid.and_then(rel_get_paradedb_index) else {
        return false;
    };
    let field_type = |index: &PgSearchRelation| {
        let schema = index.schema().ok()?;
        Some(schema.search_field(field)?.field_type())
    };
    if !is_partitioned_index(index.oid()) {
        return field_type(&index).is_some_and(|field_type| field_type.is_uuid_bytes());
    }
    // Each partition can use a different UUID layout.
    for leaf in leaf_partition_indexes(&index) {
        match field_type(&leaf) {
            Some(field_type) if field_type.is_uuid_bytes() => return true,
            Some(field_type) if field_type.is_uuid() => continue,
            _ => return false,
        }
    }
    false
}

/// Convert a FILTER clause expression to SearchQueryInput by serializing it for later conversion
///
/// ## Why we can't convert now:
/// We can't use extract_quals here because root (PlannerInfo) doesn't exist yet
/// in the planner_hook (it's created by standard_planner which runs after).
///
/// ## How we preserve the FILTER:
/// We wrap the filter expression in a PostgresExpression, which:
/// 1. **At planner hook time (now)**: Calls nodeToString() during JSON serialization,
///    converting the node tree to a string representation
/// 2. **At planning time (later)**: Calls stringToNode() during JSON deserialization,
///    recreating the node tree in the planning memory context
///
/// This is safe because:
/// - nodeToString creates a new string copy (not a pointer to planner hook memory)
/// - stringToNode allocates new nodes in current memory context
/// - The deserialized nodes live as long as needed for planning and execution
fn convert_filter_expr_to_search_query(filter_expr: *mut pg_sys::Expr) -> Option<SearchQueryInput> {
    if filter_expr.is_null() {
        return None;
    }
    // Serialize the filter expression - nodeToString will be called during JSON serialization
    let filter_node = filter_expr as *mut pg_sys::Node;
    Some(SearchQueryInput::PostgresExpression {
        expr: PostgresExpression::new(filter_node, "Window Agg Filter".to_string()),
    })
}

/// Build a TargetList for the window function and validate its OVER clause
///
/// Validates that the window function only uses supported features:
/// - Empty OVER () is supported
/// - PARTITION BY is NOT supported (returns None)
/// - Custom frame clauses are NOT supported (returns None)
/// - ORDER BY within OVER() is NOT supported (returns None)
///
/// Returns: Some(TargetList) if supported, None if unsupported features detected
unsafe fn validate_and_build_target_list(
    parse: *mut pg_sys::Query,
    agg_type: AggregateType,
    window_agg: *mut pg_sys::WindowFunc,
) -> Option<TargetList> {
    window_has_empty_over_clause(parse, window_agg).then(|| TargetList::new(agg_type))
}

/// True if the `OVER` clause of `window_agg` has no `PARTITION BY`, no `ORDER BY` and the
/// default frame.
unsafe fn window_has_empty_over_clause(
    parse: *mut pg_sys::Query,
    window_agg: *mut pg_sys::WindowFunc,
) -> bool {
    // Get the WindowClause from winref (if it exists)
    // winref is an index (1-based) into the query's windowClause list
    let winref = (*window_agg).winref;

    if winref == 0 {
        // No window clause - means empty OVER ()
        return true;
    }

    // Access the WindowClause from the list
    if (*parse).windowClause.is_null() {
        return true;
    }

    let window_clauses = PgList::<pg_sys::WindowClause>::from_pg((*parse).windowClause);

    // winref is 1-based, but list is 0-indexed
    let window_clause_idx = (winref - 1) as usize;

    if window_clause_idx >= window_clauses.len() {
        return true;
    }

    let window_clause = window_clauses.get_ptr(window_clause_idx).unwrap();

    let has_partition_by = window_has_partition_by(parse, (*window_clause).partitionClause);
    let has_frame_clause = window_has_custom_frame_clause((*window_clause).frameOptions);
    let has_order_by = window_has_order_by(parse, (*window_clause).orderClause);

    !(has_partition_by || has_frame_clause || has_order_by)
}

/// Check if the window function has a custom frame clause
/// (not the default RANGE UNBOUNDED PRECEDING AND CURRENT ROW)
unsafe fn window_has_custom_frame_clause(
    frame_options: i32, // frameOptions is a bitmask containing frame type and bounds
) -> bool {
    const FRAMEOPTION_NONDEFAULT: i32 = 0x00001;
    // Check if there's a non-default frame clause
    frame_options & FRAMEOPTION_NONDEFAULT != 0
}

/// Check if the window function has a PARTITION BY clause
fn window_has_partition_by(parse: *mut pg_sys::Query, partition_clause: *mut pg_sys::List) -> bool {
    if partition_clause.is_null() || parse.is_null() || unsafe { (*parse).targetList.is_null() } {
        return false;
    }

    let partition_list = unsafe { PgList::<pg_sys::Node>::from_pg(partition_clause) };
    !partition_list.is_empty()
}

/// Check if the window function has an ORDER BY clause within the OVER()
fn window_has_order_by(parse: *mut pg_sys::Query, order_clause: *mut pg_sys::List) -> bool {
    if order_clause.is_null() || parse.is_null() || unsafe { (*parse).targetList.is_null() } {
        return false;
    }

    let order_list = unsafe { PgList::<pg_sys::Node>::from_pg(order_clause) };
    !order_list.is_empty()
}

/// Resolve window aggregate FILTER clauses at custom plan creation time
///
/// Converts PostgresExpression filters (serialized at planner hook time) to SearchQueryInput
/// (executable at runtime). This is called at plan_custom_path time when we have access to
/// root (PlannerInfo), allowing us to use extract_quals to properly convert FILTER expressions
/// (same logic as aggregatescan).
///
/// This two-phase approach is necessary because:
/// 1. At planner_hook time: We serialize filters as PostgresExpression (no PlannerInfo yet)
/// 2. At plan_custom_path time: We convert to SearchQueryInput (PlannerInfo available)
pub fn resolve_window_aggregate_filters_at_plan_time(
    window_aggregates: &mut [WindowAggregateInfo],
    paradedb_index: &PgSearchRelation,
    root: *mut pg_sys::PlannerInfo,
    heap_rti: pg_sys::Index,
) {
    for window_agg in window_aggregates.iter_mut() {
        // Convert filters for all aggregates in this targetlist
        for agg_type in window_agg.targetlist.aggregates_mut() {
            // Check if this aggregate has a FILTER
            if !agg_type.has_filter() {
                continue;
            }

            // Try to get the filter
            let filter_opt = agg_type.filter_expr_mut();
            if let Some(filter) = filter_opt {
                // Check if it's a PostgresExpression that needs conversion
                if let SearchQueryInput::PostgresExpression { expr } = filter {
                    let filter_node = expr.node();
                    if !filter_node.is_null() {
                        // Use the same logic as aggregatescan to convert the filter
                        let mut filter_qual_state = QualExtractState::default();
                        if let Some(qual) = extract_quals(
                            &PlannerContext::from_planner(root),
                            heap_rti,
                            filter_node,
                            RestrictInfoType::BaseRelation,
                            paradedb_index,
                            false, // convert_external_to_special_qual
                            &mut filter_qual_state,
                            true, // attempt_pushdown
                        ) {
                            // Replace the PostgresExpression with the converted SearchQueryInput
                            *filter = SearchQueryInput::from(&qual);
                        }
                    }
                }
            }
        }
    }
}

/// Deserialize window aggregate placeholders from the target list at custom plan creation time
///
/// After window functions are replaced with `paradedb.window_agg(json)` placeholders at
/// planner hook time, this function extracts them from the processed target list and
/// deserializes the JSON back into WindowAggregateInfo structures.
///
/// This function:
/// 1. Iterates through target entries in the provided target list (usually processed_tlist)
/// 2. Finds `paradedb.window_agg(json)` placeholder calls
/// 3. Deserializes the JSON to recover the TargetList
/// 4. Creates `WindowAggregateInfo` with the current position as target_entry_index
///
/// Returns: Vec of WindowAggregateInfo, one for each window aggregate in the query
pub fn deserialize_window_agg_placeholders(tlist: *mut pg_sys::List) -> Vec<WindowAggregateInfo> {
    use std::ffi::CStr;

    if tlist.is_null() {
        return Vec::new();
    }
    let window_agg_procid = window_agg_oid();
    if window_agg_procid == pg_sys::InvalidOid {
        return Vec::new();
    }

    let mut window_aggs = Vec::new();
    let target_entries = unsafe { PgList::<pg_sys::TargetEntry>::from_pg(tlist) };
    for (idx, te) in target_entries.iter_ptr().enumerate() {
        let te = unsafe { &*te };
        te.expr.visit(|node| unsafe {
            if let Some(funcexpr) = nodecast!(FuncExpr, node)
                && (*funcexpr).funcid == window_agg_procid
            {
                let args = PgList::<pg_sys::Node>::from_pg((*funcexpr).args);
                if let Some(json_arg) = args.get_ptr(0)
                    && let Some(const_node) = nodecast!(Const, json_arg)
                    && !(*const_node).constisnull
                {
                    let json_varlena = (*const_node).constvalue.cast_mut_ptr::<pg_sys::varlena>();
                    let json_varlena_detoasted = pg_sys::pg_detoast_datum(json_varlena.cast());
                    let json_text = pg_sys::text_to_cstring(json_varlena_detoasted.cast());
                    let json_str = CStr::from_ptr(json_text).to_str().expect("invalid UTF-8");
                    match serde_json::from_str::<TargetList>(json_str) {
                        Ok(targetlist) => window_aggs.push(WindowAggregateInfo {
                            target_entry_index: idx,
                            targetlist,
                        }),
                        Err(e) => pgrx::error!(
                            "Failed to deserialize window aggregate specification: {}. \
                             This is an internal error - the window function replacement may have failed.",
                            e
                        ),
                    }
                }
            }
        });
    }
    window_aggs
}
