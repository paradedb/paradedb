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

use crate::api::SortDirection;
use crate::api::version::Version;
use crate::api::{CTID_FIELD_NAME, FieldName, HashSet, MvccVisibility, OrderByFeature};
use crate::gucs;
use crate::postgres::PgSearchRelation;
use crate::postgres::customscan::CreateUpperPathsHookArgs;
use crate::postgres::customscan::CustomScan;
use crate::postgres::customscan::aggregatescan::aggregate_type::AggregateType;
use crate::postgres::customscan::aggregatescan::filterquery::{FilterQuery, new_filter_query};
use crate::postgres::customscan::aggregatescan::orderby::OrderByClause;
use crate::postgres::customscan::aggregatescan::searchquery::SearchQueryClause;
use crate::postgres::customscan::aggregatescan::targetlist::{TargetList, TargetListEntry};
use crate::postgres::customscan::aggregatescan::{CustomScanBuildError, CustomScanClause};
use crate::postgres::customscan::aggregatescan::{GroupByClause, GroupingColumn};
use crate::postgres::customscan::builders::custom_path::{CustomPathBuilder, restrict_info};
use crate::postgres::customscan::explain::cleanup_json_for_explain;
use crate::postgres::customscan::pullup::SourceContext;
use crate::postgres::node::NodeExt;
use crate::postgres::search_operator_relations;
use crate::postgres::utils::{missing_partial_index_predicate, sort_json_keys};
use crate::query::SearchQueryInput;
use crate::schema::SearchIndexSchema;

use crate::postgres::customscan::limit_offset::LimitOffset;
use anyhow::Result;
use pgrx::PgList;
use pgrx::pg_sys;
use std::sync::Arc;
use tantivy::aggregation::agg_req::Aggregations;
use tantivy::aggregation::agg_req::{Aggregation, AggregationVariants};
use tantivy::aggregation::bucket::{CustomOrder, OrderTarget, TermsAggregation};
use tantivy::aggregation::metric::CountAggregation;

pub trait AggregationKey {
    const NAME: &'static str;
}

pub struct DocCountKey;
impl AggregationKey for DocCountKey {
    const NAME: &'static str = "_doc_count";
}

pub struct GroupedKey;
impl AggregationKey for GroupedKey {
    const NAME: &'static str = "grouped";
}

pub struct FilterSentinelKey;
impl AggregationKey for FilterSentinelKey {
    const NAME: &'static str = "filter_sentinel";
}

/// Identifies which aggregate metric the ORDER BY targets.
///
/// Currently only `Count` is used — non-COUNT aggregates (SUM, AVG, etc.)
/// are rejected by `detect_aggregate_orderby` because Tantivy treats NULL
/// aggregates differently from Postgres (see that function's comments).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum AggregateMetricTarget {
    /// COUNT(*) — uses `OrderTarget::Count`. Cannot produce NULLs,
    /// so the `size=K` and ordering optimizations are safe.
    Count,
}

/// ORDER BY on an aggregate metric for TopK optimization.
/// Allows pushing LIMIT into Tantivy's TermsAggregation.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct AggregateOrderBy {
    pub target: AggregateMetricTarget,
    pub direction: SortDirection,
}

#[derive(Default, Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct AggregateCSClause {
    targetlist: TargetList,
    orderby: OrderByClause,
    limit_offset: Option<LimitOffset>,
    quals: SearchQueryClause,
    indexrelid: pg_sys::Oid,
    index_created_by_version: Option<Version>,
    is_execution_time: bool,
    aggregate_orderby: Option<AggregateOrderBy>,
}

trait CollectNested<Key: AggregationKey> {
    fn iter_leaves(&self) -> Result<impl Iterator<Item = AggregationVariants>>;

    fn collect(
        &self,
        mut aggregations: Aggregations,
        children: Aggregations,
    ) -> Result<Aggregations> {
        let groupings: Vec<_> = self.iter_leaves()?.collect();

        let nested = groupings.into_iter().rfold(children, |sub, leaf| {
            Aggregations::from_iter([(
                GroupedKey::NAME.to_string(),
                Aggregation {
                    agg: leaf,
                    sub_aggregation: sub,
                },
            )])
        });

        aggregations.extend(nested);
        Ok(aggregations)
    }
}

