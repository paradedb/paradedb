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

//! Shared Arrow columnar Top-K and per-segment deferred Top-K engine.
//!
//! Both `FusedTopK` (the `topk_as_agg` accumulator inside `AggregateExec`) and
//! `SegmentedTopKExec` (the standalone `ExecutionPlan` with `DynamicFilterPhysicalExpr`
//! pushdown) build on this core:
//!
//! - `TopKConfig` describes the batch layout (`payload ++ evaluated_sort_cols`) and sort
//!   specification (`sort`, `k`, optional `distinct` + `ctid_positions`).
//! - `TopKBucket` maintains at most `k` rows in `sort` order using Arrow comparison kernels
//!   (`could_enter_cutoff`), `lexsort_to_indices`, `interleave_record_batch`, and
//!   `BatchCoalescer` compaction so input batches are never pinned.
//! - `SegmentedTopK` partitions incoming rows by `Option<SegmentOrdinal>` when one or more
//!   sort keys carry State 1 deferred `UInt64` term ordinals (`None` when every deferred
//!   sort key on a row is NULL), maintains one `TopKBucket` per bucket, and prunes dominated
//!   rows and buckets via a cross-segment `prefix_cutoff` whenever non-deferred sort keys
//!   precede the first deferred sort key.

use std::sync::Arc;

use arrow_array::cast::AsArray;
use arrow_array::types::UInt64Type;
use arrow_array::{
    Array, ArrayRef, BooleanArray, RecordBatch, RecordBatchOptions, Scalar, UInt32Array,
};
use arrow_schema::{SchemaRef, SortOptions};
use arrow_select::coalesce::BatchCoalescer;
use arrow_select::concat::concat_batches;
use arrow_select::filter::filter_record_batch;
use arrow_select::interleave::interleave_record_batch;
use arrow_select::take::{take, take_record_batch};
use datafusion::arrow::compute::{SortColumn, not};
use datafusion::common::float_semantics::normalize_floats;
use datafusion::common::utils::memory::RecordBatchMemoryCounter;
use datafusion::common::{Result, internal_err};
use datafusion::scalar::ScalarValue;
use tantivy::SegmentOrdinal;

use crate::api::HashMap;
use crate::postgres::customscan::datafusion::fill_nulls_u64;
use crate::scan::deferred_encode::{DeferredColumn, DeferredValue};

/// Immutable configuration shared across all buckets of a Top-K collector.
pub(crate) struct TopKConfig {
    pub schema: SchemaRef,
    pub key_schema: SchemaRef,
    pub k: usize,
    /// Row positions with their sort options: the ordering columns, one per
    /// ORDER BY key with its direction, followed in distinct mode by every
    /// non-ctid payload column (default options), so that it is the full
    /// distinct key. Empty without an ORDER BY or DISTINCT.
    pub sort: Vec<(usize, Option<SortOptions>)>,
    /// Payload positions of the ctid columns.
    pub ctid_positions: Vec<usize>,
    pub distinct: bool,
    /// Where the payload ends and the ordering columns begin.
    pub num_payload_fields: usize,
}

impl TopKConfig {
    pub fn new(
        schema: SchemaRef,
        sort: Vec<(usize, Option<SortOptions>)>,
        ctid_positions: Vec<usize>,
        k: usize,
        distinct: bool,
        num_payload_fields: usize,
    ) -> Result<Self> {
        let sort_pos: Vec<_> = sort.iter().map(|(i, _)| *i).collect();
        let key_schema = Arc::new(schema.project(&sort_pos)?);
        Ok(Self {
            schema,
            key_schema,
            k,
            sort,
            ctid_positions,
            distinct,
            num_payload_fields,
        })
    }

    pub fn normalized_key_batch(&self, batch: &RecordBatch) -> Result<RecordBatch> {
        let batch_cols = batch.columns();
        let columns: Vec<_> = self
            .sort
            .iter()
            .map(|(i, _)| normalize_floats(&batch_cols[*i]))
            .collect();
        let options = RecordBatchOptions::new().with_row_count(Some(batch.num_rows()));
        Ok(RecordBatch::try_new_with_options(
            Arc::clone(&self.key_schema),
            columns,
            &options,
        )?)
    }
}

