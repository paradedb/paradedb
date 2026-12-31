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

mod count_all_collector;
pub mod exec;

use std::error::Error;
use std::mem;
use std::ptr::NonNull;
use std::sync::Arc;

use crate::aggregate::count_all_collector::CountAllCollector;
use crate::aggregate::exec::AggregationExec;
use crate::aggregate::interrupt_collector::InterruptableCollector;
use crate::aggregate::mvcc_collector::MVCCFilterCollector;
use crate::api::aggregate::MvccVisibilityExt;
use crate::api::version::VersionInfo;
use crate::api::{HashSet, MvccVisibility};
use crate::index::mvcc::{MvccSatisfies, SegmentView};
use crate::index::reader::index::{SearchIndexManifest, SearchIndexReader, SegmentPruningEstimate};
use crate::launch_parallel_process;
use crate::parallel_worker::ParallelStateManager;
use crate::parallel_worker::mqueue::MessageQueueSender;
use crate::parallel_worker::{ParallelProcess, ParallelState, ParallelStateType, ParallelWorker};
use crate::parallel_worker::{QueryWorkerStyle, WorkerStyle, chunk_range};
use crate::postgres::customscan::aggregatescan::aggregate_type::AggregateType;
use crate::postgres::customscan::aggregatescan::build::{
    AggregateCSClause, AggregationKey, CollectAggregations, DocCountKey, FilterSentinelKey,
    GroupedKey,
};
use crate::postgres::customscan::aggregatescan::explain::AggregateParallelism;
use crate::postgres::customscan::aggregatescan::filterquery::rewrite_uuid_filters;
use crate::postgres::customscan::aggregatescan::json_rewrite::{
    rewrite_date_histogram_to_histogram, rewrite_json_date_histogram_to_histogram,
};
use crate::postgres::customscan::bitmap_intersection::BitmapExec;
use crate::postgres::customscan::parallel::{WorkerDecisionReason, aggregate_nworkers};
use crate::postgres::heap::VisibilityStats;
use crate::postgres::locks::{AcquiredSpinLock, Spinlock};
use crate::postgres::rel::PgSearchRelation;
use crate::postgres::serializable::{predicate_lock_read, predicate_lock_read_oid};
use crate::postgres::storage::metadata::MetaPage;
use crate::postgres::utils::ExprContextGuard;
use crate::query::SearchQueryInput;
use crate::query::tid_bitmap_stream::SharedBitmapHandle;
use crate::query::tid_bitmap_stream::{BitmapCell, BitmapCursorSource};
use crate::schema::SearchIndexSchema;

use parking_lot::Mutex;
use pgrx::{check_for_interrupts, pg_sys};
use tantivy::aggregation::Key;
use tantivy::aggregation::agg_req::Aggregations;
use tantivy::aggregation::agg_req::{Aggregation, AggregationVariants};
use tantivy::aggregation::agg_result::{
    AggregationResult, AggregationResults, BucketEntry, BucketResult, MetricResult,
};
use tantivy::aggregation::intermediate_agg_result::{
    IntermediateAggregationResult, IntermediateAggregationResults, IntermediateBucketResult,
};
use tantivy::aggregation::metric::{Stats, StatsAggregation};
use tantivy::aggregation::{
    AggContextParams, AggregationLimitsGuard, DistributedAggregationCollector,
};
use tantivy::collector::Collector;
use tantivy::index::SegmentId;

#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum AggregateRequest {
    Sql(AggregateCSClause),
    Json(Aggregations),
}

struct CheckedSum {
    key: String,
    native: bool,
}

fn collect_group_sum_stats(aggs: &mut Aggregations) -> Vec<CheckedSum> {
    // SUM already collects these stats. Request them at execution to see each
    // bucket's non-NULL count and extrema without reading the fields again.
    let groups = aggs
        .get_mut(GroupedKey::NAME)
        .expect("single grouping column");
    let mut sums = Vec::new();
    for (key, metric) in &mut groups.sub_aggregation {
        if let AggregationVariants::Sum(sum) = &mut metric.agg {
            // Native SQL SUM sets none_if_no_match. Eligible pdb.agg sums specify only a field.
            sums.push(CheckedSum {
                key: key.clone(),
                native: sum.none_if_no_match == Some(true),
            });
            metric.agg = AggregationVariants::Stats(StatsAggregation::from_field_name(mem::take(
                &mut sum.field,
            )));
        }
    }
    sums
}

const EXACT_INTEGER_LIMIT: u64 = 1_u64 << f64::MANTISSA_DIGITS;

fn sum_is_exact(rows: u64, max_magnitude: u64) -> bool {
    // Bound every partial sum, including values that cancel in the final total.
    rows.saturating_mul(max_magnitude) <= EXACT_INTEGER_LIMIT
}

fn integer_sum_is_exact(stats: &Stats, native: bool) -> bool {
    if stats.count == 0 {
        return true;
    }
    let (Some(min), Some(max)) = (stats.min, stats.max) else {
        return false;
    };
    if sum_is_exact(stats.count, min.abs().max(max.abs()) as u64) {
        return true;
    }
    // Same-sign partial sums cannot exceed the final magnitude. At the boundary
    // an unrepresentable total could have rounded down to the limit.
    if (min >= 0.0 || max <= 0.0) && stats.sum.abs() < EXACT_INTEGER_LIMIT as f64 {
        return true;
    }
    // Beyond this range JSONB can read a different integer from the shortest decimal spelling.
    native
        && min == max
        && i128::from(stats.count)
            .checked_mul(min as i128)
            .is_some_and(|product| {
                i64::try_from(product).is_ok()
                    && product == stats.sum as i128
                    && product as f64 == stats.sum
            })
}

fn restore_group_sums(
    buckets: &mut [BucketEntry],
    sums: &[CheckedSum],
    overflow: bool,
) -> Result<(), Box<dyn Error>> {
    // ExecProject can evaluate even buckets later discarded by OFFSET.
    for bucket in buckets {
        #[cfg(not(test))]
        check_for_interrupts();
        for sum in sums {
            let metric = bucket
                .sub_aggregation
                .0
                .get_mut(&sum.key)
                .ok_or("Missing grouped SUM")?;
            let AggregationResult::MetricResult(MetricResult::Stats(stats)) = metric else {
                return Err("Missing stats for grouped integer sum.".into());
            };
            if overflow && !integer_sum_is_exact(stats, sum.native) {
                return Err("Cannot guarantee an exact integer sum for this group.".into());
            }
            let value = (stats.count != 0 || !sum.native).then_some(stats.sum);
            *metric = AggregationResult::MetricResult(MetricResult::Sum(value.into()));
        }
    }
    Ok(())
}

impl AggregateRequest {
    fn into_execution_aggs(self) -> anyhow::Result<(Aggregations, Vec<CheckedSum>)> {
        let check_sums = matches!(&self, Self::Sql(clause)
            if clause.text_key_prefix.is_some_and(|prefix| prefix.has_sums));
        let mut aggs: Aggregations = self.try_into()?;
        let sums = if check_sums {
            collect_group_sum_stats(&mut aggs)
        } else {
            Vec::new()
        };
        Ok((aggs, sums))
    }