trait CollectFlat<Leaf, Marker> {
    fn iter_leaves(&self) -> Result<impl Iterator<Item = Leaf>>;

    fn collect(
        &self,
        mut aggregations: Aggregations,
        children: Aggregations,
    ) -> Result<Aggregations>
    where
        Leaf: Into<Aggregation>,
    {
        for (idx, leaf) in self.iter_leaves()?.enumerate() {
            // A `pdb.agg()` spec brings sub-aggregations of its own.
            let mut agg: Aggregation = leaf.into();
            agg.sub_aggregation.extend(children.clone());
            aggregations.insert(idx.to_string(), agg);
        }
        Ok(aggregations)
    }
}

pub trait CollectAggregations {
    fn collect(&self) -> Result<Aggregations>;
}

impl CollectAggregations for AggregateCSClause {
    fn collect(&self) -> Result<Aggregations> {
        // Validate that no contradicting visibility settings exist among custom aggregates
        self.visibility();

        // Validate that all fields referenced in custom aggregates exist in the index schema
        if self.indexrelid != pg_sys::InvalidOid {
            let indexrel =
                PgSearchRelation::with_lock(self.indexrelid, pg_sys::AccessShareLock as _);
            if let Ok(schema) = SearchIndexSchema::open(&indexrel) {
                for agg in self.aggregates() {
                    if let Err(e) = agg.validate_fields(&schema) {
                        pgrx::error!("{}", e);
                    }
                }
            }
        }

        let agg = if !self.has_groupby() {
            let metrics =
                <Self as CollectFlat<AggregateType, MetricsWithoutGroupBy>>::iter_leaves(self)?;
            let filters =
                <Self as CollectFlat<Option<FilterQuery>, FiltersWithoutGroupBy>>::iter_leaves(
                    self,
                )?;

            let mut aggs = filters
                .zip(metrics)
                .enumerate()
                .map(|(idx, (filter, metric))| {
                    let metric_agg: Aggregation = metric.into();

                    let agg = match filter {
                        Some(filter) => Aggregation {
                            agg: filter.into(),
                            sub_aggregation: Aggregations::from_iter([(0.to_string(), metric_agg)]),
                        },
                        None => metric_agg,
                    };

                    (idx.to_string(), agg)
                })
                .collect::<Aggregations>();

            if gucs::add_doc_count_to_aggs() {
                aggs.insert(
                    DocCountKey::NAME.to_string(),
                    Aggregation {
                        agg: AggregationVariants::Count(CountAggregation {
                            field: CTID_FIELD_NAME.to_string(),
                            missing: None,
                        }),
                        sub_aggregation: Default::default(),
                    },
                );
            }

            aggs
        } else {
            let metrics = <Self as CollectFlat<AggregateType, MetricsWithGroupBy>>::collect(
                self,
                Default::default(),
                Default::default(),
            )?;
            let term_aggs =
                <Self as CollectNested<GroupedKey>>::collect(self, Default::default(), metrics)?;

            if self.has_filter() {
                let metrics =
                    <Self as CollectFlat<AggregateType, MetricsWithoutGroupBy>>::iter_leaves(self)?;
                let filters =
                    <Self as CollectFlat<FilterQuery, FiltersWithGroupBy>>::iter_leaves(self)?;

                let mut aggs = filters
                    .zip(metrics)
                    .enumerate()
                    .map(|(idx, (filter, metric))| {
                        let metric_agg = Aggregations::from_iter([(
                            0.to_string(),
                            Aggregation {
                                agg: metric.into(),
                                sub_aggregation: Default::default(),
                            },
                        )]);
                        let sub_agg = <Self as CollectNested<GroupedKey>>::collect(
                            self,
                            Default::default(),
                            metric_agg,
                        )
                        .expect("should be able to collect nested aggregations");
                        let filter_agg = Aggregation {
                            agg: filter.into(),
                            sub_aggregation: sub_agg,
                        };
                        (idx.to_string(), filter_agg)
                    })
                    .collect::<Aggregations>();

                aggs.insert(
                    FilterSentinelKey::NAME.to_string(),
                    Aggregation {
                        agg: new_filter_query(&self.quals.query(), self.indexrelid)?.into(),
                        sub_aggregation: term_aggs,
                    },
                );

                aggs
            } else {
                term_aggs
            }
        };

        Ok(agg)
    }
}