/// A single sorted Top-K buffer holding at most K rows and their normalized sort keys.
pub(crate) struct TopKBucket {
    /// At most K rows in `sort` order, so the last row is the worst; in arrival
    /// order when `sort` is empty.
    entries: RecordBatch,
    /// A key-only subset of `entries` in which the keys have been normalized to facilitate
    /// comparisons according to PostgreSQL semantics. Sorted in the same order.
    normalized_keys: RecordBatch,
}

impl TopKBucket {
    pub fn empty(cfg: &TopKConfig) -> Self {
        Self {
            entries: RecordBatch::new_empty(Arc::clone(&cfg.schema)),
            normalized_keys: RecordBatch::new_empty(Arc::clone(&cfg.key_schema)),
        }
    }

    pub fn num_rows(&self) -> usize {
        self.entries.num_rows()
    }

    /// The `sort` columns of the worst row, one single-row array each, once the
    /// state is full. `None` while it is not, so that nothing is filtered.
    pub fn worst_key(&self, k: usize) -> Option<Vec<ArrayRef>> {
        if self.normalized_keys.num_rows() < k {
            None
        } else {
            let last = self.normalized_keys.num_rows() - 1;
            Some(
                self.normalized_keys
                    .columns()
                    .iter()
                    .map(|c| c.slice(last, 1))
                    .collect(),
            )
        }
    }

    /// Which rows of `key_batch` could still enter this bucket: all of them while it is
    /// not full, otherwise those sorting at or before the worst row on `cfg.sort`.
    fn could_enter(&self, cfg: &TopKConfig, key_batch: &RecordBatch) -> Result<BooleanArray> {
        let Some(worst) = self.worst_key(cfg.k) else {
            return Ok(BooleanArray::from(vec![true; key_batch.num_rows()]));
        };
        could_enter_cutoff(&cfg.sort, &worst, key_batch.columns(), key_batch.num_rows())
    }

    /// The normalized `sort` columns over state ++ `batch_keys`, in that order, so that an index
    /// below `entries.num_rows()` names a state row and anything else a row of
    /// `batch_keys` (see `pick_indices_from_sorted_concat`).
    fn concatenated_sort_columns(
        &self,
        cfg: &TopKConfig,
        batch_keys: &RecordBatch,
    ) -> Result<Vec<SortColumn>> {
        use datafusion::arrow::compute::concat;

        self.normalized_keys
            .columns()
            .iter()
            .zip(batch_keys.columns().iter())
            .zip(cfg.sort.iter().map(|(_, opt)| opt))
            .map(|((state_keys, incoming_keys), sort_opts)| {
                Ok(SortColumn {
                    values: concat(&[state_keys, incoming_keys])?,
                    options: *sort_opts,
                })
            })
            .collect()
    }

    fn pick_indices_from_sorted_concat(&self, i: u32) -> (usize, usize) {
        let i = i as usize;
        let n = self.entries.num_rows();
        if i < n { (0, i) } else { (1, i - n) }
    }

    /// Returns `(entries batch, keys batch)`.
    fn new_batches_from_sorted(
        &self,
        order: &UInt32Array,
        incoming_full: &RecordBatch,
        incoming_keys: &RecordBatch,
    ) -> Result<(RecordBatch, RecordBatch)> {
        let picks: Vec<_> = order
            .values()
            .iter()
            .map(|i| self.pick_indices_from_sorted_concat(*i))
            .collect();
        let entries_batch = interleave_record_batch(&[&self.entries, incoming_full], &picks)?;
        let keys_batch = interleave_record_batch(&[&self.normalized_keys, incoming_keys], &picks)?;
        Ok((entries_batch, keys_batch))
    }

    /// Rebuild `entries` and `normalized_keys` through a `BatchCoalescer`. The kernels in `absorb`
    /// share `Utf8View`/`BinaryView` data buffers instead of copying them, so
    /// without this the K-row state would pin whole input batches (and `size`
    /// would report them). The coalescer copies sparse view buffers into a
    /// compact one and leaves everything else alone.
    pub fn compact(&mut self, cfg: &TopKConfig) -> Result<()> {
        if self.entries.num_rows() == 0 {
            return Ok(());
        }
        let (entries_batch, keys_batch) = self.drain(cfg);
        self.entries = compact_batch(&cfg.schema, entries_batch)?;
        self.normalized_keys = compact_batch(&cfg.key_schema, keys_batch)?;
        Ok(())
    }

