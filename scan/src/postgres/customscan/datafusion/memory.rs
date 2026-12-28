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

use super::spill::{SpillNotify, buffile_disk_manager_mode};
use crate::gucs;
use crate::scan::rank_join_exec::RankJoinExec;
use datafusion::common::DataFusionError;
use datafusion::common::tree_node::{TreeNode, TreeNodeRecursion};
use datafusion::execution::TaskContext;
use datafusion::execution::disk_manager::{DiskManagerBuilder, DiskManagerMode};
use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool, MemoryReservation};
use datafusion::execution::runtime_env::{RuntimeEnv, RuntimeEnvBuilder};
use datafusion::physical_plan::joins::{HashJoinExec, SortMergeJoinExec};
use datafusion::physical_plan::sorts::sort::SortExec;
use datafusion::physical_plan::{ExecutionPlan, ExecutionPlanProperties};
use parking_lot::{Mutex, RwLock};
use pgrx::pg_sys::panic::ErrorReport;
use pgrx::{PgLogLevel, PgSqlErrorCode, function_name, pg_sys};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Consumer name registered by `datafusion-distributed` for the Flight batches a worker queues
/// while serving partitions (`src/protocol/grpc/spawn_select_all.rs`).
const NETWORK_BOUNDARY_CONSUMER: &str = "NetworkBoundary";

/// Returns `true` if `reservation` belongs to a `datafusion-distributed` transport buffer, which
/// its bounded per-partition queues and the HTTP/2 stream windows bound instead of the operator
/// `work_mem` pool.
#[inline]
fn is_excluded_transport_consumer(reservation: &MemoryReservation) -> bool {
    reservation.consumer().name() == NETWORK_BOUNDARY_CONSUMER
}

/// Caps DataFusion allocations at PostgreSQL's `work_mem` and reports an overflow as a
/// query error. A panic here used to abort the backend: on the MPP path the pool runs in
/// a parallel worker, so the panic took down the whole server instead of failing the one
/// query.
///
/// With `paradedb.spill_to_disk` off (the default), the caller pairs this with a
/// disabled disk manager, so `try_grow` past the limit aborts the query. With it on,
/// the caller wires a `BufFile`-backed disk manager instead (`spill.rs`), and this
/// limit is a backstop for whatever hasn't spilled yet.
#[derive(Debug)]
pub struct WorkMemMemoryPool {
    pool: RwLock<GreedyMemoryPool>,
    limit: AtomicUsize,
    spill_headroom: AtomicUsize,
    refusals: Mutex<Refusals>,
}

/// The pool budget of a plan.
#[derive(Debug, Clone, Copy)]
struct PlanMemory {
    limit: usize,
    /// The memory that the full sorts reserve to merge their spill files.
    spill_headroom: usize,
}

/// The consumers that the pool refused, and whether spilling would have made room for them.
#[derive(Debug, Default)]
enum Refusals {
    #[default]
    None,
    One {
        consumer: String,
        room_after_spill: bool,
    },
    Several,
}

impl WorkMemMemoryPool {
    pub fn new(limit: usize) -> Self {
        Self::with_budget(PlanMemory {
            limit,
            spill_headroom: 0,
        })
    }

    fn with_budget(budget: PlanMemory) -> Self {
        Self {
            pool: RwLock::new(GreedyMemoryPool::new(budget.limit)),
            limit: AtomicUsize::new(budget.limit),
            spill_headroom: AtomicUsize::new(budget.spill_headroom),
            refusals: Mutex::new(Refusals::None),
        }
    }

    fn record_refusal(
        &self,
        reservation: &MemoryReservation,
        additional: usize,
        reserved: usize,
        limit: usize,
    ) {
        // A spill writes out the memory of the refused consumer only. The other consumers keep
        // theirs, and some of them, such as a hash join build, cannot spill.
        let others = reserved.saturating_sub(reservation.size());
        let spill_headroom = self.spill_headroom.load(Ordering::Relaxed);
        let room_after_spill = others + additional + spill_headroom <= limit;
        let consumer = reservation.consumer().name();
        let mut refusals = self.refusals.lock();
        *refusals = match &*refusals {
            Refusals::None => Refusals::One {
                consumer: consumer.to_owned(),
                room_after_spill,
            },
            Refusals::One {
                consumer: refused,
                room_after_spill: had_room,
            } if refused == consumer => Refusals::One {
                consumer: refused.clone(),
                room_after_spill: *had_room && room_after_spill,
            },
            _ => Refusals::Several,
        };
    }

