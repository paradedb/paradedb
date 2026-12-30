# Distributed Query Spike: Experience Report

Date: 2026-12-30
Branch: `stuhood.distributed-query` (PR `#8237`, rebased onto `upstream/main` `64d730240`)
Design doc: `distributed-query.md`

## 1. Executive Summary

This spike implemented M0 and M1 of `distributed-query.md` (alongside copy-on-write immutable segments) and defaulted loopback remote execution on (`paradedb.distributed_worker_urls = 'local'`) so CI could directly benchmark the full remote TCP gRPC execution path against `main`'s local DSM MPP baseline (`9a7121aaaa`) across the StackOverflow BM25 suite (`100K`, `1M`, and `20M` rows, both clean and `99.5% visible` dirty tables).

Three CI benchmark runs and two optimization passes turned severe initial regressions (`4.46x` at `100K`, `3.13x` at `1M`, `1.45x` clean / `5.42x` dirty at `20M`, plus two 5-second early-`LIMIT` tail spikes) into net speedups on clean queries at every scale and modest overhead on dirty queries:

- Clean remote MPP vs `main` (Run 3, non-cold medians, 0 tail spikes > 500ms):
  - `100K` (`n=11`): `0.784x` (`-6.57ms`, every query faster than `main`)
  - `1M` (`n=51`): `0.788x` (`-9.27ms`)
  - `20M` (`n=108`): `0.894x` (`-10.46ms`, geomean `0.887x`, worst `1.129x`)
- Dirty (`99.5% visible`) queries vs `main` (Run 3):
  - `1M` remote dirty (`n=2`): `0.906x` (`0.841x` and `0.970x`, both faster than `main`)
  - `20M` range-partitioned dirty fallback (`n=2`): `1.001x` (`0.999x` and `1.003x`)
  - `20M` hash-partitioned remote dirty (`n=3`): `1.046x` (`+6.1ms`), `1.132x` (`+10.3ms`), and `1.183x` (`+45.7ms`, of which `+14.7ms` is clean TCP shuffle cost and `+30.9ms` is extra dirty visibility cost across 40M scanned rows)
- Control stability (`serial_clean` median vs `main`): `0.997x` (`100K`), `0.991x` (`1M`), `0.993x` (`20M`).

Core architectural verdict: hosting `datafusion-distributed`'s Tonic gRPC `Worker` directly inside persistent PostgreSQL background workers over `PgTokioRuntime` is viable and surprisingly fast, with persistent warm workers beating Postgres's per-query `LaunchParallelWorkers()` startup by `6-12ms`. However, actually running the full StackOverflow suite uncovered eight areas where production M1/M2 must significantly diverge from `distributed-query.md`.

---

## 2. Scope of the Spike

Five commits on `stuhood.distributed-query` (~9,800 net insertions across 34 files):

1. `ea3a05c4e` `Make immutable segments copy-on-write`: CoW `ambulkdelete` replacements (`ComponentOrigins`, `PinCushion`, GC) so immutable `SegmentId`s name immutable bytes across nodes.
2. `fc3f92473` `M0`: per-DB persistent background worker launcher + worker pool (`common/src/postgres/customscan/mpp/remote_registry.rs`, `joinscan/src/postgres/customscan/mpp/remote_worker.rs`), `StaticWorkerResolver`, `PgSearchRouteTaskHandler`, wire-carried `SegmentView`s, static `AssignedSegments` LPT packing in `DistributedLeafExec`, fallible `MvccSatisfies::RemoteWorker`, and remote `JoinScan` + DataFusion `AggregateScan` execution for all-visible immutable segments.
3. `65588d914` `M1`: `CoordinatorVisibilityMap`, `CoordinatorVisibilityService` gRPC server + `RemoteVisibilityClient` (`joinscan/src/postgres/customscan/mpp/remote_visibility.rs`), Mode A / Mode B `VisibilityFilterExec`, `ExternalFdGuard` VFD accounting, `TxGuardedMemoryPool` + remote `ReportSpill`, and `UnsafeSendStream` pinned cancellation soundness.
4. `4e2eed6e2` `Perf fixes` (CI Run 2): `TCP_NODELAY` on both client (`TcpChannelPool`) and server (`TcpIncoming::with_nodelay(Some(true))`), `4 MiB` HTTP/2 stream windows, `ShutdownAwareTcpStream` + `TcpShutdownSignal` teardown (eliminating 5s `quiesce_tasks()` spikes), deduplicated delta-varint/bitset `CoordinatorVisibilityMap`, and `65_536`-row batching (`REMOTE_DIRTY_SCAN_BATCH_SIZE`) on dirty eager remote scans.
5. `f0d881969` `Further optimization` (CI Run 3): single-pass `TableVmScanCache` VM capture (`index_read/src/postgres/heap.rs`), `visit_executable_scan_nodes` + range-partitioned all-mutable short-circuit + local DSM plan reuse (`scan/src/scan/execution_plan.rs`), stage-task routability check (`has_remote_eligible_stage_task`), non-double-loading `PgSearchRouteTaskHandler`, and page-level `CheckHeapPagesVisibility` RPC with coordinator Tokio-thread `RwLock` page cache + `tokio::sync::watch` singleflight + worker page cache.