impl AggregateCSClause {
    pub fn aggregates(&self) -> impl Iterator<Item = &AggregateType> {
        self.targetlist.aggregates()
    }

    pub fn aggregates_mut(&mut self) -> impl Iterator<Item = &mut AggregateType> {
        self.targetlist.aggregates_mut()
    }

    pub fn can_use_doc_count(&self, agg: &AggregateType) -> bool {
        self.has_groupby() && !self.has_filter() && agg.can_use_doc_count()
    }

    pub fn entries(&self) -> impl Iterator<Item = &TargetListEntry> {
        self.targetlist.entries()
    }

    pub fn groupby(&self) -> &GroupByClause {
        self.targetlist.groupby()
    }

    pub fn grouping_columns(&self) -> Vec<GroupingColumn> {
        self.targetlist.grouping_columns()
    }

    pub fn has_filter(&self) -> bool {
        self.targetlist
            .aggregates()
            .any(|agg| agg.filter_expr().is_some())
    }

    pub fn has_orderby(&self) -> bool {
        self.orderby.has_orderby()
    }

    pub fn has_groupby(&self) -> bool {
        !self.targetlist.grouping_columns().is_empty()
    }

    /// The statically-known `LIMIT + OFFSET`, or `None` when there is no LIMIT or
    /// its value is parameterized.
    pub fn static_fetch(&self) -> Option<usize> {
        self.limit_offset.as_ref().and_then(|lo| lo.static_fetch())
    }

    pub fn index_created_by_version(&self) -> Option<Version> {
        self.index_created_by_version
    }

    /// The query-level visibility setting for this aggregate scan.
    /// Also validates that there are no contradicting settings among custom aggregates.
    pub fn visibility(&self) -> MvccVisibility {
        AggregateType::resolve_visibility(self.aggregates())
    }

    /// True when this clause is a single doc-count aggregate with no GROUP BY,
    /// FILTER, or ORDER BY: the shape answerable by `Weight::count` alone.
    /// Matches `COUNT(*)` and pdb.agg value_count over the internal ctid field,
    /// which is present exactly once per doc.
    pub fn is_bare_doc_count(&self) -> bool {
        if self.has_groupby() || self.has_filter() || self.orderby.has_orderby() {
            return false;
        }
        let mut aggregates = self.aggregates();
        let (Some(aggregate), None) = (aggregates.next(), aggregates.next()) else {
            return false;
        };
        match aggregate {
            AggregateType::CountAny { filter: None, .. } => true,
            AggregateType::Custom {
                agg_json,
                filter: None,
                ..
            } => Self::is_doc_count_json(agg_json),
            _ => false,
        }
    }

    /// True for `{"value_count": {"field": "ctid"}}`, whose value count is
    /// equivalent to the document count.
    fn is_doc_count_json(agg_json: &serde_json::Value) -> bool {
        let Some(aggs) = agg_json.as_object() else {
            return false;
        };
        if aggs.len() != 1 {
            return false;
        }
        let Some(value_count) = aggs.get("value_count").and_then(|v| v.as_object()) else {
            return false;
        };
        let Some(field) = value_count.get("field").and_then(|f| f.as_str()) else {
            return false;
        };
        if value_count
            .iter()
            .any(|(k, v)| k != "field" && !v.is_null())
        {
            return false;
        }
        field == CTID_FIELD_NAME
    }

    pub fn planner_should_replace_aggrefs(&self) -> bool {
        self.targetlist.grouping_columns().is_empty()
            && self.orderby.orderby_info().is_empty()
            && !self.orderby.has_orderby()
    }

    pub fn query(&self) -> Arc<SearchQueryInput> {
        self.quals.query()
    }

    pub fn query_mut(&mut self) -> &mut SearchQueryInput {
        self.quals.query_mut()
    }

