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

use super::{PENDING_PER_PAGE, Pending, append};
use crate::postgres::rel::PgSearchRelation;
use pgrx::pg_guard;
use pgrx::pg_sys::CmdType::{CMD_DELETE, CMD_MERGE, CMD_UPDATE};
use pgrx::pg_sys::submodules::{ffi::pg_guard_ffi_boundary, panic::pgrx_extern_c_guard};
use pgrx::pg_sys::{self, Oid, QueryDesc, ScanDirection};
use std::cell::RefCell;
use std::ffi::c_char;
use std::iter;

// No relation handles or pins survive a table AM call.
#[derive(Eq, PartialEq)]
struct Generation {
    oid: Oid,
    tablespace: Oid,
    file: Oid,
}

impl From<&PgSearchRelation> for Generation {
    fn from(index: &PgSearchRelation) -> Self {
        #[cfg(feature = "pg15")]
        let (tablespace, file) = (index.rd_node.spcNode, index.rd_node.relNode);
        #[cfg(not(feature = "pg15"))]
        let (tablespace, file) = (index.rd_locator.spcOid, index.rd_locator.relNumber);
        Self {
            oid: index.oid(),
            tablespace,
            file,
        }
    }
}

struct Frame {
    owner: pg_sys::ResourceOwner,
    indexes: Vec<(Generation, Vec<Pending>)>,
    len: usize,
}

thread_local! {
    static CURRENT: RefCell<Option<Frame>> = const { RefCell::new(None) };
}

pub(super) fn record(index: &PgSearchRelation, event: Pending) {
    let queued = CURRENT.with_borrow_mut(|current| {
        let frame = current.as_mut()?;
        if frame.owner != unsafe { pg_sys::CurrentResourceOwner } {
            return None;
        }
        let key = Generation::from(index);
        match frame.indexes.iter_mut().find(|(id, _)| *id == key) {
            Some((_, events)) => events.push(event),
            None => frame.indexes.push((key, vec![event])),
        }
        frame.len += 1;
        Some(frame.len)
    });
    match queued {
        Some(PENDING_PER_PAGE) => drain(),
        Some(_) => {}
        None => append(index, iter::once(event)),
    }
}

// Suspend the outer statement before SPI, DDL or a read of the directory.
// Keep the outer batch intact until append succeeds, even if a trigger
// catches an error in a subtransaction.
struct Suspended(Option<Frame>);

impl Suspended {
    fn enter(next: Option<Frame>) -> Self {
        let mut saved = Self(CURRENT.take());
        if let Some(frame) = &mut saved.0 {
            for (key, pending) in &frame.indexes {
                let index = PgSearchRelation::with_lock(key.oid, pg_sys::RowExclusiveLock as _);
                assert!(Generation::from(&index) == *key, "index changed during DML");
                append(&index, pending.iter().copied());
            }
            frame.indexes.clear();
            frame.len = 0;
        }
        CURRENT.set(next);
        saved
    }
}

// We intentionally do NOT use `impl_safe_drop!` here because restoring the outer Rust frame must run even on unwind.
impl Drop for Suspended {
    fn drop(&mut self) {
        CURRENT.set(self.0.take());
    }
}

pub(super) fn drain() {
    if CURRENT.with_borrow(|frame| frame.as_ref().is_some_and(|f| f.len != 0)) {
        drop(Suspended::enter(None));
    }
}

static mut PREV_RUN: pg_sys::ExecutorRun_hook_type = None;
static mut PREV_UTILITY: pg_sys::ProcessUtility_hook_type = None;

pub unsafe fn register() {
    PREV_RUN = pg_sys::ExecutorRun_hook;
    pg_sys::ExecutorRun_hook = Some(executor_run);
    PREV_UTILITY = pg_sys::ProcessUtility_hook;
    pg_sys::ProcessUtility_hook = Some(process_utility);
}

unsafe extern "C-unwind" fn executor_run(
    desc: *mut QueryDesc,
    direction: ScanDirection::Type,
    count: u64,
    #[cfg(any(feature = "pg15", feature = "pg16", feature = "pg17"))] execute_once: bool,
) {
    pgrx_extern_c_guard(|| {
        let batch = matches!((*desc).operation, CMD_UPDATE | CMD_DELETE | CMD_MERGE)
            && pg_sys::ParallelWorkerNumber < 0
            && !pg_sys::IsInParallelMode();
        let _outer = Suspended::enter(batch.then(|| Frame {
            owner: pg_sys::CurrentResourceOwner,
            indexes: Vec::new(),
            len: 0,
        }));
        if let Some(previous) = PREV_RUN {
            pg_guard_ffi_boundary(|| {
                previous(
                    desc,
                    direction,
                    count,
                    #[cfg(any(feature = "pg15", feature = "pg16", feature = "pg17"))]
                    execute_once,
                )
            });
        } else {
            pg_sys::standard_ExecutorRun(
                desc,
                direction,
                count,
                #[cfg(any(feature = "pg15", feature = "pg16", feature = "pg17"))]
                execute_once,
            );
        }
        drain();
    })
}

#[allow(clippy::too_many_arguments)]
#[rustfmt::skip]
#[pg_guard]
unsafe extern "C-unwind" fn process_utility(
    plan: *mut pg_sys::PlannedStmt,
    query: *const c_char,
    read_only: bool,
    context: pg_sys::ProcessUtilityContext::Type,
    params: pg_sys::ParamListInfo,
    env: *mut pg_sys::QueryEnvironment,
    dest: *mut pg_sys::DestReceiver,
    qc: *mut pg_sys::QueryCompletion,
) {
    let _outer = Suspended::enter(None);
    if let Some(previous) = PREV_UTILITY {
        pg_guard_ffi_boundary(|| previous(plan, query, read_only, context, params, env, dest, qc));
    } else {
        pg_sys::standard_ProcessUtility(plan, query, read_only, context, params, env, dest, qc);
    }
}
