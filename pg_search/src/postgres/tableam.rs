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

use std::ptr;
use std::sync::OnceLock;

use crate::postgres::catalog::OidExt;
use pgrx::pg_sys::{
    self, CommandId, FullTransactionId, ItemPointer, Oid, Relation, Snapshot, TableAmRoutine,
};
use pgrx::{PgBox, pg_extern, pg_guard};

#[cfg(any(test, feature = "pg_test"))]
mod tests;

// Keep in sync with VisibilityHooks in heap_mutations.h. Only aminsert creates a birth.
#[repr(C)]
struct VisibilityHooks {
    participates: unsafe extern "C-unwind" fn(Relation) -> bool,
    inserted: unsafe extern "C-unwind" fn(Relation, ItemPointer, FullTransactionId, CommandId, u32),
    retired: unsafe extern "C-unwind" fn(Relation, ItemPointer, FullTransactionId, CommandId),
    completed: unsafe extern "C-unwind" fn(Relation, ItemPointer, FullTransactionId, u32, bool),
    vacuum: unsafe extern "C-unwind" fn(Relation, Relation, bool),
    validate: unsafe extern "C-unwind" fn(Relation, ItemPointer, Snapshot, bool),
    validation_complete: unsafe extern "C-unwind" fn(Relation, Snapshot),
}

#[pg_guard]
unsafe extern "C-unwind" fn is_paradedb(oid: Oid) -> bool {
    oid.is_paradedb_am()
}

unsafe extern "C" {
    fn paradedb_install_heap_scans(am: *mut TableAmRoutine);
    fn paradedb_install_heap_mutations(
        am: *mut TableAmRoutine,
        is_paradedb: unsafe extern "C-unwind" fn(Oid) -> bool,
        hooks: Option<&'static VisibilityHooks>,
    );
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
        let mut am = *pg_sys::GetHeapamTableAmRoutine();
        am.relation_toast_am = Some(relation_toast_am);
        paradedb_install_heap_scans(&mut am);
        #[cfg(any(test, feature = "pg_test"))]
        let hooks = Some(&tests::HOOKS);
        #[cfg(not(any(test, feature = "pg_test")))]
        let hooks = None;
        paradedb_install_heap_mutations(&mut am, is_paradedb, hooks);
        am
    });
    unsafe { PgBox::from_pg(ptr::from_ref(routine).cast_mut()) }
}

unsafe extern "C-unwind" fn relation_toast_am(_rel: Relation) -> pg_sys::Oid {
    pg_sys::HEAP_TABLE_AM_OID
}
