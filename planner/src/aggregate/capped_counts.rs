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

use std::sync::Arc;

use tantivy::aggregation::AggregationLimitsGuard;
use tantivy::aggregation::agg_req::{AggregationVariants, Aggregations};
use tantivy::aggregation::intermediate_agg_result::IntermediateAggregationResults;
use tantivy::collector::Collector;

use super::AggregateRequest;
use super::exec::AggregationExec;
use super::interrupt_collector::InterruptableCollector;
use super::mvcc_collector::MVCCFilterCollector;
use crate::api::aggregate::{CountTotals, SharedTotals};
use crate::index::reader::index::SearchIndexReader;
use crate::postgres::customscan::aggregatescan::build::CollectAggregations;
use crate::postgres::heap::VisibilityChecker;
use crate::postgres::rel::PgSearchRelation;

/// The totals of `aggregations`, whose every count is settled by
/// `rows_needed` rows: a count of every row, per FILTER, and per field of a
/// `value_count`. They are kept in `shared` when the query has participants
/// to share them with. `None` when the request holds anything but counts,
/// which the aggregation collector does not report on.
pub(super) fn count_totals(
    aggregations: &Aggregations,
    rows_needed: u64,
    shared: Option<SharedTotals>,
) -> Option<CountTotals> {
    let rows_needed = vec![rows_needed; counts_in(aggregations)?];
    Some(match shared {
        Some(shared) => CountTotals::shared(shared, rows_needed),
        None => CountTotals::local(rows_needed),
    })
}

/// How many totals [`count_totals`] keeps for `request`.
pub(super) fn totals_in(request: &AggregateRequest) -> anyhow::Result<usize> {
    match request {
        AggregateRequest::Sql(clause) if clause.capped_rows().is_some() => {
            Ok(counts_in(&clause.collect()?).unwrap_or(0))
        }
        AggregateRequest::Sql(_) | AggregateRequest::Json(_) => Ok(0),
    }
}

/// A scan for a request made only of capped counts, which ends once every
/// count has its rows.
pub struct CappedCountScan<'a> {
    aggregations: &'a Aggregations,
    totals: CountTotals,
}

impl<'a> CappedCountScan<'a> {
    /// `None` when `aggregations` holds anything but counts.
    pub fn new(aggregations: &'a Aggregations, rows_needed: u64) -> Option<Self> {
        let totals = count_totals(aggregations, rows_needed, None)?;
        Some(Self {
            aggregations,
            totals,
        })
    }

    /// Counts over `reader` until every count has its rows, or to the end of the index.
    pub fn run(
        &self,
        reader: &SearchIndexReader,
        heaprel: &PgSearchRelation,
        solve_mvcc: bool,
        limits: AggregationLimitsGuard,
    ) -> IntermediateAggregationResults {
        let (collector, vischeck) = self.aggregations.plan(
            reader,
            heaprel,
            solve_mvcc,
            limits,
            None,
            Some(Arc::new(self.totals.clone())),
        );
        pgrx::check_for_interrupts();
        collect_until_reached(reader, collector, vischeck, &self.totals)
    }
}

/// Runs `collector`, which adds to `totals`, until they are reached. It counts
/// rows after the visibility filter.
pub(super) fn collect_until_reached<C: Collector>(
    reader: &SearchIndexReader,
    collector: C,
    vischeck: Option<VisibilityChecker>,
    totals: &CountTotals,
) -> C::Fruit {
    match vischeck {
        Some(vischeck) => reader.collect_until_reached(
            InterruptableCollector::new(MVCCFilterCollector::new(collector, vischeck)),
            totals,
        ),
        None => reader.collect_until_reached(InterruptableCollector::new(collector), totals),
    }
}

/// How many counts the collector reports for `aggregations`: one per filter
/// and one per `value_count`. `None` when the request holds anything else.
fn counts_in(aggregations: &Aggregations) -> Option<usize> {
    let mut counts = 0;
    for aggregation in aggregations.values() {
        counts += match &aggregation.agg {
            AggregationVariants::Filter(_) => 1 + counts_in(&aggregation.sub_aggregation)?,
            AggregationVariants::Count(_) if aggregation.sub_aggregation.is_empty() => 1,
            _ => return None,
        };
    }
    Some(counts)
}