Intentionally out of scope for this throw-away spike (deferred to M2+): Pre-Flight RPC, canonical `SegmentOrdinal` remapping on lagging standbys, multi-node DNS discovery, mTLS/auth, `BaseScan` distribution, and vector/heap-filter offloading.

---

## 3. Where We Need to Significantly Diverge from `distributed-query.md`

### 3.1. Visibility RPC Granularity: Page-Level Bitmaps + Two-Level Cache + Singleflight (Not CTID-Level RPCs)

Original design (`distributed-query.md`, Section 4): Mode B batches `(heap_oid, Vec<ctid>)` on dirty blocks and sends unary `CheckHeapVisibility` RPCs with a worker-side per-query CTID cache.

What happened in practice:

- On `20M`, `benchmarks/datasets/stackoverflow/dirty.sql` only dirties `10,912` heap blocks in `stackoverflow_posts`, `4,930` in `comments`, and `253` in `users` (`~15,842` unique dirty blocks across `p` + `c`).
- With CTID-level RPCs at default 8,192-row batches (Run 1), `join_aggregate_count - hash_partitioned (99.5% visible)` issued ~`4,700` tiny RPCs (~52 CTIDs each) and took `1,353.3ms` (`5.42x` vs `main`).
- Even after raising eager dirty scan batching to `65_536` rows (Run 2), it still issued `615` RPCs (`255.8K` CTIDs) and recorded `Buffers: shared hit = 108,339` (`~102K` heap buffer pins for only `~15.8K` unique dirty blocks, ~6.5x amplification across 32 overlapping Tantivy segments and 8 workers), taking `395.95ms` (`1.585x`). Every RPC serialized onto the coordinator's single Postgres main thread (`MainThreadExecutor::jobs`).

Required divergence:

- Switch Mode B from CTID-level to page-level RPCs: `CheckHeapPagesVisibility(query_id, heap_oid, Vec<BlockNumber>) -> Vec<PageVisibilityBitmap>`.
- On the coordinator, pin and share-lock each missing dirty heap block once (with OS prefetching) and evaluate `1..=maxoff` using `heap_hot_search_buffer(..., all_dead = null, first_call = true)` (skipping `LP_UNUSED`/`LP_DEAD` in Rust and skipping `GlobalVisTestFor`/`HeapTupleIsSurelyDead` by passing null `all_dead`). Because HOT chains never cross heap block boundaries and index CTIDs point only to root line pointers (`LP_NORMAL` / `LP_REDIRECT`), a page's visibility bitmap is `2-20` bytes and invariant for the lifetime of the MVCC snapshot.
- Keep a query-scoped concurrent `RwLock` page cache on `CoordinatorVisibilityState` plus `tokio::sync::watch` singleflight deduplication (`in_flight -> page_cache` strict lock order). Cache hits return directly from Tokio worker threads without touching the Postgres main thread or `shared_buffers`; concurrent cold misses from multiple workers pin each dirty block at most once.
- Cache page bitmaps on the worker side as well (`RemoteVisibilityState` + `RemoteVisibilityClient`), resolving all other tuples on the same dirty block across later batches and segments locally.
- Measured effect (Run 2 -> Run 3 on `20M join_aggregate_count - hash_partitioned (99.5% visible)`): `Buffers: shared hit` dropped `108,339 -> 28,890` (3.8x fewer than Run 2 and 6.5x fewer than local DSM `range_partitioned`'s `187,505`), `plan_finished_at` dropped `350.4ms -> 285.5ms`, and `users` in `join_aggregate_left_disjunctive_count` achieved ~60% worker page-cache hit rate over just ~305 fetched blocks.

### 3.2. Coordinator Visibility Map: Single-Pass Table-Level Capture & Compact Wire Encoding (Not Per-Segment VM Scans)

Original design (`distributed-query.md`, Section 4): capture per-segment dirty ranges by reusing `VisibilityChecker::scan_dirty_blocks` and ship `Vec<Range<BlockNumber>>` per segment.

What happened in practice:

- In Run 1, shipping per-segment `dirty_ranges` duplicated the same `~11K` dirty block intervals across 32 overlapping segments x 9 task variants, bloating `plan_bytes_sent` to `9.6 MB` (`plan_send_latency_max = 109ms` on `join_aggregate_count`).
- Even after deduplicating dirty intervals at table level and compactly encoding them (delta-varint with 1-bit single-block flag vs dense bitset, auto-selected, shrinking `plan_bytes_sent` from `9.6 MB -> 444 KB` in Run 2), `classify_scan_segments_for_remote` still called `capture_segment_visibility_map` once per segment: scanning Postgres's VM 72 times for a 2-table join (`38` segments on `p` + `34` on `c`), cloning and sorting ~`418K` duplicate `(start, end)` pairs, and inflating `plan_us` from `6.2ms` to `23.4ms`.
- Worse, `prepare_remote_plan` called `visit_scan_nodes`, which visited `DistributedLeafExec::original()` (whose `remote_placement` remained `Unset`), re-running `classify_scan_segments_for_remote` a second time outside `plan_us` (`+8-11ms` unmeasured gap on every dirty query).

Required divergence:

- Add a relation-level `TableVmScanCache` on `VisibilityChecker` (`capture_table_visibility_map`) that computes the union heap-block span of all non-sparse immutable segments, scans Postgres's VM once, counts per-segment dirty blocks via binary search without allocation, and builds `CoordinatorVisibilityMap` directly from the single sorted range slice.
- Always encode `CoordinatorVisibilityMap.dirty_ranges` once per table with compact delta-varint/bitset compression (never per segment).
- Never inspect `DistributedLeafExec::original()` in `prepare_remote_plan` once variants are materialized (`visit_executable_scan_nodes`).
- Measured effect (Run 2 -> Run 3): `plan_us` on dirty `20M` joins dropped from `17.4-24.3ms` down to `2.7-3.7ms` (6x-8x faster), and clean `20M` median improved from `0.935x` to `0.894x` as a direct side effect.

### 3.3. Stage-Level Routability, Local DSM Plan Reuse, and Coordinator Double-Loading

Original design (`distributed-query.md`, Section 5): check whether scans are remote-eligible, pin mutable segments to the coordinator, and route other tasks round-robin across worker URLs (including the coordinator).

What happened in practice:

1. Single-coordinator trap (`2.750x` / `+224.3ms` on `20M join_aggregate_left_disjunctive_count - range_partitioned (99.5% visible)`): `u` had only 1 tiny mutable segment (253 rows), leaving several `u` range partitions `RemoteEligible`, while sibling `p` had 6 table-spanning mutable segments making all 9 `p` variants `CoordinatorOnly`. Because `prepare_remote_plan` only checked `has_remote_eligible_scan` (true due to `u`), it committed to remote mode, and `PgSearchRouteTaskHandler` pinned all 9 co-partitioned `Stage 1` tasks serially onto the single coordinator process (`local_coordinator_channels=9, remote_coordinator_channels=0, num_workers=1`).
2. Double-planning penalty on local DSM fallback (`+40.9ms` on `20M join_aggregate_count - range_partitioned (99.5% visible)`): remote planning scanned the VM 72 times, declined remote mode, and then rebuilt the entire physical plan from scratch for local DSM.
3. Coordinator double-loading (`t0` + `t8`) and idle `remote_0`: when `t0` held mutable segments (`CoordinatorOnly`) and routing used `task_number % 9` over `[remote_0..remote_7, coordinator]`, `t0` went to the coordinator, `t1..t7` went to `remote_1..remote_7`, `remote_0` sat completely idle in Stages 1 and 2, and `t8` (`8 % 9`) landed back on the coordinator! On `join_aggregate_count`, `t8` ran `140ms` of local Tantivy scans across 693 main-thread batches on the exact same `MainThreadExecutor` FIFO queue serving 615 incoming visibility RPCs.

Required divergence:

- Share one stage-level predicate (`stage_task_index_requires_coordinator`) between `prepare_remote_plan` and `PgSearchRouteTaskHandler`, and gate remote mode on `has_remote_eligible_stage_task` (at least one non-head stage task actually routable to a remote worker).
- Short-circuit `RangePartitioned` scans where every partition contains a mutable segment before scanning the VM (`try_short_circuit_local_range_variants`), and track `can_reuse_for_local_dsm` so declined remote plans with identical `MppBudget` reuse the physical plan directly on local DSM fallback.
- In `PgSearchRouteTaskHandler`, inspect all tasks in the stage deterministically: whenever a stage already pins one or more tasks to the coordinator (e.g. mutable `t0`), route the stage's remote-eligible tasks exclusively across `remote_0..remote_{W-1}` by remote rank.
- Measured effect (Run 2 -> Run 3): both `20M` dirty `range_partitioned` queries went from `2.750x` and `1.160x` to `1.003x` and `0.999x` vs `main`; `local_coordinator_channels` on `join_aggregate_count - hash_partitioned` dropped `5 -> 3`.

### 3.4. Mutable Segments Disqualify Range-Partitioned Joins on Live Tables

Original design (`distributed-query.md`, Section 3): assumed pinning mutable segments to a coordinator task handles ongoing writes cleanly.

What happened in practice:

- That works well for `Shared` (hash-partitioned) joins because mutable segments isolate into `t0` while all immutable segments offload to `t1..tN`.
- It breaks down completely for `RangePartitioned` joins: `dirty.sql` modified only `10,912` rows in `p` (`8.7K` surviving in mutable segments), `4,930` rows in `c` (`1.0K`), and `253` rows in `u`, yet because mutable segments are not range-partitioned by join key, their min..max join-key bounds intersect every single range partition. Even a single scattered `UPDATE` or `INSERT` forces all 9 partitions `CoordinatorOnly` and drops the entire query back to local DSM.
- This is a major gap for M2+, because on clean `20M` data, remote `range_partitioned` joins are fast (`0.900x` median, `-12.2ms` vs `main`, and zero inter-stage shuffle!).

Required divergence for M2:

- Decouple tiny mutable segments from range-partitioned immutable scans: when a table's mutable segments are small (e.g. `< 64K` rows), scan them once on the coordinator (takes `0.5-4.6ms`, already MVCC-filtered), range-split the resulting `RecordBatch`es by partition bounds (`~1K` rows / `~8 KB` per partition), and union them (inline or via a tiny coordinator delta stage) with each remote worker's range-partitioned immutable scan.

### 3.5. Tonic / HTTP/2 Transport and Teardown Realities vs `DefaultChannelResolver`

Original design (`distributed-query.md`, Section 2 & 7): delegate cross-node hops to `datafusion-distributed`'s `DefaultChannelResolver`, rely on Tonic defaults + `Server::tcp_nodelay`, and enable LZ4 compression on network hops.

What happened in practice (Run 1):

1. `40ms` Nagle / Delayed-ACK stalls on every small gRPC exchange caused `100K` remote clean median to be `4.458x` (`+127ms`) and `1M` to be `3.125x` (`+93ms`). Tonic `0.14.9`'s `serve_with_incoming_shutdown` silently ignores `Server::tcp_nodelay(true)`, and `df-d`'s `DefaultChannelResolver` sets neither `tcp_nodelay(true)` nor larger HTTP/2 flow-control windows (default 64 KiB stream window stalls high-throughput Arrow IPC shuffles).
2. Two `5.0s` tail spikes (`join_left_disjunctive_04pct_uuid - lazy_topk`, `join_aggregate_topk_count_low_selectivity_uuid - hash_partitioned`): on early-`LIMIT` cancellation, aborting Tonic's accept-loop future left detached per-connection `serve_connection` / hyper tasks alive until `PgTokioRuntime::quiesce_tasks()` hit its 5-second timeout.
3. LZ4 compression (`paradedb.distributed_compression`) defaulted to `off` for loopback to avoid burning CPU on high-bandwidth links.

Required divergence:

- Do not rely on `df-d`'s `DefaultChannelResolver` as-is: use a custom `TcpChannelPool` setting `.tcp_nodelay(true)` and `.initial_stream_window_size(4 MiB)` (matching DSM's `HTTP2_STREAM_WINDOW_SIZE`), and wrap server sockets with `TcpIncoming::from(listener).with_nodelay(Some(true))` on persistent workers.
- Wrap coordinator-side ephemeral TCP server and outbound connections in `ShutdownAwareTcpStream` + `TcpShutdownSignal` (`joinscan/src/postgres/customscan/mpp/remote_transport.rs`): give HTTP/2 a short graceful `GOAWAY` window (`25ms`) on teardown, then force-close active sockets so detached Tonic tasks unwind immediately instead of hitting `quiesce_tasks()` timeouts. (All tail spikes dropped from 2 to 0 across all 3 scales.)
- Treat `distributed_compression` as topology-aware (`off` for loopback / high-bandwidth local networks, `lz4` for bandwidth-constrained cross-node/cross-AZ links).