    /// Estimates the number of logical operations needed to aggregate each matching document.
    /// Each collector update counts as one operation; string cardinality also includes
    /// sorting its distinct values. The caller multiplies this count by estimated matching
    /// documents and cpu_operator_cost. Value multiplicity is not included.
    pub fn updates_per_doc(&self, reader: &SearchIndexReader) -> Option<usize> {
        let mut updates_per_doc = 0;
        match self {
            AggregateRequest::Sql(clause) => {
                if clause.is_bare_doc_count() {
                    return Some(0);
                }
                if clause.has_filter() {
                    return None;
                }
                updates_per_doc += clause.grouping_columns().len();
                for aggregate in clause.aggregates() {
                    if clause.can_use_doc_count(aggregate) {
                        continue;
                    }
                    updates_per_doc += if matches!(aggregate, AggregateType::CountAny { .. }) {
                        1
                    } else {
                        tantivy_updates_per_doc(&aggregate.clone().into(), reader)?
                    };
                }
            }
            AggregateRequest::Json(aggregations) => {
                for aggregation in aggregations.values() {
                    updates_per_doc += tantivy_updates_per_doc(aggregation, reader)?;
                }
            }
        }
        Some(updates_per_doc)
    }
}

fn tantivy_updates_per_doc(aggregation: &Aggregation, reader: &SearchIndexReader) -> Option<usize> {
    if matches!(aggregation.agg, AggregationVariants::Filter(_)) {
        return None;
    }
    let mut updates = 1;
    if let AggregationVariants::Cardinality(cardinality) = &aggregation.agg
        && reader
            .schema()
            .search_field(&cardinality.field)
            .is_some_and(|field| field.is_text())
    {
        // String cardinality sorts distinct term IDs before resolving and hashing them.
        // Without distinct-value statistics, allow one value per document in the largest
        // segment: sorting N values adds ceil(log2(N)) comparisons per value.
        let segment_docs = reader
            .segment_readers()
            .iter()
            .map(|segment| segment.max_doc())
            .max()
            .unwrap_or(0);
        updates += (segment_docs.max(1) as f64).log2().ceil() as usize;
    }
    for child in aggregation.sub_aggregation.values() {
        updates += tantivy_updates_per_doc(child, reader)?;
    }
    Some(updates)
}

impl TryInto<Aggregations> for AggregateRequest {
    type Error = anyhow::Error;

    fn try_into(self) -> Result<Aggregations, Self::Error> {
        match self {
            AggregateRequest::Sql(aggregation) => aggregation.collect(),
            AggregateRequest::Json(aggregations) => Ok(aggregations),
        }
    }
}

#[repr(C)]
#[derive(Debug, Copy, Clone)]
struct State {
    // these require the Spinlock mutex for atomic access (read and write)
    mutex: Spinlock,
    _pad: [u8; 4],
    nlaunched: usize,
    remaining_segments: usize,
}

// SAFETY: State is #[repr(C)] with explicit padding. All fields are
// integer types (Spinlock = i32 wrapper, usize). Every bit pattern is valid.
unsafe impl bytemuck::Zeroable for State {}
unsafe impl bytemuck::Pod for State {}

#[repr(C)]
#[derive(Debug, Copy, Clone)]
struct Config {
    indexrelid: pg_sys::Oid,
    _pad1: [u8; 4],
    total_segments: usize,
    solve_mvcc: u8,
    collect_visibility_stats: u8,
    _pad2: [u8; 6],
    memory_limit: u64,
    bucket_limit: u32,
    _pad3: [u8; 4],
}

// SAFETY: Config is #[repr(C)] with explicit padding. All fields are
// integer types (Oid = u32 wrapper, usize, u8, u64, u32). Every bit
// pattern is valid.
unsafe impl bytemuck::Zeroable for Config {}
unsafe impl bytemuck::Pod for Config {}

impl Config {
    fn new(
        indexrelid: pg_sys::Oid,
        total_segments: usize,
        solve_mvcc: bool,
        collect_visibility_stats: bool,
        memory_limit: u64,
        bucket_limit: u32,
    ) -> Self {
        Self {
            indexrelid,
            _pad1: [0; 4],
            total_segments,
            solve_mvcc: solve_mvcc as u8,
            collect_visibility_stats: collect_visibility_stats as u8,
            _pad2: [0; 6],
            memory_limit,
            bucket_limit,
            _pad3: [0; 4],
        }
    }

    fn solve_mvcc(&self) -> bool {
        self.solve_mvcc != 0
    }

    fn collect_visibility_stats(&self) -> bool {
        self.collect_visibility_stats != 0
    }
}

impl State {
    fn new(nlaunched: usize, remaining_segments: usize) -> Self {
        Self {
            mutex: Spinlock::new(),
            _pad: [0; 4],
            nlaunched,
            remaining_segments,
        }
    }

    fn set_launched_workers(&mut self, nlaunched: usize) {
        let _lock = self.mutex.acquire();
        self.nlaunched = nlaunched;
    }

    fn launched_workers(&mut self) -> usize {
        let _lock = self.mutex.acquire();
        self.nlaunched
    }
}

type NumDeletedDocs = u32;

#[derive(Copy, Clone, Debug, bytemuck::Zeroable, bytemuck::Pod)]
#[repr(C)]
struct SegmentDeletedDocs {
    segment_id_bytes: [u8; 16],
    deleted_docs: u32,
}

impl SegmentDeletedDocs {
    fn new(id: SegmentId, deleted: NumDeletedDocs) -> Self {
        Self {
            segment_id_bytes: *id.uuid_bytes(),
            deleted_docs: deleted,
        }
    }

    fn segment_id(&self) -> SegmentId {
        SegmentId::from_bytes(self.segment_id_bytes)
    }
}

struct ParallelAggregation {
    state: State,
    config: Config,
    query_bytes: Vec<u8>,
    agg_req_bytes: Vec<u8>,
    bitmap_handle_bytes: Vec<u8>,
    segment_view_bytes: Vec<u8>,
    segment_ids: Vec<SegmentDeletedDocs>,
    ambulkdelete_epoch: u32,
}

impl ParallelStateType for State {}
impl ParallelStateType for Config {}
impl ParallelStateType for SegmentDeletedDocs {}

const _: () = assert!(size_of::<State>() == 24);
const _: () = assert!(size_of::<Config>() == 40);
const _: () = assert!(size_of::<SegmentDeletedDocs>() == 20);

impl ParallelProcess for ParallelAggregation {
    fn state_values(&self) -> Vec<&dyn ParallelState> {
        vec![
            &self.state,
            &self.config,
            &self.agg_req_bytes,
            &self.query_bytes,
            &self.segment_ids,
            &self.ambulkdelete_epoch,
            &self.bitmap_handle_bytes,
            &self.segment_view_bytes,
        ]
    }
}

impl ParallelAggregation {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        indexrelid: pg_sys::Oid,
        query: &SearchQueryInput,
        aggregation: &AggregateRequest,
        solve_mvcc: bool,
        collect_visibility_stats: bool,
        memory_limit: u64,
        bucket_limit: u32,
        segment_ids: Vec<SegmentDeletedDocs>,
        segment_view: SegmentView,
        ambulkdelete_epoch: u32,
        bitmap_handle: Option<SharedBitmapHandle>,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            state: State::new(0, segment_ids.len()),
            config: Config::new(
                indexrelid,
                segment_ids.len(),
                solve_mvcc,
                collect_visibility_stats,
                memory_limit,
                bucket_limit,
            ),
            agg_req_bytes: serde_json::to_vec(&aggregation)?,
            query_bytes: serde_json::to_vec(query)?,
            bitmap_handle_bytes: postcard::to_allocvec(&bitmap_handle)?,
            segment_view_bytes: postcard::to_allocvec(segment_view.entries())?,
            segment_ids,
            ambulkdelete_epoch,
        })
    }
}

struct ParallelAggregationWorker<'a> {
    state: &'a mut State,
    config: Config,
    aggregation: Option<AggregateRequest>,
    query: Arc<SearchQueryInput>,
    segment_ids: Vec<SegmentDeletedDocs>,
    segment_view: SegmentView,
    #[allow(dead_code)]
    ambulkdelete_epoch: u32,
    /// The owner's published claim table, attached lazily by bgworkers (the
    /// leader must not re-attach the area it created).
    bitmap_handle: Option<SharedBitmapHandle>,
    /// The area this bgworker attached, detached at the end of `run` (cursors
    /// are gone once aggregation finishes; the leader's own area is not ours).
    attached_area: *mut pg_sys::dsa_area,
}