    fn spill_makes_room(&self) -> bool {
        matches!(
            *self.refusals.lock(),
            Refusals::One {
                room_after_spill: true,
                ..
            }
        )
    }

    /// Resize the pool budget after an MPP worker stage plan has been decoded.
    pub fn resize_for_plan(
        &self,
        plan: &Arc<dyn ExecutionPlan>,
        work_mem: usize,
        hash_mem_multiplier: f64,
        sort_spill_reservation: usize,
    ) {
        let budget =
            estimate_plan_memory(plan, work_mem, hash_mem_multiplier, sort_spill_reservation);
        self.limit.store(budget.limit, Ordering::Relaxed);
        self.spill_headroom
            .store(budget.spill_headroom, Ordering::Relaxed);
        let mut pool = self.pool.write();
        debug_assert_eq!(
            pool.reserved(),
            0,
            "WorkMemMemoryPool::resize_for_plan called after reservations were already taken"
        );
        *pool = GreedyMemoryPool::new(budget.limit);
    }
}

impl std::fmt::Display for WorkMemMemoryPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "WorkMemMemoryPool")
    }
}

impl MemoryPool for WorkMemMemoryPool {
    fn name(&self) -> &str {
        "WorkMemMemoryPool"
    }

    fn grow(&self, reservation: &MemoryReservation, additional: usize) {
        // `datafusion-distributed` registers a `NetworkBoundary` consumer (`spawn_select_all`)
        // to track the Flight batches a worker queues for its partition streams, using
        // infallible `MemoryReservation::grow`/`shrink`.
        //
        // Exclude those transport buffers from the pool-wide `GreedyMemoryPool` counter so they
        // do not consume the operator `work_mem` budget (which `create_memory_pool` sizes only
        // for sort and join operators) and cause `try_grow` callers (`SortExec`, `HashJoinExec`,
        // `GroupedHashAggregateStream`, etc.) to spill or fail with `ResourcesExhausted`. The
        // bounded per-partition queues and HTTP/2 stream windows bound them instead.
        if is_excluded_transport_consumer(reservation) {
            return;
        }
        self.pool.read().grow(reservation, additional);
    }

    fn shrink(&self, reservation: &MemoryReservation, returned: usize) {
        // Mirror `grow`: `NetworkBoundary` is not counted in `self.pool`.
        if is_excluded_transport_consumer(reservation) {
            return;
        }
        self.pool.read().shrink(reservation, returned);
    }

    fn try_grow(
        &self,
        reservation: &MemoryReservation,
        additional: usize,
    ) -> Result<(), DataFusionError> {
        if is_excluded_transport_consumer(reservation) {
            return Ok(());
        }
        let limit = self.limit.load(Ordering::Relaxed);
        let pool = self.pool.read();
        pool.try_grow(reservation, additional).map_err(|_| {
            self.record_refusal(reservation, additional, pool.reserved(), limit);
            DataFusionError::ResourcesExhausted(format!(
                "query exceeded the work_mem limit of {limit} bytes",
            ))
        })
    }

    fn reserved(&self) -> usize {
        self.pool.read().reserved()
    }
    fn memory_limit(&self) -> datafusion::execution::memory_pool::MemoryLimit {
        // A bounded pool should say so. DataFusion consults this to keep the
        // `PartialReduce` fast path off a bounded pool; the spilling aggregate
        // streams look at `tmp_files_enabled()` instead.
        datafusion::execution::memory_pool::MemoryLimit::Finite(self.limit.load(Ordering::Relaxed))
    }
}

fn estimate_plan_memory(
    plan: &Arc<dyn ExecutionPlan>,
    work_mem: usize,
    hash_mem_multiplier: f64,
    sort_spill_reservation: usize,
) -> PlanMemory {
    let mut total_memory = 0usize;
    let mut full_sorts = 0usize;
    plan.apply(|node| {
        let partitions = node.output_partitioning().partition_count();
        // TODO: Also budget hash `AggregateExec` (`work_mem * hash_mem_multiplier * partitions`)
        // and `RepartitionExec` per-partition coalescer buffers once `spilling_buffile_*` test
        // thresholds are adjusted accordingly.
        if node.is::<HashJoinExec>() || node.is::<RankJoinExec>() {
            total_memory += (work_mem as f64 * hash_mem_multiplier) as usize * partitions;
        } else if let Some(sort) = node.downcast_ref::<SortExec>() {
            total_memory += work_mem * partitions;
            // A sort with a fetch keeps only its top rows, and it never spills.
            if sort.fetch().is_none() {
                full_sorts += partitions;
            }
        } else if node.is::<SortMergeJoinExec>() {
            total_memory += work_mem * partitions;
        }
        Ok(TreeNodeRecursion::Continue)
    })
    .expect("Failed to traverse plan for estimating memory");

    PlanMemory {
        limit: total_memory.max(work_mem),
        spill_headroom: full_sorts * sort_spill_reservation,
    }
}

