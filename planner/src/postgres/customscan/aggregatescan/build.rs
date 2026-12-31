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
use crate::api::{AggVisibility, CTID_FIELD_NAME, CountLimit, HashSet, MvccVisibility};
use crate::gucs;
use crate::nodecast;
use crate::postgres::PgSearchRelation;
use crate::postgres::customscan::CreateUpperPathsHookArgs;
use crate::postgres::customscan::CustomScan;
use crate::postgres::customscan::aggregatescan::aggregate_type::AggregateType;
use crate::postgres::customscan::aggregatescan::filterquery::{FilterQuery, new_filter_query};
use crate::postgres::customscan::aggregatescan::orderby::OrderByClause;
use crate::postgres::customscan::aggregatescan::searchquery::SearchQueryClause;
use crate::postgres::customscan::aggregatescan::targetlist::{ExtractedTantivyTarget, TargetList};
use crate::postgres::customscan::aggregatescan::{CustomScanBuildError, CustomScanClause};
use crate::postgres::customscan::aggregatescan::{GroupByClause, GroupingColumn};
use crate::postgres::customscan::builders::custom_path::{CustomPathBuilder, restrict_info};
use crate::postgres::customscan::explain::cleanup_json_for_explain;
use crate::postgres::customscan::explainer::Explainer;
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
use tantivy::aggregation::Key;
use tantivy::aggregation::agg_req::Aggregations;
use tantivy::aggregation::agg_req::{Aggregation, AggregationVariants};
use tantivy::aggregation::bucket::{CustomOrder, Order, OrderTarget, TermsAggregation};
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
    #[serde(default)]
    pub(crate) check_group_count: bool,
    #[serde(default)]
    pub(crate) text_key_prefix: Option<TextKeyPrefix>,
}

#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub(crate) struct TextKeyPrefix {
    pub has_sums: bool,
}

