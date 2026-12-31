# JoinScan

JoinScan intercepts PostgreSQL join planning and replaces the standard executor with a DataFusion-based pipeline that operates entirely on columnar index data. The core strategy is **late materialization**: execute the join using only index data, apply sorting and limits, then access the PostgreSQL heap only for the final K result rows.

## Physical Plan

For a typical `SELECT ... FROM files JOIN documents ... ORDER BY title LIMIT K`:

```txt
ProjectionExec
  TantivyDecodeExec                   ← decodes term ordinals to strings for final K rows only
    TantivyFetchExec                  ← resolves doc addresses to term ordinals for those rows
      SegmentedTopKExec               ← global threshold pruning + final sort + LIMIT K
        HashJoinExec                  ← join on columnar fields
          PgSearchScan (documents)    ← BM25 search
          PgSearchScan (files)        ← lazy scan, deferred columns, receives dynamic filters
```

When a viable PostgreSQL parallel launch is available, JoinScan uses Massively Parallel Processing (MPP) via `datafusion-distributed` to parallelize queries. DataFusion's in-process multithreading is bypassed because PostgreSQL coordinates independent parallel worker processes. For a viable MPP launch, `DistributedPlanner` slices the physical plan into network stages (`DistributedExec`); logical tasks are assigned round-robin across the active participants (the leader when `parallel_leader_participation = on`, plus the attached parallel workers), so one participant may host multiple tasks.

[`SegmentedTopKExec`][topk-exec] publishes dynamic filter thresholds that are pushed down through the join to the probe-side scan, pruning rows at the scanner level. It also performs the final materialized sort and LIMIT, so the lookup above it only fetches and decodes K rows (not K×segments).

## How It Works

### 1. Activation

JoinScan fires when all conditions are met: LIMIT present, equi-join keys exist, all columns are columnar indexed, all tables have ParadeDB indexes, and at least one `@@@` predicate or a vector distance `ORDER BY`. See [`create_custom_path()`][activation] for the full checklist.

### 2. Planning

The planner hook builds a [`JoinCSClause`][joincsc] — a serializable IR capturing the [`RelNode`][relnode] join tree, predicates, ORDER BY, and LIMIT. This is stored in `CustomScan.custom_private` and deserialized at execution time.

- [`build.rs`](build.rs) — `RelNode`, `JoinCSClause`, `JoinSource`
- [`planning.rs`](planning.rs) — cost estimation, field validation
- [`predicate.rs`](predicate.rs) — Postgres expression translation
- [`privdat.rs`](privdat.rs) — serialization

### 3. Physical Plan Construction

[`scan_state.rs`](scan_state.rs) builds a DataFusion logical plan from the `JoinCSClause`, then runs [physical optimization][optimizer-rules]:

1. **[`RangePartitioningRule`](range_partitioning_rule.rs)** — coordinates split points across joins for MPP range partitioning bottom-up, evaluating leaf and subplan joins and injecting range split points into `PgSearchTableProvider`s
2. **`LateMaterializationRule`** — injects [`TantivyDecodeExec`][decode-exec] over [`TantivyFetchExec`][fetch-exec] to defer string materialization. With `paradedb.defer_column_fetch = off` the scan resolves term ordinals itself and only the decode node is injected
3. **[`RangeCoPartitionedJoinRule`](range_partitioning_rule.rs)** — flips a `CollectLeft` hash join to `Partitioned` mode when both sides declare compatible `Partitioning::Range` layouts (any join type except a null-aware `NOT IN` anti join), so MPP joins partition pairs task-locally instead of broadcasting the build side
4. **[`RankJoinRule`][rank-join-rule]** — rewrites eligible top-K scored and vector-ordered `HashJoinExec` subtrees (conjunctive, disjunctive `ScanMode::Disjunctive` / `ScanMode::Tagged`, and single-sided `NRJN` `Inner` / `LeftSemi` / `RightSemi` / `LeftMark` / `RightMark` joins, configuring mark-join `short_circuit` / `drop_unmatched` and capping enclosing `FilterExec` batch size to `K`) into [`RankJoinExec`][rank-join-exec] over lazy Sorted Access (`SA`) + Random Access (`RA`) point-lookup scan streams, or places a single-sided sorted branch (vector distance, BM25 score, or fast-field column, including `RightMark` / `LeftMark` disjunctions with pushable local arms) on the probe side of `HashJoinExec` (`Partitioned` when range co-partitioned, or `CollectLeft` with `LazyParallelMode::WorkerPool` otherwise), disables output batch coalescing (`with_coalesce_batches(false)`) on `HashJoinExec` along the probe spine, and pushes outer [`VisibilityFilterExec`](visibility_filter.rs) nodes below the join when the build side is selective
5. **[`DeferredPlacementRule`](../../../scan/deferred_placement_rule.rs)** — decides per column where the fetch and the decode of a deferred string column run: a build side or a fan-out join moves the fetch into the scan, and a fan-out with no bounded consumer above (a limit, segmented Top-K, or an aggregate column `DeferredAggregateRule` can lift) moves the decode there too. `paradedb.defer_column_fetch` and `paradedb.defer_string_decode` override it
6. **[`DeferredAggregateRule`](../../../scan/deferred_aggregate_rule.rs)** — lifts deferred columns past `AggregateExec`: plain group keys run on term ordinals per partial group before decode; non-distinct `COUNT(col)` and `pdb_agg`/`pdb_precombine_agg` `value_count` columns run on State 1 ordinals with no decode at all; bounded non-distinct `topk_as_agg` payload/sort columns run through `FusedTopK` (in segmented mode when an ordering key is deferred) and decode only surviving `List<Struct>` state slots above `Partial`
7. **[`SegmentedTopKRule`][topk-rule]** — injects [`SegmentedTopKExec`][topk-exec] for Top K on deferred columns, removes the now-redundant `SortExec(TopK)` and transfers ownership of its already pushed-down `DynamicFilterPhysicalExpr` into the injected node, [wraps blocking nodes][wrap-blocking] with [`FilterPassthroughExec`][filter-passthrough]
8. **`FilterPushdown` + [`UnwrapFilterPassthroughRule`][filter-passthrough]** — pushes dynamic filters through the plan and then strips the temporary `FilterPassthroughExec` wrappers

When MPP is eligible, `DistributedPlanner` builds an MPP execution tree (`DistributedExec`), slicing it into isolated tasks. Plans with fewer than two producer tasks, or launches with fewer than two total participants (`0` attached workers, or `1` attached worker when `parallel_leader_participation = off`), run serially.

### 4. Deferred Columns

String columns are emitted as a [packed `UInt64`](../../../scan/deferred_encode.rs) (doc_address | term_ordinal) so intermediate nodes work with cheap integer ordinals instead of decoded strings. A list column such as `text[]` is emitted as its doc address alone, since one row holds many terms, and the decode node reads the whole list in one step. The [decision to defer](../../../scan/table_provider.rs) is made in [`configure_deferred_outputs()`][defer-decision].

The lookup has two halves with different access patterns, so they are separate nodes. [`TantivyFetchExec`][fetch-exec] reads the columnar field (doc_address → term_ordinal); it wants doc order, which a join above the scan no longer keeps. [`TantivyDecodeExec`][decode-exec] reads the segment dictionary (term_ordinal → string); it is random access either way, and ordinals are much narrower than strings, so it can move above joins and shuffles at the same cost per row. The planner places the two next to each other and [`DeferredPlacementRule`](../../../scan/deferred_placement_rule.rs) then moves either half into the scan when the path above would run it out of doc order or on multiplied rows. `paradedb.defer_column_fetch` and `paradedb.defer_string_decode` pin each half instead. A list has no fetch half, so it either stays at the decode point or moves into the scan whole, and only `paradedb.defer_string_decode` applies to it.

CTID columns are also deferred to eliminate redundant fast-field decompression and reads. Under [`VisibilityFilterExec`](visibility_filter.rs), for all-visible blocks confirmed via PostgreSQL's visibility map and `.ctid_map`, CTID fetching is deferred: the node emits a tagged `DocAddress` ([`DeferredCtid`](../../../scan/deferred_encode.rs), with bit 63 set) rather than reading the `ctid` fast field. Real CTIDs are only fetched for dirty blocks where checking heap MVCC visibility is strictly required. [`VisibilityFilterExec`](visibility_filter.rs) tracks execution metrics (`ctids_fetched` and `ctids_lazy`) to report how many CTIDs were decompressed/read from fast fields versus how many remained deferred. For queries where limits or joins discard candidate rows, these decompressed fast-field CTIDs are never read. When surviving rows reach `JoinScanState`, `resolve_batch_ctids` resolves any remaining `DocAddress` values in batch using `FFHelper` right before tuple construction.

### 5. Pruning Path