impl<'a> ParallelAggregationWorker<'a> {
    /// bgworkers only: attach the owner's claim table so this worker's scorers
    /// stream their (consumer, segment) cursors. The area detaches at process
    /// exit.
    /// Worker `worker_number` attaches the owner's table as participant
    /// `worker_number + 1`; the owner is slot 0.
    fn attach_bitmap_handle(&mut self, worker_number: i32) {
        if let Some(handle) = self.bitmap_handle.take() {
            let area = unsafe { pg_sys::dsa_attach(handle.area) };
            self.attached_area = area;
            let cell = BitmapCell::default();
            cell.fill(std::sync::Arc::new(BitmapCursorSource::shared(
                area,
                handle.table,
                worker_number as u32 + 1,
            )));
            Arc::make_mut(&mut self.query).attach_bitmap_cell(&cell);
        }
    }

    /// Leader participation: inject the leader's existing source instead of
    /// re-attaching the DSA area it created.
    fn attach_bitmap_source(&mut self, source: std::sync::Arc<BitmapCursorSource>) {
        self.bitmap_handle = None;
        let cell = BitmapCell::default();
        cell.fill(source);
        Arc::make_mut(&mut self.query).attach_bitmap_cell(&cell);
    }

    #[allow(clippy::too_many_arguments)]
    fn new_local(
        aggregation: AggregateRequest,
        query: Arc<SearchQueryInput>,
        segment_ids: Vec<SegmentDeletedDocs>,
        segment_view: SegmentView,
        ambulkdelete_epoch: u32,
        indexrelid: pg_sys::Oid,
        solve_mvcc: bool,
        collect_visibility_stats: bool,
        memory_limit: u64,
        bucket_limit: u32,
        state: &'a mut State,
    ) -> Self {
        Self {
            state,
            config: Config::new(
                indexrelid,
                segment_ids.len(),
                solve_mvcc,
                collect_visibility_stats,
                memory_limit,
                bucket_limit,
            ),
            aggregation: Some(aggregation),
            query,
            segment_ids,
            segment_view,
            ambulkdelete_epoch,
            bitmap_handle: None,
            attached_area: std::ptr::null_mut(),
        }
    }

    fn checkout_segments(&mut self, worker_number: i32) -> HashSet<SegmentId> {
        let nworkers = self.state.launched_workers();
        let nsegments = self.config.total_segments;

        let mut segment_ids = HashSet::default();

        let (_, many_segments) = chunk_range(nsegments, nworkers, worker_number as usize);
        let _lock = self.state.mutex.acquire();
        while let Some(segment_id) = self.checkout_segment(&_lock) {
            segment_ids.insert(segment_id);

            if segment_ids.len() == many_segments {
                // we have all the segments we need
                break;
            }
        }

        segment_ids
    }

    fn checkout_segment(&mut self, _guard: &AcquiredSpinLock) -> Option<SegmentId> {
        if self.state.remaining_segments == 0 {
            return None;
        }
        self.state.remaining_segments -= 1;
        self.segment_ids
            .get(self.state.remaining_segments)
            .map(|entry| entry.segment_id())
    }

    fn execute_aggregate(
        &mut self,
        worker_style: QueryWorkerStyle,
        expr_context: Option<*mut pg_sys::ExprContext>,
        planstate: Option<*mut pg_sys::PlanState>,
        existing_reader: Option<&SearchIndexReader>,
    ) -> anyhow::Result<Option<(IntermediateAggregationResults, VisibilityStats)>> {
        let segment_ids = self.checkout_segments(worker_style.worker_number());
        if segment_ids.is_empty() {
            return Ok(None);
        }
        let indexrel =
            PgSearchRelation::with_lock(self.config.indexrelid, pg_sys::AccessShareLock as _);

        // Use provided context if available (for non-parallel/leader execution with correlation),
        // otherwise create a standalone context (for parallel workers)
        let standalone_context;
        let context_ptr = if let Some(ctx) = expr_context {
            ctx
        } else {
            standalone_context = ExprContextGuard::new();
            standalone_context.as_ptr()
        };

        let opened_reader;
        let reader = if let Some(reader) = existing_reader {
            reader
        } else {
            opened_reader = SearchIndexReader::open_with_context(
                &indexrel,
                self.query.clone(),
                false,
                MvccSatisfies::ParallelWorker(SegmentView::new(
                    self.segment_view
                        .entries()
                        .iter()
                        .filter(|entry| segment_ids.contains(&entry.id))
                        .cloned()
                        .collect(),
                )),
                NonNull::new(context_ptr),
                planstate.and_then(NonNull::new),
                self.query.needs_tokenizer(),
                None,
            )?;
            &opened_reader
        };

        let use_min_sentinel_fields = match self.aggregation.as_ref() {
            Some(AggregateRequest::Sql(clause)) => clause.use_min_sentinel_fields(),
            _ => HashSet::default(),
        };
        let from_sql = matches!(self.aggregation.as_ref(), Some(AggregateRequest::Sql(_)));
        let count_all = matches!(self.aggregation.as_ref(), Some(AggregateRequest::Sql(clause))
                if clause.is_bare_doc_count()
                    && matches!(clause.aggregates().next(), Some(AggregateType::CountAny { .. })));
        // A capped count is all a scan can stop early for: another aggregate reads every row,
        // and so does a query that only groups and has no aggregate.
        let all_capped = matches!(self.aggregation.as_ref(), Some(AggregateRequest::Sql(clause))
                if clause.aggregates().next().is_some()
                    && clause.aggregates().all(|aggregate| aggregate.count_limit().is_some()));
        let (mut aggregations, _) = self.aggregation.take().unwrap().into_execution_aggs()?;
        let include_doc_count = aggregations.contains_key(DocCountKey::NAME);
        let schema = indexrel.schema()?;
        if from_sql {
            // ensure GROUP BY includes a bucket for documents missing the group-by value
            set_missing_on_terms(&mut aggregations, &schema, &use_min_sentinel_fields);
        }

        let nworkers = self.state.launched_workers();
        let limits = AggregationLimitsGuard::new(
            Some(self.config.memory_limit / std::cmp::max(nworkers as u64, 1)),
            Some(self.config.bucket_limit),
        );
        let heaprel = indexrel
            .heap_relation()
            .expect("index should belong to a heap relation");
        // The leader's lock already covers this read. Each backend keeps its own table of the
        // predicate locks it holds, though, and a worker without the relation lock in it takes
        // a redundant tuple lock on every heap visibility check below.
        predicate_lock_read(&heaprel, unsafe { pg_sys::GetActiveSnapshot() });
        let visibility_stats = self
            .config
            .collect_visibility_stats()
            .then(|| Arc::new(Mutex::new(VisibilityStats::default())));
        let (base_collector, vischeck) = aggregations.plan(
            reader,
            &heaprel,
            self.config.solve_mvcc(),
            limits,
            visibility_stats.clone(),
        );

        let start = std::time::Instant::now();
        let intermediate_results = if all_capped {
            match vischeck {
                Some(vischeck) => reader.collect_until_reached(base_collector, |aggregation| {
                    InterruptableCollector::new(MVCCFilterCollector::new(aggregation, vischeck))
                }),
                None => reader.collect_until_reached(base_collector, InterruptableCollector::new),
            }
        } else if let Some(vischeck) = vischeck {
            if count_all {
                reader.collect(CountAllCollector::new(
                    base_collector,
                    vischeck,
                    self.query.is_match_all(),
                    include_doc_count,
                ))
            } else {
                let mvcc_collector = MVCCFilterCollector::new(base_collector, vischeck);
                reader.collect(InterruptableCollector::new(mvcc_collector))
            }
        } else {
            reader.collect(InterruptableCollector::new(base_collector))
        };
        pgrx::debug1!(
            "Worker #{}: collected {segment_ids:?} in {:?}",
            unsafe { pg_sys::ParallelWorkerNumber },
            start.elapsed()
        );
        let stats = visibility_stats
            .map(|stats| std::mem::take(&mut *stats.lock()))
            .unwrap_or_default();
        Ok(Some((intermediate_results, stats)))
    }
}

