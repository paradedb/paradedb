// Copyright (c) 2023-2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::count_all_collector::{CountAllCollector, count_result};
use super::exec::AggregationExec;
use super::interrupt_collector::InterruptableCollector;
use super::mvcc_collector::MVCCFilterCollector;
use super::{AggregateRequest, set_missing_on_terms};
use crate::api::HashSet;
use crate::index::reader::index::SearchIndexReader;
use crate::postgres::customscan::aggregatescan::build::{AggregationKey, DocCountKey};
use crate::postgres::heap::VisibilityStats;
use crate::postgres::rel::PgSearchRelation;
use crate::query::SearchQueryInput;
use anyhow::{Result, bail};
use fleet::engine::{Operation, Reply};
use parking_lot::Mutex;
use std::sync::Arc;
use tantivy::aggregation::agg_req::{AggregationVariants, Aggregations};
use tantivy::aggregation::agg_result::AggregationResults;
use tantivy::aggregation::{
    AggContextParams, AggregationLimitsGuard, DistributedAggregationCollector,
};
use tantivy::collector::Collector;

fn portable(aggs: &Aggregations) -> bool {
    aggs.values().all(|agg| {
        // COUNT(*) uses the trivial filter. Other builders can contain a PG expression.
        if let AggregationVariants::Filter(filter) = &agg.agg
            && !serde_json::to_value(filter).is_ok_and(|v| v == "*")
        {
            return false;
        }
        portable(&agg.sub_aggregation)
    })
}

pub(super) fn execute(
    index: &PgSearchRelation,
    reader: &SearchIndexReader,
    query: &SearchQueryInput,
    request: &AggregateRequest,
    memory_limit: u64,
    bucket_limit: u32,
    mut stats: Option<&mut VisibilityStats>,
) -> Result<Option<AggregationResults>> {
    if query.has_heap_filters()
        || query.has_postgres_expressions()
        || query.bitmap_consumer_count() != 0
    {
        return Ok(None);
    }
    let mut aggregations: Aggregations = request.clone().try_into()?;
    if !portable(&aggregations) {
        return Ok(None);
    }
    if let AggregateRequest::Sql(clause) = request {
        set_missing_on_terms(
            &mut aggregations,
            &index.schema()?,
            &clause.use_min_sentinel_fields(),
        );
    }
    let count = request.is_count_all();
    let include_count = aggregations.contains_key(DocCountKey::NAME);
    let operation = if count {
        Operation::Count
    } else {
        Operation::Aggregate {
            aggregations: serde_json::to_vec(&aggregations)?,
            memory_limit,
            bucket_limit,
        }
    };
    let Some(remote) = reader.start_remote(reader.candidate_segment_readers(), operation)? else {
        return Ok(None);
    };
    let limits = || AggregationLimitsGuard::new(Some(memory_limit), Some(bucket_limit));
    let remote_set: HashSet<_> = remote.ordinals().iter().copied().collect();
    let mut local = reader
        .candidate_segment_readers()
        .filter(|(ord, _)| !remote_set.contains(ord))
        .map(|(_, r)| r.segment_id())
        .peekable();
    let mut partials = Vec::with_capacity(remote_set.len() + 1);
    if local.peek().is_some() {
        let heap = index
            .heap_relation()
            .expect("aggregate index needs a table");
        let local_stats = stats
            .is_some()
            .then(|| Arc::new(Mutex::new(VisibilityStats::default())));
        let (collector, checker) =
            aggregations.plan(reader, &heap, true, limits(), local_stats.clone());
        let result = match checker {
            Some(checker) if count => reader.collect_segments(
                local,
                CountAllCollector::new(collector, checker, query.is_match_all(), include_count),
            ),
            Some(checker) => reader.collect_segments(
                local,
                InterruptableCollector::new(MVCCFilterCollector::new(collector, checker)),
            ),
            None => reader.collect_segments(local, InterruptableCollector::new(collector)),
        };
        partials.push(Ok(result));
        if let (Some(output), Some(local)) = (stats.as_deref_mut(), local_stats) {
            output.merge(std::mem::take(&mut *local.lock()));
        }
    }
    for (_, reply) in remote.finish(stats)? {
        partials.push(Ok(match reply {
            Reply::Count(n) if count => count_result(n, include_count)?,
            Reply::Aggregate(bytes) if !count => postcard::from_bytes(&bytes)?,
            _ => bail!("unexpected aggregate reply from search coordinator"),
        }));
    }
    let tokenizers = reader.searcher().index().tokenizers().clone();
    let collector = DistributedAggregationCollector::from_aggs(
        aggregations.clone(),
        AggContextParams::new(limits(), tokenizers),
    );
    Ok(Some(
        collector
            .merge_fruits(partials)?
            .into_final_result(aggregations, limits())?,
    ))
}