There are three primary mechanisms pushed down to the scan via `DynamicFilterPhysicalExpr`:

1. **Query-Time Pushdown (Index):** Filters that are static and known at the start of the scan (such as `InList` predicates up to `paradedb.hash_join_inlist_max_distinct_values`, single-column `HashTableLookupExpr` predicates above it from a `HashJoin` build side, and disjunctive `OR` predicates combining local arms such as `ScanMode::Tagged` tags or fast-field predicates with `RightMark` dynamic filters, controlled by `paradedb.hash_join_filter_pushdown`) are converted into native Tantivy queries (`TermSetQuery` for convertible `InList`s, `TermPredicateQuery` for `HashTableLookupExpr` and fallback `InList`s on tokenized text, datetimes, or unbounded numeric, and `BooleanQuery::union` / `EmptyQuery` for pushed `RightMark` disjunctions) via [`try_dynamic_filter_pushdown`][try-pushdown]. This filters documents _while_ executing the search across inverted index postings or dictionary/columnar fast fields, reporting `dynamic_filter_pushdown_<strategy>` (`TermSetQuery`) and `dynamic_filter_pushdown_hash_<strategy>` (`TermPredicateQuery`) in `EXPLAIN ANALYZE`.

2. **Pre-Filter Pushdown (Columnar Fields):** Applies only to bare `DynamicFilterPhysicalExpr`s (like `DynamicSegmentPruner`): evolving thresholds (such as the global threshold from [`SegmentedTopKExec`][topk-exec]), multi-column numeric `HashTableLookupExpr`s, or high-density numeric `InList` predicates kept off the Tantivy `LinearScan` path on standard unsorted scans (`InListLinearFallback::KeepAsPreFilter`) are evaluated as `PreFilter`s against fast fields (whereas `lazy_sort` top-K scans use `InListLinearFallback::PushToIndex` so top-K collectors always filter during collection). Compound `RightMark` `OR` disjunctions are accepted at `PgSearchScan` solely for Query-Time Index Pushdown (gated by `is_disjunct_arm_supported_by_scan`); if index pushdown declines one, the outer `FilterExec` above `HashJoinExec` evaluates it over decoded Arrow columns. [`PgSearchScan`][scan-plan] tracks incomplete dynamic filters via `DynamicFilterTracking` and re-reads `current()` only when a filter advances (reusing `PreFilter`s across batches otherwise). [`Scanner::next`][scanner-next] applies the `PreFilter`s _after_ the search but _before_ heap visibility checks and Arrow column materialization. For strings, each `PreFilter` rewrites literal comparisons and `InList`s once per segment (cached by `SegmentOrdinal`) into segment-local ordinal bounds or sets via [`try_rewrite_binary`][rewrite-binary] and `try_rewrite_in_list`, filtering directly against the fetched term ordinals.

3. **On-Demand Random Access (`RA`) Point Lookups (`RankLookupPhysicalExpr`):** Rather than acting as a persistent monotonic filter, [`RankJoinExec`][rank-join-exec] uses `DynamicFilterPhysicalExpr` as a bidirectional RPC channel to add random-access semantics on top of the child `SendableRecordBatchStream`. Before polling a child for an `RA` probe, `RankJoinExec` writes a `RankLookupPhysicalExpr` (join key values + optional `score_threshold`) into the dynamic filter; the leaf lazy-sort stream immediately consumes and resets it to `lit(true)`, executing a one-shot Tantivy `TermSetQuery` + `PruningScorer` lookup without advancing the `SA` window cursor (and writes `lit(false)` / `Boolean(None)` back when `SA` or `SA + RA` exhausts).

### 6. Execution Result

After all input is consumed, `SegmentedTopKExec` materializes sort column values, performs the final sort, and emits exactly K rows. The lookup above it fetches and decodes deferred strings for those K rows only. As each surviving `RecordBatch` is received, `JoinScanState` resolves any deferred CTIDs (unresolved `DocAddress`es from all-visible blocks) in batch via `FFHelper`. It then fetches heap tuples — the only point where the PostgreSQL heap is accessed.

### 7. MPP Execution and Parallelism

JoinScan does not use DataFusion's standard in-process multithreading. Since PostgreSQL already coordinates execution across independent backend processes via the `Gather` node, relying on thread-level parallelism inside a Postgres worker would result in `Workers * Threads` explosions, and Postgres does not support interacting with its APIs anywhere but on the `main` thread.