impl ParallelWorker for ParallelAggregationWorker<'_> {
    fn new_parallel_worker(state_manager: ParallelStateManager) -> Self {
        let state = state_manager
            .object::<State>(0)
            .expect("wrong type for state")
            .expect("missing state value");
        let config = state_manager
            .object::<Config>(1)
            .expect("wrong type for config")
            .expect("missing config value");
        let agg_req_bytes = state_manager
            .slice::<u8>(2)
            .expect("wrong type for agg_req_bytes")
            .expect("missing agg_req_bytes value");
        let query_bytes = state_manager
            .slice::<u8>(3)
            .expect("wrong type for query_bytes")
            .expect("missing query_bytes value");
        let segment_ids = state_manager
            .slice::<SegmentDeletedDocs>(4)
            .expect("wrong type for segment_ids")
            .expect("missing segment_ids value");
        let ambulkdelete_epoch = state_manager
            .object::<u32>(5)
            .expect("wrong type for ambulkdelete_epoch")
            .expect("missing ambulkdelete_epoch value");

        let bitmap_handle_bytes = state_manager
            .slice::<u8>(6)
            .expect("wrong type for bitmap_handle_bytes")
            .expect("missing bitmap_handle_bytes value");

        let segment_view_bytes = state_manager
            .slice::<u8>(7)
            .expect("wrong type for segment_view_bytes")
            .expect("missing segment_view_bytes value");
        let segment_view = SegmentView::new(
            postcard::from_bytes(segment_view_bytes)
                .expect("segment_view_bytes should deserialize"),
        );
        let aggregation = serde_json::from_slice::<AggregateRequest>(agg_req_bytes)
            .expect("agg_req_bytes should deserialize into an Aggregations");
        let query = serde_json::from_slice::<SearchQueryInput>(query_bytes)
            .expect("query_bytes should deserialize into an SearchQueryInput");
        let bitmap_handle = postcard::from_bytes::<Option<SharedBitmapHandle>>(bitmap_handle_bytes)
            .expect("bitmap_handle_bytes should deserialize");
        Self {
            state,
            config: *config,
            aggregation: Some(aggregation),
            query: Arc::new(query),
            segment_ids: segment_ids.to_vec(),
            segment_view,
            ambulkdelete_epoch: *ambulkdelete_epoch,
            bitmap_handle,
            attached_area: std::ptr::null_mut(),
        }
    }

    fn run(mut self, mq_sender: &MessageQueueSender, worker_number: i32) -> anyhow::Result<()> {
        self.attach_bitmap_handle(worker_number);
        // wait for all workers to launch
        while self.state.launched_workers() == 0 {
            check_for_interrupts();
            std::thread::yield_now();
        }

        let result = self.execute_aggregate(
            QueryWorkerStyle::ParallelWorker(worker_number),
            None,
            None,
            None,
        );
        if !self.attached_area.is_null() {
            unsafe { pg_sys::dsa_detach(self.attached_area) };
            self.attached_area = std::ptr::null_mut();
        }
        if let Some(intermediate_results) = result? {
            let bytes = postcard::to_allocvec(&intermediate_results)?;
            Ok(mq_sender.send(bytes)?)
        } else {
            Ok(())
        }
    }
}

fn finalize_guarded_groups(
    merged: IntermediateAggregationResults,
    mut aggregations: Aggregations,
    sums: &[CheckedSum],
    limits: AggregationLimitsGuard,
    bucket_limit: u32,
    can_truncate: bool,
) -> Result<AggregationResults, Box<dyn Error>> {
    // After finalization, sum_other_doc_count also includes groups omitted by LIMIT.
    let groups = match merged.get(FilterSentinelKey::NAME) {
        Some(IntermediateAggregationResult::Bucket(IntermediateBucketResult::Filter {
            sub_aggregations,
            ..
        })) => sub_aggregations,
        _ => &merged,
    };
    let mut overflow = false;
    if let Some(IntermediateAggregationResult::Bucket(IntermediateBucketResult::Terms {
        buckets,
    })) = groups.get(GroupedKey::NAME)
    {
        overflow =
            buckets.entries().len() > bucket_limit as usize || buckets.sum_other_doc_count() != 0;
        if overflow && !can_truncate {
            return Err(format!(
                "GROUP BY produced more than paradedb.max_term_agg_buckets ({bucket_limit}) groups. Raise paradedb.max_term_agg_buckets to cover the group cardinality."
            ).into());
        }
        // Preserve count order when every segment returned all its groups.
        if can_truncate
            && buckets.sum_other_doc_count() == 0
            && let Some(Aggregation {
                agg: AggregationVariants::Terms(terms),
                ..
            }) = aggregations.get_mut(GroupedKey::NAME)
        {
            terms.order = None;
        }
    }
    let mut result = merged.into_final_result(aggregations, limits)?;
    if !sums.is_empty()
        && let Some(AggregationResult::BucketResult(BucketResult::Terms { buckets, .. })) =
            result.0.get_mut(GroupedKey::NAME)
    {
        restore_group_sums(buckets, sums, overflow)?;
    }
    Ok(result)
}

