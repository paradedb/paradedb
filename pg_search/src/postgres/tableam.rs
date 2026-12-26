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
use crate::postgres::rel::PgSearchRelation;
use crate::postgres::storage::mvcc;
use pgrx::pg_sys::{
    self, BlockNumber, Datum, IndexBuildCallback, IndexInfo, Relation, Snapshot, TableAmRoutine,
    TableScanDesc, ValidateIndexState,
};
use pgrx::{PgBox, pg_extern, pg_guard};

mod mutations;
#[cfg(any(test, feature = "pg_test"))]
mod tests;
mod validation;

unsafe fn tracks(index: &PgSearchRelation) -> bool {
    let flags = index.rd_index;
    let class = index.rd_rel;
    !flags.is_null()
        && (*flags).indislive
        && (*flags).indisready
        && (*class).relpersistence as u8 == pg_sys::RELPERSISTENCE_PERMANENT
        && (*class).relam.is_paradedb_am()
        && mvcc::enabled(index)
}

#[pg_guard]
#[unsafe(no_mangle)]
unsafe extern "C-unwind" fn paradedb_tracks_index(index: Relation) -> bool {
    tracks(&PgSearchRelation::from_pg(index))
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
        am.tuple_delete = DISPATCH.tuple_delete;
        am.tuple_update = DISPATCH.tuple_update;
        am.relation_vacuum = DISPATCH.relation_vacuum;
        pg_sys::CacheRegisterRelcacheCallback(Some(mutations::invalidate), Datum::null());
        am
    });
    unsafe { PgBox::from_pg(ptr::from_ref(routine).cast_mut()) }
}

unsafe extern "C-unwind" fn relation_toast_am(_rel: Relation) -> pg_sys::Oid {
    pg_sys::HEAP_TABLE_AM_OID
}