### 3.6. Static LPT Segment Assignment vs Dynamic Work-Stealing (`WorkUnitFeed`)

Original design (`distributed-query.md`, Section 3): use static per-task `AssignedSegments` in `DistributedLeafExec` for `Shared` mode, treating `df-d`'s `WorkUnitFeed` as an optional future mitigation.

What happened in practice:

- Nearly every remaining clean `20M` regression (`1.06x - 1.13x`) stems from static LPT segment skew (where `main` used DSM dynamic work-stealing) combined with TCP shuffle copies:
  - `join_permissioned_search_60pct_uuid - lazy_topk` (`1.129x`, `+31.1ms`, worst clean query on 20M): `t1` took `165.2ms` while `t3` took `67.2ms` (`2.46x` skew) because each task expanded Top-K windows independently over statically assigned segments.
  - `aggregate_topk_count - aggregate_scan` (`1.064x`, `+48.1ms`): `t1` took `576.2ms` while `t6` took `317.5ms` (`1.81x` skew) due to per-segment string-decode variance and `32 % 9` count imbalance (5 tasks get 4 segments, 4 tasks get 3 segments).
  - `join_disjunctive_score_sort_high_selectivity - hash_partitioned` (`1.120x`, `+69.6ms`): `Stage 3` (`p`) ranged `41.0ms - 79.5ms` (`1.94x` skew) and `Stage 4` (`c`) ranged `60.8ms - 78.5ms` (`32 % 9`).
  - `join_aggregate_left_disjunctive_count - hash_partitioned`: LPT packed `p`'s 38 segments by `max_doc()` before static range filter `creation_date >= '2015-01-01'` pruned 22/38 segments, giving `t6` `1.11M` rows (`44.6ms`) while `t1` got `447K` (`18.8ms`) and clean `t3` got `0` rows (`96ns`).