#[allow(clippy::too_many_arguments)]
pub fn execute_aggregate(
    index: &PgSearchRelation,
    manifest: Option<&SearchIndexManifest>,
    query: Arc<SearchQueryInput>,
    mut agg_req: AggregateRequest,
    visibility: MvccVisibility,
    memory_limit: u64,
    bucket_limit: u32,
    expr_context: *mut pg_sys::ExprContext,
    planstate: *mut pg_sys::PlanState,
    mut bitmap_exec: Option<&mut BitmapExec>,
    segment_pruning: Option<&mut SegmentPruningEstimate>,
    mut visibility_stats: Option<&mut VisibilityStats>,
    mut parallelism: Option<&mut AggregateParallelism>,
) -> Result<AggregationResults, Box<dyn Error>> {
    if let Some(heaprelid) = index.rel_oid() {
        predicate_lock_read_oid(heaprelid, unsafe { pg_sys::GetActiveSnapshot() });
    }

    // We need to rewrite date_histogram requests to regular histogram requests because we are
    // no longer storing dates in tantivy's DateTime.
    // We rewrite these here instead of at AggregateRequest construction time because we need
    // the unmodified json later to decide how to rewrite the results.
    let rewrite_dates = index.created_by_version().stores_datetimes_in_i64();
    match &mut agg_req {
        AggregateRequest::Json(aggregations) if rewrite_dates => {
            for agg in aggregations.values_mut() {
                rewrite_date_histogram_to_histogram(agg)
                    .expect("a valid date_histogram should always be a valid histogram");
            }
        }
        AggregateRequest::Sql(clause) => {
            for agg in clause.aggregates_mut() {
                if let AggregateType::Custom { agg_json, .. } = agg {
                    rewrite_uuid_filters(agg_json, index)?;
                    if rewrite_dates {
                        rewrite_json_date_histogram_to_histogram(agg_json);
                    }
                }
            }
        }
        _ => (),
    }
    let agg_req = agg_req;

    unsafe {
        // Determine once whether this aggregation request originated from SQL
        let agg_from_sql = matches!(&agg_req, AggregateRequest::Sql(_));
        // A cached plan may execute under a different bucket cap.
        let can_truncate = matches!(&agg_req, AggregateRequest::Sql(clause)
            if clause.uses_text_key_prefix()
                && clause.static_fetch().is_some_and(|n| n <= bucket_limit as usize));
        let check_group_count =
            matches!(&agg_req, AggregateRequest::Sql(clause) if clause.check_group_count);
        let finalize = |merged: IntermediateAggregationResults,
                        aggregations: Aggregations,
                        sums: Vec<CheckedSum>|
         -> Result<AggregationResults, Box<dyn Error>> {
            let limits = AggregationLimitsGuard::new(Some(memory_limit), Some(bucket_limit));
            if !check_group_count {
                return Ok(merged.into_final_result(aggregations, limits)?);
            }
            finalize_guarded_groups(
                merged,
                aggregations,
                &sums,
                limits,
                bucket_limit,
                can_truncate,
            )
        };
        // Extract fields needing min sentinel before agg_req is moved
        let use_min_sentinel_fields = match &agg_req {
            AggregateRequest::Sql(clause) => clause.use_min_sentinel_fields(),
            _ => HashSet::default(),
        };
        let reader = match manifest {
            Some(manifest) => SearchIndexReader::from_manifest_with_context(
                manifest,
                index,
                query.clone(),
                false,
                NonNull::new(expr_context),
                NonNull::new(planstate),
                query.needs_tokenizer(),
            ),
            None => SearchIndexReader::open_with_context(
                index,
                query.clone(),
                false,
                MvccSatisfies::Snapshot,
                NonNull::new(expr_context),
                NonNull::new(planstate),
                query.needs_tokenizer(),
                None,
            ),
        }?;
        if let Some(stats) = segment_pruning {
            *stats = reader.segment_pruning_estimate();
        }

        let solve_mvcc = visibility.resolve_filtering(index, query.clone(), Some(&reader));

        // Fast path: a bare doc count without MVCC filtering is answerable by
        // `Weight::count` — a stored-doc_freq metadata read for term queries
        // on delete-free segments, a scoreless docset drain otherwise —
        // skipping the aggregation framework's per-doc column iteration.
        if !solve_mvcc
            && matches!(&agg_req, AggregateRequest::Sql(clause) if clause.is_bare_doc_count())
        {
            // Serial execution: the scorers claim private cursors.
            if let Some(bitmap_exec) = bitmap_exec.as_deref_mut()
                && let Some(cell) = query.bitmap_cell()
                && cell.get().is_none()
                && let Some(source) = bitmap_exec.private_source()
            {
                cell.fill(source);
            }
            if let Some(stats) = parallelism {
                stats.worker_selection_reason = Some(WorkerDecisionReason::DocumentCount);
            }
            let count = reader.count_matched_docs()?;
            let mut results = AggregationResults::default();
            // Key "0" matches `CollectAggregations::collect`'s enumeration of
            // the single aggregate.
            results.0.insert(
                "0".to_string(),
                tantivy::aggregation::agg_result::AggregationResult::MetricResult(
                    tantivy::aggregation::agg_result::MetricResult::Count(
                        tantivy::aggregation::metric::SingleMetricResult {
                            value: Some(count as f64),
                        },
                    ),
                ),
            );
            return Ok(results);
        }

        let (nworkers, parallel_cost) =
            aggregate_nworkers(index, &reader, query.clone(), &agg_req, solve_mvcc);

        let ambulkdelete_epoch = MetaPage::open(index).ambulkdelete_epoch();
        // Prune segments via `.stats` before publishing the segment claim list so workers never
        // claim or open segments that cannot match the query.
        let segment_ids = reader
            .candidate_segment_readers()
            .map(|(_, r)| SegmentDeletedDocs::new(r.segment_id(), r.num_deleted_docs()))
            .collect::<Vec<_>>();
        // Publish the bitmap claim table for the worker pool: rebuild the
        // leader's bitmap into this scan's own DSA area, mint one iteration state
        // per participant slot, and refresh the leader's cell (cloned into
        // `query`) with the shared view.
        let mut leader_bitmap_source = None;
        let bitmap_handle = bitmap_exec.and_then(|bitmap_exec| {
            let consumers = query.bitmap_consumer_count();
            if consumers == 0 {
                return None;
            }
            let segments: Vec<SegmentId> =
                segment_ids.iter().map(|entry| entry.segment_id()).collect();
            let handle = bitmap_exec.shared_source(consumers, &segments, nworkers as u32 + 1)?;
            if let Some(cell) = query.bitmap_cell()
                && let Some(source) = bitmap_exec.source()
            {
                cell.fill(source);
            }
            leader_bitmap_source = bitmap_exec.source();
            Some(handle)
        });
        let process = ParallelAggregation::new(
            index.oid(),
            &query,
            &agg_req,
            solve_mvcc,
            visibility_stats.is_some(),
            memory_limit,
            bucket_limit,
            segment_ids,
            reader.segment_view_for_parallel_workers(),
            ambulkdelete_epoch,
            bitmap_handle,
        )?;

        if let Some(stats) = parallelism.as_deref_mut() {
            stats.workers_requested = nworkers;
            stats.worker_selection_reason = Some(if parallel_cost.is_some() {
                WorkerDecisionReason::CostModel
            } else {
                WorkerDecisionReason::PerSegment
            });
            stats.cost = parallel_cost;
        }
        pgrx::debug1!(
            "requesting {nworkers} parallel workers, with parallel_leader_participation={}",
            *std::ptr::addr_of!(pg_sys::parallel_leader_participation)
        );
        if let Some(mut process) = launch_parallel_process!(
            ParallelAggregation<ParallelAggregationWorker>,
            process,
            WorkerStyle::Query,
            nworkers,
            16384
        ) {
            // signal our workers with the number of workers actually launched
            // they need this before they can begin checking out the correct segment counts
            let mut nlaunched = process.launched_workers();
            if let Some(stats) = parallelism {
                stats.workers_launched = nlaunched;
            }
            pgrx::debug1!("launched {nlaunched} workers");
            if pg_sys::parallel_leader_participation {
                nlaunched += 1;
                pgrx::debug1!(
                    "with parallel_leader_participation=true, actual worker count={nlaunched}"
                );
            }

            process
                .state_manager_mut()
                .object::<State>(0)?
                .unwrap()
                .set_launched_workers(nlaunched);

            // leader participation
            let mut agg_results = Vec::with_capacity(nlaunched);
            if pg_sys::parallel_leader_participation {
                let mut worker =
                    ParallelAggregationWorker::new_parallel_worker(*process.state_manager());
                if let Some(source) = leader_bitmap_source.clone() {
                    worker.attach_bitmap_source(source);
                }
                if let Some((result, stats)) = worker.execute_aggregate(
                    QueryWorkerStyle::ParallelLeader,
                    Some(expr_context),
                    Some(planstate),
                    None,
                )? {
                    if let Some(output) = visibility_stats.as_deref_mut() {
                        output.merge(stats);
                    }
                    agg_results.push(Ok(result));
                }
            }

            // wait for workers to finish, collecting their intermediate aggregate results
            for (_worker_number, message) in process {
                let (worker_results, stats) = postcard::from_bytes::<(
                    IntermediateAggregationResults,
                    VisibilityStats,
                )>(&message)?;
                if let Some(output) = visibility_stats.as_deref_mut() {
                    output.merge(stats);
                }

                agg_results.push(Ok(worker_results));
            }

            // have tantivy finalize the intermediate results from each worker
            let (mut aggregations, sums) = agg_req.into_execution_aggs()?;
            // normalize missing on terms here too before merge, but only for SQL-originated requests
            if agg_from_sql {
                let schema = index.schema()?;
                set_missing_on_terms(&mut aggregations, &schema, &use_min_sentinel_fields);
            }
            // Get the tokenizer manager from the index (has all custom tokenizers registered)
            let tokenizer_manager = reader.searcher().index().tokenizers().clone();
            let collector = DistributedAggregationCollector::from_aggs(
                aggregations.clone(),
                AggContextParams::new(
                    AggregationLimitsGuard::new(Some(memory_limit), Some(bucket_limit)),
                    tokenizer_manager,
                ),
            );
            finalize(collector.merge_fruits(agg_results)?, aggregations, sums)
        } else {
            // couldn't launch any workers, so we just execute the aggregate right here in this backend
            let segment_ids = reader
                .candidate_segment_readers()
                .map(|(_, r)| SegmentDeletedDocs::new(r.segment_id(), r.num_deleted_docs()))
                .collect::<Vec<_>>();
            let mut state = State::new(1, segment_ids.len());
            let mut worker = ParallelAggregationWorker::new_local(
                agg_req.clone(),
                query,
                segment_ids,
                reader.segment_view_for_parallel_workers(),
                ambulkdelete_epoch,
                index.oid(),
                solve_mvcc,
                visibility_stats.is_some(),
                memory_limit as _,
                bucket_limit as _,
                &mut state,
            );

            let worker_result = worker.execute_aggregate(
                QueryWorkerStyle::NonParallel,
                Some(expr_context),
                Some(planstate),
                Some(&reader),
            )?;
            if worker_result.is_none() && reader.segment_readers().is_empty() {
                return Ok(AggregationResults::default());
            }

            let (mut aggregations, sums) = agg_req.into_execution_aggs()?;
            if agg_from_sql {
                let schema = index.schema()?;
                set_missing_on_terms(&mut aggregations, &schema, &use_min_sentinel_fields);
            }
            let agg_results = if let Some((agg_results, stats)) = worker_result {
                if let Some(output) = visibility_stats {
                    output.merge(stats);
                }
                agg_results
            } else {
                let tokenizer_manager = reader.searcher().index().tokenizers().clone();
                DistributedAggregationCollector::from_aggs(
                    aggregations.clone(),
                    AggContextParams::new(
                        AggregationLimitsGuard::new(Some(memory_limit), Some(bucket_limit)),
                        tokenizer_manager,
                    ),
                )
                .merge_fruits(Vec::new())?
            };
            finalize(agg_results, aggregations, sums)
        }
    }
}

