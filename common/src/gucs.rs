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

use pgrx::guc::GucEnum;
use pgrx::pg_sys::panic::ErrorReport;
use pgrx::{
    GucContext, GucFlags, GucRegistry, GucSetting, PgLogLevel, PgSqlErrorCode, function_name,
    pg_sys,
};
use std::ffi::CStr;
use std::num::NonZeroUsize;
use tantivy::aggregation::DEFAULT_BUCKET_LIMIT;
use tantivy::vector::AdaptiveProbeParams;

pub const MAX_MUTABLE_SEGMENT_ROWS: usize = 10000;
pub const MAX_TARGET_SEGMENT_COUNT: i32 = 1024;
/// Default value for `paradedb.rank_join_unscored_selectivity_threshold` (`0.08`).
///
/// Calibrated around Tantivy's `DocSet::size_hint()` when `QueryEstimate::estimate_docs` falls
/// back to `scorer_estimate`: `FastFieldRangeQuery` reports `column.num_docs() / 10` (`~0.09999`),
/// `TermSetQuery` / `TermPredicateQuery` report `~1.0` under `Gallop` / `LinearScan` and exact
/// `bitset.len()` under `BitsetFromPostings`, and text queries use segment `doc_freq` counts.
pub const UNSCORED_SELECTIVITY_THRESHOLD: f64 = 0.08;
/// Default value for `paradedb.vector_rank_join_unscored_selectivity_threshold` (`0.40`).
///
/// Single-sided vector Top-K joins pay significantly higher `SA` window expansion and serial `RA`
/// lookup cost than BM25 Block-Max WAND, so numeric-key (and small string-key) vector joins
/// prefer `HashJoinExec` with a `lazy_sort` dynamic-filter-pushed probe up to ~40% survival.
pub const VECTOR_UNSCORED_SELECTIVITY_THRESHOLD: f64 = 0.40;

#[derive(pgrx::PostgresGucEnum, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum PlannerWarnings {
    Off,
    #[default]
    Warning,
    Error,
}

#[derive(pgrx::PostgresGucEnum, Clone, Copy, Debug, PartialEq, Eq, Default)]
enum DisjunctionPruning {
    #[default]
    #[name = c"auto"]
    Auto,
    #[name = c"wand"]
    Wand,
    #[name = c"maxscore"]
    MaxScore,
}

static DISJUNCTION_PRUNING: GucSetting<DisjunctionPruning> =
    GucSetting::<DisjunctionPruning>::new(DisjunctionPruning::Auto);

/// Spill DataFusion sorts and aggregates (and the join operators DataFusion can spill) to
/// a `BufFile` temp file on `work_mem` overflow, instead of erroring. Off by default.
static SPILL_TO_DISK: GucSetting<bool> = GucSetting::<bool>::new(false);

static ENABLE_CONNECT_BANNER: GucSetting<bool> = GucSetting::<bool>::new(true);

/// Allows the user to toggle the use of our "ParadeDB Base Scan".
static ENABLE_CUSTOM_SCAN: GucSetting<bool> = GucSetting::<bool>::new(true);

/// Each alternative is one more posting list in the query. A rule usually lists a few words, so
/// the default stops only an outlier.
const DEFAULT_SYNONYMS_MAX_ALTERNATIVES: i32 = 32;
static SYNONYMS_MAX_ALTERNATIVES: GucSetting<i32> =
    GucSetting::<i32>::new(DEFAULT_SYNONYMS_MAX_ALTERNATIVES);

static SYNONYMS_MAX_RULES_PER_KEY: GucSetting<i32> =
    GucSetting::<i32>::new(tantivy::synonyms::DEFAULT_MAX_RULES_PER_KEY as i32);

static ENABLE_BITMAP_POSTINGS: GucSetting<bool> = GucSetting::<bool>::new(true);

/// Allows the user to toggle bitmap intersection with non-ParadeDB indexes.
static ENABLE_BITMAP_INTERSECTION: GucSetting<bool> = GucSetting::<bool>::new(true);

/// Allows the user to toggle the use of our "ParadeDB Aggregate Scan".
static ENABLE_AGGREGATE_CUSTOM_SCAN: GucSetting<bool> = GucSetting::<bool>::new(true);

static COUNT_PARALLEL_THRESHOLD_MULTIPLIER: GucSetting<f64> = GucSetting::<f64>::new(96.0);

/// Allows visibility proofs from segment bounds and heap-block document ranges.
static ENABLE_VISIBILITY_MAP_SHORTCUTS: GucSetting<bool> = GucSetting::<bool>::new(true);

/// Allows pruning segments via `.stats` and `.fast` field bounds before estimation and execution.
static ENABLE_SEGMENT_PRUNING: GucSetting<bool> = GucSetting::<bool>::new(true);

/// Controls ParadeDB planner, execution, and V1 API diagnostics.
static PLANNER_WARNINGS: GucSetting<PlannerWarnings> =
    GucSetting::<PlannerWarnings>::new(PlannerWarnings::Warning);

/// Recheck saved plans when their diagnostic policy changes, including SET LOCAL rollback.
/// PostgreSQL calls assign hooks before updating the GUC's stored value.
#[pgrx::pg_guard]
unsafe extern "C-unwind" fn assign_planner_warnings(
    new_value: std::ffi::c_int,
    _extra: *mut std::ffi::c_void,
) {
    if new_value != PLANNER_WARNINGS.get().to_ordinal() {
        unsafe { pg_sys::ResetPlanCache() };
    }
}

/// Allows the user to toggle the use of our "ParadeDB Join Scan".
static ENABLE_JOIN_CUSTOM_SCAN: GucSetting<bool> = GucSetting::<bool>::new(true);

/// Allows the user to toggle range co-partitioning for joins.
static ENABLE_RANGE_PARTITIONED_JOIN: GucSetting<bool> = GucSetting::<bool>::new(true);

/// Allows the user to toggle the use of the custom scan without use of the `@@@` operator. The
/// default is `false`.
static ENABLE_CUSTOM_SCAN_WITHOUT_OPERATOR: GucSetting<bool> = GucSetting::<bool>::new(false);

/// Allows the user to toggle the use of custom scan for queries that include non-indexed fields.
/// When enabled, queries with non-indexed predicates will use HeapExpr for heap filtering.
static ENABLE_FILTER_PUSHDOWN: GucSetting<bool> = GucSetting::<bool>::new(true);

/// Allows the user to enable or disable the ColumnarExecState executor. Default is `true`.
static ENABLE_COLUMNAR_EXEC: GucSetting<bool> = GucSetting::<bool>::new(true);

/// In a Top K query, the limit is multiplied by this factor to determine the chunk size.
static LIMIT_FETCH_MULTIPLIER: GucSetting<f64> = GucSetting::<f64>::new(1.0);

/// The scale factor for the chunk size in a Top K query.
static TOPK_RETRY_SCALE_FACTOR: GucSetting<i32> = GucSetting::<i32>::new(2);

/// The maximum chunk size for a Top K query.
static MAX_TOPK_CHUNK_SIZE: GucSetting<i32> = GucSetting::<i32>::new(100_000);

/// The maximum number of terms a single term set in a query may contain.
static MAX_TERM_SET_SIZE: GucSetting<i32> = GucSetting::<i32>::new(256 * 1024);

/// The maximum number of buckets that can be returned by a TermsAggregation
static MAX_TERM_AGG_BUCKETS: GucSetting<i32> = GucSetting::<i32>::new(DEFAULT_BUCKET_LIMIT as i32);

/// Estimated matching row count below which `visibility => 'threshold'` applies
/// transaction visibility checking. At or above it, the aggregate reads raw index
/// data. Small result sets are where an unvacuumed dead tuple visibly skews the
/// answer, so those keep the checks; large ones trade a negligible error margin
/// for the scan.
static VISIBILITY_THRESHOLD: GucSetting<i32> = GucSetting::<i32>::new(10_000);

/// Minimum estimated number of dirty (non-all-visible) heap blocks across the table
/// before emitting a once-per-statement warning when at least half of the scanned
/// range is not all-visible in the visibility map. Set to 0 to disable.
static VISIBILITY_MAP_WARNING_THRESHOLD: GucSetting<i32> = GucSetting::<i32>::new(10_000);

/// The maximum response size in bytes for a window aggregate.
static MAX_WINDOW_AGGREGATE_RESPONSE_BYTES: GucSetting<i32> = GucSetting::<i32>::new(1_048_576);

/// For testing, ensures the same handling of null aggregates as Postgres
static ADD_DOC_COUNT_TO_AGGS: GucSetting<bool> = GucSetting::<bool>::new(false);

/// The number of columnar fields below which the ColumnarExecState will be used, rather
/// than the NormalExecState. The Columnar execution mode fetches data as column-oriented, whereas
/// the Normal mode fetches data as row-oriented.
///
/// Each fetch from a fast-field column costs one or two disk seeks, whereas a fetch of a row
/// generally costs one. But with a wide enough row, fetching multiple columns might still result
/// in better cache performance than fetching a row.
static COLUMNAR_EXEC_COLUMN_THRESHOLD: GucSetting<i32> = GucSetting::<i32>::new(3);
static COLUMNAR_EXEC_COLUMN_THRESHOLD_NAME: &CStr = c"paradedb.columnar_exec_column_threshold";

/// The `PER_TUPLE_COST` is an arbitrary value that needs to be really high.  In fact, we default
/// to one hundred million.
///
/// The reason for this is we really do not want Postgres to choose a plan where the `@@@` operator
/// is used in a sequential scan, filter, or recheck condition... unless of course there's no
/// other way to solve the query.
///
/// This value is a multiplier that Postgres applies to the estimated row count any given `@@@`
/// query clause will return.  In our case, higher is better.
///
/// Our IAM impl has its own costing functions that don't use this GUC and provide sensible estimates
/// for the overall IndexScan.  That plus this help to persuade Postgres to use our IAM whenever
/// it logically can.
static PER_TUPLE_COST: GucSetting<f64> = GucSetting::<f64>::new(100_000_000.0);

static GLOBAL_TARGET_SEGMENT_COUNT: GucSetting<i32> = GucSetting::<i32>::new(0);
/// The shortest index build, in milliseconds, that ends with a summary; `-1` for none.
static INDEX_BUILD_SUMMARY_MIN_DURATION: GucSetting<i32> = GucSetting::<i32>::new(60_000);
static GLOBAL_ENABLE_BACKGROUND_MERGING: GucSetting<bool> = GucSetting::<bool>::new(true);
/// Allows the user to stop `CREATE INDEX` from setting `vacuum_index_cleanup = on` on the table.
static AUTO_SET_VACUUM_INDEX_CLEANUP: GucSetting<bool> = GucSetting::<bool>::new(true);
static GLOBAL_MUTABLE_SEGMENT_ROWS: GucSetting<i32> = GucSetting::<i32>::new(-1);
static EXPLAIN_RECURSIVE_ESTIMATES: GucSetting<bool> = GucSetting::<bool>::new(false);

/// When true, queries with expensive scorer construction (fuzzy, regex, range)
/// use a cheap heuristic for selectivity estimation instead of building a full Tantivy scorer.
static ENABLE_HEURISTIC_SELECTIVITY: GucSetting<bool> = GucSetting::<bool>::new(true);