Required divergence for M2:

- Near-term: apply static segment pruning (and post-prune doc estimates) before LPT packing so pruned segments do not distort bucket weights.
- Medium-term (M2/M3): promote `df-d`'s `WorkUnitFeed` dynamic work-stealing from "optional" to a real scheduler path for `Shared` non-range scans (especially `lazy_topk`, high-variance string scans, and heterogeneous multi-node clusters where replica load varies dynamically).

### 3.7. `AggregateScan` Deferred Visibility (`VisibilityFilterExec`) Break-Even

Original design (`distributed-query.md`, Section 4): split visibility into Mode A / Mode B `VisibilityFilterExec` while noting `AggregateScan` uses eager visibility.

Analysis from this spike (quantifying why an earlier experiment deferring visibility in `AggregateScan` was not faster):

- Unlike `JoinScan` (where `DeferredCtid` must flow through the join anyway to fetch heap tuples at the top), `AggregateScan` does not need `ctid` at all (`HashJoinExec` in `join_aggregate_count` has `projection=[]`, `output_bytes = 0 B`). Deferring visibility adds a brand-new 8-byte `DeferredCtid` column (`c_carry ≈ 3-6 ns/row` on co-located range joins, `10-15 ns/row` on hash-partitioned shuffles).
- Because eager `AggregateScan` already skips `ctid` fast-field reads on clean rows (`check_segment_docs_mask`), and page-level visibility caching amortizes a page read across all `T` tuples on that page (`T ≈ 10` on `posts`, `~30` on `comments`, `~50` on `users`), post-join survival `s` only avoids `(1 - s)^T` of dirty pages.
- Break-even condition per input row (independent of `N`):
  `d * [ ((1 - s)^T / T) * c_page + (1 - s) * c_ctid_ff ] > c_carry + s * c_vis_exec`