    /// Pushes the FILTER that every aggregate shares into the search query, as
    /// if it were written in `WHERE`. The aggregates see the same rows either
    /// way, and the index intersects the two, where a filter aggregation tests
    /// every row the search matches.
    ///
    /// A `GROUP BY` keeps its FILTERs: a group none of whose rows pass still
    /// has to be returned.
    fn push_shared_filter_into_query(&mut self) {
        if self.has_groupby() {
            return;
        }
        let shared = {
            let mut filters = self.aggregates().map(AggregateType::filter_expr);
            let Some(Some(shared)) = filters.next() else {
                return;
            };
            if !filters.all(|filter| filter.as_ref() == Some(&shared)) {
                return;
            }
            shared
        };
        // Evaluated on the heap for every row it is given: the index has
        // nothing to intersect.
        if shared.has_heap_filters() {
            return;
        }
        for aggregate in self.aggregates_mut() {
            aggregate.remove_filter();
        }
        // Like a security qual, the clause filters and adds no score.
        let filter = SearchQueryInput::ConstScore {
            query: Box::new(Arc::unwrap_or_clone(shared)),
            score: 0.0,
        };
        let search = std::mem::take(self.quals.query_mut());
        *self.quals.query_mut() = match search {
            SearchQueryInput::All => filter,
            search => SearchQueryInput::Boolean {
                must: vec![search, filter],
                should: Vec::new(),
                must_not: Vec::new(),
                minimum_should_match: None,
            },
        };
    }

    pub fn visit_queries(&self, f: &mut impl FnMut(&SearchQueryInput)) {
        f(&self.query());
        for agg in self.targetlist.aggregates() {
            if let Some(filter) = agg.filter_expr() {
                f(&filter);
            }
        }
    }

    pub fn set_is_execution_time(&mut self) {
        self.is_execution_time = true;
    }

    /// Returns set of field names where the sentinel should use MIN values
    /// (i.e., NULLs should sort FIRST in the final output)
    ///
    /// We need a MIN sentinel (treating NULL as -Infinity) when:
    /// 1. Sort is ASC and we want NULLs FIRST (-Infinity < any value).
    /// 2. Sort is DESC and we want NULLs LAST (any value > -Infinity, so -Infinity comes last in DESC).
    ///
    /// Conversely, we use a MAX sentinel (treating NULL as +Infinity) when:
    /// 1. Sort is ASC and we want NULLs LAST (any value < +Infinity).
    /// 2. Sort is DESC and we want NULLs FIRST (+Infinity > any value, so +Infinity comes first in DESC).
    pub fn use_min_sentinel_fields(&self) -> HashSet<String> {
        use crate::api::{OrderByFeature, SortDirection};
        self.orderby
            .orderby_info()
            .iter()
            .filter(|info| match info.direction {
                SortDirection::AscNullsFirst | SortDirection::DescNullsLast => true,
                SortDirection::AscNullsLast | SortDirection::DescNullsFirst => false,
            })
            .filter_map(|info| match &info.feature {
                OrderByFeature::Field { name, .. } => Some(name.to_string()),
                OrderByFeature::Score { .. }
                | OrderByFeature::ScoreSum { .. }
                | OrderByFeature::Var { .. }
                | OrderByFeature::NullTest { .. }
                | OrderByFeature::VectorDistance { .. } => None,
            })
            .collect()
    }
}

impl CustomScanClause for AggregateCSClause {
    type Args = CreateUpperPathsHookArgs;

    fn add_to_custom_path<CS: CustomScan<Args = Self::Args>>(
        &self,
        builder: CustomPathBuilder<CS>,
    ) -> CustomPathBuilder<CS> {
        let mut builder = self.targetlist.add_to_custom_path(builder);
        builder = self.orderby.add_to_custom_path(builder);
        builder = self.limit_offset.add_to_custom_path(builder);
        builder = self.quals.add_to_custom_path(builder);
        builder
    }

    fn explain_output(&self) -> Box<dyn Iterator<Item = (String, String)>> {
        let aggregate =
            CollectAggregations::collect(self).expect("should be able to collect aggregations");

        let aggregate_types = std::iter::once((
            String::from("Applies to Aggregates"),
            self.targetlist
                .aggregates()
                .map(|agg| agg.clone().to_string())
                .collect::<Vec<_>>()
                .join(", "),
        ));

        let aggregate_json = {
            let mut aggregate_json =
                serde_json::to_value(&aggregate).expect("should be able to serialize aggregations");
            cleanup_json_for_explain(&mut aggregate_json);
            sort_json_keys(&mut aggregate_json);
            std::iter::once((
                String::from("Aggregate Definition"),
                serde_json::to_string(&aggregate_json)
                    .expect("should be able to serialize aggregations"),
            ))
        };

        let topk_output: Vec<(String, String)> = if let (true, Some(agg_order)) =
            (self.limit_offset.is_some(), &self.aggregate_orderby)
        {
            let dir = match agg_order.direction {
                SortDirection::DescNullsFirst | SortDirection::DescNullsLast => "DESC",
                _ => "ASC",
            };
            vec![(String::from("TopK Order"), format!("COUNT(*) {}", dir))]
        } else {
            vec![]
        };

        Box::new(
            aggregate_types
                .chain(self.groupby().explain_output())
                .chain(self.limit_offset.explain_output())
                .chain(topk_output)
                .chain(aggregate_json),
        )
    }

