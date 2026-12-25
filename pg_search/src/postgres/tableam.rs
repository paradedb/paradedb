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

use std::ffi::c_void;
use std::ptr;
use std::sync::OnceLock;

use crate::postgres::catalog::OidExt;
use pgrx::pg_sys::{
    self, BlockNumber, CommandId, Datum, FullTransactionId, IndexBuildCallback, IndexInfo,
    ItemPointer, Relation, Snapshot, TableAmRoutine, TableScanDesc, ValidateIndexState,
};
use pgrx::{PgBox, pg_extern, pg_guard};

mod mutations;
#[cfg(any(test, feature = "pg_test"))]
mod tests;

#[cfg(any(test, feature = "pg_test"))]
const HOOKS: Option<&VisibilityHooks> = Some(&tests::HOOKS);
#[cfg(not(any(test, feature = "pg_test")))]
const HOOKS: Option<&VisibilityHooks> = None;

// Insert notifications supply context. Only aminsert establishes index membership.
struct VisibilityHooks {
    participates: unsafe fn(Relation) -> bool,
    inserted: unsafe fn(Relation, ItemPointer, FullTransactionId, CommandId, u32),
    retired: unsafe fn(Relation, ItemPointer, FullTransactionId, CommandId),
    completed: unsafe fn(Relation, ItemPointer, FullTransactionId, u32, bool),
    before_vacuum: unsafe fn(Relation, Relation),
    validate: unsafe fn(Relation, ItemPointer, Snapshot, bool),
    validation_complete: unsafe fn(Relation, Snapshot),
}

impl VisibilityHooks {
    unsafe fn tracks(&self, index: Relation) -> bool {
        let flags = (*index).rd_index;
        let class = (*index).rd_rel;
        !flags.is_null()
            && (*flags).indislive
            && (*flags).indisready
            && (*class).relpersistence as u8 == pg_sys::RELPERSISTENCE_PERMANENT
            && (*class).relam.is_paradedb_am()
            && (self.participates)(index)
    }
}

#[pg_guard]
#[unsafe(no_mangle)]
unsafe extern "C-unwind" fn paradedb_tracks_index(index: Relation) -> bool {
    HOOKS.is_some_and(|hooks| hooks.tracks(index))
}

#[pg_guard]
#[unsafe(no_mangle)]
unsafe extern "C-unwind" fn paradedb_validate_root(
    index: Relation,
    root: ItemPointer,
    snapshot: Snapshot,
    missing: bool,
) {
    if let Some(hooks) = HOOKS {
        (hooks.validate)(index, root, snapshot, missing);
    }
}

#[pg_guard]
#[unsafe(no_mangle)]
unsafe extern "C-unwind" fn paradedb_validation_complete(index: Relation, snapshot: Snapshot) {
    if let Some(hooks) = HOOKS {
        (hooks.validation_complete)(index, snapshot);
    }
}

unsafe extern "C-unwind" {
    #[link_name = "paradedb_mutation_dispatch"]
    static DISPATCH: TableAmRoutine;

    fn paradedb_index_build_range_scan(
        table: Relation,
        index: Relation,
        index_info: *mut IndexInfo,
        allow_sync: bool,
        any_visible: bool,
        progress: bool,
        start_block: BlockNumber,
        num_blocks: BlockNumber,
        callback: IndexBuildCallback,
        callback_state: *mut c_void,
        scan: TableScanDesc,
    ) -> f64;

    fn paradedb_index_validate_scan(
        table: Relation,
        index: Relation,
        index_info: *mut IndexInfo,
        snapshot: Snapshot,
        state: *mut ValidateIndexState,
    );
}

fn heap() -> &'static TableAmRoutine {
    static HEAP: OnceLock<TableAmRoutine> = OnceLock::new();
    HEAP.get_or_init(|| unsafe { *pg_sys::GetHeapamTableAmRoutine() })
}

#[pg_extern(
    schema = "pdb",
    sql = "
CREATE FUNCTION pdb.paradedb_heap_handler(internal) RETURNS table_am_handler
LANGUAGE c STRICT AS 'MODULE_PATHNAME', '@FUNCTION_NAME@';
CREATE ACCESS METHOD paradedb_heap TYPE TABLE HANDLER pdb.paradedb_heap_handler;
"
)]
fn paradedb_heap_handler(_fcinfo: pg_sys::FunctionCallInfo) -> PgBox<TableAmRoutine> {
    static ROUTINE: OnceLock<TableAmRoutine> = OnceLock::new();
    let routine = ROUTINE.get_or_init(|| unsafe {
        let mut am = *heap();
        am.relation_toast_am = Some(relation_toast_am);
        am.index_build_range_scan = Some(paradedb_index_build_range_scan);
        am.index_validate_scan = Some(paradedb_index_validate_scan);
        if HOOKS.is_some() {
            am.tuple_insert = DISPATCH.tuple_insert;
            am.multi_insert = DISPATCH.multi_insert;
            am.tuple_insert_speculative = DISPATCH.tuple_insert_speculative;
            am.tuple_complete_speculative = DISPATCH.tuple_complete_speculative;
            am.tuple_delete = DISPATCH.tuple_delete;
            am.tuple_update = DISPATCH.tuple_update;
            am.relation_vacuum = DISPATCH.relation_vacuum;
            pg_sys::CacheRegisterRelcacheCallback(Some(mutations::invalidate), Datum::null());
        }
        am
    });
    unsafe { PgBox::from_pg(ptr::from_ref(routine).cast_mut()) }
}

unsafe extern "C-unwind" fn relation_toast_am(_rel: Relation) -> pg_sys::Oid {
    pg_sys::HEAP_TABLE_AM_OID
}