- At `d = 0.5%` dirty on warm `shared_buffers` (`c_page ≈ 1,500 ns`, `c_ctid_ff ≈ 30 ns`), even infinite row reduction (`s -> 0`) saves at most `0.9 ns/row` (`T = 10`) or `0.4 ns/row` (`T = 30`), far below `c_carry`. Even on `join_aggregate_left_disjunctive_count` (`22.4x` reduction, `s = 4.47%` on `p`), `34.4%` of `p`'s dirty pages still have a surviving row, saving only `~3ms` while paying `~5-10ms` to shuffle/gather `43 MB` of `DeferredCtid`s (and `u` cannot legally be deferred on `p LEFT JOIN u`).
- Deferred visibility in `AggregateScan` only breaks even on warm cache when BOTH `d >= 10-25%` dirty AND `1/s >= 10-30x` (scaling with `T` and shuffle cost), or on cold heap disk I/O (`c_page ≈ 100 us`). In remote mode it also risks pinning `Stage 3` `HashJoinExec` to the coordinator whenever the deferred table has mutable segments.
- Conclusion: keep `AggregateScan` on eager visibility with page-level RPCs and large dirty scan batching (`65_536`), rather than introducing `VisibilityFilterExec` into `AggregateScan` unconditionally.

### 3.8. High Dirty Fractions & Single-Thread Coordinator Ceiling

Original design (`distributed-query.md`, Section 4): use a high-dirty-fraction heuristic (`distributed_dirty_pin_threshold`) to keep heavily dirty segments local on the coordinator for barriered queries.

What happened in practice:

- Pinning heavily dirty segments to the coordinator inside remote mode executes them serially on the single coordinator process (worse than 8-worker local DSM!).
- At `0.5%` dirty (`~15.8K` unique dirty blocks), single-thread coordinator page-level checking takes only `~20ms`. At much higher dirty fractions (e.g. `10-50%` dirty = `200K+` unique blocks), a single coordinator main thread will saturate linearly.

Required divergence:

- When a barriered query's dirty fraction (or total unique dirty blocks) exceeds the coordinator threshold, decline remote mode and fall back to local DSM parallel workers (parallelizing heap checks across local processes) rather than serializing all dirty segments on the single coordinator process.
- Longer-term for tightly caught-up physical standbys (M2/M3): optionally evaluate shipping the coordinator snapshot `(xmin, xmax, xip, curcid)` + `snapshot_lsn` barrier so standbys check dirty heap pages locally once `replay_lsn >= snapshot_lsn` (handling `suboverflowed` and uncommitted flushed segments conservatively by falling back to page-level RPC). Note: loopback benchmarks must NOT shortcut via shared local buffers if we want CI to remain an honest measure of cross-node RPC cost.

### 3.9. PostgreSQL Lifecycle & Soundness Details Surfaced by Implementation

Several low-level invariants not spelled out in `distributed-query.md` were essential to make persistent remote workers crash- and leak-free across all 18 `pg_regress` MPP suites:

- `TxGuardedMemoryPool` (`joinscan/src/postgres/customscan/mpp/remote_worker.rs`): DataFusion `BufFile` spill files live inside `WorkMemMemoryPool` and may drop slightly after a stage stream finishes. Wrapping the memory pool with an `Arc<WorkerTxGuard>` guarantees the remote worker's read-only transaction and `ResourceOwner` stay open until every `BufFile` closes cleanly.
- `UnsafeSendStream` pinned cancellation (`scan/src/postgres/customscan/mpp/`): pinning the inner `Pin<Box<S>>` ensures dropping a cancelled stream never moves a self-referential `async_stream` future while routing `Drop` back to the Postgres main thread.
- `ExternalFdGuard` (`AcquireExternalFD` / `ReleaseExternalFD`): bracketing all persistent TCP listener and pooled channel FDs so Postgres's VFD cache properly accounts for long-lived Tokio sockets.
- `CoordinatorVisibilityState::close()`: explicitly clearing checkers and page cache before `EndCustomScan` / transaction cleanup so no `PgSearchRelation` or `BufferManager` outlives the scan's `ResourceOwner`.

---

## 4. Relative Performance Takeaways

### 4.1. Progression Across CI Runs (Median Ratio vs `main` `9a7121aaaa`)