    fn from_pg(args: &Self::Args, context: &SourceContext) -> Result<Self, CustomScanBuildError> {
        let index = context
            .indexrel
            .as_ref()
            .expect("should always have an index here");
        // A query that doesn't imply a partial index's predicate can't use this
        // index at all, whatever the targetlist holds, so this decides before the
        // clauses below report a narrower reason for the same decline.
        let (restrict_info, _) = restrict_info(args.input_rel());
        if missing_partial_index_predicate(index.rd_indpred, &restrict_info) {
            return Err("query does not imply the partial index predicate".into());
        }

        let targetlist = TargetList::from_pg(args, context)?;
        // OrderBy is optional - if we can't extract it but there IS a sort clause,
        // use unpushable() to remember that ordering exists
        let orderby = match OrderByClause::from_pg(args, context) {
            Ok(o) => o,
            Err(_) => {
                let has_sort_clause = unsafe {
                    !args.root().parse.is_null() && !(*args.root().parse).sortClause.is_null()
                };
                if has_sort_clause {
                    OrderByClause::unpushable()
                } else {
                    OrderByClause::default()
                }
            }
        };
        // `None` without a LIMIT, or when a DISTINCT or window stage above the
        // grouping needs every bucket.
        let limit_offset = args.grouping_limit_offset();
        let quals = SearchQueryClause::from_pg(args, context)?;

        // The planner can simplify the operator out of the quals, so the query as written counts too.
        if !gucs::enable_custom_scan_without_operator()
            && !quals.uses_our_operator()
            && !targetlist.uses_our_operator()
            && !unsafe { search_operator_relations::applies_to(args.root, context.heap_rti) }
        {
            return Err(CustomScanBuildError::NotInteresting);
        }

        // Detect ORDER BY on aggregate for TopK optimization
        let aggregate_orderby = if orderby.has_orderby() && orderby.orderby_info().is_empty() {
            unsafe { detect_aggregate_orderby(args, &targetlist) }
        } else {
            None
        };

        let mut clause = Self {
            targetlist,
            orderby,
            limit_offset,
            quals,
            indexrelid: index.oid(),
            index_created_by_version: index.created_by_version(),
            is_execution_time: false,
            aggregate_orderby,
        };
        if gucs::enable_aggregate_filter_pushdown() {
            clause.push_shared_filter_into_query();
        }
        Ok(clause)
    }
}

/// Returns true when the query has ORDER BY with an aggregate among its keys
/// + LIMIT. These queries are routed to DataFusion instead of Tantivy because:
/// - Tantivy's max_buckets (65000) silently drops groups beyond that limit,
///   which could exclude groups that belong in the top-K.
/// - DataFusion has no bucket cap and provides native TopK via SortExec(fetch=K),
///   over the whole key list.
///
/// This is a lightweight parse-tree check used before building the full
/// AggregateCSClause — it only looks at the sort clause structure.
pub unsafe fn has_aggregate_orderby_with_limit(args: &CreateUpperPathsHookArgs) -> bool {
    let parse = args.root().parse;
    if parse.is_null() || (*parse).sortClause.is_null() || (*parse).groupClause.is_null() {
        return false;
    }
    // Must have a plain count LIMIT for TopK to matter
    if (*parse).limitCount.is_null()
        || (*parse).limitOption == pg_sys::LimitOption::LIMIT_OPTION_WITH_TIES
    {
        return false;
    }
    let sort_clauses = PgList::<pg_sys::SortGroupClause>::from_pg((*parse).sortClause);
    sort_clauses.iter_ptr().any(|sort_clause_ptr| {
        let sort_expr = pg_sys::get_sortgroupclause_expr(sort_clause_ptr, (*parse).targetList);
        // The sort expression must BE an aggregate — not merely contain one.
        sort_expr
            .find_single_node::<pg_sys::Aggref>()
            .is_some_and(|aggref| aggref as *mut pg_sys::Node == sort_expr)
    })
}