/// Returns a memory pool that fails the query with a `ResourcesExhausted` error when the
/// `work_mem` budget is exceeded, rather than crashing the backend.
///
/// Sized for `JoinScan` and `AggregateScan`. The estimate is per-operator: `HashJoinExec`
/// reserves `work_mem * hash_mem_multiplier`, sorts reserve `work_mem`, each times their
/// partition count. `sort_spill_reservation` is the merge memory that each full sort reserves
/// when it can spill.
pub fn create_memory_pool(
    plan: &Arc<dyn ExecutionPlan>,
    work_mem: usize,
    hash_mem_multiplier: f64,
    sort_spill_reservation: usize,
) -> Arc<dyn MemoryPool> {
    Arc::new(WorkMemMemoryPool::with_budget(estimate_plan_memory(
        plan,
        work_mem,
        hash_mem_multiplier,
        sort_spill_reservation,
    )))
}

/// Build the DataFusion `RuntimeEnv` for JoinScan and AggregateScan: the `work_mem` pool,
/// plus a disk manager gated on `paradedb.spill_to_disk`. Off (default): disabled, so
/// `try_grow` past `work_mem` errors instead of writing untracked temp files. On: spills
/// through Postgres's `BufFile`, so files respect `temp_file_limit`/`temp_tablespaces`
/// and are cleaned up with the transaction.
pub fn build_runtime_env(
    memory_pool: Arc<dyn MemoryPool>,
    on_spill: SpillNotify,
) -> Arc<RuntimeEnv> {
    let spill_to_disk =
        crate::postgres::customscan::mpp::run_on_main_thread(|_| gucs::spill_to_disk());
    build_runtime_env_with_spill(memory_pool, spill_to_disk, on_spill)
}

/// Like [`build_runtime_env`], but accepts an explicit `spill_to_disk` flag forwarded from the
/// coordinator's session in remote distributed mode.
pub fn build_runtime_env_with_spill(
    memory_pool: Arc<dyn MemoryPool>,
    spill_to_disk: bool,
    on_spill: SpillNotify,
) -> Arc<RuntimeEnv> {
    let disk_manager_mode = if spill_to_disk {
        buffile_disk_manager_mode(on_spill)
    } else {
        DiskManagerMode::Disabled
    };
    Arc::new(
        RuntimeEnvBuilder::new()
            .with_memory_pool(memory_pool)
            .with_disk_manager_builder(DiskManagerBuilder::default().with_mode(disk_manager_mode))
            .build()
            .expect("Failed to create RuntimeEnv"),
    )
}

/// The text that every out-of-memory error of a plan contains. An MPP worker sends its error
/// as text, so the leader cannot match on [`DataFusionError::ResourcesExhausted`].
const RESOURCES_EXHAUSTED: &str = "Resources exhausted";

/// DataFusion's error texts for an operator that had to spill while temporary files were off.
const SPILL_REFUSED: [&str; 2] = [
    "(DiskManager is disabled)",
    "temporary files are not enabled",
];

/// Each error gives one path to follow, so that an agent cannot pick a wrong one. The message
/// points to the `HINT`, which has the statements to run.
#[derive(Debug, PartialEq)]
enum Remedy {
    /// A hash aggregate reserves memory to merge its spill files, and that size is known only
    /// after it spills. So the `HINT` also gives a higher `work_mem` if spilling is not enough.
    SpillToDisk { then_work_mem: String },
    /// This works where an operator, such as a hash join, cannot spill. If double is still too
    /// small, the next error doubles it again.
    RaiseWorkMem { to: String },
}

impl Remedy {
    fn message(&self, scan: &str) -> String {
        let action = match self {
            Remedy::SpillToDisk { .. } => "Turn on paradedb.spill_to_disk as shown in the HINT.",
            Remedy::RaiseWorkMem { .. } => "Raise work_mem to the value shown in the HINT.",
        };
        format!("{scan} needs more memory than work_mem allows. {action}")
    }

