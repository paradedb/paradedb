## Problem

Currently, the lower bound for latency of a single ParadeDB custom scan is driven by:

1. the number of parallel workers available on a single machine
2. the throughput of its attached storage
3. the number of segments in the index (because parallelism occurs at the segment level, or by range partition boundaries)

In embarrassingly parallel cases like Top-K search, aggregations, or partitioned joins, latency is bounded by the index size relative to a single node's compute and IO.

## Proposal

Opportunistically offload index segment scanning and DataFusion execution stages to PostgreSQL physical replicas (and/or sibling nodes sharing physical replication) over gRPC. Any node receiving a query acts as the "Coordinator" for that query (whether it is the primary or a physical standby), and fans out stages across local and remote workers using `datafusion-distributed` (`df-d`).

Several prerequisites are now in place in the codebase:

- Copy-on-write immutable segments (`11afd1356`): `ambulkdelete` mints fresh `SegmentId`s rather than mutating `.del` files in place, with `ComponentOrigins`, reference-counted `PinCushion`, and mark-and-sweep GC. An immutable `SegmentId` therefore names identical on-disk segment bytes on every replica that has replayed it.
- Native Tonic/gRPC MPP (`joinscan/src/postgres/customscan/mpp/`): `JoinScan` and DataFusion `AggregateScan` already execute via upstream `datafusion-distributed`'s `Worker::into_worker_server()`, `ChannelResolver`, `WorkerResolver`, `LocalWorkerContext`, `PgTokioRuntime` + `MainThreadExecutor`, remote dynamic filters, and `EXPLAIN ANALYZE` metrics merging.
- Range co-partitioned joins (`RangePartitioningRule`, `RangeCoPartitionedJoinRule`, `PartitionSegments`) and late materialization (`TantivyFetchExec`, `TantivyDecodeExec`, `SegmentedTopKExec`).
- Per-segment Visibility Map + `.ctid_map` proofs (`VisibilityChecker::is_segment_all_visible`, `scan_dirty_blocks`, `doc_id_ranges_needing_visibility_checks` in `index_read/src/postgres/heap.rs`) and `VisibilityFilterExec` (`scan/src/postgres/customscan/joinscan/visibility_filter.rs`).

The initial target remains `JoinScan` and DataFusion `AggregateScan`, which already have stage boundaries in `datafusion-distributed`, with `BaseScan` (pure Tantivy) as followup work.

---

## Modern Architecture & Components

### 1. RPC Layer & Remote Worker Pool

Local MPP already runs `datafusion-distributed`'s Tonic/gRPC `Worker` directly inside PostgreSQL backends via `PgTokioRuntime` (`common/src/postgres/customscan/mpp/interrupt.rs`), using `DsmAsyncStream` as the transport (`joinscan/src/postgres/customscan/mpp/worker.rs`). Rather than adding a separate Listener that parses gRPC and proxies `RecordBatch`es over `shm_mq` to child workers, remote workers should serve Tonic gRPC directly over TCP (reusing `PgTokioRuntime` + `MainThreadExecutor`).

PostgreSQL constraints shaping the worker pool:

- Database affinity: a PostgreSQL background worker can connect to only one database (`BackgroundWorker::connect_worker_to_spi_by_oid`). Following `index_write/src/postgres/mutable_sweep.rs`, a launcher background worker spawns per-database worker process(es) (or a configurable pool of `N` workers per database so a single node can saturate multiple CPU cores of main-thread Tantivy/PostgreSQL FFI).
- Per-task transaction and locking: unlike local PG parallel workers (which inherit database, transaction, snapshot, and relation locks from the leader), a remote worker must:
  1. Validate cluster identity via `datafusion-distributed` passthrough headers / `ConfigExtension`: `(system_identifier, db_oid, pg_search_version)`. Physical replication keeps `db_oid` and `indexrelid` identical across primary and standbys.
  2. Begin a read-only transaction with an active snapshot (`GetTransactionSnapshot` / `PushActiveSnapshot`) for each task, engaging `hot_standby_feedback` on standbys.
  3. Acquire `AccessShareLock` on each scanned index (`PgSearchRelation::with_lock` instead of lockless `PgSearchRelation::open`). Remote workers never open or read heap relations.
  4. Hold `SegmentPins` (`PinCushion`) until task completion, then cleanly abort/commit the read-only transaction on `coordinator_channel` EOS or cancellation.