// Sentinel strings for NULL values in terms aggregations (used for text/json columns).
// Using longer prefixes and extreme Unicode codepoints to minimize collision risk.
pub const NULL_SENTINEL_MIN: &str = "\u{0000}\u{0000}\u{0000}\u{0000}__PDB_NULL__"; // Sorts BEFORE other strings
pub const NULL_SENTINEL_MAX: &str = "\u{10FFFF}\u{10FFFF}\u{10FFFF}\u{10FFFF}__PDB_NULL__"; // Sorts AFTER other strings (max Unicode codepoint)

// recursively set a `missing` bucket on all terms aggregations so NULL values produce a group
fn set_missing_on_terms(
    aggs: &mut Aggregations,
    schema: &SearchIndexSchema,
    use_min_sentinel_fields: &HashSet<String>,
) {
    use crate::schema::SearchFieldType;

    for (
        name,
        Aggregation {
            agg,
            sub_aggregation,
        },
    ) in aggs.iter_mut()
    {
        let is_sql_groupby_terms =
            name == crate::postgres::customscan::aggregatescan::build::GroupedKey::NAME;
        if let AggregationVariants::Terms(terms) = agg
            && terms.missing.is_none()
            // SQL GROUP BY on an array column always groups on `UNNEST(col)`. In PostgreSQL,
            // `UNNEST(NULL)` and `UNNEST('{}')` produce zero rows rather than a NULL group,
            // so do not synthesize a missing bucket for SQL GROUP BY array fields.
            // User-provided `pdb.agg()` terms aggregations keep their existing missing behavior.
            && !(is_sql_groupby_terms
                && schema
                    .search_field_with_data(&terms.field)
                    .is_some_and(|(_, data)| data.is_array))
        {
            // use_min determines if we use MIN sentinels (sort first) or MAX sentinels (sort last)
            let use_min = use_min_sentinel_fields.contains(&terms.field);
            // NOTE: We must use type-appropriate sentinels because Tantivy's terms aggregation
            // sorts buckets by their key type. Using mismatched types (e.g., string sentinel
            // for numeric column) would break the sort order.
            //
            // WARNING: Numeric sentinels (i64::MIN/MAX, u64::MAX, f64::MIN/MAX) could
            // theoretically collide with valid data values, though this is unlikely in practice.
            // TODO: Consider improving Tantivy's NULL handling in aggregates to avoid this.
            let sentinel = match schema.get_field_type(&terms.field) {
                Some(SearchFieldType::I64(_)) => Some(if use_min {
                    Key::I64(i64::MIN)
                } else {
                    Key::I64(i64::MAX)
                }),
                Some(SearchFieldType::Date(_)) => {
                    // DateTime fields: Tantivy's terms aggregation doesn't accept Key::I64
                    // for DateTime columns (it validates the Key type against column type).
                    // We skip setting a missing value, which means NULL dates will be
                    // excluded from GROUP BY results rather than appearing as a separate group.
                    // This matches standard SQL behavior where NULLs are typically excluded
                    // from aggregations unless explicitly handled.
                    //
                    // As of v0.24.1 (DATETIME_I64_STORAGE_VERSION), this is a legacy-only
                    // codepath: new indexes store datetime values as i64 and so use the
                    // I64 sentinel arm above.
                    None
                }
                Some(SearchFieldType::U64(_)) => {
                    // For U64, 0 is a common value so we use string for MIN
                    Some(if use_min {
                        Key::Str(NULL_SENTINEL_MIN.to_string())
                    } else {
                        Key::U64(u64::MAX)
                    })
                }
                Some(SearchFieldType::F64(_)) => Some(if use_min {
                    Key::F64(f64::MIN)
                } else {
                    Key::F64(f64::MAX)
                }),
                Some(SearchFieldType::Bool(_)) => Some(if use_min {
                    Key::Str(NULL_SENTINEL_MIN.to_string())
                } else {
                    Key::Str(NULL_SENTINEL_MAX.to_string())
                }),
                _ => {
                    // Default for text/json/etc - string sentinels are safe here
                    Some(if use_min {
                        Key::Str(NULL_SENTINEL_MIN.to_string())
                    } else {
                        Key::Str(NULL_SENTINEL_MAX.to_string())
                    })
                }
            };
            terms.missing = sentinel;
        }
        set_missing_on_terms(sub_aggregation, schema, use_min_sentinel_fields);
    }
}

/// True for a bucket key that stands in for NULL: the sentinels
/// [`set_missing_on_terms`] chooses per column type.
fn is_missing_sentinel(key: &serde_json::Value) -> bool {
    match key {
        serde_json::Value::String(s) => s == NULL_SENTINEL_MAX || s == NULL_SENTINEL_MIN,
        serde_json::Value::Number(n) => {
            n.as_i64().is_some_and(|v| v == i64::MAX || v == i64::MIN)
                || n.as_u64().is_some_and(|v| v == u64::MAX)
                || n.as_f64().is_some_and(|v| v == f64::MAX || v == f64::MIN)
        }
        _ => false,
    }
}