    fn hint(&self) -> String {
        match self {
            Remedy::SpillToDisk { then_work_mem } => format!(
                "Run SET paradedb.spill_to_disk = on and rerun the query. If it still fails, \
                 also run SET work_mem = '{then_work_mem}'."
            ),
            Remedy::RaiseWorkMem { to } => {
                format!("Run SET work_mem = '{to}' and rerun the query.")
            }
        }
    }
}

fn doubled_work_mem(work_mem_kb: i32) -> String {
    let doubled = i64::from(work_mem_kb)
        .saturating_mul(2)
        .min(i64::from(i32::MAX));
    format_kb(doubled)
}

/// An MPP worker records refusals in its own pool, which the leader can't read. So an error
/// from a worker gets the `work_mem` remedy, which works without spilling.
fn spill_makes_room_for(task_ctx: Option<&TaskContext>, error: &str) -> bool {
    let Some(runtime) = task_ctx.map(TaskContext::runtime_env) else {
        return false;
    };
    !runtime.disk_manager.tmp_files_enabled()
        && SPILL_REFUSED.iter().any(|text| error.contains(text))
        && runtime
            .memory_pool
            .as_ref()
            .downcast_ref::<WorkMemMemoryPool>()
            .is_some_and(WorkMemMemoryPool::spill_makes_room)
}

/// Formats `kb` kilobytes with the largest unit that `SET work_mem` accepts without a fraction.
fn format_kb(kb: i64) -> String {
    const KB_PER_MB: i64 = 1024;
    const KB_PER_GB: i64 = 1024 * KB_PER_MB;
    if kb % KB_PER_GB == 0 {
        format!("{}GB", kb / KB_PER_GB)
    } else if kb % KB_PER_MB == 0 {
        format!("{}MB", kb / KB_PER_MB)
    } else {
        format!("{kb}kB")
    }
}