```text
Scale / Group       | n   | Run 1 (M0+M1)           | Run 2 (TCP+compact VM)  | Run 3 (Tier 1+2)
--------------------+-----+-------------------------+-------------------------+------------------------
100K remote_clean   |  11 | 4.458x (+126.74ms)      | 0.799x ( -6.10ms)       | 0.784x ( -6.57ms)
100K serial_clean   | 224 | 1.000x (  -0.00ms)      | 0.995x ( -0.02ms)       | 0.997x ( -0.01ms)
--------------------+-----+-------------------------+-------------------------+------------------------
1M   remote_clean   |  51 | 3.125x ( +92.94ms)      | 0.799x ( -8.68ms)       | 0.788x ( -9.27ms)
1M   remote_dirty   |   2 | 6.585x (+213.31ms)      | 0.971x ( -1.01ms)       | 0.906x ( -3.47ms)
1M   serial_clean   | 186 | 0.993x (  -0.03ms)      | 1.013x ( +0.11ms)       | 0.991x ( -0.04ms)
--------------------+-----+-------------------------+-------------------------+------------------------
20M  remote_clean   | 108 | 1.452x ( +72.37ms)      | 0.935x ( -6.60ms)       | 0.894x (-10.46ms)
20M  remote_dirty   |   3 | 5.418x (+355.64ms)      | 1.550x (+52.96ms)       | 1.132x (+10.28ms)
20M  local_dsm_drt  |   2 | 1.829x (+109.20ms)      | 1.955x (+132.60ms)      | 1.001x ( +0.09ms)
20M  serial_clean   | 129 | 0.998x (  -0.00ms)      | 0.993x ( -0.02ms)       | 0.993x ( -0.04ms)
```

### 4.2. `20M` Clean Remote MPP Breakdown (Run 3 vs `main`, `n=108`)

By latency bucket:

```text
Bucket      |  n | median | med_delta |    min |    max
------------+----+--------+-----------+--------+-------
25-100ms    | 53 | 0.844x |  -10.63ms | 0.548x | 1.037x
100-300ms   | 32 | 0.949x |  -10.75ms | 0.717x | 1.129x
300-1000ms  | 21 | 0.988x |   -3.91ms | 0.740x | 1.120x
>1000ms     |  2 | 0.922x |  -90.90ms | 0.866x | 0.977x
```

By plan shape:

```text
Plan Shape        |  n | median | med_delta |   best |  worst
------------------+----+--------+-----------+--------+-------
range_partitioned | 32 | 0.900x |  -12.21ms | 0.639x | 0.996x
rank_join         |  8 | 0.853x |  -11.37ms | 0.745x | 0.969x
default           | 15 | 0.849x |  -10.71ms | 0.745x | 0.973x
aggregate_scan    |  3 | 0.867x |   -9.31ms | 0.593x | 1.064x
lazy_topk         | 12 | 0.889x |  -11.71ms | 0.793x | 1.129x
hash_partitioned  | 38 | 0.975x |   -5.48ms | 0.548x | 1.120x
```

### 4.3. `20M` Dirty (`99.5% visible`) Join Breakdown (Run 3 vs `main`)

```text
Query                                                         | mode      |  main |    r1 |    r2 |    r3 |   r3/m |  r3-m | m +drt | r3 +drt
--------------------------------------------------------------+-----------+-------+-------+-------+-------+--------+-------+--------+--------
join_aggregate_count - hash_partitioned                       | remote    | 249.8 | 1353.3| 396.0 | 295.5 | 1.183x | +45.7 |  +34.7 |   +65.7
join_aggregate_count - range_partitioned                      | local_dsm | 255.8 | 267.8 | 296.7 | 255.6 | 0.999x |  -0.2 |  +39.5 |   +54.7
join_aggregate_left_disjunctive_count - hash_partitioned      | remote    |  77.9 | 433.5 | 120.7 |  88.2 | 1.132x | +10.3 |   +9.2 |   +17.0
join_aggregate_left_disjunctive_count - range_partitioned     | local_dsm | 128.2 | 334.6 | 352.5 | 128.6 | 1.003x |  +0.4 |  +26.8 |   +38.3
join_aggregate_left_disjunctive_count_uuid - hash_partitioned | remote    | 131.9 | 338.8 | 184.9 | 138.1 | 1.046x |  +6.1 |   +9.9 |   +13.9
```

### 4.4. Four Key Performance Takeaways

1. Persistent warm background workers beat Postgres ephemeral parallel workers by ~`6-12ms` per query.
   - Local DSM MPP on `main` pays `~4.5-6ms` in `prepare + attach` (`LaunchParallelWorkers()` `fork()` + DSM attach) plus cold per-process state (relcache, Tantivy `SearchIndexReader` / `MmapDirectory` / `PinCushion`, Tokio runtime, allocator arenas) on every query.
   - Persistent remote workers already have open TCP channels, warm Tokio runtimes, and warm OS/relcache state (`prepare=0us, attach=0us, leader_setup≈250us`). Every single `range_partitioned` (`n=32`), `rank_join` (`n=8`), and `default` (`n=15`) clean query at `20M` was faster in loopback TCP mode than local DSM MPP!
   - Takeaway for single-node ParadeDB too: moving local MPP from ephemeral Postgres parallel workers to a persistent per-DB background worker pool (over DSM or UDS/TCP) would likely deliver a `~6-12ms` speedup across all short/medium MPP queries on `main` even without multi-node distribution.