/// Walk the json value looking for NULL sentinel "key" values where they would be in a
/// `pdb.agg('{"terms":{...` agg query, and if found, replace the sentinel with null
pub fn scrub_missing_sentinel_value(val: &mut serde_json::Value) {
    if let Some(buckets) = val.get_mut("buckets").and_then(|v| v.as_array_mut()) {
        for bucket in buckets.iter_mut().filter_map(|b| b.as_object_mut()) {
            for (k, v) in bucket {
                match (k.as_str(), &v) {
                    ("key", key) if is_missing_sentinel(key) => {
                        *v = serde_json::Value::Null;
                    }
                    (_, serde_json::Value::Object(_)) => {
                        scrub_missing_sentinel_value(v);
                    }
                    _ => (),
                }
            }
        }
    }
}

#[cfg(test)]
mod scrub_missing_sentinel_value_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn replaces_min_sentinel_key_with_null() {
        let mut input = json!({
            "buckets": [
                { "key": NULL_SENTINEL_MIN, "doc_count": 5 }
            ]
        });
        scrub_missing_sentinel_value(&mut input);
        assert_eq!(input["buckets"][0]["key"], serde_json::Value::Null);
        assert_eq!(input["buckets"][0]["doc_count"], 5);
    }

    #[test]
    fn replaces_max_sentinel_key_with_null() {
        let mut input = json!({
            "buckets": [
                { "key": NULL_SENTINEL_MAX, "doc_count": 3 }
            ]
        });
        scrub_missing_sentinel_value(&mut input);
        assert_eq!(input["buckets"][0]["key"], serde_json::Value::Null);
        assert_eq!(input["buckets"][0]["doc_count"], 3);
    }

    #[test]
    fn replaces_only_sentinel_keys_in_mixed_buckets() {
        let mut input = json!({
            "buckets": [
                { "key": "alpha", "doc_count": 1 },
                { "key": NULL_SENTINEL_MAX, "doc_count": 2 },
                { "key": "beta", "doc_count": 3 },
                { "key": NULL_SENTINEL_MIN, "doc_count": 4 }
            ]
        });
        scrub_missing_sentinel_value(&mut input);
        assert_eq!(input["buckets"][0]["key"], "alpha");
        assert_eq!(input["buckets"][1]["key"], serde_json::Value::Null);
        assert_eq!(input["buckets"][2]["key"], "beta");
        assert_eq!(input["buckets"][3]["key"], serde_json::Value::Null);
    }

    #[test]
    fn leaves_normal_string_keys_unchanged() {
        let mut input = json!({
            "buckets": [
                { "key": "alpha", "doc_count": 1 },
                { "key": "", "doc_count": 2 }
            ]
        });
        let original = input.clone();
        scrub_missing_sentinel_value(&mut input);
        assert_eq!(input, original);
    }

    #[test]
    fn leaves_numeric_keys_unchanged() {
        let mut input = json!({
            "buckets": [
                { "key": 42, "doc_count": 1 },
                { "key": -1, "doc_count": 2 },
                { "key": 3.444, "doc_count": 3 }
            ]
        });
        let original = input.clone();
        scrub_missing_sentinel_value(&mut input);
        assert_eq!(input, original);
    }

    #[test]
    fn leaves_boolean_and_null_keys_unchanged() {
        let mut input = json!({
            "buckets": [
                { "key": true, "doc_count": 1 },
                { "key": null, "doc_count": 2 }
            ]
        });
        let original = input.clone();
        scrub_missing_sentinel_value(&mut input);
        assert_eq!(input, original);
    }

    #[test]
    fn returns_unchanged_when_no_buckets_field() {
        let mut input = json!({
            "value": 42,
            "other": "data"
        });
        let original = input.clone();
        scrub_missing_sentinel_value(&mut input);
        assert_eq!(input, original);
    }

    #[test]
    fn returns_unchanged_when_buckets_is_not_array() {
        let mut input = json!({ "buckets": "not an array" });
        let original = input.clone();
        scrub_missing_sentinel_value(&mut input);
        assert_eq!(input, original);
    }

    #[test]
    fn handles_empty_buckets_array() {
        let mut input = json!({ "buckets": [] });
        let original = input.clone();
        scrub_missing_sentinel_value(&mut input);
        assert_eq!(input, original);
    }

    #[test]
    fn returns_unchanged_when_top_level_is_not_object() {
        let mut input = json!([
            { "buckets": [{ "key": NULL_SENTINEL_MIN }] }
        ]);
        let original = input.clone();
        scrub_missing_sentinel_value(&mut input);
        assert_eq!(input, original);
    }

    #[test]
    fn recurses_into_subagg_buckets() {
        let mut input = json!({
            "buckets": [
                {
                    "key": NULL_SENTINEL_MAX,
                    "doc_count": 1,
                    "sub": {
                        "buckets": [
                            { "key": NULL_SENTINEL_MIN, "doc_count": 1 }
                        ]
                    }
                }
            ]
        });
        scrub_missing_sentinel_value(&mut input);
        assert_eq!(input["buckets"][0]["key"], serde_json::Value::Null);
        assert_eq!(
            input["buckets"][0]["sub"]["buckets"][0]["key"],
            serde_json::Value::Null
        );
    }
}

