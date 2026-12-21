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

use pgrx::pg_sys::{self, Relation, TableAmRoutine};
use pgrx::{PgBox, pg_extern};

unsafe extern "C" {
    fn paradedb_install_heap_scans(am: *mut TableAmRoutine);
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
        am
    });
    unsafe { PgBox::from_pg(ptr::from_ref(routine).cast_mut()) }
}

unsafe extern "C-unwind" fn relation_toast_am(_rel: Relation) -> pg_sys::Oid {
    pg_sys::HEAP_TABLE_AM_OID
}