Instead, MPP via `datafusion-distributed` is our only mechanism for parallelizing joins. It assigns logical tasks across participating processes (parallel workers and, when `parallel_leader_participation = on`, the leader) based on segment count:

1. **Partition Output Definition**: Because index segments are checked out atomically from shared memory, [`PgSearchScanPlan`][scan-plan] natively partitions its output by the number of segments. In [`table_provider.rs`](../../../scan/table_provider.rs), we formally expose the scan's output partition count as `min(segment_count, target_partitions)`. When the `RangePartitioningRule` has injected range split points, the scan instead declares `Partitioning::Range` with the split points, which lets DataFusion treat the two sides of a join as co-partitioned.
2. **Task Estimation**: During MPP planning, [`pg_search_scan_desired_task_count`](../../../scan/execution_plan.rs) (`on_desired_task_count_event`) intercepts the leaf nodes and requests exactly this `partition_count` number of tasks.
3. **Execution Routing**: For a viable MPP launch, tasks are assigned round-robin across the participating processes, and each participant uses `ParallelScanState` to lazily claim segments. Plans with fewer than two tasks or fewer than two total participants run serially.

## Key Files

| File                                                       | Purpose                                                                               |
| ---------------------------------------------------------- | ------------------------------------------------------------------------------------- |
| [`mod.rs`](mod.rs)                                         | Lifecycle, [activation checks][activation], parallel support                          |
| [`build.rs`](build.rs)                                     | [`RelNode`][relnode], [`JoinCSClause`][joincsc], `JoinSource`                         |
| [`scan_state.rs`](scan_state.rs)                           | DataFusion plan building, [optimizer registration][optimizer-rules], result streaming |
| [`planning.rs`](planning.rs)                               | Cost estimation, field validation, ORDER BY extraction                                |
| [`predicate.rs`](predicate.rs)                             | Postgres expression → `JoinLevelExpr`                                                 |
| [`range_partitioning_rule.rs`](range_partitioning_rule.rs) | Rules that synchronize Join-side MPP partition boundaries and co-partition the join   |
| [`visibility_filter.rs`](visibility_filter.rs)             | Deferred MVCC visibility checking: `VisibilityFilterNode`, `VisibilityFilterExec`     |
| [`translator.rs`](../datafusion/translator.rs)             | Postgres ↔ DataFusion expression mapping                                              |
| [`explain.rs`](../datafusion/explain.rs)                   | EXPLAIN output formatting                                                             |

Execution-layer files under [`pg_search/src/scan/`](../../../scan/):

| File                                                                                 | Purpose                                                                                                                   |
| ------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------- |
| [`rank_join_exec.rs`][rank-join-exec]                                                | [`RankJoinExec`][rank-join-exec] — pull-based `SA + RA` symmetric hash rank join                                          |
| [`rank_join_rule.rs`][rank-join-rule]                                                | [`RankJoinRule`][rank-join-rule] — rewrites top-K scored and vector-ordered `HashJoinExec` subtrees                       |
| [`segmented_topk.rs`](../../../scan/segmented_topk.rs)                               | Shared columnar `TopKBucket` and per-segment `SegmentedTopK` core used by `SegmentedTopKExec` and `FusedTopK`             |
| [`segmented_topk_exec.rs`][topk-exec]                                                | [`SegmentedTopKExec`][topk-exec] — `ExecutionPlan` shell with State 0 fetch, global threshold publishing, and final merge |
| [`segmented_topk_rule.rs`][topk-rule]                                                | Optimizer rule, [`wrap_blocking_nodes`][wrap-blocking]                                                                    |
| [`visibility_ctid_resolver_rule.rs`](../../../scan/visibility_ctid_resolver_rule.rs) | Wires scan-side FFHelper into `VisibilityFilterExec` for ctid resolution                                                  |
| [`tantivy_fetch_exec.rs`][fetch-exec]                                                | Columnar field fetch: doc address → term ordinal                                                                          |
| [`tantivy_decode_exec.rs`][decode-exec]                                              | Dictionary decode: term ordinal → string/bytes (top-level or `List<Struct>` slots)                                        |
| [`filter_passthrough_exec.rs`][filter-passthrough]                                   | Transparent wrapper enabling filter pushdown through blocking nodes                                                       |
| [`batch_scanner.rs`](../../../scan/batch_scanner.rs)                                 | [`Scanner::next()`][scanner-next] — batch iteration, pre-filter, visibility                                               |
| [`execution_plan.rs`](../../../scan/execution_plan.rs)                               | [`PgSearchScanPlan`][scan-plan] — lazy `SA + RA` top-K scan and dynamic filter integration                                |
| [`pre_filter.rs`](../../../scan/pre_filter.rs)                                       | [`try_rewrite_binary`][rewrite-binary], [`collect_filters`][collect-filters]                                              |
| [`deferred_encode.rs`](../../../scan/deferred_encode.rs)                             | Packed deferred column construction and unpacking                                                                         |