pub use index_read::aggregate::{COLLECTOR_BATCH_SIZE, interrupt_collector, mvcc_collector};

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{from_value, json};
    use tantivy::aggregation::intermediate_agg_result::{
        IntermediateKey, IntermediateMetricResult, IntermediateTermBucketEntry,
        IntermediateTermBucketResult,
    };
    use tantivy::aggregation::metric::IntermediateStats;

    fn max_exact_sum_rows(input_bits: u32) -> u64 {
        1_u64 << (f64::MANTISSA_DIGITS - (input_bits - 1))
    }

    #[test]
    fn large_integer_sums_use_the_observed_input_bound() {
        let rows = max_exact_sum_rows(i32::BITS);
        let magnitude = u64::from(i32::MIN.unsigned_abs());
        assert!(sum_is_exact(rows, magnitude));
        assert!(sum_is_exact(rows + 2, 1));
        assert!(!sum_is_exact(rows + 2, magnitude));
        assert!(!sum_is_exact(u64::MAX, magnitude));
    }

    #[test]
    fn integer_sum_row_limit_includes_the_last_exact_total() {
        let exact_limit = 1_u64 << f64::MANTISSA_DIGITS;
        for (bits, magnitude) in [
            (i16::BITS, u64::from(i16::MIN.unsigned_abs())),
            (i32::BITS, u64::from(i32::MIN.unsigned_abs())),
        ] {
            let rows = max_exact_sum_rows(bits);
            assert!(sum_is_exact(rows, magnitude));
            assert!(!sum_is_exact(rows + 1, magnitude));
            assert_eq!(rows * magnitude, exact_limit);
            let one_more = rows * magnitude + 1;
            assert_ne!(one_more as f64 as u64, one_more);
        }
    }

    fn checked_sum_request(native: bool) -> (Aggregations, CheckedSum) {
        let mut sum = json!({"field":"score"});
        if native {
            sum["none_if_no_match"] = true.into();
        }
        let mut request = from_value(json!({
            "grouped": {"terms":{"field":"tags","size":1},"aggs":{"0":{"sum":sum}}}
        }))
        .unwrap();
        let mut sums = collect_group_sum_stats(&mut request);
        assert_eq!(sums.len(), 1);
        let checked = sums.pop().unwrap();
        assert_eq!(checked.key, "0");
        assert_eq!(checked.native, native);
        let metric = &request[GroupedKey::NAME].sub_aggregation["0"].agg;
        assert!(matches!(metric, AggregationVariants::Stats(stats) if stats.field == "score"));
        (request, checked)
    }

    #[test]
    fn grouped_sums_check_every_finalized_bucket_only_on_overflow() {
        let exact = 1_u64 << f64::MANTISSA_DIGITS;
        let minimum = f64::from(i32::MIN);
        let rows = exact / u64::from(i32::MIN.unsigned_abs()) + 2;
        let (_, sum) = checked_sum_request(true);
        let bucket = |stats: IntermediateStats| {
            let mut sub_aggregation = AggregationResults::default();
            sub_aggregation.0.insert(
                sum.key.clone(),
                AggregationResult::MetricResult(MetricResult::Stats(stats.finalize())),
            );
            BucketEntry {
                key: Key::Str("a".into()),
                key_as_string: None,
                doc_count: rows.max(stats.count()),
                sub_aggregation,
            }
        };
        let ones = bucket(IntermediateStats::from_parts(rows, rows as f64, 1.0, 1.0));
        let sparse = bucket(IntermediateStats::from_parts(1, minimum, minimum, minimum));
        let rounded = bucket(IntermediateStats::from_parts(
            rows,
            -(exact as f64),
            minimum,
            0.0,
        ));
        let mut in_cap = [bucket(IntermediateStats::from_parts(
            rows, minimum, minimum, 0.0,
        ))];
        let maximum = f64::from(i32::MAX);
        let count = rows - 1;
        let same_sign = maximum + (count - 1) as f64;
        let constant = minimum * count as f64;
        let mut large = [
            bucket(IntermediateStats::from_parts(
                count, same_sign, 1.0, maximum,
            )),
            bucket(IntermediateStats::from_parts(
                count, constant, minimum, minimum,
            )),
        ];
        let mixed = IntermediateStats::from_parts(rows, minimum + maximum, minimum, maximum);
        let rounded_constant =
            IntermediateStats::from_parts(count, maximum * count as f64, maximum, maximum);
        let too_many = (1_u64 << i32::BITS) + 1;
        let out_of_range =
            IntermediateStats::from_parts(too_many, minimum * too_many as f64, minimum, minimum);
        let rejected = [
            bucket(mixed),
            bucket(rounded_constant),
            bucket(out_of_range),
        ];
        let json_rows = 2 * (count - 1) + 1;
        let json_total = minimum * json_rows as f64;
        let native_only = bucket(IntermediateStats::from_parts(
            json_rows, json_total, minimum, minimum,
        ));
        let (_, custom) = checked_sum_request(false);
        let sums = [sum];
        let mut safe = [ones.clone(), sparse];
        restore_group_sums(&mut safe, &sums, true).unwrap();
        assert_eq!(
            safe[0].sub_aggregation.0["0"],
            AggregationResult::MetricResult(MetricResult::Sum((rows as f64).into()))
        );
        let mut rounded_second = [ones.clone(), rounded.clone()];
        let error = restore_group_sums(&mut rounded_second, &sums, true).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Cannot guarantee an exact integer sum")
        );
        let mut with_offset = [rounded, ones];
        let error = restore_group_sums(&mut with_offset, &sums, true).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Cannot guarantee an exact integer sum")
        );
        restore_group_sums(&mut in_cap, &sums, false).unwrap();
        assert_eq!(
            in_cap[0].sub_aggregation.0["0"],
            AggregationResult::MetricResult(MetricResult::Sum(minimum.into()))
        );
        for entry in rejected {
            assert!(restore_group_sums(&mut [entry], &sums, true).is_err());
        }
        restore_group_sums(&mut large, &sums, true).unwrap();
        for (entry, expected) in large.iter().zip([same_sign, constant]) {
            assert_eq!(
                entry.sub_aggregation.0["0"],
                AggregationResult::MetricResult(MetricResult::Sum(expected.into()))
            );
        }
        let mut native = [native_only.clone()];
        restore_group_sums(&mut native, &sums, true).unwrap();
        assert_eq!(
            native[0].sub_aggregation.0["0"],
            AggregationResult::MetricResult(MetricResult::Sum(json_total.into()))
        );
        let error = restore_group_sums(&mut [native_only], &[custom], true).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Cannot guarantee an exact integer sum")
        );
    }

    #[test]
    fn grouped_sums_distinguish_limit_from_segment_and_merged_overflow() {
        const CAP: u32 = 2;
        let rows = (1_u64 << (f64::MANTISSA_DIGITS - (i32::BITS - 1))) + 2;
        let stats =
            IntermediateStats::from_parts(rows, -1.0, f64::from(i32::MIN), f64::from(i32::MAX));
        let (request, sum) = checked_sum_request(true);
        let mut sub_aggregation = IntermediateAggregationResults::default();
        sub_aggregation
            .push(
                sum.key.clone(),
                IntermediateAggregationResult::Metric(IntermediateMetricResult::Stats(stats)),
            )
            .unwrap();
        let sums = [sum];
        let run = |groups: u32, omitted: u64| {
            let entries = (0..groups).map(|idx| {
                (
                    IntermediateKey::Str(idx.to_string()),
                    IntermediateTermBucketEntry {
                        doc_count: rows,
                        sub_aggregation: sub_aggregation.clone(),
                    },
                )
            });
            let mut merged = IntermediateAggregationResults::default();
            let buckets = IntermediateTermBucketResult::new(entries, omitted, 0);
            merged
                .push(
                    GroupedKey::NAME.into(),
                    IntermediateAggregationResult::Bucket(IntermediateBucketResult::Terms {
                        buckets,
                    }),
                )
                .unwrap();
            finalize_guarded_groups(
                merged,
                request.clone(),
                &sums,
                AggregationLimitsGuard::new(None, Some(CAP)),
                CAP,
                true,
            )
        };
        run(CAP, 0).unwrap();
        for (groups, omitted) in [(CAP + 1, 0), (CAP, 1)] {
            let error = run(groups, omitted).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("Cannot guarantee an exact integer sum")
            );
        }
    }

    #[test]
    fn segment_deleted_docs_round_trips() {
        let id = SegmentId::generate_random();
        let entry = SegmentDeletedDocs::new(id, 42);

        assert_eq!(entry.segment_id(), id);
        assert_eq!(entry.deleted_docs, 42);
    }

    #[test]
    fn segment_deleted_docs_bytes_match_fields() {
        let entry = SegmentDeletedDocs {
            segment_id_bytes: [1; 16],
            deleted_docs: 99,
        };
        let bytes = bytemuck::bytes_of(&entry);
        assert_eq!(bytes.len(), size_of::<SegmentDeletedDocs>());
        assert_eq!(&bytes[..16], &[1u8; 16]);
    }

    #[test]
    fn config_solve_mvcc_accessor() {
        let mut config: Config = bytemuck::Zeroable::zeroed();
        assert!(!config.solve_mvcc());
        config.solve_mvcc = 1;
        assert!(config.solve_mvcc());
        config.solve_mvcc = 2;
        assert!(config.solve_mvcc());
    }

    #[test]
    fn config_collect_visibility_stats_accessor() {
        let mut config: Config = bytemuck::Zeroable::zeroed();
        assert!(!config.collect_visibility_stats());
        config.collect_visibility_stats = 1;
        assert!(config.collect_visibility_stats());
        config.collect_visibility_stats = 2;
        assert!(config.collect_visibility_stats());
    }

    #[test]
    fn config_zeroed_has_no_uninit_padding() {
        let config: Config = bytemuck::Zeroable::zeroed();
        let bytes = bytemuck::bytes_of(&config);
        assert_eq!(bytes[4..8], [0; 4]);
        assert_eq!(bytes[18..24], [0; 6]);
        assert_eq!(bytes[36..40], [0; 4]);
        assert_eq!(bytes.len(), 40);
    }

    #[test]
    fn state_zeroed_has_no_uninit_padding() {
        let state: State = bytemuck::Zeroable::zeroed();
        let bytes = bytemuck::bytes_of(&state);
        assert_eq!(bytes[4..8], [0; 4]);
        assert_eq!(bytes.len(), 24);
    }
}