/// Raises `error` from the DataFusion plan of `scan`, which ran with `task_ctx`. If the plan
/// needed more memory than its pool has, the error shows the remedy.
pub fn report_execution_error(
    scan: &str,
    task_ctx: Option<&TaskContext>,
    error: &DataFusionError,
) -> ! {
    let error = error.to_string();
    if !error.contains(RESOURCES_EXHAUSTED) {
        pgrx::error!("{scan} failed in DataFusion: {error}");
    }
    let work_mem = doubled_work_mem(unsafe { pg_sys::work_mem });
    let remedy = if spill_makes_room_for(task_ctx, &error) {
        Remedy::SpillToDisk {
            then_work_mem: work_mem,
        }
    } else {
        Remedy::RaiseWorkMem { to: work_mem }
    };
    ErrorReport::new(
        PgSqlErrorCode::ERRCODE_INSUFFICIENT_RESOURCES,
        remedy.message(scan),
        function_name!(),
    )
    .set_detail(format!("DataFusion error: {error}"))
    .set_hint(remedy.hint())
    .report(PgLogLevel::ERROR);
    unreachable!("an ERROR report does not return")
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow_schema::{DataType, Field, Schema, SortOptions};
    use datafusion::execution::memory_pool::MemoryConsumer;
    use datafusion::physical_expr::expressions::Column;
    use datafusion::physical_expr::{LexOrdering, PhysicalSortExpr};
    use datafusion::physical_plan::empty::EmptyExec;

    #[test]
    fn resize_for_plan_counts_only_the_full_sorts_in_the_headroom() {
        let schema = Arc::new(Schema::new(vec![Field::new("a", DataType::Int32, false)]));
        let ordering = LexOrdering::new([PhysicalSortExpr::new(
            Arc::new(Column::new("a", 0)),
            SortOptions::default(),
        )])
        .unwrap();
        let full_sort: Arc<dyn ExecutionPlan> = Arc::new(SortExec::new(
            ordering.clone(),
            Arc::new(EmptyExec::new(schema)),
        ));
        let top_k: Arc<dyn ExecutionPlan> =
            Arc::new(SortExec::new(ordering, full_sort).with_fetch(Some(10)));

        let pool = WorkMemMemoryPool::new(1);
        pool.resize_for_plan(&top_k, 1000, 2.0, 300);
        assert_eq!(pool.limit.load(Ordering::Relaxed), 2000);
        assert_eq!(pool.spill_headroom.load(Ordering::Relaxed), 300);
    }

    #[test]
    fn each_remedy_points_to_its_hint() {
        let raise = Remedy::RaiseWorkMem {
            to: doubled_work_mem(4096),
        };
        assert_eq!(
            raise.message("Join Scan"),
            "Join Scan needs more memory than work_mem allows. Raise work_mem to the value \
             shown in the HINT."
        );
        assert_eq!(
            raise.hint(),
            "Run SET work_mem = '8MB' and rerun the query."
        );
        let spill = Remedy::SpillToDisk {
            then_work_mem: doubled_work_mem(4096),
        };
        assert_eq!(
            spill.message("Aggregate Scan"),
            "Aggregate Scan needs more memory than work_mem allows. Turn on \
             paradedb.spill_to_disk as shown in the HINT."
        );
        assert_eq!(
            spill.hint(),
            "Run SET paradedb.spill_to_disk = on and rerun the query. If it still fails, also \
             run SET work_mem = '8MB'."
        );
    }

    #[test]
    fn doubled_work_mem_stops_at_the_max() {
        assert_eq!(doubled_work_mem(64), "128kB");
        assert_eq!(doubled_work_mem(i32::MAX), "2147483647kB");
    }

    #[test]
    fn spill_refused_matches_the_disabled_disk_manager() {
        let disk_manager = Arc::new(
            DiskManagerBuilder::default()
                .with_mode(DiskManagerMode::Disabled)
                .build()
                .unwrap(),
        );
        let error = disk_manager.create_tmp_file("Sorting").err().unwrap();
        assert!(error.to_string().contains(SPILL_REFUSED[0]));
    }

    #[test]
    fn spill_makes_room_only_for_one_consumer_that_fits() {
        let fits = |held_by_others: usize, held: usize, asked: usize, headroom: usize| {
            let pool = Arc::new(WorkMemMemoryPool::with_budget(PlanMemory {
                limit: 1000,
                spill_headroom: headroom,
            }));
            let as_dyn: Arc<dyn MemoryPool> = Arc::clone(&pool) as _;
            let others = MemoryConsumer::new("HashJoinInput").register(&as_dyn);
            others.try_grow(held_by_others).unwrap();
            let refused = MemoryConsumer::new("ExternalSorter[0]").register(&as_dyn);
            refused.try_grow(held).unwrap();
            refused.try_grow(asked).unwrap_err();
            pool.spill_makes_room()
        };
        assert!(fits(600, 300, 200, 0));
        assert!(!fits(900, 50, 200, 0));
        assert!(!fits(600, 300, 200, 300));

        let pool = Arc::new(WorkMemMemoryPool::new(1000));
        let as_dyn: Arc<dyn MemoryPool> = Arc::clone(&pool) as _;
        let first = MemoryConsumer::new("a").register(&as_dyn);
        let second = MemoryConsumer::new("b").register(&as_dyn);
        first.try_grow(2000).unwrap_err();
        second.try_grow(2000).unwrap_err();
        assert!(!pool.spill_makes_room());
    }

    #[test]
    fn format_kb_uses_the_largest_whole_unit() {
        assert_eq!(format_kb(128), "128kB");
        assert_eq!(format_kb(1536), "1536kB");
        assert_eq!(format_kb(8192), "8MB");
        assert_eq!(format_kb(2 * 1024 * 1024), "2GB");
        assert_eq!(format_kb(i64::from(i32::MAX)), "2147483647kB");
    }

    #[test]
    fn try_grow_past_work_mem_errors_instead_of_panicking() {
        let pool: Arc<dyn MemoryPool> = Arc::new(WorkMemMemoryPool::new(1024));
        let res = MemoryConsumer::new("test").register(&pool);
        res.try_grow(512).expect("within budget should succeed");
        let err = res
            .try_grow(4096)
            .expect_err("over budget must return an error, not panic");
        assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
        assert!(err.to_string().contains("work_mem"));
    }

    #[test]
    fn grow_is_infallible_past_work_mem() {
        // The infallible path must not panic even past the limit; only `try_grow` enforces.
        let pool: Arc<dyn MemoryPool> = Arc::new(WorkMemMemoryPool::new(1024));
        let res = MemoryConsumer::new("test").register(&pool);
        res.grow(8192);
        assert_eq!(pool.reserved(), 8192);

        // The transport consumer is excluded across `grow`, `try_grow`, and `shrink`, while still
        // tracking its own `MemoryReservation::size()`.
        let transport_res = MemoryConsumer::new(NETWORK_BOUNDARY_CONSUMER).register(&pool);
        transport_res.grow(4096);
        transport_res
            .try_grow(4096)
            .expect("excluded transport consumer try_grow must succeed");
        assert_eq!(transport_res.size(), 8192);
        assert_eq!(pool.reserved(), 8192);
        transport_res.shrink(8192);
        assert_eq!(transport_res.size(), 0);
        assert_eq!(pool.reserved(), 8192);
    }
}