    /// Admits the rows of `batch` (a row of `cfg.schema`: payload then ordering
    /// columns) that belong in the K best, and returns whether `entries` was
    /// replaced.
    pub fn absorb(&mut self, cfg: &TopKConfig, batch: &RecordBatch) -> Result<bool> {
        use datafusion::arrow::compute::{concat, lexsort_to_indices, partition};

        if cfg.k == 0 {
            return Ok(false);
        }

        // Arrival mode (no ORDER BY, no DISTINCT) admits in arrival order, so once
        // full nothing later can enter: skip the batch outright.
        if !cfg.distinct && cfg.sort.is_empty() && self.entries.num_rows() == cfg.k {
            return Ok(false);
        }

        let normalized_key_batch = cfg.normalized_key_batch(batch)?;
        let survivors_pred = self.could_enter(cfg, &normalized_key_batch)?;

        // 1) kernel-based prefilter against the worst row
        let survivors = filter_record_batch(batch, &survivors_pred)?;
        let survivor_keys = filter_record_batch(&normalized_key_batch, &survivors_pred)?;
        if survivors.num_rows() == 0 {
            // nothing can enter
            return Ok(false);
        }

        // 1a) Arrival mode, not yet full: take enough survivors to fill k and call it good.
        if cfg.sort.is_empty() {
            let sk = (cfg.k - self.entries.num_rows()).min(survivors.num_rows());
            let enough_survivors = survivors.slice(0, sk);
            self.entries = concat_batches(&cfg.schema, [&self.entries, &enough_survivors])?;
            let enough_survivor_keys = survivor_keys.slice(0, sk);
            self.normalized_keys = concat_batches(
                &cfg.key_schema,
                [&self.normalized_keys, &enough_survivor_keys],
            )?;
            return Ok(true);
        }

        // 2) Sort (state ++ survivors)
        let sort_columns = self.concatenated_sort_columns(cfg, &survivor_keys)?;
        // DISTINCT collapses duplicates after the sort, so every survivor must be
        // placed; non-DISTINCT is purely sort order, so only the top k are needed.
        let sort_limit = if cfg.distinct { None } else { Some(cfg.k) };
        let order = lexsort_to_indices(&sort_columns, sort_limit)?;

        if cfg.distinct {
            // 3) materialize the full key in sorted order, so that equal rows are
            // adjacent and `partition` yields one range per distinct group
            let sorted_keys: Vec<_> = sort_columns
                .iter()
                .map(|c| Ok(take(c.values.as_ref(), &order, None)?))
                .collect::<Result<_>>()?;
            let ranges = partition(&sorted_keys)?.ranges();

            // prep ctids in the same order, filling NULLS with u64::MAX so they sort last in min_by
            let ctids: Vec<_> = cfg
                .ctid_positions
                .iter()
                .map(|idx| {
                    let arr = take(
                        &concat(&[self.entries.column(*idx), survivors.column(*idx)])?,
                        &order,
                        None,
                    )?;
                    fill_nulls_u64(arr, u64::MAX)
                })
                .collect::<Result<_>>()?;
            let ctids: Vec<_> = ctids
                .iter()
                .map(|a| a.as_primitive::<UInt64Type>())
                .collect();

            // 4) For each of the first k groups, pick one row to represent it.
            let mut picks = Vec::with_capacity(cfg.k.min(ranges.len()));
            for range in ranges.iter().take(cfg.k) {
                // Every row of a group carries the same key values, so for the
                // output any row will do; without ctid columns the pick cannot be
                // observed at all.
                if range.len() == 1 || ctids.is_empty() {
                    picks.push(self.pick_indices_from_sorted_concat(order.value(range.start)));
                    continue;
                }

                // Otherwise take the row with the lexicographically smallest ctid
                // tuple, NULLs last (mapped to u64::MAX). Like a group-by's
                // `min(ctid)`, that is a property of the group's rows, not of the
                // order they arrived or sorted in, so the state is the same
                // whatever the batching.
                let sorted_order_min_ctid_idx = range
                    .clone()
                    .min_by(|a, b| {
                        let at = ctids.iter().map(|c| c.value(*a));
                        let bt = ctids.iter().map(|c| c.value(*b));
                        at.cmp(bt)
                    })
                    .expect("should always produce a value since range.len() > 0");
                picks.push(
                    self.pick_indices_from_sorted_concat(order.value(sorted_order_min_ctid_idx)),
                );
            }

            // 5) Construct the new record batch and keys accordingly
            self.entries = interleave_record_batch(&[&self.entries, &survivors], &picks)?;
            self.normalized_keys =
                interleave_record_batch(&[&self.normalized_keys, &survivor_keys], &picks)?;
            Ok(true)
        } else {
            // 3) Interleave the record batches based on sort order
            let (new_entries, new_keys) =
                self.new_batches_from_sorted(&order, &survivors, &survivor_keys)?;
            self.entries = new_entries;
            self.normalized_keys = new_keys;
            Ok(true)
        }
    }