fn nest_groups(
    terms: impl DoubleEndedIterator<Item = TermsAggregation>,
    children: Aggregations,
) -> Aggregations {
    terms.rfold(children, |sub_aggregation, term| {
        Aggregations::from_iter([(
            GroupedKey::NAME.to_string(),
            Aggregation {
                agg: AggregationVariants::Terms(term),
                sub_aggregation,
            },
        )])
    })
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
        self.validate_visibility();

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
            let has_filter = self.has_filter();
            let terms = self.grouping_terms(has_filter);

            if has_filter {
                let filter_metrics =
                    <Self as CollectFlat<AggregateType, MetricsWithoutGroupBy>>::iter_leaves(self)?;
                let filters =
                    <Self as CollectFlat<FilterQuery, FiltersWithGroupBy>>::iter_leaves(self)?;

                let mut aggs = filters
                    .zip(filter_metrics)
                    .enumerate()
                    .map(|(idx, (filter, metric))| {
                        let metric_agg = Aggregations::from_iter([(
                            0.to_string(),
                            Aggregation {
                                agg: metric.into(),
                                sub_aggregation: Default::default(),
                            },
                        )]);
                        let filter_agg = Aggregation {
                            agg: filter.into(),
                            sub_aggregation: nest_groups(terms.iter().cloned(), metric_agg),
                        };
                        (idx.to_string(), filter_agg)
                    })
                    .collect::<Aggregations>();

                aggs.insert(
                    FilterSentinelKey::NAME.to_string(),
                    Aggregation {
                        agg: new_filter_query(&self.quals.query(), self.indexrelid)?.into(),
                        sub_aggregation: nest_groups(terms.into_iter(), metrics),
                    },
                );

                aggs
            } else {
                nest_groups(terms.into_iter(), metrics)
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

    fn bucket_fetch(&self, grouping_columns: usize) -> Option<usize> {
        if grouping_columns == 1
            && (!self.orderby.has_orderby() || self.aggregate_orderby.is_some())
        {
            self.static_fetch()
        } else {
            None
        }
    }

    pub fn uses_text_key_prefix(&self) -> bool {
        self.text_key_prefix.is_some()
    }

    fn guard_grouping_limit(
        &mut self,
        context: &SourceContext,
        has_paradedb_agg: bool,
        args: &CreateUpperPathsHookArgs,
        raw_scan_tlist: &PgList<pg_sys::TargetEntry>,
    ) {
        if self.orderby.has_pushed_orders() || self.limit_offset.is_none() {
            return;
        }
        let columns = self.grouping_columns();
        let has_target_srfs =
            unsafe { args.root().parse.as_ref() }.is_some_and(|query| query.hasTargetSRFs);
        let needs_guard = has_paradedb_agg || has_target_srfs;
        if self.bucket_fetch(columns.len()).is_none() {
            if needs_guard {
                self.limit_offset = None;
            }
            return;
        }
        self.check_group_count = needs_guard;
        if !has_target_srfs
            && !self.has_orderby()
            && !self.has_filter()
            && let Some(schema) = context.schema()
            && let Some((field, data)) = schema.search_field_with_data(&columns[0].field_name)
            && field.is_text()
            && !data.is_array
        {
            self.check_group_count = true;
            if field.is_raw_sortable() && unsafe { groups_by_text_column(args) } {
                self.text_key_prefix =
                    self.prefix_metrics(&schema, &columns[0].field_name, raw_scan_tlist);
            }
        }
    }

    fn prefix_metrics(
        &self,
        schema: &SearchIndexSchema,
        key: &str,
        raw_scan_tlist: &PgList<pg_sys::TargetEntry>,
    ) -> Option<TextKeyPrefix> {
        let mut has_sums = false;
        let group = raw_scan_tlist.get_ptr(0)?;
        for (idx, agg) in self.aggregates().enumerate() {
            let entry = raw_scan_tlist.get_ptr(idx + 1)?;
            let aggref = unsafe { &*nodecast!(Aggref, (*entry).expr)? };
            if !aggref.aggorder.is_null() || !aggref.aggdirectargs.is_null() || aggref.aggvariadic {
                return None;
            }
            // AggregateType retains the resolved field, not casts on its original argument.
            let input = if matches!(agg, AggregateType::Custom { .. }) {
                None
            } else {
                unsafe {
                    if aggref.aggstar && agg.can_use_doc_count() {
                        continue;
                    }
                    let args = PgList::<pg_sys::TargetEntry>::from_pg(aggref.args);
                    let expr = (*args.get_ptr(0)?).expr;
                    if agg.can_use_doc_count() && pg_sys::equal(expr.cast(), (*group).expr.cast()) {
                        continue;
                    }
                    Some(&*nodecast!(Var, expr)?)
                }
            };
            let (field, sum) = match agg {
                AggregateType::Count {
                    field,
                    missing: None,
                    group_key: None,
                    ..
                }
                | AggregateType::Min {
                    field,
                    missing: None,
                    ..
                }
                | AggregateType::Max {
                    field,
                    missing: None,
                    ..
                } => (field.as_str(), false),
                AggregateType::Sum {
                    field,
                    missing: None,
                    ..
                } => (field.as_str(), true),
                AggregateType::Custom { agg_json, .. } => {
                    let spec = agg_json.as_object().filter(|spec| spec.len() == 1)?;
                    let (metric, args) = spec.iter().next()?;
                    let args = args.as_object().filter(|args| args.len() == 1)?;
                    let field = args.get("field")?.as_str()?;
                    match metric.as_str() {
                        "value_count" if field == key => continue,
                        "min" | "max" => (field, false),
                        "sum" => (field, true),
                        _ => return None,
                    }
                }
                _ => return None,
            };
            let (column, data) = schema.search_field_with_data(field)?;
            let attno = data.source.heap_attno()? + 1;
            let oid = column.field_type().typeoid().value();
            if data.is_array
                || !matches!(oid, pg_sys::INT2OID | pg_sys::INT4OID)
                || input.is_some_and(|var| {
                    var.vartype != oid || usize::try_from(var.varattno).ok() != Some(attno)
                })
            {
                return None;
            }
            has_sums |= sum;
        }
        Some(TextKeyPrefix { has_sums })
    }

    pub fn index_created_by_version(&self) -> Option<Version> {
        self.index_created_by_version
    }

    fn pdb_agg_calls(&self) -> impl Iterator<Item = (&serde_json::Value, &AggVisibility)> {
        self.aggregates().filter_map(AggregateType::pdb_agg_call)
    }

    /// Errors if the visibility settings known when the query is planned contradict
    /// each other. One given as a query parameter is compared when the query runs.
    fn validate_visibility(&self) {
        AggVisibility::shared_when_planned(self.pdb_agg_calls().map(|(_, setting)| setting));
    }

    /// The query-level visibility setting of one execution, with a setting given
    /// as a query parameter read from `estate`.
    /// Also validates that there are no contradicting settings.
    pub fn visibility_at_execution(&self, estate: *mut pg_sys::EState) -> MvccVisibility {
        AggVisibility::shared_at_execution(self.pdb_agg_calls(), estate)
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

    pub fn query(&self) -> Arc<SearchQueryInput> {
        self.quals.query()
    }

    pub fn query_mut(&mut self) -> &mut SearchQueryInput {
        self.quals.query_mut()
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
        self.orderby
            .pushed_orders()
            .iter()
            .filter(|order| match order.direction {
                SortDirection::AscNullsFirst | SortDirection::DescNullsLast => true,
                SortDirection::AscNullsLast | SortDirection::DescNullsFirst => false,
            })
            .map(|order| order.field_name.clone())
            .collect()
    }

    /// Build this clause and also return the raw `custom_scan_tlist` (`[group_exprs..., aggrefs...]`)
    /// for PostgreSQL's `set_customscan_references` and `ExecProject`.
    pub fn build_with_scan_tlist<CS: CustomScan<Args = CreateUpperPathsHookArgs>>(
        builder: CustomPathBuilder<CS>,
        context: &SourceContext,
        has_paradedb_agg: bool,
    ) -> Result<(CustomPathBuilder<CS>, Self, PgList<pg_sys::TargetEntry>), CustomScanBuildError>
    {
        let (mut clause, raw_scan_tlist) = Self::from_pg_with_scan_tlist(builder.args(), context)?;
        clause.guard_grouping_limit(context, has_paradedb_agg, builder.args(), &raw_scan_tlist);
        let builder = clause.add_to_custom_path(builder);
        Ok((builder, clause, raw_scan_tlist))
    }

    pub fn from_pg_with_scan_tlist(
        args: &CreateUpperPathsHookArgs,
        context: &SourceContext,
    ) -> Result<(Self, PgList<pg_sys::TargetEntry>), CustomScanBuildError> {
        let index = context
            .indexrel
            .as_ref()
            .expect("should always have an index here");
        // A query that doesn't imply a partial index's predicate can't use this
        // index at all, whatever the targetlist holds, so this decides before the
        // clauses below report a narrower reason for the same decline.
        let (restrict_info, _) = restrict_info(args.input_rel());
        if missing_partial_index_predicate(index.rd_indpred, context.heap_rti, &restrict_info) {
            return Err(CustomScanBuildError::PartialIndex(index.clone()));
        }

        let extracted_target = ExtractedTantivyTarget::from_pg(args, context)?;
        let orderby = OrderByClause::from_groupby(args, extracted_target.targetlist().groupby());
        // `None` without a LIMIT, or when a DISTINCT or window stage above the
        // grouping needs every bucket.
        let limit_offset = args.grouping_limit_offset();
        let quals = SearchQueryClause::from_pg(args, context)?;

        // The planner can simplify the operator out of the quals, so the query as written counts too.
        if !gucs::enable_custom_scan_without_operator()
            && !quals.uses_our_operator()
            && !extracted_target.targetlist().uses_our_operator()
            && !unsafe { search_operator_relations::applies_to(args.root, context.heap_rti) }
        {
            return Err(CustomScanBuildError::NotInteresting);
        }

        let targetlist = extracted_target.targetlist();
        if !targetlist.grouping_columns().is_empty()
            && targetlist
                .aggregates()
                .any(|aggregate| aggregate.count_limit().is_some())
        {
            return Err(CustomScanBuildError::Fixable(
                CountLimit::WITH_GROUP_BY.into(),
            ));
        }

        // Detect ORDER BY on aggregate for TopK optimization
        let aggregate_orderby = if orderby.has_orderby() && !orderby.has_pushed_orders() {
            unsafe {
                detect_aggregate_orderby(
                    args,
                    extracted_target.targetlist(),
                    extracted_target.aggrefs(),
                )
            }
        } else {
            None
        };

        let (targetlist, raw_scan_tlist) = unsafe { extracted_target.into_parts() };

        Ok((
            Self {
                targetlist,
                orderby,
                limit_offset,
                quals,
                indexrelid: index.oid(),
                index_created_by_version: index.created_by_version(),
                is_execution_time: false,
                aggregate_orderby,
                check_group_count: false,
                text_key_prefix: None,
            },
            raw_scan_tlist,
        ))
    }

    fn add_to_custom_path<CS: CustomScan<Args = CreateUpperPathsHookArgs>>(
        &self,
        builder: CustomPathBuilder<CS>,
    ) -> CustomPathBuilder<CS> {
        let builder = self.orderby.add_to_custom_path(builder);
        let builder = self.limit_offset.add_to_custom_path(builder);
        self.quals.add_to_custom_path(builder)
    }

    pub fn add_to_explainer(&self, explainer: &mut Explainer) {
        for (key, value) in self.explain_output() {
            explainer.add_text(&format!("  {}", key), &value);
        }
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
    aggrefs: &[*mut pg_sys::Aggref],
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

    // Match the sort Aggref against the deduplicated raw aggregates.
    let pos = aggrefs
        .iter()
        .position(|known| pg_sys::equal(sort_expr.cast(), (*known).cast()))?;
    let agg = targetlist.aggregates().nth(pos)?;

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

unsafe fn groups_by_text_column(args: &CreateUpperPathsHookArgs) -> bool {
    if !args.is_single_grouping_column() {
        return false;
    }
    let query = &*args.root().parse;
    let groups = PgList::<pg_sys::SortGroupClause>::from_pg(query.groupClause);
    let group = groups.get_ptr(0).expect("single grouping column");
    let expr = pg_sys::get_sortgroupclause_expr(group, query.targetList);
    (*group).eqop.to_u32() == pg_sys::TextEqualOperator
        && nodecast!(Var, expr)
            .is_some_and(|var| matches!((*var).vartype, pg_sys::TEXTOID | pg_sys::VARCHAROID))
}

impl AggregateCSClause {
    fn grouping_terms(&self, has_filter: bool) -> Vec<TermsAggregation> {
        let pushed_orders = self.orderby.pushed_orders();
        let grouping_columns = self.targetlist.grouping_columns();

        let max_buckets = gucs::max_term_agg_buckets() as u32;

        // A global first-K key ranks no later in any contributing segment.
        // SUM needs the full cap to distinguish overflow from LIMIT truncation.
        let size = self
            .bucket_fetch(grouping_columns.len())
            .map_or(max_buckets, |fetch| fetch.min(max_buckets as usize) as u32);
        let align_filtered_groups = self.check_group_count && has_filter;
        let text_key_prefix = self.uses_text_key_prefix();
        let segment_size = match self.text_key_prefix {
            Some(prefix) if !prefix.has_sums => size,
            _ => max_buckets,
        };

        // Only apply aggregate ordering for single grouping column
        let aggregate_orderby = if grouping_columns.len() == 1 {
            self.aggregate_orderby.clone()
        } else {
            None
        };

        grouping_columns
            .into_iter()
            .enumerate()
            .map(move |(idx, column)| {
                let pushed_order = pushed_orders.get(idx);
                if let Some(order) = pushed_order {
                    debug_assert_eq!(order.field_name, column.field_name);
                }

                let mut terms_agg = TermsAggregation {
                    field: column.field_name,
                    size: Some(size),
                    segment_size: Some(segment_size),
                    ..Default::default()
                };

                if let Some(ref agg_order) = aggregate_orderby {
                    // Only COUNT-based ordering is pushed down (detect_aggregate_orderby
                    // rejects non-COUNT targets due to Tantivy/Postgres NULL semantics mismatch).
                    terms_agg.order = Some(CustomOrder {
                        target: OrderTarget::Count,
                        order: agg_order.direction.into(),
                    });
                } else if let Some(order) = pushed_order {
                    terms_agg.order = Some(CustomOrder {
                        target: OrderTarget::Key,
                        order: order.direction.into(),
                    });
                } else if align_filtered_groups || text_key_prefix {
                    // A key in the sentinel's first K ranks no later in any filtered subset.
                    terms_agg.order = Some(CustomOrder {
                        target: OrderTarget::Key,
                        order: Order::Asc,
                    });
                    if text_key_prefix {
                        // Missing has the last ordinal. A numeric key sorts after every string.
                        terms_agg.missing = Some(Key::U64(u64::MAX));
                    }
                }

                terms_agg
            })
            .collect()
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