- VFD accounting: bracket long-lived TCP sockets opened via `tokio::net` with PostgreSQL's `AcquireExternalFD` / `ReleaseExternalFD` (as noted in `common/src/postgres/customscan/mpp/interrupt.rs`).
- Endpoint exposure:
  - Spike / M1: each per-DB worker binds a TCP address directly (configured via GUC or assigned from a port range) and serves `Worker::into_worker_server()`.
  - M2 / M3: a single node-level port can front the pool, either via a lightweight discovery/pre-flight RPC that returns worker ports or an HTTP/2 reverse proxy routing to per-DB local workers.
- Coordinator reachability for peer-to-peer shuffles and callbacks:
  - In `datafusion-distributed`, multi-stage shuffles connect workers directly to sibling workers via `ChannelResolver`. Any participant producing a stage consumed by a remote worker (including the coordinator's `worker-0`, or local workers on the coordinator) must be reachable over TCP by remote workers.
  - The coordinator's Tonic server also hosts `CoordinatorVisibilityService` (see Visibility below) on the same `PgTokioRuntime`, serviced on the coordinator's main thread via `try_run_on_main_thread` while `block_on` awaits the query stream.

### 2. Execution Transport (`HybridChannelResolver`)

Replace the local-only `DsmGrpcChannelResolver` on cross-node queries with a `HybridChannelResolver` implementing `datafusion_distributed::ChannelResolver`:

- Same-process reads (`url == self_url`): short-circuit in memory via `LocalWorkerContext` (already supported by `df-d`).
- Same-node peer workers (optional optimization when mixing local PG parallel workers and remote replicas): route over `DsmGrpcChannelResolver` / `DsmAsyncStream` with compression disabled (`None`).
- Cross-node hops: delegate to `datafusion_distributed::grpc::DefaultChannelResolver` (TTI-cached multiplexed HTTP/2 Tonic channels over TCP) with `with_distributed_compression(Some(CompressionType::LZ4_FRAME))` enabled for network hops.

### 3. Decoupling Plan Dispatch & Scans from DSM (`ParallelScanState`)

Currently, local MPP relies on shared DSM (`ParallelScanState`) in several places that do not exist across nodes:

1. Wire-carried `SegmentView`s:
   - Today, `PgSearchScanPlan::decode_for_dispatch`, `VisibilityFilterExec::decode_for_dispatch`, and `scan/src/scan/deferred_lookup.rs` (`rebuild_mvcc`) pull per-source `SegmentView`s from `ParallelScanState`.
   - For cross-node queries, carry canonical per-source `SegmentView`s (at minimum the ordered immutable `SegmentId` list) over gRPC via `ConfigExtension` / headers or dispatch descriptors (`ScanDispatchDescriptor`, `DeferredLookupRebuild`).
2. Static per-task segment assignment for `Shared` mode:
   - `RangePartitioned` scans already embed explicit `PartitionSegments` on each `DistributedLeafExec` variant and do not touch `ParallelScanState` during `build_standard_stream` (`scan/src/scan/execution_plan.rs`).
   - Non-range (`Shared`) scans currently work-steal from DSM via `search_lazy(ps, ...)`.
   - For cross-node queries, `pg_search_scan_scale_up_leaf_node` (`ScaleUpLeafNodeHandler`) should populate an explicit `AssignedSegments` list on each `DistributedLeafExec` variant and execute via `SearchIndexReader::search_segments`:
     - Mutable segments (`LoadedSegmentMetaEntry::Memory`) depend on local heap state and `mutable_cache` generations, so they cannot be offloaded by `SegmentId`. Group mutable segments into a coordinator-pinned task variant (or keep queries with only mutable segments local).
     - Immutable segments are partitioned across task variants (consistent-hashed by `SegmentId` for buffer-cache / page-cache affinity, or bin-packed by `num_docs`).
   - Note: `datafusion-distributed` also offers `WorkUnitFeed` / `WorkUnitFeedProvider` for coordinator-driven dynamic work-stealing over `coordinator_channel`. Static `DistributedLeafExec` assignment is simpler for M1/M2, preserves cache affinity, and lets `RouteTaskHandler` inspect a task's exact `SegmentId`s before dialing; `WorkUnitFeed` remains an option later if dynamic skew mitigation is needed.
3. Canonical `SegmentOrdinal` consistency:
   - Packed `DocAddress` values (`DeferredCtid`, deferred string State 0/1) encode `SegmentOrdinal`.
   - `MVCCDirectory::load_metas` (`storage/src/index/directory/mvcc.rs`) already sorts persisted segments before mutable segments, so omitting trailing mutable segments on remote workers leaves all immutable `SegmentOrdinal`s unchanged.
   - If a lagging replica is missing an immutable segment (M2), remote workers must open only their assigned segments and remap `local_ord -> canonical_ord` against the coordinator's `SegmentView` (and any `TantivyFetchExec` / `TantivyDecodeExec` above a shuffle must either run at the scan or on a node holding all referenced segments, such as the coordinator).
4. Fallible segment loading and safe pinning:
   - `load_metas` (`storage/src/index/directory/utils.rs`) currently panics if `MvccSatisfies::ParallelWorker` misses a segment. Add a fallible `MvccSatisfies::RemoteWorker(SegmentView)` path that returns a typed `SegmentUnavailable` error instead of panicking.
   - GC / `hot_standby_feedback` safety invariant: on a remote worker, a segment is accepted only if it is present and not retired (`!entry.is_deleted()`) after the worker's read-only transaction has taken its snapshot, and is immediately pinned in `PinCushion`:
     - If the remote worker is the primary, `PinCushion` pins `pintest_blockno` in shared buffers so `garbage_collect_index` sees `recyclable() == false`.
     - If the remote worker is a standby, its active transaction snapshot + `hot_standby_feedback = on` + `segment_metas_garbage` prevents the primary from recycling blocks of any segment retired after that snapshot.
     - If a segment is already `is_deleted()` on the remote node, the remote worker rejects it as `SegmentUnavailable` (rather than racing GC), and the coordinator falls back to another replica or local execution.
5. Explicit M1 / spike exclusions (fall back to local MPP):
   - Vector Top-K scans relying on `SharedVectorRouting`'s DSM atomic work counter (`shared_vector_work`).
   - Queries with `heap_filters` (`query.has_heap_filters()`).
   - `SpillNotifier` DSM flag (replace with per-task reporting via `datafusion-distributed`'s `TaskFinishedHandler`).

### 4. Visibility: Coordinator Visibility Map + Split Visibility Checking

Rule: remote workers never read the PostgreSQL heap or evaluate MVCC snapshots locally.

The original design assumed `VisibilityFilter` could simply be relocated to execute last on the coordinator. That does not hold for barriers (`AggregateScan`, `Limit`, `Sort` with fetch, `Distinct`, `Window`, or the checked/null-supplying side of `Left`/`Right`/`Semi`/`Anti` joins), where dead rows must be filtered out before the barrier drops `ctid`s or alters results. Furthermore, DataFusion `AggregateScan` currently uses `VisibilityMode::Eager` (`joinscan/src/postgres/customscan/aggregatescan/datafusion_exec.rs`) unless `MvccVisibility::Raw`.

To support both `JoinScan` and `AggregateScan` with exact MVCC semantics across all query shapes, split visibility into two layers backed by a snapshot of the coordinator's Visibility Map:

1. Coordinator Visibility Map (`CoordinatorVisibilityMap`):
   - At query start, the coordinator reads its own PostgreSQL Visibility Map (`_vm` fork, 1 `ALL_VISIBLE` bit per 8 KiB heap block: ~1.6 MiB raw for a 100 GiB table) over the heap block ranges covered by the query's segments, reusing `VisibilityChecker::scan_dirty_blocks` (`index_read/src/postgres/heap.rs`).
   - The VM must come from the coordinator (not the replica's local `_vm`), because a lagging replica's VM could still show a block as `ALL_VISIBLE` after the primary dirtied it before the coordinator's snapshot. Conversely, `ALL_VISIBLE = true` observed on the coordinator under its snapshot remains monotonically valid for the lifetime of that snapshot.
   - Shipped per relation (or per segment) in compact form: `AllVisible`, `DirtyBlocks(Vec<Range<BlockNumber>>)` (or compressed bitmap when dense), or `CheckAll` if the dirty fraction exceeds a threshold.

2. Split visibility execution:
   - VM-only check (`VmVisibilityCheck`, runs on remote workers):
     - Combines `CoordinatorVisibilityMap` with each immutable segment's local `.ctid_map` (`BlockToDocIdMap`) and `ctid` fast field (reusing `doc_id_ranges_needing_visibility_checks` / `partition_bitmap_visibility`).
     - Rows on `ALL_VISIBLE` blocks are immediately proven visible on the remote worker with zero heap access and zero coordinator RPCs. For `JoinScan`, they retain lazy `DeferredCtid` values; for `AggregateScan` / pruned scans, no `ctid` is emitted.
     - Only rows on dirty blocks require heap verification (and have their raw `ctid` read from the `ctid` fast field).
   - Heap-only check (`HeapVisibilityCheck`, runs against the coordinator's snapshot):
     - Mode A (Coordinator-only `HeapVisibilityFilterExec`, deferred): for queries without a barrier between the scan and the coordinator stage (inner joins, preserved side of outer/semi/anti joins), remote workers pass dirty-block rows up tagged with their raw `ctid`, while already-proven all-visible rows carry their `DeferredCtid` marker. A coordinator-pinned `HeapVisibilityFilterExec` skips all-visible rows and checks only the dirty-block rows locally against the coordinator's heap and snapshot (zero extra round trips during the scan).
     - Mode B (Batched/cached Heap Visibility RPC back to coordinator): for queries where visibility must run below a barrier (`AggregateScan`, `Limit`, `Sort+fetch`, `Distinct`, `Window`, checked side of outer/semi/anti joins), remote workers batch `(heap_oid, Vec<ctid>)` for dirty-block rows (with a per-query worker-side cache for repeated probes) and send a unary `CheckHeapVisibility` RPC to `CoordinatorVisibilityService` on the coordinator's Tonic server. Because `VmVisibilityCheck` eliminates all-visible blocks first, clean/vacuumed segments make zero visibility RPCs; only matched rows on dirty blocks cross the wire.
     - High-dirty-fraction heuristic: for barriered queries over un-vacuumed segments with a high dirty-block ratio, the scheduler prefers pinning those segments to the coordinator rather than shipping large dirty CTID batches over RPC.

### 5. Distributed Scheduler & Pre-Flight (`RouteTaskHandler`)

`datafusion-distributed` already provides `RouteTaskHandler` and `CoordinatorToWorkerDialer` (`events/route_tasks.rs`), which receive `task_specialized_plan` and `stage_plan` per task and can call `dialer.dial(url)` across candidate URLs with retry/failover (errors from `WorkerSessionBuilder` fail `dial()` synchronously).

- Coordinator-pinned routing (Spike / M1):
  - `PgSearchRouteTaskHandler` inspects `task_specialized_plan` and pins tasks containing mutable segments, coordinator-only `HeapVisibilityFilterExec`, or heavily dirty barriered segments to the coordinator's `LocalWorkerContext` URL.
  - Eligible immutable-segment tasks are routed across configured worker URLs (including the coordinator when participating) with deterministic segment affinity, falling back to the coordinator if `dialer.dial(remote_url)` fails.
- Pre-Flight RPC (M2):
  - Before dialing stage tasks, coordinator issues one parallel Pre-Flight RPC per candidate replica carrying `(system_identifier, db_oid, required_segment_ids)`.
  - Each replica responds with available worker capacity (free slots) and which `SegmentId`s are locally present and live (`!is_deleted()`).
  - Coordinator builds the task-to-worker assignment from segment presence and capacity, falling back to local execution when no replica has the required segment(s) or spare capacity.

### 6. Node Discovery

- Static Resolver (Spike / M1): `StaticWorkerResolver` configured via GUC (e.g. `paradedb.distributed_worker_urls`) for local testing, benchmarking, and static clusters.
- Dynamic Resolver (M3): `KubernetesDnsWorkerResolver` querying CNPG headless service `A`/`SRV` records (e.g. `<cluster-name>-pods`) with periodic refresh and liveness tracking.

### 7. Productionization

- Networking: HTTP/2 connection pooling and keep-alives (`DefaultChannelResolver` TTI cache + Tonic keep-alive settings), Arrow IPC LZ4 compression for cross-node streams, TLS/mTLS or shared-secret cluster authentication.
- Resiliency: dial and execution timeouts (GUC), cancellation propagation via `coordinator_channel` EOS, graceful fallback to local execution on unreachable or lagging replicas.
- Observability: extend `EXPLAIN ANALYZE` (`MppLaunchTiming`, `TaskFinishedHandler`, `DistributedExec` metrics) to report per-node task counts, local fallbacks, bytes shuffled, RPC latency, and VM-shortcut vs coordinator-heap-RPC visibility counts.

### 8. Remote `BaseScan` Plan

`BaseScan` (`basescan/src/postgres/customscan/basescan/`) currently runs pure Tantivy without DataFusion, using an iterative "re-query for invisible tuples" strategy (`TopKRetryState`) plus snippets and window aggregates.

To distribute `BaseScan` (M4), expose eligible pure-Tantivy scans (especially Top-K and filtered search) as DataFusion `ExecutionPlan`s (or reuse `PgSearchScanPlan` + `SegmentedTopKExec`) executed on the same `df-d` worker pool. Because `CoordinatorVisibilityMap` + `VmVisibilityCheck` + batched `CoordinatorVisibilityService` RPC resolves visibility on the remote worker during Top-K collection, remote workers return only visible Top-K candidates, avoiding cross-node re-query loops for invisible tuples.

---

## Milestones

Each milestone is a vertical slice that can be manually tested end-to-end in `psql` and benchmarked with `benchmarks/` (or a multi-node harness) before moving on.

### M0 (Spike): Loopback & 2-Node TCP Execution (All-Visible Analytical Queries)

Prove cross-process and cross-node TCP gRPC execution for `JoinScan` and DataFusion `AggregateScan` on clean (vacuumed, all-visible) datasets, with minimum throw-away plumbing so we can immediately measure TCP overhead and 1-node vs 2-node scaling.

- Components:
  - Per-DB background worker(s) hosting `Worker::into_worker_server()` over TCP on `PgTokioRuntime` (read-only transaction, `AccessShareLock`, `PinCushion` per task).
  - `StaticWorkerResolver` GUC (`paradedb.distributed_worker_urls`) + `HybridChannelResolver` (`LocalWorkerContext` + `DefaultChannelResolver` over TCP, configurable LZ4 compression).
  - Wire-carried `SegmentView`s + explicit `AssignedSegments` in `DistributedLeafExec` for `Shared` mode (alongside existing `RangePartitioned`).
  - `PgSearchRouteTaskHandler` pinning mutable segments and any non-all-visible segments (via existing `VisibilityChecker::is_segment_all_visible`) to the coordinator's `LocalWorkerContext`, while offloading 100%-all-visible immutable segments with `check_visibility = false`.
  - Fallible `MvccSatisfies::RemoteWorker` (returns `SegmentUnavailable` instead of panicking on missing or retired segments).
  - Temporary spike-only bypass of the OSS `in_hot_standby()` gate when testing against a local streaming-replication standby.
- Manual test & benchmark:
  - Manual test (`psql`): run `EXPLAIN ANALYZE` on hash-partitioned joins, range-partitioned joins, and DataFusion `AggregateScan` against (a) a local loopback TCP worker and (b) a 2-node primary + physical standby cluster (modeled on `tests/tests/replication.rs`). Confirm remote worker URLs appear in `DistributedExec`, outputs match serial execution row-for-row, and newly inserted mutable-segment rows stay accurate via coordinator pinning.
  - Benchmark: run `benchmarks` (`--dataset stackoverflow --index bm25 --skip-index`, clean VM) comparing:
    1. local DSM MPP vs loopback TCP (isolating TCP + LZ4 overhead), and
    2. 1-node vs 2-node primary + standby latency across join and aggregate queries.

### M1: Exact MVCC Visibility Under Mutations (Coordinator VM + Split Visibility)

Remove the "all-visible segments only" constraint so distributed queries over actively mutated / dirty tables remain 100% MVCC-accurate without remote heap access.

- Components:
  - `CoordinatorVisibilityMap` (`AllVisible` / `DirtyBlocks(Vec<Range<BlockNumber>>)` / `CheckAll`) built from the coordinator's `_vm` via `VisibilityChecker::scan_dirty_blocks` and shipped to remote workers.
  - Split visibility into `VmVisibilityCheck` (on remote workers, using `CoordinatorVisibilityMap` + `.ctid_map` + `ctid` fast field) and `HeapVisibilityCheck`:
    - Mode A: coordinator-pinned `HeapVisibilityFilterExec` for non-barrier `JoinScan`s (zero extra RPCs during scan).
    - Mode B: batched, per-query-cached `CheckHeapVisibility` RPC to `CoordinatorVisibilityService` on the coordinator's Tonic server for barriered queries (`AggregateScan`, `Limit`, `Sort+fetch`, `Distinct`, `Window`, checked side of `Left`/`Right`/`Semi`/`Anti` joins).
    - High-dirty-fraction heuristic to keep heavily dirty segments local on the coordinator for barriered queries.
  - Hardened worker lifecycle: VFD accounting (`AcquireExternalFD` / `ReleaseExternalFD`), clean cancellation/abort teardown, and `TaskFinishedHandler` spill/metric reporting.
- Manual test & benchmark:
  - Manual test (`psql` + integration tests): run concurrent `INSERT` / `UPDATE` / `DELETE` (including HOT updates, aborted transactions, and open uncommitted transactions) on a 2-node primary + standby setup without `VACUUM`. Verify `JoinScan` (inner, left, semi, anti, `LIMIT`, `DISTINCT`) and `AggregateScan` match serial Postgres row-for-row, and confirm `EXPLAIN ANALYZE` reports VM-shortcut vs coordinator-heap-RPC visibility counts.
  - Benchmark: run `benchmarks` on `-- @mvcc_sensitive` dirty-VM variants (`benchmarks/src/visibility.rs`) comparing clean vs dirty latency, coordinator RPC counts, and Mode A vs Mode B overhead.

### M2: Pre-Flight Scheduling, Replication Lag & Fault Tolerance

Eliminate query failures under replication lag, concurrent `VACUUM` / merges, and replica restarts or overload.

- Components:
  - Pre-Flight RPC: coordinator queries candidate replicas in parallel with `(system_identifier, db_oid, required_segment_ids)` and receives live (`!is_deleted()`) segment availability + free worker capacity.
  - Capacity- and cache-affinity-aware `RouteTaskHandler` with automatic failover and local fallback on missing segments, saturated workers, or failed `dial()`.
  - Canonical `SegmentOrdinal` remapping on remote workers when a lagging replica holds only a subset of immutable segments (and safe placement of `TantivyFetchExec` / `TantivyDecodeExec`).
  - (Immutable CoW segments are already complete in `11afd1356`.)
- Manual test & benchmark:
  - Manual test & chaos tests:
    - Pause WAL replay on standby (`pg_wal_replay_pause()`), insert/merge/`VACUUM` on primary so primary holds segments absent on standby, and verify distributed queries succeed with exact results while `EXPLAIN ANALYZE` shows lagging segments falling back locally and replicated segments still offloading.
    - Stop/restart a replica between queries and verify transparent fallback without errors.
    - Run Stressgres / property tests under continuous writes, merges, and `VACUUM` in both loopback and 2-node replication modes.
  - Benchmark: measure Pre-Flight RPC overhead (1 RTT) and compare warm-cache latency across repeated query runs with vs without segment-affinity routing on a 2-3 node cluster.

### M3: Dynamic Discovery & Production Readiness

Run on multi-node Kubernetes/CNPG clusters with zero static peer configuration, security, and full observability.

- Components:
  - `KubernetesDnsWorkerResolver` (CNPG headless service `A`/`SRV` discovery + liveness refresh).
  - Single-port node listener / worker-pool multiplexing, mTLS or cluster auth, dial and execution timeout GUCs, HTTP/2 keep-alives, and `EXPLAIN ANALYZE` / metrics observability (per-node breakdown, fallback counters, bytes shuffled, RPC latency).
- Manual test & benchmark:
  - Manual test: deploy a 3-node CNPG cluster (1 primary + 2 standbys), scale from 1 to 3 pods and trigger a pod restart / failover, confirming automatic peer discovery with no GUC changes and per-node visibility in `EXPLAIN ANALYZE`.
  - Benchmark & soak: run the `20m` Stack Overflow join/aggregate benchmark suite across 1 vs 2 vs 3 CNPG nodes (cold + warm latency and throughput scaling), plus multi-node Antithesis / Stressgres suites.

### M4: Support for `BaseScan`

Extend cross-node distribution to single-table `BaseScan` search and Top-K queries.

- Components:
  - Remote `BaseScan` Top-K / filtered-search `ExecutionPlan` over the `df-d` worker framework, reusing `CoordinatorVisibilityMap` + `VmVisibilityCheck` + `CoordinatorVisibilityService` to filter invisible tuples during remote Top-K collection without cross-node retry loops.
- Manual test & benchmark:
  - Manual test (`psql`): run single-table `@@@` + `ORDER BY pdb.score(id) DESC LIMIT K` and filtered searches across a 2-3 node cluster, verifying work fans out in `EXPLAIN ANALYZE` and matches serial `BaseScan` on both clean and dirty tables.
  - Benchmark: run the single-table Stack Overflow `bm25` query suite (`benchmarks --dataset stackoverflow --index bm25`) comparing 1-node local parallel `BaseScan` vs 2-3 node distributed execution on cold and warm caches.