    /// Return the existing record batch and normalized key batch, and replace them with empty ones.
    pub fn drain(&mut self, cfg: &TopKConfig) -> (RecordBatch, RecordBatch) {
        let mut entries_res = RecordBatch::new_empty(Arc::clone(&cfg.schema));
        std::mem::swap(&mut self.entries, &mut entries_res);
        let mut keys_res = RecordBatch::new_empty(Arc::clone(&cfg.key_schema));
        std::mem::swap(&mut self.normalized_keys, &mut keys_res);
        (entries_res, keys_res)
    }

    pub fn memory_usage(&self) -> usize {
        let mut counter = RecordBatchMemoryCounter::new();
        counter.count_batch(&self.entries);
        counter.count_batch(&self.normalized_keys);
        counter.memory_usage()
    }
}

fn compact_batch(schema: &SchemaRef, batch: RecordBatch) -> Result<RecordBatch> {
    let mut coalescer = BatchCoalescer::new(Arc::clone(schema), batch.num_rows());
    coalescer.push_batch(batch)?;
    coalescer.finish_buffered_batch()?;
    Ok(coalescer
        .next_completed_batch()
        .expect("one pushed batch should always yield one finished batch"))
}

/// Per-segment Top-K state used when one or more non-DISTINCT ORDER BY keys are
/// State 1 deferred `UInt64` term ordinals.
///
/// Within one Tantivy segment, State 1 term ordinals preserve exact lexicographic
/// string order and equality under raw `u64` comparisons. Incoming rows are routed
/// into one `TopKBucket` per `Option<SegmentOrdinal>` (`None` when all deferred sort
/// columns are NULL on a row), and `drain_to_batch` emits their union.
///
/// When non-deferred sort keys precede the first deferred sort key (`prefix_len > 0`),
/// a cross-segment `prefix_cutoff` prunes dominated incoming rows before bucketing and
/// prunes dominated buckets on drain.
///
/// A row of a plain segment has no term ordinal. After `split_plain_rows`, such a row is kept
/// out of the buckets in `plain_rows`, and the owner compares those rows by value.
pub(crate) struct SegmentedTopK {
    deferred_sort_cols: Vec<usize>,
    prefix_len: usize,
    buckets: HashMap<Option<SegmentOrdinal>, TopKBucket>,
    /// Whether `absorb` moves the rows of plain segments to `plain_rows`.
    splits_plain_rows: bool,
    plain_rows: Vec<RecordBatch>,
    prefix_cutoff: Option<Vec<ArrayRef>>,
}

impl SegmentedTopK {
    pub fn new(deferred_sort_cols: Vec<usize>, prefix_len: usize) -> Self {
        Self {
            deferred_sort_cols,
            prefix_len,
            buckets: HashMap::default(),
            splits_plain_rows: false,
            plain_rows: Vec::new(),
            prefix_cutoff: None,
        }
    }

    /// The owner calls this when a deferred sort column has a plain segment, because the split
    /// is a pass over every batch.
    pub fn split_plain_rows(&mut self) {
        self.splits_plain_rows = true;
    }

    pub fn num_plain_rows(&self) -> usize {
        self.plain_rows.iter().map(RecordBatch::num_rows).sum()
    }

    /// Removes the plain rows and returns them as one batch of `cfg.schema`.
    pub fn take_plain_rows(&mut self, cfg: &TopKConfig) -> Result<RecordBatch> {
        let batches = std::mem::take(&mut self.plain_rows);
        Ok(concat_batches(&cfg.schema, &batches)?)
    }

    /// Adds `batch`, rows of `cfg.schema` with a doc address in a deferred sort column, to the
    /// plain rows. The copy keeps the input batch's view buffers from staying in memory.
    pub fn put_plain_rows(&mut self, cfg: &TopKConfig, batch: RecordBatch) -> Result<()> {
        if batch.num_rows() > 0 {
            self.plain_rows.push(compact_batch(&cfg.schema, batch)?);
        }
        Ok(())
    }