/// Factor that scales the heuristic match estimate into a `DocSet::cost()` for the TopK
/// worker decision on expensive-to-estimate shapes (see `EXPENSIVE_QUERY_COST_FACTOR`).
static EXPENSIVE_QUERY_COST_FACTOR: GucSetting<f64> =
    GucSetting::<f64>::new(crate::EXPENSIVE_QUERY_COST_FACTOR);

/// Minimum number of rows per parallel worker.
/// Controls how many workers are spawned based on estimated row count.
/// Based on benchmarks, the crossover point where parallel becomes beneficial
/// is around 300K rows total. Setting to 300K ensures tables under ~300K rows
/// won't use parallel, and larger tables scale workers appropriately.
static MIN_ROWS_PER_WORKER: GucSetting<i32> = GucSetting::<i32>::new(300000);

/// Override the scanner batch size when dynamic filters are pushed down.
/// 0 means disabled (use the scanner's default). When > 0, the scanner's batch
/// size is capped to this value during filter pushdown so that Top K can tighten
/// its threshold between batches.
static DYNAMIC_FILTER_BATCH_SIZE: GucSetting<i32> = GucSetting::<i32>::new(0);

/// Where one half of a late-materialized string column's lookup runs. `Auto` leaves the
/// choice to the placement rule; `On` keeps the step as late as the other half allows; `Off`
/// runs it inside the scan.
#[derive(pgrx::PostgresGucEnum, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum DeferredPlacement {
    #[default]
    #[name = c"auto"]
    Auto,
    #[name = c"on"]
    On,
    #[name = c"off"]
    Off,
}

static DEFER_COLUMN_FETCH: GucSetting<DeferredPlacement> =
    GucSetting::<DeferredPlacement>::new(DeferredPlacement::Auto);

static DEFER_STRING_DECODE: GucSetting<DeferredPlacement> =
    GucSetting::<DeferredPlacement>::new(DeferredPlacement::Auto);

/// Allows the user to enable or disable the SegmentedTopK optimization.
/// When enabled, Top K queries on deferred (late-materialized) string/bytes columns
/// use per-segment ordinal pruning to reduce dictionary decoding.
static ENABLE_SEGMENTED_TOPK: GucSetting<bool> = GucSetting::<bool>::new(true);

/// Allows the user to enable or disable `RankJoinExec` (SA + RA Rank Join) for top-K scored joins.
static ENABLE_RANK_JOIN: GucSetting<bool> = GucSetting::<bool>::new(true);

/// Minimum estimated matching rows on both join inputs required before `RankJoinRule`
/// replaces a one-pass `HashJoinExec` with `RankJoinExec`. Set to 0 in tests to bypass
/// the row-count floor.
static RANK_JOIN_MIN_ROWS: GucSetting<i32> = GucSetting::<i32>::new(10_000);

/// Minimum estimated selectivity (`planner_estimated_rows / total_docs`) required across
/// unscored (`RA`) inputs of a single-sided (`NRJN`) BM25/field join and unscored `base_query`
/// filters of `ScanMode::Disjunctive` joins when `rank_join_min_rows > 0`. Also caps
/// `VECTOR_RANK_JOIN_UNSCORED_SELECTIVITY_THRESHOLD` for large string/bytes build sides.
static RANK_JOIN_UNSCORED_SELECTIVITY_THRESHOLD: GucSetting<f64> =
    GucSetting::<f64>::new(UNSCORED_SELECTIVITY_THRESHOLD);

/// Minimum estimated selectivity (`planner_estimated_rows / total_docs`) required across
/// unscored (`RA`) inputs of a single-sided vector Top-K join when `rank_join_min_rows > 0`
/// (capped to `rank_join_unscored_selectivity_threshold` for large string/bytes build sides).
static VECTOR_RANK_JOIN_UNSCORED_SELECTIVITY_THRESHOLD: GucSetting<f64> =
    GucSetting::<f64>::new(VECTOR_UNSCORED_SELECTIVITY_THRESHOLD);

/// Forces JoinScan to compute ORDER BY + LIMIT through the `topk_as_agg` aggregate
/// instead of a `SortExec(fetch)`. Development switch for the Top-K-as-aggregate path;
/// a window query with a LIMIT takes that path regardless.
static JOINSCAN_FORCE_TOPK_AS_AGG: GucSetting<bool> = GucSetting::<bool>::new(false);

/// When on, `mpp_log!()` routes through `pgrx::warning!()` so runtime traces appear in
/// the Postgres server log (and in CI benchmark logs). When off, `mpp_log!()` is a no-op.
static MPP_DEBUG: GucSetting<bool> = GucSetting::<bool>::new(false);

#[cfg(debug_assertions)]
static MPP_TEST_PANIC_IN_WORKER: GucSetting<bool> = GucSetting::<bool>::new(false);

/// Dedicated diagnostic GUC for per-shuffle EOF row counts. These lines emit concurrently
/// from every participant and can reorder between runs, so they're kept off `mpp_debug` to
/// avoid flaking regress expected files. Turn this on in long-running benchmark queries to
/// capture per-participant input/output row counts per shuffle at WARNING level (server log + CI
/// logs). When off, the same call sites route through `debug1!()` — still reachable via
/// `SET log_min_messages = DEBUG1` but invisible to CI's default WARNING capture.
static MPP_TRACE: GucSetting<bool> = GucSetting::<bool>::new(false);

/// Minimum estimated row count in the scan's largest source for MPP to engage. The launch
/// (worker spawn, plan dispatch, per-worker index opens) costs tens of milliseconds; below
/// this size a serial plan finishes in the same order, so the query stays serial. Each
/// source counts the rows its predicate is estimated to match (its live document count when
/// unanalyzed). The benchmark grid loses across the board at 100k matched rows and wins
/// from 1m up; the default sits between.
///
/// The default is a measurement, not a constant: it tracks the MPP-vs-serial crossover,
/// which moves whenever MPP's per-query economics move. Recalibrate it when the launch
/// floor shrinks, and when the distributed plan closes a capability gap against the serial
/// plan. The known open gap is dynamic filters across process boundaries: within one
/// process a join's build side prunes the probe scan, but a filter never crosses the mesh,
/// so selective joins pay a penalty under MPP that inflates the serial side of the
/// crossover. To recompute: run the benchmark suite's join queries (serial vs the MPP
/// alternatives) across the dataset scales and set the default between the largest losing
/// scale and the smallest winning one.
/// TODO: Consider reconciling or replacing `paradedb.mpp_min_rows` with PostgreSQL's
/// `min_parallel_table_scan_size` and `min_parallel_index_scan_size` size gates.
static MPP_MIN_ROWS: GucSetting<i32> = GucSetting::<i32>::new(500_000);

/// Per-query DSM ring budget divided across the `2 * N * (N - 1)` SPSC byte rings in an MPP mesh
/// with `N = W + 1` processes (`1` leader plus `W` background workers), floored at `16 KiB` and
/// rounded down to a power of two. With the default `8 MiB` setting, each ring is `2 MiB` at
/// `W = 1`, `512 KiB` at `W = 2`, `256 KiB` at `W = 3`, `128 KiB` at `W = 4`, `32 KiB` at `W = 8`,
/// and `16 KiB` at `W = 16`, keeping the per-query DSM allocation bounded within Docker's default
/// `64 MiB` `/dev/shm` across worker counts. Messages larger than a ring stream through it in
/// chunks, so the size bounds backpressure granularity and launch cost, not what a query can carry.
static MPP_QUEUE_SIZE: GucSetting<i32> = GucSetting::<i32>::new(8 * 1024 * 1024);

/// Arrow IPC compression used for cross-node distributed gRPC streams.
#[derive(pgrx::PostgresGucEnum, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum DistributedCompression {
    #[name = c"off"]
    Off,
    #[default]
    #[name = c"lz4"]
    Lz4,
}

/// Persistent per-database TCP gRPC worker count for distributed query execution.
/// `-1` auto-sizes from `max_parallel_workers` and `max_worker_processes` (leaving headroom for
/// sweep/merge/autovacuum workers); `0` disables spawning persistent TCP workers.
static DISTRIBUTED_WORKER_COUNT: GucSetting<i32> = GucSetting::<i32>::new(-1);

/// Base TCP listen port for persistent distributed workers. `0` binds an ephemeral loopback port
/// (`127.0.0.1:0`) and registers it in shared memory; `> 0` binds `0.0.0.0:<port + worker_idx>`.
static DISTRIBUTED_LISTEN_PORT: GucSetting<i32> = GucSetting::<i32>::new(0);

/// Remote worker URLs for distributed execution: empty disables remote mode (uses local DSM MPP),
/// `'local'` uses this node's own persistent TCP workers from shared memory ("local only remote"
/// mode), or a comma-separated list of `http://host:port` URLs.
static DISTRIBUTED_WORKER_URLS: GucSetting<Option<std::ffi::CString>> =
    GucSetting::<Option<std::ffi::CString>>::new(Some(c"local"));

static DISTRIBUTED_COMPRESSION: GucSetting<DistributedCompression> =
    GucSetting::<DistributedCompression>::new(DistributedCompression::Lz4);

/// Spike-only escape hatch allowing hot standbys to open ParadeDB indexes for multi-node tests.
static DISTRIBUTED_ALLOW_STANDBY: GucSetting<bool> = GucSetting::<bool>::new(false);

/// Controls how dirty immutable segments are visibility-checked under remote distributed execution.
#[derive(pgrx::PostgresGucEnum, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum DistributedVisibilityMode {
    /// Mode A (coordinator-pinned) for head-stage / single-task visibility filters and heavily
    /// dirty sources; Mode B (remote VM + batched/cached coordinator RPC) for multi-task
    /// distributed visibility filters and moderately dirty eager scans.
    #[default]
    #[name = c"auto"]
    Auto,
    /// Force Mode A: pin every dirty `VisibilityFilterExec` to the coordinator (zero RPCs).
    #[name = c"coordinator"]
    Coordinator,
    /// Force Mode B: run immutable dirty `VisibilityFilterExec`s on remote workers using
    /// `CoordinatorVisibilityMap` + batched/cached coordinator heap RPCs.
    #[name = c"remote_rpc"]
    RemoteRpc,
}

static DISTRIBUTED_VISIBILITY_MODE: GucSetting<DistributedVisibilityMode> =
    GucSetting::<DistributedVisibilityMode>::new(DistributedVisibilityMode::Auto);

/// Dirty heap-block fraction (`dirty_blocks / segment_block_span`, in `0.0..=1.0`) at or above
/// which an immutable segment is pinned to the coordinator instead of being offloaded with Mode B
/// visibility RPCs. `0.0` pins all dirty segments (M0 behavior); `1.0` offloads all dirty
/// immutable segments.
static DISTRIBUTED_DIRTY_PIN_THRESHOLD: GucSetting<f64> = GucSetting::<f64>::new(0.5);