## GUCs

| GUC                                                        | Default | Effect                                                                                                                                                                                                                                                                                                                                                                       |
| ---------------------------------------------------------- | ------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `paradedb.enable_join_custom_scan`                         | `on`    | Master switch                                                                                                                                                                                                                                                                                                                                                                |
| `paradedb.enable_range_partitioned_join`                   | `true`  | Range co-partitioned joins                                                                                                                                                                                                                                                                                                                                                   |
| `paradedb.enable_rank_join`                                | `true`  | `RankJoinExec` (`SA + RA` Rank Join) injection for top-K scored and vector-ordered joins                                                                                                                                                                                                                                                                                     |
| `paradedb.rank_join_min_rows`                              | `10000` | Minimum estimated matching rows on both join inputs before `RankJoinRule` replaces `HashJoinExec`                                                                                                                                                                                                                                                                            |
| `paradedb.rank_join_unscored_selectivity_threshold`        | `0.08`  | Minimum estimated selectivity across unscored (`RA`) inputs of a single-sided (`NRJN`) BM25/field join (using disjunctive survival `P_any` across `LeftMark` / `RightMark` chains) and peer unscored base filters of a `ScanMode::Disjunctive` join (`min_rows > 0`; also caps `paradedb.vector_rank_join_unscored_selectivity_threshold` on large string/bytes build sides) |
| `paradedb.vector_rank_join_unscored_selectivity_threshold` | `0.40`  | Minimum estimated selectivity across unscored (`RA`) inputs of a single-sided vector Top-K join (`min_rows > 0`; capped to `paradedb.rank_join_unscored_selectivity_threshold` on large string/bytes build sides; keeps `RankJoinExec` below threshold when join keys cannot push down)                                                                                      |
| `paradedb.hash_join_filter_pushdown`                       | `auto`  | Controls Tantivy pushdown of hash-join dynamic filters (`auto`, `inlist`, `hash`, `off`)                                                                                                                                                                                                                                                                                     |
| `paradedb.hash_join_inlist_max_distinct_values`            | `5000`  | Maximum distinct build-side keys materialized as an `InList` dynamic filter before switching to `HashTableLookupExpr` (`TermPredicateQuery`); `0` always uses `HashTableLookupExpr`                                                                                                                                                                                          |
| `paradedb.enable_segmented_topk`                           | `true`  | `SegmentedTopKExec` injection                                                                                                                                                                                                                                                                                                                                                |
| `paradedb.defer_column_fetch`                              | `auto`  | Fetch term ordinals with the decode (`on`), in the scan (`off`), or per the placement rule (`auto`)                                                                                                                                                                                                                                                                          |
| `paradedb.defer_string_decode`                             | `auto`  | Decode strings at the consumer (`on`), in the scan (`off`), or per the placement rule (`auto`)                                                                                                                                                                                                                                                                               |

[activation]: mod.rs
[relnode]: build.rs
[joincsc]: build.rs
[optimizer-rules]: scan_state.rs
[rank-join-exec]: ../../../scan/rank_join_exec.rs
[rank-join-rule]: ../../../scan/rank_join_rule.rs
[topk-exec]: ../../../scan/segmented_topk_exec.rs
[topk-rule]: ../../../scan/segmented_topk_rule.rs
[wrap-blocking]: ../../../scan/segmented_topk_rule.rs
[filter-passthrough]: ../../../scan/filter_passthrough_exec.rs
[fetch-exec]: ../../../scan/tantivy_fetch_exec.rs
[decode-exec]: ../../../scan/tantivy_decode_exec.rs
[scan-plan]: ../../../scan/execution_plan.rs
[scanner-next]: ../../../scan/batch_scanner.rs
[rewrite-binary]: ../../../scan/pre_filter.rs
[collect-filters]: ../../../scan/pre_filter.rs
[defer-decision]: ../../../scan/table_provider.rs
[try-pushdown]: ../../../scan/pre_filter.rs