    pub fn prefix_len(&self) -> usize {
        self.prefix_len
    }

    pub fn num_buckets(&self) -> usize {
        self.buckets.len()
    }

    /// Number of non-NULL segment buckets seen (excludes the all-NULL `None` bucket).
    pub fn num_segments(&self) -> usize {
        self.buckets.keys().filter(|seg| seg.is_some()).count()
    }

    /// The 1-row worst key for `seg` once that bucket has accumulated `k` rows.
    pub fn bucket_worst_key(&self, seg: Option<SegmentOrdinal>, k: usize) -> Option<Vec<ArrayRef>> {
        self.buckets.get(&seg).and_then(|b| b.worst_key(k))
    }

    /// Admits rows of `batch` into their per-segment buckets and returns the buckets whose
    /// contents changed.
    pub fn absorb(
        &mut self,
        cfg: &TopKConfig,
        mut batch: RecordBatch,
    ) -> Result<Vec<Option<SegmentOrdinal>>> {
        debug_assert!(!cfg.distinct);

        if cfg.k == 0 || batch.num_rows() == 0 {
            return Ok(Vec::new());
        }

        if let Some(ref cutoff) = self.prefix_cutoff {
            let prefix_cols: Vec<ArrayRef> = cfg.sort[..self.prefix_len]
                .iter()
                .map(|(i, _)| normalize_floats(batch.column(*i)))
                .collect();
            let Some(filtered) =
                filter_by_prefix_cutoff(cfg, self.prefix_len, cutoff, &prefix_cols, batch)?
            else {
                return Ok(Vec::new());
            };
            batch = filtered;
        }

        if self.splits_plain_rows {
            let is_plain = {
                let deferred_cols: Vec<DeferredColumn<'_>> = self
                    .deferred_sort_cols
                    .iter()
                    .map(|&col_idx| DeferredColumn::try_new(batch.column(col_idx).as_ref()))
                    .collect::<std::result::Result<_, _>>()?;
                let is_plain: Vec<bool> = (0..batch.num_rows())
                    .map(|row| {
                        deferred_cols
                            .iter()
                            .any(|col| matches!(col.value(row), DeferredValue::DocAddress(_)))
                    })
                    .collect();
                BooleanArray::from(is_plain)
            };
            match is_plain.true_count() {
                0 => {}
                n if n == batch.num_rows() => {
                    self.put_plain_rows(cfg, batch)?;
                    return Ok(Vec::new());
                }
                _ => {
                    self.put_plain_rows(cfg, filter_record_batch(&batch, &is_plain)?)?;
                    batch = filter_record_batch(&batch, &not(&is_plain)?)?;
                }
            }
        }

        let deferred_cols: Vec<DeferredColumn<'_>> = self
            .deferred_sort_cols
            .iter()
            .map(|&col_idx| DeferredColumn::try_new(batch.column(col_idx).as_ref()))
            .collect::<std::result::Result<_, _>>()?;

        let first_seg = extract_row_segment(&deferred_cols, 0)?;
        let mut groups: Option<HashMap<Option<SegmentOrdinal>, Vec<u32>>> = None;
        for row in 1..batch.num_rows() {
            let seg = extract_row_segment(&deferred_cols, row)?;
            if let Some(ref mut map) = groups {
                map.entry(seg).or_default().push(row as u32);
            } else if seg != first_seg {
                let mut map: HashMap<Option<SegmentOrdinal>, Vec<u32>> = HashMap::default();
                map.insert(first_seg, (0..row as u32).collect());
                map.entry(seg).or_default().push(row as u32);
                groups = Some(map);
            }
        }

        let mut updated_segs = Vec::new();
        let mut absorb_seg = |seg: Option<SegmentOrdinal>, sub: &RecordBatch| -> Result<()> {
            let bucket = self
                .buckets
                .entry(seg)
                .or_insert_with(|| TopKBucket::empty(cfg));
            if bucket.absorb(cfg, sub)? {
                bucket.compact(cfg)?;
                updated_segs.push(seg);
            }
            Ok(())
        };
        match groups {
            None => absorb_seg(first_seg, &batch)?,
            Some(map) => {
                for (seg, indices) in map {
                    let sub_batch = take_record_batch(&batch, &UInt32Array::from(indices))?;
                    absorb_seg(seg, &sub_batch)?;
                }
            }
        }

        if !updated_segs.is_empty() && self.prefix_len > 0 {
            self.recompute_prefix_cutoff(cfg)?;
        }
        Ok(updated_segs)
    }