/// Detects ORDER BY on aggregate metrics (e.g., ORDER BY COUNT(*) DESC)
/// for TopK optimization in TermsAggregation.
///
/// Returns `Some(AggregateOrderBy)` when the sort clause targets a single aggregate
/// that can be pushed down to Tantivy's TermsAggregation ordering.
unsafe fn detect_aggregate_orderby(
    args: &CreateUpperPathsHookArgs,
    targetlist: &TargetList,
) -> Option<AggregateOrderBy> {
    let parse = args.root().parse;
    if parse.is_null() || (*parse).sortClause.is_null() || (*parse).groupClause.is_null() {
        return None;
    }

    // Only support single sort clause for TopK
    let sort_clauses = PgList::<pg_sys::SortGroupClause>::from_pg((*parse).sortClause);
    if sort_clauses.len() != 1 {
        return None;
    }

    // Don't support TopK with aggregate filters (different tree structure)
    if targetlist.aggregates().any(|agg| agg.has_filter()) {
        return None;
    }

    let sort_clause_ptr = sort_clauses.get_ptr(0)?;
    let sort_expr = pg_sys::get_sortgroupclause_expr(sort_clause_ptr, (*parse).targetList);

    // The sort expression must BE an aggregate — not merely contain one.
    // e.g. ORDER BY COUNT(*) DESC is safe, but ORDER BY ABS(SUM(score)) DESC
    // is not: ABS() breaks monotonicity, so Tantivy's ordering wouldn't match.
    let aggref = sort_expr.find_single_node::<pg_sys::Aggref>()?;
    if aggref as *mut pg_sys::Node != sort_expr {
        return None;
    }

    // Determine sort direction; bail out if the operator is unrecognized
    // so we fall back to the un-optimized path rather than risk wrong results.
    let direction =
        SortDirection::from_sort_op((*sort_clause_ptr).sortop, (*sort_clause_ptr).nulls_first)?;

    // Find matching position in output_rel target using structural equality
    let reltarget = args.output_rel().reltarget;
    if reltarget.is_null() {
        return None;
    }
    let target_exprs = PgList::<pg_sys::Expr>::from_pg((*reltarget).exprs);

    let mut match_pos = None;
    for (pos, target_expr) in target_exprs.iter_ptr().enumerate() {
        if pg_sys::equal(
            sort_expr as *const core::ffi::c_void,
            target_expr as *const core::ffi::c_void,
        ) {
            match_pos = Some(pos);
            break;
        }
    }

    let pos = match_pos?;

    // Check if this position is an Aggregate in our TargetList
    let entry = targetlist.entries().nth(pos)?;
    let agg = match entry {
        TargetListEntry::Aggregate(agg) => agg,
        _ => return None,
    };

    // Only COUNT(*) is safe for TopK ordering pushdown. Non-COUNT
    // aggregates (SUM, AVG, MIN, MAX) can produce NULL when all values
    // in a group are NULL. Tantivy treats NULL sums as 0 / omits them,
    // which differs from Postgres's NULL semantics. This causes groups
    // to be mis-ordered or pruned, so we bail out for non-COUNT targets.
    // `COUNT(group_key)` reads 0 on the NULL bucket, but Tantivy ranks
    // that bucket by its `doc_count`.
    if matches!(agg, AggregateType::CountAny { .. }) {
        return Some(AggregateOrderBy {
            target: AggregateMetricTarget::Count,
            direction,
        });
    }

    None
}