/// Controls which hash-join dynamic filter expressions ParadeDB pushes into Tantivy.
#[derive(pgrx::PostgresGucEnum, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum HashJoinFilterPushdown {
    /// Push `InListExpr` as `TermSetQuery` (falling back to `TermPredicateQuery`) up to
    /// `paradedb.hash_join_inlist_max_distinct_values`, and single-column `HashTableLookupExpr`
    /// as `TermPredicateQuery`.
    #[default]
    #[name = c"auto"]
    Auto,
    /// Push `InListExpr` as `TermSetQuery` only; disable `TermPredicateQuery` pushdown.
    #[name = c"inlist"]
    InList,
    /// Skip `InListExpr` materialization and push all single-column join filters as
    /// `TermPredicateQuery`.
    #[name = c"hash"]
    Hash,
    /// Disable Tantivy pushdown of hash-join dynamic filters (keep them in `PreFilter` /
    /// `HashJoinExec`). TopK dynamic filters are unaffected.
    #[name = c"off"]
    Off,
}

static HASH_JOIN_FILTER_PUSHDOWN: GucSetting<HashJoinFilterPushdown> =
    GucSetting::<HashJoinFilterPushdown>::new(HashJoinFilterPushdown::Auto);

/// Maximum byte size of a build-side `InListExpr` dynamic filter materialized by DataFusion's
/// `HashJoinExec` before falling back to `HashTableLookupExpr`.
static HASH_JOIN_INLIST_MAX_SIZE: GucSetting<i32> = GucSetting::<i32>::new(16 * 1024 * 1024);

/// Maximum number of distinct keys in a build-side `InListExpr` dynamic filter materialized by
/// DataFusion's `HashJoinExec` before switching to `HashTableLookupExpr`.
///
/// Above this K, `HashJoinExec` emits a zero-copy `HashTableLookupExpr` (`ArrayMap` or
/// `JoinHashMap`) instead of allocating `K` `Literal` expressions and a duplicate `StaticFilter`
/// hash set. Single-column `HashTableLookupExpr`s push into Tantivy as `TermPredicateQuery`s on
/// compatible indexed or fast fields (unless `paradedb.hash_join_filter_pushdown` disables them),
/// so `InListExpr` is reserved for the sparse point-lookup regime (`BitsetFromPostings` /
/// `Gallop`, matching `0.005 * 1M = 5,000` on a 1M-doc segment). Set to 0 to always emit
/// `HashTableLookupExpr`.
static HASH_JOIN_INLIST_MAX_DISTINCT_VALUES: GucSetting<i32> = GucSetting::<i32>::new(5_000);

/// Row count threshold below which DataFusion converts a partitioned HashJoinExec
/// to CollectLeft (broadcast). Set to 0 to force Partitioned mode.
static HASH_JOIN_SINGLE_PARTITION_THRESHOLD_ROWS: GucSetting<i32> =
    GucSetting::<i32>::new(128 * 1024);

/// Byte size threshold below which DataFusion converts a partitioned HashJoinExec
/// to CollectLeft (broadcast). Set to 0 to force Partitioned mode.
static HASH_JOIN_SINGLE_PARTITION_THRESHOLD: GucSetting<i32> = GucSetting::<i32>::new(1024 * 1024);

/// Kill-switch for galloping execution of `TermSetWeight` (`TermSetQuery`,
/// `FastFieldTermSetQuery`, and `TermPredicateQuery`) on sorted segments.
/// When `false`, the planner never returns the gallop strategy regardless of
/// density, falling back to `BitsetFromPostings` or `LinearScan`.
static TERM_SET_GALLOP_ENABLED: GucSetting<bool> = GucSetting::<bool>::new(true);

/// First-column `BitsetFromPostings` density gate for unique-valued
/// columns (`D = 1`, i.e. `dict_size >= N`, e.g. primary keys). Bitset
/// is admitted when `K' / N <= bitset_max_density_unique`. Default
/// `1/2000 = 0.0005` (Phase 6.11) — calibrated against the SSTable
/// backend where per-`dict.get` zstd block decompress dominates per-K
/// cost on unique columns. Matches
/// `tantivy::query::TermSetStrategyConfig::default()`.
static TERM_SET_BITSET_MAX_DENSITY_UNIQUE: GucSetting<f64> = GucSetting::<f64>::new(1.0 / 2000.0);

/// First-column `BitsetFromPostings` density gate for non-unique
/// columns (`D >= 2`, e.g. foreign-key shape). Bitset is admitted when
/// `K' / N <= bitset_max_density_multi`. Default `1/200 = 0.005`
/// (Phase 6.13) — 10× looser than the unique threshold because batched
/// dictionary lookups amortize the zstd block decompress across
/// multiple keys per block on non-unique columns. Matches
/// `tantivy::query::TermSetStrategyConfig::default()`.
static TERM_SET_BITSET_MAX_DENSITY_MULTI: GucSetting<f64> = GucSetting::<f64>::new(1.0 / 200.0);

const FILTER_WORK_NORMALIZATION_FLOOR: f64 = 0.1;
const MAX_VECTOR_WORK_BUDGET: usize = 100_000;
const MAX_VECTOR_CLUSTER_MAX_PROBE: i32 =
    (MAX_VECTOR_WORK_BUDGET as f64 / FILTER_WORK_NORMALIZATION_FLOOR) as i32;

/// Global IVF probe budget, normalized by filter selectivity.
static VECTOR_CLUSTER_MAX_PROBE: GucSetting<i32> = GucSetting::<i32>::new(100);

/// Returns the public IVF probe budget.
pub fn vector_cluster_max_probe() -> usize {
    VECTOR_CLUSTER_MAX_PROBE.get() as usize
}

/// Converts the public probe setting to the existing average-cluster work budget.
pub fn vector_probe_budget(selectivity: f64) -> usize {
    let scale = FILTER_WORK_NORMALIZATION_FLOOR
        + (1.0 - FILTER_WORK_NORMALIZATION_FLOOR) * selectivity.clamp(0.0, 1.0);
    ((vector_cluster_max_probe() as f64 * scale).round() as usize).max(1)
}

static VECTOR_ROUTER_RERANK_FACTOR: GucSetting<f64> = GucSetting::<f64>::new(2.0);
static VECTOR_ROUTER_MIN_BEAM_FRACTION: GucSetting<f64> = GucSetting::<f64>::new(0.5);
static VECTOR_ROUTER_APS: GucSetting<bool> = GucSetting::<bool>::new(true);

pub fn vector_router_rerank_factor() -> f32 {
    VECTOR_ROUTER_RERANK_FACTOR.get() as f32
}

pub fn vector_router_min_beam_fraction() -> f32 {
    VECTOR_ROUTER_MIN_BEAM_FRACTION.get() as f32
}

pub fn vector_router_aps() -> bool {
    VECTOR_ROUTER_APS.get()
}

/// Which routing a vector scan uses, for measuring router quality on one index.
#[derive(pgrx::PostgresGucEnum, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum VectorRouterAudit {
    /// Routing as configured, including the located path.
    #[default]
    #[name = c"off"]
    Off,
    /// Every segment routes through its stored router; no segment takes the located path.
    #[name = c"stored"]
    Stored,
    /// Every segment routes and ranks all of its centroids exactly instead of using its stored
    /// router.
    #[name = c"flat"]
    Flat,
}

static VECTOR_ROUTER_AUDIT: GucSetting<VectorRouterAudit> =
    GucSetting::<VectorRouterAudit>::new(VectorRouterAudit::Off);

pub fn vector_router_audit() -> VectorRouterAudit {
    VECTOR_ROUTER_AUDIT.get()
}

/// Fixed IVF cluster-open cost measured in fully scored rows.
static VECTOR_FIXED_PROBE_COST_ROWS: GucSetting<f64> =
    GucSetting::<f64>::new(tantivy::vector::DEFAULT_FIXED_PROBE_COST_ROWS);

/// Returns the fixed IVF cluster-open cost.
pub fn vector_fixed_probe_cost_rows() -> f64 {
    VECTOR_FIXED_PROBE_COST_ROWS.get()
}

/// Maximum quantization layers scored; zero disables quantized scoring.
static VECTOR_MAX_SCAN_LEVELS: GucSetting<i32> = GucSetting::<i32>::new(3);

/// Returns the maximum quantization prefix depth.
pub fn vector_max_scan_levels() -> usize {
    VECTOR_MAX_SCAN_LEVELS.get().max(0) as usize
}

/// Shows per-segment vector scan statistics in `EXPLAIN (ANALYZE, VERBOSE)`.
static VECTOR_STATS: GucSetting<bool> = GucSetting::<bool>::new(false);

/// Returns whether per-segment vector scan statistics are shown in EXPLAIN.
pub fn vector_stats() -> bool {
    VECTOR_STATS.get()
}

/// Allows a `partition_by` other than the vector field on an index with a vector field.
static VECTOR_ALLOW_SCALAR_PARTITION: GucSetting<bool> = GucSetting::<bool>::new(false);

/// Whether `CREATE INDEX` and `REINDEX` accept a `partition_by` other than the vector field on an
/// index with a vector field. Each partition has its own clusters, so recall holds only for
/// queries that filter to one partition.
pub fn vector_allow_scalar_partition() -> bool {
    VECTOR_ALLOW_SCALAR_PARTITION.get()
}

/// Registered for compatibility. Nothing reads it.
static VECTOR_ROUTER_RECALL_TARGET: GucSetting<f64> = GucSetting::<f64>::new(1.0);

/// Registered for compatibility. Nothing reads it.
static VECTOR_RECALL_TARGET: GucSetting<f64> = GucSetting::<f64>::new(1.0);

/// Minimum merged-segment row count for IVF vector storage.
static VECTOR_CLUSTERING_THRESHOLD: GucSetting<i32> = GucSetting::<i32>::new(500);

/// Returns the IVF clustering threshold.
pub fn vector_clustering_threshold() -> usize {
    VECTOR_CLUSTERING_THRESHOLD.get().max(1) as usize
}

/// Allows the user to toggle caching read-time indexed mutable segments in shared memory.
static ENABLE_MUTABLE_SEGMENT_CACHE: GucSetting<bool> = GucSetting::<bool>::new(true);

/// Size of the shared memory slab pool used to cache read-time indexed mutable segments.
static MUTABLE_SEGMENT_CACHE_SIZE: GucSetting<i32> = GucSetting::<i32>::new(64 * 1024 * 1024);
const MIN_ADAPTIVE_PROBE_BUDGET: usize = 100;
static VECTOR_ADAPTIVE_PROBING: GucSetting<bool> = GucSetting::<bool>::new(true);

pub fn vector_adaptive_probing(budget: usize) -> Option<AdaptiveProbeParams> {
    (VECTOR_ADAPTIVE_PROBING.get() && budget >= MIN_ADAPTIVE_PROBE_BUDGET)
        .then_some(AdaptiveProbeParams::default())
}