    fn recompute_prefix_cutoff(&mut self, cfg: &TopKConfig) -> Result<()> {
        use datafusion::arrow::compute::{concat, lexsort_to_indices};

        // Buckets partition disjoint rows, so once total rows across all buckets >= k
        // the k-th best prefix overall is a sound global bound.
        let total_rows: usize = self
            .buckets
            .values()
            .map(|b| b.normalized_keys.num_rows())
            .sum();
        if total_rows < cfg.k {
            self.prefix_cutoff = None;
            return Ok(());
        }
        let sort_columns: Vec<SortColumn> = (0..self.prefix_len)
            .map(|j| {
                let refs: Vec<&dyn Array> = self
                    .buckets
                    .values()
                    .filter(|b| b.normalized_keys.num_rows() > 0)
                    .map(|b| b.normalized_keys.column(j).as_ref())
                    .collect();
                Ok(SortColumn {
                    values: concat(&refs)?,
                    options: cfg.sort[j].1,
                })
            })
            .collect::<Result<_>>()?;
        let order = lexsort_to_indices(&sort_columns, Some(cfg.k))?;
        let kth_idx = order.value(cfg.k - 1) as usize;
        self.prefix_cutoff = Some(
            sort_columns
                .iter()
                .map(|sc| ScalarValue::try_from_array(&sc.values, kth_idx)?.to_array())
                .collect::<Result<Vec<_>>>()?,
        );
        Ok(())
    }

    pub fn drain_to_batch(&mut self, cfg: &TopKConfig) -> Result<RecordBatch> {
        let cutoff = self.prefix_cutoff.take();
        let mut drained: Vec<(Option<SegmentOrdinal>, TopKBucket)> = self.buckets.drain().collect();
        drained.sort_by_key(|(seg, _)| *seg);
        let mut batches: Vec<RecordBatch> = Vec::with_capacity(drained.len());
        for (_, mut bucket) in drained {
            let (entries, normalized_keys) = bucket.drain(cfg);
            if entries.num_rows() == 0 {
                continue;
            }
            let filtered = match cutoff.as_deref() {
                Some(cutoff) => filter_by_prefix_cutoff(
                    cfg,
                    self.prefix_len,
                    cutoff,
                    &normalized_keys.columns()[..self.prefix_len],
                    entries,
                )?,
                None => Some(entries),
            };
            if let Some(batch) = filtered {
                batches.push(batch);
            }
        }
        batches.append(&mut self.plain_rows);
        match batches.len() {
            0 => Ok(RecordBatch::new_empty(Arc::clone(&cfg.schema))),
            1 => Ok(batches.pop().unwrap()),
            _ => Ok(concat_batches(&cfg.schema, &batches)?),
        }
    }

    pub fn memory_usage(&self) -> usize {
        let buckets_size: usize = self.buckets.values().map(TopKBucket::memory_usage).sum();
        let mut plain_rows_counter = RecordBatchMemoryCounter::new();
        for batch in &self.plain_rows {
            plain_rows_counter.count_batch(batch);
        }
        let cutoff_size: usize = self.prefix_cutoff.as_ref().map_or(0, |cols| {
            cols.iter().map(|c| c.get_array_memory_size()).sum()
        });
        buckets_size
            + plain_rows_counter.memory_usage()
            + cutoff_size
            + self.buckets.capacity() * size_of::<(Option<SegmentOrdinal>, TopKBucket)>()
            + self.plain_rows.capacity() * size_of::<RecordBatch>()
            + self.deferred_sort_cols.capacity() * size_of::<usize>()
    }
}

fn filter_by_prefix_cutoff(
    cfg: &TopKConfig,
    prefix_len: usize,
    cutoff: &[ArrayRef],
    prefix_cols: &[ArrayRef],
    batch: RecordBatch,
) -> Result<Option<RecordBatch>> {
    let pred = could_enter_cutoff(
        &cfg.sort[..prefix_len],
        cutoff,
        prefix_cols,
        batch.num_rows(),
    )?;
    match pred.true_count() {
        0 => Ok(None),
        n if n == batch.num_rows() => Ok(Some(batch)),
        _ => Ok(Some(filter_record_batch(&batch, &pred)?)),
    }
}