impl CollectNested<GroupedKey> for AggregateCSClause {
    fn iter_leaves(&self) -> Result<impl Iterator<Item = AggregationVariants>> {
        let orderby_info = self.orderby.orderby_info();
        let grouping_columns = self.targetlist.grouping_columns();

        let max_buckets = gucs::max_term_agg_buckets() as u32;

        // `size` controls how many buckets the final merge returns.
        // `segment_size` controls per-segment collection. We always keep
        // segment_size = max_buckets so every segment contributes accurate
        // counts — setting segment_size = K causes per-segment approximation
        // errors where groups distributed across segments get undercounted.
        //
        // With segment_size = max_buckets, correctness is the same as the
        // non-TopK path: exact counts as long as distinct groups ≤ max_buckets.
        // The only optimization is `size = K` limiting the merged output.
        // Postgres still adds Sort + Limit above us for final ordering.
        let size = {
            // We can use LIMIT-based size optimization when:
            // 1. There's exactly one grouping column (multiple columns need all combinations)
            // 2. Either no ORDER BY, or ORDER BY targets COUNT (the only safe aggregate
            //    for TopK — see detect_aggregate_orderby for why non-COUNT is excluded)
            // 3. The LIMIT is statically known — parameterized LIMIT can't be
            //    folded into bucket size at planning time.
            let can_limit_buckets = grouping_columns.len() == 1
                && (!self.orderby.has_orderby() || self.aggregate_orderby.is_some());

            if can_limit_buckets {
                if let Some(fetch) = self.limit_offset.as_ref().and_then(|lo| lo.static_fetch()) {
                    (fetch as u32).min(max_buckets)
                } else {
                    max_buckets
                }
            } else {
                max_buckets
            }
        };

        // Only apply aggregate ordering for single grouping column
        let aggregate_orderby = if grouping_columns.len() == 1 {
            self.aggregate_orderby.clone()
        } else {
            None
        };

        Ok(grouping_columns.into_iter().map(move |column| {
            let orderby = orderby_info.iter().find(|info| {
                if let OrderByFeature::Field {
                    name: field_name, ..
                } = &info.feature
                {
                    field_name == &FieldName::from(column.field_name.clone())
                } else {
                    false
                }
            });

            let mut terms_agg = TermsAggregation {
                field: column.field_name.clone(),
                size: Some(size),
                // Always collect all buckets per segment for accurate counts.
                // Only the final merge output is limited to `size`.
                segment_size: Some(max_buckets),
                ..Default::default()
            };

            if let Some(ref agg_order) = aggregate_orderby {
                // Only COUNT-based ordering is pushed down (detect_aggregate_orderby
                // rejects non-COUNT targets due to Tantivy/Postgres NULL semantics mismatch).
                terms_agg.order = Some(CustomOrder {
                    target: OrderTarget::Count,
                    order: agg_order.direction.into(),
                });
            } else if let Some(orderby) = orderby {
                terms_agg.order = Some(CustomOrder {
                    target: OrderTarget::Key,
                    order: orderby.direction.into(),
                });
            }

            AggregationVariants::Terms(terms_agg)
        }))
    }
}

pub struct MetricsWithGroupBy;
pub struct MetricsWithoutGroupBy;
pub struct FiltersWithGroupBy;
pub struct FiltersWithoutGroupBy;

impl CollectFlat<AggregateType, MetricsWithoutGroupBy> for AggregateCSClause {
    fn iter_leaves(&self) -> Result<impl Iterator<Item = AggregateType>> {
        Ok(self.targetlist.aggregates().cloned())
    }
}

impl CollectFlat<AggregateType, MetricsWithGroupBy> for AggregateCSClause {
    fn iter_leaves(&self) -> Result<impl Iterator<Item = AggregateType>> {
        Ok(self.targetlist.aggregates().filter_map(|agg| {
            if !agg.can_use_doc_count() {
                Some(agg.clone())
            } else {
                None
            }
        }))
    }
}

impl CollectFlat<Option<FilterQuery>, FiltersWithoutGroupBy> for AggregateCSClause {
    fn iter_leaves(&self) -> Result<impl Iterator<Item = Option<FilterQuery>>> {
        Ok(self.targetlist.aggregates().map(|agg| {
            agg.filter_expr()
                .as_ref()
                .map(|q| new_filter_query(q, agg.indexrelid()).expect("filter query"))
        }))
    }
}

impl CollectFlat<FilterQuery, FiltersWithGroupBy> for AggregateCSClause {
    fn iter_leaves(&self) -> Result<impl Iterator<Item = FilterQuery>> {
        Ok(self.targetlist.aggregates().map(|agg| {
            let query = match agg.filter_expr() {
                Some(q) => q.clone(),
                None => Arc::new(SearchQueryInput::All),
            };
            new_filter_query(&query, agg.indexrelid()).expect("filter query")
        }))
    }
}