pub fn init() {
    GucRegistry::define_bool_guc(
        c"pdb.enable_connect_banner",
        c"Show the ParadeDB banner when psql connects",
        c"Applies to psql connections on PostgreSQL 17 and newer.",
        &ENABLE_CONNECT_BANNER,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_bool_guc(
        c"paradedb.vector_adaptive_probing",
        c"Stop vector probing early using admission-rate decay",
        c"Applies when the internal probe-work budget is at least 100. May stop probing early after competitive-candidate admission decays. Threshold pruning remains enabled independently.",
        &VECTOR_ADAPTIVE_PROBING,
        GucContext::Userset,
        GucFlags::default(),
    );
    // Note that Postgres is very specific about the naming convention of variables.
    // They must be namespaced... we use 'paradedb.<variable>' below.

    GucRegistry::define_bool_guc(
        c"paradedb.spill_to_disk",
        c"Spill DataFusion queries to disk instead of erroring on work_mem overflow",
        c"When a JoinScan or AggregateScan query would exceed work_mem, spill sorts and aggregates (and the join operators DataFusion can spill) to a BufFile-backed temp file and complete the query, instead of returning a work_mem-exceeded error",
        &SPILL_TO_DISK,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_bool_guc(
        c"paradedb.enable_custom_scan",
        c"Enable ParadeDB's custom scan",
        c"Enable ParadeDB's custom scan, which replaces table scans with ParadeDB index scans in cases where beneficial",
        &ENABLE_CUSTOM_SCAN,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_int_guc(
        c"paradedb.synonyms_max_alternatives",
        c"The most alternatives that one run of query tokens expands to",
        c"A match query drops the alternatives of a run past this count. A phrase query searches one phrase for each combination of alternatives, and it drops the phrases past this count. Both keep the tokens of the query when a rule lists them. In a query parser string, a word has the limit of a match and a quoted phrase has the limit of a phrase query.",
        &SYNONYMS_MAX_ALTERNATIVES,
        1,
        i32::MAX,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_int_guc(
        c"paradedb.synonyms_max_rules_per_key",
        c"The most rules that one synonym key reads in a segment",
        c"A key in more rules reads only the first ones in document order.",
        &SYNONYMS_MAX_RULES_PER_KEY,
        1,
        i32::MAX,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_bool_guc(
        c"paradedb.enable_aggregate_custom_scan",
        c"Enable ParadeDB's custom aggregate scan",
        c"Enable ParadeDB's custom aggregate scan, which replaces row-based aggregates with column-based aggregates where beneficial",
        &ENABLE_AGGREGATE_CUSTOM_SCAN,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_bool_guc(
        c"paradedb.enable_bitmap_postings",
        c"Use optional term posting bitmaps for unscored queries",
        c"Disable to read ordinary postings without rebuilding the index",
        &ENABLE_BITMAP_POSTINGS,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_bool_guc(
        c"paradedb.enable_bitmap_intersection",
        c"Enable intersecting ParadeDB scans with bitmaps from other indexes",
        c"When enabled (default), a ParadeDB scan whose query carries heap-filter predicates covered by another index (btree, GiST, GIN) builds that index's bitmap and prunes documents against it before touching the heap.",
        &ENABLE_BITMAP_INTERSECTION,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_bool_guc(
        c"paradedb.enable_visibility_map_shortcuts",
        c"Enable visibility-map shortcuts for segments and document ranges",
        c"When disabled, fetch each matching document's CTID and use per-row visibility checks",
        &ENABLE_VISIBILITY_MAP_SHORTCUTS,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_bool_guc(
        c"paradedb.enable_segment_pruning",
        c"Enable segment pruning from per-segment field statistics",
        c"When disabled, queries do not prune segments via .stats or .fast bounds during planning or execution",
        &ENABLE_SEGMENT_PRUNING,
        GucContext::Userset,
        GucFlags::default(),
    );

    unsafe {
        GucRegistry::define_enum_guc_with_hooks(
            c"paradedb.planner_warnings",
            c"Controls ParadeDB planning and execution diagnostics",
            c"When set to 'warning' (default), logs warnings about performance pitfalls and \
              deprecated SQL syntax. When set to 'error', raises an error instead, except during \
              EXPLAIN without ANALYZE. When set to 'off', suppresses these diagnostics. \
              Changing this setting invalidates cached plans.",
            &PLANNER_WARNINGS,
            GucContext::Userset,
            GucFlags::default(),
            None,
            Some(assign_planner_warnings),
            None,
        );
    }

    GucRegistry::define_enum_guc(
        c"paradedb.disjunction_pruning",
        c"Pruning algorithm for scored term disjunctions",
        c"'auto' selects per segment; 'wand' or 'maxscore' overrides the automatic cutoffs for eligible score-ordered top-k disjunctions. Other query paths are unchanged.",
        &DISJUNCTION_PRUNING,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_bool_guc(
        c"paradedb.enable_join_custom_scan",
        c"Enable ParadeDB's join custom scan",
        c"Enable ParadeDB's join custom scan, which pushes eligible joins down into the ParadeDB executor. Default is true.",
        &ENABLE_JOIN_CUSTOM_SCAN,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_bool_guc(
        c"paradedb.enable_range_partitioned_join",
        c"Enables range co-partitioned joins and asymmetric range alignment for MPP joins",
        c"When enabled, MPP inner joins co-partition or align streams using split points from partition_by indexes. Co-partitioning requires partition_by on both tables, while asymmetric alignment requires it only on the larger table. Default is true.",
        &ENABLE_RANGE_PARTITIONED_JOIN,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_bool_guc(
        c"paradedb.enable_custom_scan_without_operator",
        c"Enable ParadeDB's custom scan to run without the `@@@` operator",
        c"Enable ParadeDB's custom scan to run even when the `@@@` operator has not been used in a query, as long as the entire WHERE clause is able to be pushed down",
        &ENABLE_CUSTOM_SCAN_WITHOUT_OPERATOR,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_bool_guc(
        c"paradedb.enable_filter_pushdown",
        c"Enable ParadeDB's custom scan for queries with non-indexed fields",
        c"Enable ParadeDB's custom scan to handle queries that include non-indexed field predicates using HeapExpr for heap filtering. When disabled, such queries will fall back to standard PostgreSQL execution",
        &ENABLE_FILTER_PUSHDOWN,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_bool_guc(
        c"paradedb.enable_columnar_exec",
        c"Enable ColumnarExecState executor",
        c"Enable the ColumnarExecState executor for handling multiple string columnar fields or mixed string/numeric columnar fields",
        &ENABLE_COLUMNAR_EXEC,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_int_guc(
                COLUMNAR_EXEC_COLUMN_THRESHOLD_NAME,        c"Threshold of fetched columns below which ColumnarExecState will be used.",
        c"The number of columnar fields below which the ColumnarExecState will be used, rather \
         than the NormalExecState. The Columnar execution mode fetches data as column-oriented, whereas \
         the Normal mode fetches data as row-oriented.",
        &COLUMNAR_EXEC_COLUMN_THRESHOLD,
        0,
        i32::MAX,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_float_guc(
        c"paradedb.per_tuple_cost",
        c"Arbitrary multiplier for the cost of retrieving a tuple from a USING paradedb index outside of an IndexScan",
        c"Default is 100,000,000.0.  It is very expensive to use a USING paradedb index in the wrong query plan",
        &PER_TUPLE_COST,
        0.0,
        f64::MAX,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_float_guc(
        c"paradedb.count_parallel_threshold_multiplier",
        c"Parallelism threshold multiplier for fast count traversal",
        c"Discounts traversal work for match-all or term-only counts without GROUP BY, FILTER, or ORDER BY. Heap visibility work is not discounted.",
        &COUNT_PARALLEL_THRESHOLD_MULTIPLIER,
        1.0,
        1_000_000.0,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_float_guc(
        c"paradedb.limit_fetch_multiplier",
        c"Multiplier for the limit in a Top K query",
        c"The limit is multiplied by this factor to determine the chunk size. A higher value reduces the probability of a re-query for a Top K query but increases query times.",
        &LIMIT_FETCH_MULTIPLIER,
        1.0,
        100.0,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_float_guc(
        c"paradedb.expensive_query_cost_factor",
        c"Cost factor for expensive-to-estimate queries in the TopK worker decision",
        c"For fuzzy/regex/MLT queries (whose scorer is too expensive to build at plan time), the heuristic match estimate is multiplied by this factor to approximate the query's DocSet::cost(). Higher values make these shapes parallelize more readily.",
        &EXPENSIVE_QUERY_COST_FACTOR,
        0.0,
        100000.0,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_int_guc(
        c"paradedb.max_topk_chunk_size",
        c"Maximum chunk size for a Top K query",
        c"A higher value reduces the probability of a re-query for a Top K query but increases the memory usage",
        &MAX_TOPK_CHUNK_SIZE,
        1,
        1_000_000,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_int_guc(
        c"paradedb.topk_retry_scale_factor",
        c"Scale factor for the chunk size in a Top K query",
        c"The chunk size is multiplied by this factor on subsequent retries. A higher value reduces the probability of a re-query for a Top K query but increases query times.",
        &TOPK_RETRY_SCALE_FACTOR,
        1,
        100,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_int_guc(
        c"paradedb.max_term_agg_buckets",
        c"Maximum number of buckets/groups that can be returned by a terms aggregation",
        c"If a GROUP BY / terms aggregation would produce more groups than this, the result would be silently truncated, so the query is cancelled with an error instead. Raise this to cover the group cardinality, or add a LIMIT to bound the result.",
        &MAX_TERM_AGG_BUCKETS,
        1,
        DEFAULT_BUCKET_LIMIT as i32,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_int_guc(
        c"paradedb.max_term_set_size",
        c"Maximum number of terms in a single term set in a query",
        c"A query whose term set (e.g. `pdb.term_set`, `IN (...)`, or `= ANY(array)` against an indexed field) contains more terms than this is rejected with an error, and one with more than half this many emits a warning. Very large term sets are usually better expressed as a join.",
        &MAX_TERM_SET_SIZE,
        1,
        i32::MAX,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_int_guc(
        c"paradedb.visibility_threshold",
        c"Estimated matching row count below which `visibility => 'threshold'` applies transaction visibility checking",
        c"An aggregate using `visibility => 'threshold'` applies MVCC visibility checking when the query's estimated matching row count is strictly less than this, and reads raw index data otherwise. Has no effect on `visibility => 'transaction'` or `visibility => 'raw'`.",
        &VISIBILITY_THRESHOLD,
        0,
        i32::MAX,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_int_guc(
        c"paradedb.visibility_map_warning_threshold",
        c"Minimum number of dirty heap blocks before warning about a stale visibility map",
        c"When a scan checks the visibility map and estimates at least this many non-all-visible heap blocks across the table (covering at least 50% of the scanned block range), emits a once-per-statement warning recommending VACUUM and autovacuum tuning. Set to 0 (or set paradedb.planner_warnings = 'off') to disable.",
        &VISIBILITY_MAP_WARNING_THRESHOLD,
        0,
        i32::MAX,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_int_guc(
        c"paradedb.max_window_aggregate_response_bytes",
        c"Maximum response size in bytes for a window aggregate.",
        c"The maximum response size in bytes for a window aggregate during a parallel scan. If this is exceeded, the query will be cancelled.",
        &MAX_WINDOW_AGGREGATE_RESPONSE_BYTES,
        1024,
        i32::MAX,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_int_guc(
        c"paradedb.global_target_segment_count",
        c"a global target segment count override",
        c"Setting this to a non-zero value ignores the `target_segment_count` property on all indexes in favor of this value",
        &GLOBAL_TARGET_SEGMENT_COUNT,
        0,
        MAX_TARGET_SEGMENT_COUNT,
        GucContext::Sighup,
        GucFlags::default(),
    );

    GucRegistry::define_int_guc(
        c"paradedb.index_build_summary_min_duration",
        c"Shortest CREATE INDEX or REINDEX that ends with a build summary",
        c"A build that takes at least this long ends with a NOTICE giving each build process's time per phase and each segment's rows, lists, times and size. 0 prints it for every build, -1 for none.",
        &INDEX_BUILD_SUMMARY_MIN_DURATION,
        -1,
        i32::MAX,
        GucContext::Userset,
        GucFlags::UNIT_MS,
    );

    GucRegistry::define_bool_guc(
        c"paradedb.global_enable_background_merging",
        c"Enable write-triggered background merging",
        c"Periodic mutable sweeps are controlled separately by paradedb.mutable_sweep_interval",
        &GLOBAL_ENABLE_BACKGROUND_MERGING,
        GucContext::Sighup,
        GucFlags::default(),
    );

    GucRegistry::define_bool_guc(
        c"paradedb.auto_set_vacuum_index_cleanup",
        c"Set vacuum_index_cleanup = on for a table that gets a ParadeDB index",
        c"Applies to tables that do not set vacuum_index_cleanup themselves. Turning it off does not reset tables that already have the option.",
        &AUTO_SET_VACUUM_INDEX_CLEANUP,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_bool_guc(
        c"paradedb.explain_recursive_estimates",
        c"Enable recursive estimates in EXPLAIN VERBOSE",
        c"Shows estimated document counts for nested query components. Expensive operation, use for debugging only.",
        &EXPLAIN_RECURSIVE_ESTIMATES,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_int_guc(
        c"paradedb.vector_cluster_max_probe",
        c"Global IVF probe budget normalized by filter selectivity for vector ORDER BY queries",
        c"Controls the router request and the work ceiling. Adaptive probing may stop before the ceiling is reached.",
        &VECTOR_CLUSTER_MAX_PROBE,
        1,
        MAX_VECTOR_CLUSTER_MAX_PROBE,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_float_guc(
        c"paradedb.vector_fixed_probe_cost_rows",
        c"Fixed per-probe cost (the cluster OPEN) in rows of full work, for the IVF probe budget (testing knob)",
        c"Rows of work charged for opening one IVF cluster.",
        &VECTOR_FIXED_PROBE_COST_ROWS,
        0.001,
        10_000.0,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_float_guc(
        c"paradedb.vector_router_rerank_factor",
        c"Approximate candidates retained per requested centroid by quantized routing",
        c"Retain ceil(factor * router_k) candidates before exact reranking. A factor of 1 removes padding but still reranks exactly. Does not widen list selection or change document probing budgets.",
        &VECTOR_ROUTER_RERANK_FACTOR,
        1.0,
        16.0,
        GucContext::Userset,
        GucFlags::default(),
    );
    GucRegistry::define_float_guc(
        c"paradedb.vector_router_min_beam_fraction",
        c"Minimum fraction of each quantized router level's lists to open",
        c"Query-time shortlist breadth. Full-precision routing retains its existing beam.",
        &VECTOR_ROUTER_MIN_BEAM_FRACTION,
        0.0,
        1.0,
        GucContext::Userset,
        GucFlags::default(),
    );
    GucRegistry::define_bool_guc(
        c"paradedb.vector_router_aps",
        c"Allow stacked routing to stop after quiet lists",
        c"Applies to full-precision and quantized hierarchical routing.",
        &VECTOR_ROUTER_APS,
        GucContext::Userset,
        GucFlags::default(),
    );
    GucRegistry::define_enum_guc(
        c"paradedb.vector_router_audit",
        c"Diagnostic, for measuring router quality",
        c"'stored' routes every segment through its stored router and disables the located path. 'flat' also disables the located path and ranks every centroid of every segment exactly instead of using the stored router, under the same probe budget. 'off' routes as configured.",
        &VECTOR_ROUTER_AUDIT,
        GucContext::Userset,
        GucFlags::default(),
    );
    // Registered so SHOW and pg_settings stay stable. Nothing reads these.
    GucRegistry::define_float_guc(
        c"paradedb.vector_router_recall_target",
        c"Registered for compatibility; nothing reads it",
        c"Accepted so existing settings keep working. Nothing reads it. Use paradedb.vector_cluster_max_probe to control probing.",
        &VECTOR_ROUTER_RECALL_TARGET,
        0.000001,
        1.0,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_float_guc(
        c"paradedb.vector_recall_target",
        c"Registered for compatibility; nothing reads it",
        c"Accepted so existing settings keep working. Nothing reads it. Use paradedb.vector_cluster_max_probe to control probing.",
        &VECTOR_RECALL_TARGET,
        0.000001,
        1.0,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_int_guc(
        c"paradedb.max_scan_levels",
        c"Maximum quantized vector layers scored before exact scoring",
        c"Uses a prefix of the quantization schedule built for the vector field. Values above the built layer count clamp to that count. 0 disables quantized scoring; routing and the probe budget still apply.",
        &VECTOR_MAX_SCAN_LEVELS,
        0,
        3,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_bool_guc(
        c"paradedb.vector_stats",
        c"Show per-segment vector scan statistics in EXPLAIN (ANALYZE, VERBOSE)",
        c"Adds the Segment Info block with per-segment probe, layer, exact-scoring, and IO counters for vector ORDER BY queries. Intended for diagnosing vector search performance.",
        &VECTOR_STATS,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_bool_guc(
        c"paradedb.vector_allow_scalar_partition",
        c"Allow a partition_by other than the vector field on an index with a vector field",
        c"Checked when an index is built. Each partition has its own clusters, so recall holds only for queries that filter to one partition.",
        &VECTOR_ALLOW_SCALAR_PARTITION,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_int_guc(
        c"paradedb.vector_clustering_threshold",
        c"Doc-count boundary at which merged segments switch from flat to IVF vector storage",
        c"A merge whose target segment has at least this many docs writes clustered (IVF) vector storage; below it, flat. Captured into the index's stored settings at CREATE INDEX time.",
        &VECTOR_CLUSTERING_THRESHOLD,
        1,
        i32::MAX,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_int_guc(
        c"paradedb.global_mutable_segment_rows",
        c"a global mutable segment rows override",
        c"Setting this to a non-negative value ignores the `mutable_segment_rows` property on all indexes in favor of this value",
        &GLOBAL_MUTABLE_SEGMENT_ROWS,
        -1,
        MAX_MUTABLE_SEGMENT_ROWS as i32,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_bool_guc(
        c"paradedb.add_doc_count_to_aggs",
        c"for testing, ensures the same handling of null aggregates as Postgres",
        c"Meant for internal testing usage",
        &ADD_DOC_COUNT_TO_AGGS,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_bool_guc(
        c"paradedb.enable_heuristic_selectivity",
        c"Use heuristic selectivity for expensive query types",
        c"When enabled, fuzzy, regex, and range queries use a cheap heuristic for planner selectivity estimation instead of constructing a full Tantivy scorer. Default is true.",
        &ENABLE_HEURISTIC_SELECTIVITY,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_int_guc(
        c"paradedb.min_rows_per_worker",
        c"Minimum rows per parallel worker",
        c"Controls how many parallel workers are used based on estimated row count. \
          Workers are limited so each processes at least this many rows. \
          Set to 0 to disable this check and use segment-based parallelism only.",
        &MIN_ROWS_PER_WORKER,
        0,
        i32::MAX,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_enum_guc(
        c"paradedb.defer_column_fetch",
        c"Where the columnar-field fetch of a late-materialized string column runs",
        c"When 'auto' (default), the placement rule keeps the fetch with the decode unless the \
          rows reach it out of doc order or multiplied by a join, in which case the scan \
          resolves the term ordinals itself. 'on' keeps the fetch with the decode, wherever \
          the decode runs; 'off' always runs it in the scan. A list column has no fetch step \
          of its own, so this setting does not apply to it.",
        &DEFER_COLUMN_FETCH,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_enum_guc(
        c"paradedb.defer_string_decode",
        c"Where the dictionary decode of a late-materialized string column runs",
        c"When 'auto' (default), the placement rule defers the decode to the point where the \
          string is consumed unless a join multiplies the rows on the way and nothing above \
          bounds them, in which case the scan decodes the column. 'on' always defers the \
          decode; 'off' never defers a string column. A list column such as text[] follows \
          this setting as a whole and is read and decoded in one step where it is consumed.",
        &DEFER_STRING_DECODE,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_bool_guc(
        c"paradedb.enable_segmented_topk",
        c"Enable SegmentedTopK optimization for Top K queries on deferred columns",
        c"When enabled, ORDER BY on a late-materialized string/bytes column with LIMIT \
          uses per-segment ordinal pruning to reduce dictionary decoding. \
          All input is collected before emitting (EmissionType::Final) so only \
          the exact Top K rows per segment are sent to dictionary decoding. \
          Global thresholds are published progressively to the scanner \
          for early row pruning during collection.",
        &ENABLE_SEGMENTED_TOPK,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_bool_guc(
        c"paradedb.enable_rank_join",
        c"Enable RankJoinExec (SA + RA Rank Join) for top-K scored joins",
        c"When enabled, top-K joins ordered by a monotonic score expression use \
          RankJoinExec with lazy score-ordered (SA) and point-lookup (RA) scan streams.",
        &ENABLE_RANK_JOIN,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_int_guc(
        c"paradedb.rank_join_min_rows",
        c"Minimum estimated matching rows on both join inputs for RankJoinExec",
        c"Minimum estimated matching rows on both join inputs before RankJoinRule replaces \
          a one-pass HashJoinExec with RankJoinExec. Set to 0 to bypass the size floor.",
        &RANK_JOIN_MIN_ROWS,
        0,
        i32::MAX,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_float_guc(
        c"paradedb.rank_join_unscored_selectivity_threshold",
        c"Minimum estimated selectivity on unscored join inputs and disjunctive base filters for RankJoinExec",
        c"Minimum estimated selectivity (matched_rows / total_docs) across unscored (RA) \
          inputs of a single-sided (NRJN) BM25/field join and peer unscored base filters of a \
          disjunctive (ScanMode::Disjunctive) join when paradedb.rank_join_min_rows > 0. Also \
          caps paradedb.vector_rank_join_unscored_selectivity_threshold for large string/bytes \
          build sides.",
        &RANK_JOIN_UNSCORED_SELECTIVITY_THRESHOLD,
        0.0,
        1.0,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_float_guc(
        c"paradedb.vector_rank_join_unscored_selectivity_threshold",
        c"Minimum estimated selectivity on unscored join inputs for vector RankJoinExec",
        c"Minimum estimated selectivity (matched_rows / total_docs) across unscored (RA) \
          inputs of a single-sided vector Top-K join before preferring HashJoinExec with a \
          lazy_sort dynamic-filter-pushed probe when paradedb.rank_join_min_rows > 0 (capped to \
          paradedb.rank_join_unscored_selectivity_threshold for large string/bytes build sides; \
          keeps RankJoinExec when join keys cannot push down).",
        &VECTOR_RANK_JOIN_UNSCORED_SELECTIVITY_THRESHOLD,
        0.0,
        1.0,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_bool_guc(
        c"paradedb.joinscan_force_topk_as_agg",
        c"Force JoinScan to compute ORDER BY + LIMIT with the topk_as_agg aggregate",
        c"Development switch. When enabled, JoinScan runs its Top K through the \
          topk_as_agg aggregate instead of a SortExec(fetch).",
        &JOINSCAN_FORCE_TOPK_AS_AGG,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_enum_guc(
        c"paradedb.hash_join_filter_pushdown",
        c"Controls Tantivy pushdown of hash-join dynamic filters ('auto', 'inlist', 'hash', 'off').",
        c"'auto' (default) pushes InList filters up to paradedb.hash_join_inlist_max_distinct_values and hash-table lookup filters above it; 'inlist' pushes InList filters only; 'hash' always uses hash-table lookup filters; 'off' disables Tantivy pushdown of hash-join dynamic filters.",
        &HASH_JOIN_FILTER_PUSHDOWN,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_int_guc(
        c"paradedb.hash_join_inlist_max_size",
        c"Maximum byte size of a join-derived InList dynamic filter materialized by DataFusion.",
        c"Maximum byte size of a build-side InList dynamic filter materialized by DataFusion before falling back to HashTableLookupExpr.",
        &HASH_JOIN_INLIST_MAX_SIZE,
        0,
        i32::MAX,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_int_guc(
        c"paradedb.hash_join_inlist_max_distinct_values",
        c"Maximum number of distinct values in a join-derived InList dynamic filter before switching to HashTableLookupExpr. Set to 0 to always emit HashTableLookupExpr.",
        c"Maximum number of distinct build-side keys materialized as an InList dynamic filter by DataFusion before switching to zero-copy HashTableLookupExpr. Set to 0 to always emit HashTableLookupExpr; use paradedb.hash_join_filter_pushdown = 'off' to disable Tantivy pushdown.",
        &HASH_JOIN_INLIST_MAX_DISTINCT_VALUES,
        0,
        i32::MAX,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_int_guc(
        c"paradedb.hash_join_single_partition_threshold_rows",
        c"Row count threshold below which DataFusion converts partitioned hash joins to CollectLeft (broadcast). Set to 0 to force Partitioned mode.",
        c"Row count threshold below which DataFusion converts partitioned hash joins to CollectLeft (broadcast). Set to 0 to force Partitioned mode.",
        &HASH_JOIN_SINGLE_PARTITION_THRESHOLD_ROWS,
        0,
        i32::MAX,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_int_guc(
        c"paradedb.hash_join_single_partition_threshold",
        c"Byte size threshold below which DataFusion converts partitioned hash joins to CollectLeft (broadcast). Set to 0 to force Partitioned mode.",
        c"Byte size threshold below which DataFusion converts partitioned hash joins to CollectLeft (broadcast). Set to 0 to force Partitioned mode.",
        &HASH_JOIN_SINGLE_PARTITION_THRESHOLD,
        0,
        i32::MAX,
        GucContext::Userset,
        GucFlags::default(),
    );

    // TermSet strategy density thresholds (issue #4895). The kill-switch
    // (paradedb.term_set_gallop_enabled) is the safety override if the
    // gallop optimization regresses unexpectedly; the three density
    // values tune the planner without recompiling. Each density is
    // unitless and bounded to [0.0, 1.0]. Gates use `<=` so a threshold
    // value at the cell's density admits the more-aggressive strategy.
    GucRegistry::define_bool_guc(
        c"paradedb.term_set_gallop_enabled",
        c"Enable galloping execution of TermSetWeight queries on sorted segments.",
        c"When false, TermSetQuery, FastFieldTermSetQuery, and TermPredicateQuery skip galloping even on sorted segments. Acts as a kill-switch for the issue #4895 optimization.",
        &TERM_SET_GALLOP_ENABLED,
        GucContext::Userset,
        GucFlags::default(),
    );
    GucRegistry::define_float_guc(
        c"paradedb.term_set_bitset_max_density_unique",
        c"BitsetFromPostings is selected over LinearScan when K' / N is at or below this density on unique-valued columns (D = 1).",
        c"For columns where every doc has a distinct value (primary keys, UUIDs). K' is the number of distinct terms surviving min/max pruning; N is the segment size. Default 0.0005 (= 1/2000) calibrated against the SSTable backend in Phase 6.11. Lower values route more queries to LinearScan.",
        &TERM_SET_BITSET_MAX_DENSITY_UNIQUE,
        0.0,
        1.0,
        GucContext::Userset,
        GucFlags::default(),
    );
    GucRegistry::define_float_guc(
        c"paradedb.term_set_bitset_max_density_multi",
        c"BitsetFromPostings is selected over LinearScan when K' / N is at or below this density on non-unique columns (D >= 2).",
        c"For columns where multiple docs share the same value (foreign keys, status enums). Default 0.005 (= 1/200), 10x looser than the unique threshold because batched dictionary lookups amortize the SSTable zstd block decompress across multiple keys per block on non-unique columns (Phase 6.13). Lower values route more queries to LinearScan.",
        &TERM_SET_BITSET_MAX_DENSITY_MULTI,
        0.0,
        1.0,
        GucContext::Userset,
        GucFlags::default(),
    );
    GucRegistry::define_int_guc(
        c"paradedb.dynamic_filter_batch_size",
        c"Scanner batch size override for dynamic filter pushdown",
        c"When > 0, caps the scanner batch size during dynamic filter pushdown so that \
          Top K can tighten its threshold between batches. 0 disables the override.",
        &DYNAMIC_FILTER_BATCH_SIZE,
        0,
        128_000,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_bool_guc(
        c"paradedb.mpp_debug",
        c"Emit verbose MPP runtime diagnostics",
        c"When enabled, `mpp_log!()` calls route through `pgrx::warning!()` so MPP \
          lifecycle and transport events appear in the Postgres server log. Default is false.",
        &MPP_DEBUG,
        GucContext::Userset,
        GucFlags::default(),
    );

    #[cfg(debug_assertions)]
    GucRegistry::define_bool_guc(
        c"paradedb.mpp_test_panic_in_worker",
        c"Trigger a panic in the MPP worker",
        c"Used for testing error propagation.",
        &MPP_TEST_PANIC_IN_WORKER,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_bool_guc(
        c"paradedb.mpp_trace",
        c"Emit MPP setup timing at WARNING level",
        c"When enabled, mesh setup timing (ring create and attach in leader_setup / \
          worker_setup) routes through `pgrx::warning!()` so it appears in the Postgres \
          server log (and in CI benchmark logs). These lines emit from every participant \
          and can reorder run-to-run, so they're kept off `mpp_debug` to avoid flaking \
          regress expected files. Default is false.",
        &MPP_TRACE,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_int_guc(
        c"paradedb.mpp_min_rows",
        c"Minimum estimated source row count for MPP",
        c"MPP engages only when the scan's largest source is estimated to match at least \
          this many rows (its live document count when the table is unanalyzed); smaller \
          queries run serially, where the launch cost would dominate. Set to 0 to disable \
          the size gate.",
        &MPP_MIN_ROWS,
        0,
        i32::MAX,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_int_guc(
        c"paradedb.mpp_queue_size",
        c"Queue size budget for MPP DSM SPSC byte rings",
        c"Sets the per-query DSM ring budget divided across all 2 * N * (N - 1) SPSC rings in an \
          MPP mesh with N = W + 1 processes (`mpp_queue_size / (2 * N * (N - 1))`, floored at \
          16kB and rounded down to a power of two). Accepts standard Postgres byte units (e.g. \
          '64MB', '1GB', '512kB'). With the default 8MB setting, each ring is 2MB at W=1, 512kB \
          at W=2, 256kB at W=3, 128kB at W=4, 32kB at W=8, and 16kB at W=16, keeping the \
          per-query DSM allocation bounded within Docker's default 64MB /dev/shm across worker \
          counts. Payloads larger than a ring stream through it in chunks. Lower this on \
          memory-constrained boxes; raise it when shuffle batches routinely back up the ring.",
        &MPP_QUEUE_SIZE,
        64 * 1024,
        1024 * 1024 * 1024,
        GucContext::Userset,
        GucFlags::UNIT_BYTE,
    );

    GucRegistry::define_int_guc(
        c"paradedb.distributed_worker_count",
        c"Number of persistent per-database TCP gRPC worker processes",
        c"Set to -1 (default) to auto-size from max_parallel_workers and max_worker_processes, \
          0 to disable persistent distributed workers, or a positive integer up to 64.",
        &DISTRIBUTED_WORKER_COUNT,
        -1,
        64,
        GucContext::Sighup,
        GucFlags::default(),
    );

    GucRegistry::define_int_guc(
        c"paradedb.distributed_listen_port",
        c"Base TCP port for persistent distributed workers (0 = ephemeral loopback)",
        c"When 0 (default), each worker binds 127.0.0.1:0 and publishes its port to shared memory. \
          When > 0, worker i binds 0.0.0.0:(port + i) for cross-node clusters.",
        &DISTRIBUTED_LISTEN_PORT,
        0,
        65535,
        GucContext::Sighup,
        GucFlags::default(),
    );

    GucRegistry::define_string_guc(
        c"paradedb.distributed_worker_urls",
        c"Remote worker endpoints for distributed query execution",
        c"Empty string disables remote TCP MPP (uses local DSM MPP). 'local' routes to this node's \
          own persistent TCP workers via shared memory. Otherwise a comma-separated list of \
          http://host:port URLs.",
        &DISTRIBUTED_WORKER_URLS,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_enum_guc(
        c"paradedb.distributed_compression",
        c"Arrow IPC compression for distributed gRPC streams ('off', 'lz4')",
        c"Controls wire compression for cross-node distributed DataFusion gRPC streams.",
        &DISTRIBUTED_COMPRESSION,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_bool_guc(
        c"paradedb.distributed_allow_standby",
        c"Spike-only toggle allowing hot standbys to serve ParadeDB index reads",
        c"Default false. When true, bypasses the hot-standby check for multi-node distributed \
          query testing.",
        &DISTRIBUTED_ALLOW_STANDBY,
        GucContext::Sighup,
        GucFlags::default(),
    );

    GucRegistry::define_enum_guc(
        c"paradedb.distributed_visibility_mode",
        c"Distributed MVCC visibility placement for dirty immutable segments ('auto', 'coordinator', 'remote_rpc')",
        c"Controls whether dirty VisibilityFilterExec nodes pin to the coordinator (Mode A) or \
          run on remote workers with CoordinatorVisibilityMap + batched coordinator RPCs (Mode B).",
        &DISTRIBUTED_VISIBILITY_MODE,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_float_guc(
        c"paradedb.distributed_dirty_pin_threshold",
        c"Dirty block fraction at or above which immutable segments pin to the coordinator",
        c"Range 0.0 to 1.0 (default 0.5). Set to 0.0 to pin all dirty segments to the coordinator \
          or 1.0 to offload all dirty immutable segments via CoordinatorVisibilityService.",
        &DISTRIBUTED_DIRTY_PIN_THRESHOLD,
        0.0,
        1.0,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_bool_guc(
        c"paradedb.enable_mutable_segment_cache",
        c"Enable caching read-time indexed mutable segments in PostgreSQL shared memory",
        c"When enabled (default), mutable segments indexed during query execution are cached \
          in PostgreSQL shared memory to avoid redundant re-indexing across queries and parallel workers.",
        &ENABLE_MUTABLE_SEGMENT_CACHE,
        GucContext::Userset,
        GucFlags::default(),
    );

    unsafe {
        GucRegistry::define_int_guc_with_hooks(
            c"paradedb.mutable_segment_cache_size",
            c"Shared-memory cache size for read-time indexed mutable segments",
            c"Sets the shared memory allocated at startup for the mutable segment slab cache. \
              Must be a power of two (e.g. '64MB', '128MB'). Default is 64MB.",
            &MUTABLE_SEGMENT_CACHE_SIZE,
            1024 * 1024,
            1024 * 1024 * 1024,
            GucContext::Postmaster,
            GucFlags::UNIT_BYTE,
            Some(check_mutable_segment_cache_size),
            None,
            None,
        );
    }
}

#[pgrx::pg_guard]
unsafe extern "C-unwind" fn check_mutable_segment_cache_size(
    newval: *mut std::ffi::c_int,
    _extra: *mut *mut std::ffi::c_void,
    _source: pg_sys::GucSource::Type,
) -> bool {
    if newval.is_null() {
        return false;
    }
    let val = unsafe { *newval };
    if val <= 0 || !(val as u32).is_power_of_two() {
        unsafe {
            pgrx::guc::GucCheckError::new(
                "paradedb.mutable_segment_cache_size must be a power of two",
            )
            .with_detail("The mutable segment slab allocator requires power-of-two sizing.")
            .with_hint("Specify a power of two in bytes (e.g. '32MB', '64MB', '128MB', '256MB').")
            .apply();
        }
        return false;
    }
    true
}

pub fn enable_mutable_segment_cache() -> bool {
    ENABLE_MUTABLE_SEGMENT_CACHE.get()
}

pub fn mutable_segment_cache_size() -> usize {
    let size = MUTABLE_SEGMENT_CACHE_SIZE.get().max(1024 * 1024) as usize;
    assert!(
        size.is_power_of_two(),
        "paradedb.mutable_segment_cache_size must be a power of two"
    );
    size
}

/// Whether DataFusion queries spill to a `BufFile` temp file on `work_mem` overflow.
pub fn spill_to_disk() -> bool {
    SPILL_TO_DISK.get()
}

pub fn synonyms_max_alternatives() -> usize {
    SYNONYMS_MAX_ALTERNATIVES.get() as usize
}

pub fn synonyms_max_rules_per_key() -> usize {
    SYNONYMS_MAX_RULES_PER_KEY.get() as usize
}

pub fn enable_custom_scan() -> bool {
    ENABLE_CUSTOM_SCAN.get()
}

pub fn enable_aggregate_custom_scan() -> bool {
    ENABLE_AGGREGATE_CUSTOM_SCAN.get()
}

pub fn enable_visibility_map_shortcuts() -> bool {
    ENABLE_VISIBILITY_MAP_SHORTCUTS.get()
}

pub fn enable_segment_pruning() -> bool {
    ENABLE_SEGMENT_PRUNING.get()
}

pub fn enable_bitmap_postings() -> bool {
    ENABLE_BITMAP_POSTINGS.get()
}

pub fn enable_bitmap_intersection() -> bool {
    ENABLE_BITMAP_INTERSECTION.get()
}

pub fn planner_warnings() -> PlannerWarnings {
    PLANNER_WARNINGS.get()
}

pub fn disjunction_pruning() -> tantivy::query::DisjunctionPruning {
    match DISJUNCTION_PRUNING.get() {
        DisjunctionPruning::Auto => tantivy::query::DisjunctionPruning::Auto,
        DisjunctionPruning::Wand => tantivy::query::DisjunctionPruning::BlockWand,
        DisjunctionPruning::MaxScore => tantivy::query::DisjunctionPruning::BlockMaxScore,
    }
}

pub fn enable_join_custom_scan() -> bool {
    ENABLE_JOIN_CUSTOM_SCAN.get()
}

pub fn enable_range_partitioned_join() -> bool {
    ENABLE_RANGE_PARTITIONED_JOIN.get()
}

pub fn enable_custom_scan_without_operator() -> bool {
    ENABLE_CUSTOM_SCAN_WITHOUT_OPERATOR.get()
}

pub fn enable_filter_pushdown() -> bool {
    ENABLE_FILTER_PUSHDOWN.get()
}

pub fn is_columnar_exec_enabled() -> bool {
    ENABLE_COLUMNAR_EXEC.get()
}

pub fn columnar_exec_column_threshold() -> usize {
    COLUMNAR_EXEC_COLUMN_THRESHOLD
        .get()
        .try_into()
        .unwrap_or_else(|e| {
            panic!(
                "{} must be positive. {e}",
                COLUMNAR_EXEC_COLUMN_THRESHOLD_NAME.to_str().unwrap()
            );
        })
}

pub fn per_tuple_cost() -> f64 {
    PER_TUPLE_COST.get()
}

pub fn max_topk_chunk_size() -> i32 {
    MAX_TOPK_CHUNK_SIZE.get()
}

pub fn global_target_segment_count() -> i32 {
    GLOBAL_TARGET_SEGMENT_COUNT.get()
}

pub fn global_enable_background_merging() -> bool {
    GLOBAL_ENABLE_BACKGROUND_MERGING.get()
}

/// The shortest index build that ends with a summary; `None` when no build does.
pub fn index_build_summary_min_duration() -> Option<std::time::Duration> {
    u64::try_from(INDEX_BUILD_SUMMARY_MIN_DURATION.get())
        .ok()
        .map(std::time::Duration::from_millis)
}

pub fn auto_set_vacuum_index_cleanup() -> bool {
    AUTO_SET_VACUUM_INDEX_CLEANUP.get()
}

// NB:  MEMORY_BUDGET_NUM_BYTES_MIN comes from [`tantivy::index_writer::MEMORY_BUDGET_NUM_BYTES_MIN`], which is not publicly exposed
pub mod limits {
    const MARGIN_IN_BYTES: usize = 1_000_000;
    // Size of the margin for the `memory_arena`. A segment is closed when the remaining memory
    // in the `memory_arena` goes below MARGIN_IN_BYTES.
    pub const MEMORY_BUDGET_NUM_BYTES_MIN: usize = 15 * MARGIN_IN_BYTES;

    // We impose the memory per thread to be no greater than 1GB. Tantivy's hard limit is 4GB,
    // but a single writer sees no meaningful throughput gains past ~1GB, so anything more is
    // just wasted memory.
    pub const MEMORY_BUDGET_NUM_BYTES_MAX: usize = 1024 * 1024 * 1024;
}

pub fn adjust_maintenance_work_mem(nlaunched: usize) -> NonZeroUsize {
    let nlaunched = nlaunched.max(1);
    let mwm_as_bytes = unsafe { pg_sys::maintenance_work_mem as usize } * 1024;
    let per_worker_budget = mwm_as_bytes / nlaunched;

    if per_worker_budget < limits::MEMORY_BUDGET_NUM_BYTES_MIN {
        ErrorReport::new(
            PgSqlErrorCode::ERRCODE_INSUFFICIENT_RESOURCES,
            "`maintenance_work_mem` is not high enough to give each parallel worker 15MB",
            function_name!(),
        )
        .set_detail(format!("this query asked for {nlaunched} workers, so `maintenance_work_mem` must be at least {nlaunched} * 15MB"))
        .set_hint("`SET maintenance_work_mem = <number>`")
        .report(PgLogLevel::ERROR);
    } else {
        pgrx::debug1!(
            "adjust_maintenance_work_mem: per_worker_budget: {per_worker_budget}, minimum: {}",
            limits::MEMORY_BUDGET_NUM_BYTES_MIN
        );
    }

    // clamp the per_worker_budget to the min/max values
    let per_worker_budget = per_worker_budget.clamp(
        limits::MEMORY_BUDGET_NUM_BYTES_MIN,
        limits::MEMORY_BUDGET_NUM_BYTES_MAX - 1,
    );

    NonZeroUsize::new(per_worker_budget * nlaunched).unwrap()
}

/// Which interpretation of the `work_mem` setting to return from [`WorkMem::get`].
pub enum WorkMem {
    /// The raw `work_mem` setting, in bytes.
    Postgres,
    /// `work_mem` clamped to the min/max budget tantivy requires.
    Tantivy,
}

impl WorkMem {
    pub fn get(self) -> NonZeroUsize {
        let wm_as_bytes = unsafe { pg_sys::work_mem as usize * 1024 };
        let wm_as_bytes = match self {
            WorkMem::Postgres => wm_as_bytes,
            WorkMem::Tantivy => wm_as_bytes.clamp(
                limits::MEMORY_BUDGET_NUM_BYTES_MIN,
                limits::MEMORY_BUDGET_NUM_BYTES_MAX - 1,
            ),
        };

        NonZeroUsize::new(wm_as_bytes).unwrap()
    }

    pub fn bytes(self) -> usize {
        self.get().get()
    }
}

pub fn limit_fetch_multiplier() -> f64 {
    LIMIT_FETCH_MULTIPLIER.get()
}

pub fn count_parallel_threshold_multiplier() -> f64 {
    COUNT_PARALLEL_THRESHOLD_MULTIPLIER.get()
}

pub fn expensive_query_cost_factor() -> f64 {
    EXPENSIVE_QUERY_COST_FACTOR.get()
}

pub fn visibility_threshold() -> u64 {
    VISIBILITY_THRESHOLD.get().max(0) as u64
}

pub fn visibility_map_warning_threshold() -> u64 {
    VISIBILITY_MAP_WARNING_THRESHOLD.get().max(0) as u64
}

pub fn max_term_agg_buckets() -> i32 {
    let v = MAX_TERM_AGG_BUCKETS.get();
    if v <= 0 {
        pgrx::error!("paradedb.max_term_agg_buckets must be a positive integer");
    }
    v
}

pub fn max_term_set_size() -> usize {
    MAX_TERM_SET_SIZE.get().max(1) as usize
}

pub fn max_window_aggregate_response_bytes() -> usize {
    MAX_WINDOW_AGGREGATE_RESPONSE_BYTES.get() as usize
}

pub fn topk_retry_scale_factor() -> i32 {
    TOPK_RETRY_SCALE_FACTOR.get()
}

pub fn global_mutable_segment_rows() -> Option<usize> {
    let value = GLOBAL_MUTABLE_SEGMENT_ROWS.get();
    if value >= 0 {
        Some(value as usize)
    } else {
        None
    }
}

pub fn explain_recursive_estimates() -> bool {
    EXPLAIN_RECURSIVE_ESTIMATES.get()
}

pub fn enable_heuristic_selectivity() -> bool {
    ENABLE_HEURISTIC_SELECTIVITY.get()
}

pub fn min_rows_per_worker() -> i32 {
    MIN_ROWS_PER_WORKER.get()
}

pub fn add_doc_count_to_aggs() -> bool {
    ADD_DOC_COUNT_TO_AGGS.get()
}

pub fn dynamic_filter_batch_size() -> i32 {
    DYNAMIC_FILTER_BATCH_SIZE.get()
}

pub fn enable_segmented_topk() -> bool {
    ENABLE_SEGMENTED_TOPK.get()
}

pub fn enable_rank_join() -> bool {
    ENABLE_RANK_JOIN.get()
}

pub fn rank_join_min_rows() -> usize {
    RANK_JOIN_MIN_ROWS.get().max(0) as usize
}

pub fn rank_join_unscored_selectivity_threshold() -> f64 {
    RANK_JOIN_UNSCORED_SELECTIVITY_THRESHOLD
        .get()
        .clamp(0.0, 1.0)
}

pub fn vector_rank_join_unscored_selectivity_threshold() -> f64 {
    VECTOR_RANK_JOIN_UNSCORED_SELECTIVITY_THRESHOLD
        .get()
        .clamp(0.0, 1.0)
}

pub fn joinscan_force_topk_as_agg() -> bool {
    JOINSCAN_FORCE_TOPK_AS_AGG.get()
}

pub fn defer_column_fetch() -> DeferredPlacement {
    DEFER_COLUMN_FETCH.get()
}

pub fn defer_string_decode() -> DeferredPlacement {
    DEFER_STRING_DECODE.get()
}

pub fn mpp_debug() -> bool {
    MPP_DEBUG.get()
}

#[cfg(debug_assertions)]
pub fn mpp_test_panic_in_worker() -> bool {
    MPP_TEST_PANIC_IN_WORKER.get()
}

pub fn mpp_trace() -> bool {
    MPP_TRACE.get()
}

pub fn mpp_min_rows() -> i32 {
    MPP_MIN_ROWS.get()
}

pub fn mpp_queue_size() -> usize {
    MPP_QUEUE_SIZE.get() as usize
}

pub fn distributed_worker_count() -> i32 {
    DISTRIBUTED_WORKER_COUNT.get()
}

/// Effective number of persistent per-database TCP workers to maintain.
///
/// When `paradedb.distributed_worker_count` is `-1` (auto), sizes to `max_parallel_workers`
/// bounded by `max_worker_processes - 4` (leaving headroom for sweep/merge/launcher workers) and
/// capped at `8`.
pub fn effective_distributed_worker_count() -> u32 {
    let configured = DISTRIBUTED_WORKER_COUNT.get();
    if configured == 0 {
        return 0;
    }
    let max_workers = unsafe { pg_sys::max_worker_processes }.max(0) as u32;
    let headroom_cap = max_workers.saturating_sub(4);
    if configured > 0 {
        return (configured as u32).min(headroom_cap);
    }
    let max_parallel = unsafe { pg_sys::max_parallel_workers }.max(0) as u32;
    max_parallel.min(headroom_cap).min(8)
}

pub fn distributed_listen_port() -> u16 {
    DISTRIBUTED_LISTEN_PORT.get().clamp(0, u16::MAX as i32) as u16
}

pub fn distributed_worker_urls() -> String {
    DISTRIBUTED_WORKER_URLS
        .get()
        .and_then(|c| c.into_string().ok())
        .unwrap_or_default()
}

pub fn distributed_compression() -> DistributedCompression {
    DISTRIBUTED_COMPRESSION.get()
}

pub fn distributed_allow_standby() -> bool {
    DISTRIBUTED_ALLOW_STANDBY.get()
}

pub fn distributed_visibility_mode() -> DistributedVisibilityMode {
    DISTRIBUTED_VISIBILITY_MODE.get()
}

pub fn distributed_dirty_pin_threshold() -> f64 {
    DISTRIBUTED_DIRTY_PIN_THRESHOLD.get().clamp(0.0, 1.0)
}

pub fn hash_join_filter_pushdown() -> HashJoinFilterPushdown {
    HASH_JOIN_FILTER_PUSHDOWN.get()
}

pub fn hash_join_inlist_max_size() -> i32 {
    HASH_JOIN_INLIST_MAX_SIZE.get()
}

pub fn hash_join_inlist_max_distinct_values() -> i32 {
    HASH_JOIN_INLIST_MAX_DISTINCT_VALUES.get()
}

pub fn hash_join_single_partition_threshold_rows() -> i32 {
    HASH_JOIN_SINGLE_PARTITION_THRESHOLD_ROWS.get()
}

pub fn hash_join_single_partition_threshold() -> i32 {
    HASH_JOIN_SINGLE_PARTITION_THRESHOLD.get()
}

pub fn term_set_gallop_enabled() -> bool {
    TERM_SET_GALLOP_ENABLED.get()
}

pub fn term_set_bitset_max_density_unique() -> f64 {
    TERM_SET_BITSET_MAX_DENSITY_UNIQUE.get()
}

pub fn term_set_bitset_max_density_multi() -> f64 {
    TERM_SET_BITSET_MAX_DENSITY_MULTI.get()
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use super::*;
    use pgrx::prelude::*;

    macro_rules! assert_approx_eq {
        ($a:expr, $b:expr, $percent:expr) => {{
            let a = $a;
            let b = $b;
            let diff = if a > b { a - b } else { b - a };
            let max_val = a.max(b);
            let max_diff = ((max_val as f64) * ($percent as f64 / 100.0)).ceil() as usize;

            assert!(
                diff <= max_diff,
                "assertion failed: `a = {}`, `b = {}` differ by more than {}% (allowed: {}, actual: {})",
                a,
                b,
                $percent,
                max_diff,
                diff
            );
        }};
    }

    #[pg_test]
    fn test_adaptive_vector_probe_settings() {
        Spi::run(
            "RESET paradedb.vector_cluster_max_probe; SET paradedb.vector_adaptive_probing = on;",
        )
        .unwrap();
        assert_eq!(vector_cluster_max_probe(), 100);
        assert!(vector_adaptive_probing(vector_cluster_max_probe()).is_some());
        for (budget, adaptive) in [
            (1, false),
            (MIN_ADAPTIVE_PROBE_BUDGET - 1, false),
            (MIN_ADAPTIVE_PROBE_BUDGET, true),
            (MIN_ADAPTIVE_PROBE_BUDGET + 1, true),
            (100_000, true),
            (25, false),
        ] {
            Spi::run(&format!(
                "SET paradedb.vector_cluster_max_probe = {budget};"
            ))
            .unwrap();
            assert_eq!(vector_cluster_max_probe(), budget);
            assert_eq!(
                vector_adaptive_probing(vector_cluster_max_probe()).is_some(),
                adaptive
            );
        }
        assert_eq!(vector_cluster_max_probe(), 25);
        Spi::run("SET paradedb.vector_adaptive_probing = off;").unwrap();
        assert!(vector_adaptive_probing(vector_cluster_max_probe()).is_none());
        assert_eq!(vector_cluster_max_probe(), 25);
        Spi::run("RESET paradedb.vector_cluster_max_probe;").unwrap();
        assert_eq!(vector_cluster_max_probe(), 100);
        assert!(vector_adaptive_probing(vector_cluster_max_probe()).is_none());
    }

    #[pg_test]
    fn test_normalized_vector_probe_budget() {
        for (probe, selectivity, work) in [
            (62, 1.0, 62),
            (63, 0.1, 12),
            (64, 0.01, 7),
            (1, 0.0, 1),
            (MAX_VECTOR_CLUSTER_MAX_PROBE, 0.0, MAX_VECTOR_WORK_BUDGET),
        ] {
            Spi::run(&format!("SET paradedb.vector_cluster_max_probe = {probe}")).unwrap();
            assert_eq!(vector_probe_budget(selectivity), work);
        }
        Spi::run("SET paradedb.vector_cluster_max_probe = 100; SET paradedb.vector_adaptive_probing = on").unwrap();
        assert!(vector_adaptive_probing(vector_probe_budget(0.01)).is_none());
        assert!(vector_adaptive_probing(vector_probe_budget(1.0)).is_some());
    }

    #[pg_test]
    fn test_vector_probe_budget_rounds_fraction() {
        Spi::run("SET paradedb.vector_cluster_max_probe = 25.5;").unwrap();
        assert_eq!(vector_cluster_max_probe(), 26);
    }

    #[pg_test(
        error = "0 is outside the valid range for parameter \"paradedb.vector_cluster_max_probe\" (1 .. 1000000)"
    )]
    fn test_vector_probe_budget_rejects_zero() {
        Spi::run("SET paradedb.vector_cluster_max_probe = 0;").unwrap();
    }

    #[pg_test(
        error = "1000001 is outside the valid range for parameter \"paradedb.vector_cluster_max_probe\" (1 .. 1000000)"
    )]
    fn test_vector_probe_budget_rejects_above_max() {
        Spi::run("SET paradedb.vector_cluster_max_probe = 1000001;").unwrap();
    }

    #[pg_test]
    fn test_work_mem() {
        Spi::run("SET work_mem = '4MB';").unwrap();
        assert_approx_eq!(WorkMem::Tantivy.bytes(), 15 * 1_000_000, 1.0);
        assert_approx_eq!(WorkMem::Postgres.bytes(), 4 * 1024 * 1024, 1.0);

        Spi::run("SET work_mem = '1GB';").unwrap();
        assert_approx_eq!(WorkMem::Tantivy.bytes(), 1024 * 1024 * 1024, 1.0);
        assert_approx_eq!(WorkMem::Postgres.bytes(), 1024 * 1024 * 1024, 1.0);
    }

    #[pg_test]
    fn test_adjust_maintenance_work_mem() {
        Spi::run("SET maintenance_work_mem = '16MB';").unwrap();
        assert_approx_eq!(adjust_maintenance_work_mem(0).get(), 16 * 1024 * 1024, 1.0);
        assert_approx_eq!(adjust_maintenance_work_mem(1).get(), 16 * 1024 * 1024, 1.0);
        assert!(std::panic::catch_unwind(|| adjust_maintenance_work_mem(2)).is_err());
        assert!(std::panic::catch_unwind(|| adjust_maintenance_work_mem(10)).is_err());

        Spi::run("SET maintenance_work_mem = '1GB';").unwrap();
        assert_approx_eq!(
            adjust_maintenance_work_mem(0).get(),
            1024 * 1024 * 1024,
            1.0
        );
        assert_approx_eq!(
            adjust_maintenance_work_mem(1).get(),
            1024 * 1024 * 1024,
            1.0
        );
        assert_approx_eq!(
            adjust_maintenance_work_mem(2).get(),
            1024 * 1024 * 1024,
            1.0
        );
        assert_approx_eq!(
            adjust_maintenance_work_mem(10).get(),
            1024 * 1024 * 1024,
            1.0
        );
        assert!(std::panic::catch_unwind(|| adjust_maintenance_work_mem(128)).is_err());

        // Each worker is capped at 1GB, so raising maintenance_work_mem beyond
        // nlaunched * 1GB does not hand any single worker more than 1GB.
        const ONE_GB: usize = 1024 * 1024 * 1024;
        Spi::run("SET maintenance_work_mem = '8GB';").unwrap();
        // 1 worker: 8GB budget clamped down to the 1GB per-worker cap.
        assert_approx_eq!(adjust_maintenance_work_mem(1).get(), ONE_GB, 1.0);
        // 2 workers: each capped at 1GB -> 2GB total.
        assert_approx_eq!(adjust_maintenance_work_mem(2).get(), 2 * ONE_GB, 1.0);
        // 8 workers: 8GB / 8 = 1GB each, exactly at the cap -> 8GB total.
        assert_approx_eq!(adjust_maintenance_work_mem(8).get(), 8 * ONE_GB, 1.0);
    }
}