/// Which rows of `key_columns` sort at or before the single-row `cutoff` on `sort`.
/// Ties on every compared column pass, so callers never drop rows that could win on
/// later tiebreakers or on ctid in distinct mode.
fn could_enter_cutoff(
    sort: &[(usize, Option<SortOptions>)],
    cutoff: &[ArrayRef],
    key_columns: &[ArrayRef],
    num_rows: usize,
) -> Result<BooleanArray> {
    use datafusion::arrow::compute::kernels::cmp::not_distinct;
    use datafusion::arrow::compute::{and, or};

    let mut survivors = BooleanArray::from(vec![false; num_rows]);
    // rows still tied with the cutoff row on every column seen so far
    let mut ties = BooleanArray::from(vec![true; num_rows]);

    for (((_, opts), wcol), key_col) in sort.iter().zip(cutoff.iter()).zip(key_columns.iter()) {
        // find all that sort before for this column
        let opts = (*opts).unwrap_or_default();
        let before = sorts_before(key_col, wcol, &opts)?;
        // a row that was tied so far and sorts before on this column is decided:
        // OR it into the survivors
        survivors = or(&survivors, &and(&ties, &before)?)?;
        // ties now becomes all points where the comparison is equal (not_distinct = same value or both null)
        ties = and(&ties, &not_distinct(key_col, &Scalar::new(wcol))?)?;
        if ties.true_count() == 0 {
            // nothing left to decide
            break;
        }
    }
    // Any remaining ties could enter, so OR them into the survivors
    survivors = or(&survivors, &ties)?;

    Ok(survivors)
}

/// The rows of `col` that sort strictly before the single value in `refcol`
/// under `opts`, as a null-free boolean array.
fn sorts_before(col: &ArrayRef, refcol: &ArrayRef, opts: &SortOptions) -> Result<BooleanArray> {
    use arrow_select::filter::prep_null_mask_filter;
    use datafusion::arrow::compute::kernels::cmp::{gt, lt};
    use datafusion::arrow::compute::or;
    use datafusion::arrow::compute::{is_not_null, is_null};

    // if refcol is null, then the result depends only on opts.nulls_first.
    if refcol.is_null(0) {
        if opts.nulls_first {
            return Ok(BooleanArray::from(vec![false; col.len()]));
        } else {
            return Ok(is_not_null(col)?);
        }
    }

    // otherwise compare using sort direction
    let refval = Scalar::new(refcol);
    let cmp = if opts.descending {
        gt(col, &refval)?
    } else {
        lt(col, &refval)?
    };
    // lt/gt comparisons with null will leave nulls in the boolean array, which are treated as
    // "UNKNOWN". This converts them to false, leaving cmp as an array containing everything that
    // definitively sorts before the refcol when considering sort direction.
    //
    // When null_count() is 0 there is no null bitmap on cmp, and `prep_null_mask_filter`
    // panics on its absence.
    let cmp = match cmp.null_count() {
        0 => cmp,
        _ => prep_null_mask_filter(&cmp),
    };

    // if nulls_first and the column has nulls, OR those into the result since they sort
    // before the non-null refcol
    if opts.nulls_first && col.null_count() > 0 {
        Ok(or(&cmp, &is_null(col)?)?)
    } else {
        Ok(cmp)
    }
}

fn extract_row_segment(
    deferred_cols: &[DeferredColumn<'_>],
    row: usize,
) -> Result<Option<SegmentOrdinal>> {
    let mut row_seg: Option<SegmentOrdinal> = None;
    for col in deferred_cols {
        match col.value(row) {
            DeferredValue::TermOrdinal { segment_ord, .. } => {
                if let Some(prev) = row_seg
                    && prev != segment_ord
                {
                    return internal_err!(
                        "SegmentedTopK: deferred sort columns disagree on segment ({prev} vs {segment_ord})"
                    );
                }
                row_seg = Some(segment_ord);
            }
            DeferredValue::Null => {}
            DeferredValue::DocAddress(_) => {
                return internal_err!(
                    "SegmentedTopK: deferred sort column row {row} still carries a doc address; a TantivyFetchExec must resolve it first"
                );
            }
        }
    }
    Ok(row_seg)
}