2. `VisibilityFilterExec::AllVisibleBypass` and single-pass `TableVmScanCache` are large wins independent of distribution.
   - On `join_distinct_parent_sort - range_partitioned` (`373.9ms` vs `505.2ms`, `-131.3ms` / `0.740x`) and `join_foreign_filter_local_sort - hash_partitioned` (`46.1ms` vs `84.1ms`, `-38.0ms` / `0.548x`), proving all segments all-visible once on the coordinator and stamping `VisibilityFilterExec::AllVisibleBypass` reduced `VisibilityFilterExec` over millions of joined rows to `3-214us` (zero-copy passthrough), saving up to `130ms` compared to local DSM workers re-checking VM/doc-ranges per batch!
   - Backporting both `TableVmScanCache` and `VisibilityFilterExec::AllVisibleBypass` to local MPP on `main` is low-risk and immediately pays off.

3. Loopback TCP shuffle overhead is modest (`+5-12%`) and concentrated on heavy multi-stage hash shuffles.
   - On `range_partitioned` and `rank_join` (minimal shuffle bytes), TCP loopback overhead is essentially invisible (completely outweighed by persistent worker startup savings).
   - On heavy multi-stage `hash_partitioned` joins shuffling hundreds of MB (`join_disjunctive_score_sort_high_selectivity` `1.120x`, `join_aggregate_disjunctive_count` `1.099x`, `join_aggregate_count` `1.068x`), loopback TCP socket copies + HTTP/2 framing add roughly `+15ms` to `+70ms` compared to zero-syscall DSM rings (compounded by static LPT `32 % 9` skew).
   - In a true multi-node cluster (`N` nodes), `HybridChannelResolver` should keep intra-node hops over DSM rings (or persistent local shared memory) and use TCP only for cross-node hops, where `N`-way CPU and storage scale-out offsets network serialization.

4. Dirty-data remote visibility overhead is now small at `0.5%` dirty, and the remaining gap is well-understood.
   - On `join_aggregate_left_disjunctive_count_uuid` (`+4.0ms` extra dirty delta) and `join_aggregate_left_disjunctive_count` (`+7.7ms` extra dirty delta), page-level caching already puts remote mode within `~4-8ms` of local parallel DSM.
   - On `join_aggregate_count - hash_partitioned` (`+30.9ms` extra dirty delta over `main`'s `+34.7ms`), the remaining time splits between ~`20ms` of serial coordinator reads of `~15.8K` unique dirty blocks and `56-58` sequential blocking RPCs per worker on `Stage 2` (`comments`, averaging only ~45 new blocks per RPC). Async prefetching / pipelining of dirty blocks across batches would collapse those 58 sequential RTTs into a handful if further optimization is needed before M2.

---

## 5. Recommended Next Steps

1. Backport immediate single-node wins to `main` (independent of distributed query):
   - Single-pass `TableVmScanCache` in `index_read/src/postgres/heap.rs`.
   - `VisibilityFilterExec::AllVisibleBypass` for proven all-visible scans in local MPP.
   - Evaluate a persistent worker pool for local MPP based on the `6-12ms` launch savings observed here.
2. Update `distributed-query.md` to incorporate the divergences in Section 3 before productionizing M0/M1.
3. For M2 (real multi-node execution):
   - Implement Pre-Flight RPC + canonical `SegmentOrdinal` remapping + multi-node primary/standby benchmarks (measuring true 1-node vs 2-node vs 3-node scale-out and WAL replication lag rather than loopback-only overhead).
   - Add small-mutable-segment shipping/unioning for `RangePartitioned` joins so range-partitioned queries stay distributed under live writes.
   - Fix pre-prune LPT weighting (and evaluate `WorkUnitFeed` dynamic work-stealing for `lazy_topk` and high-variance scans).
   - Route high-dirty-fraction barriered queries to local DSM parallel fallback rather than single-coordinator pinning, and consider async dirty-block RPC pipelining for full-table dirty scans.
