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

use crate::postgres::index::root_index_name;
use crate::postgres::rel::PgSearchRelation;
use pgrx::pg_sys;
use std::ffi::{CStr, CString};

/// Why a query that does not imply the WHERE clause of the partial `index` cannot use it, and
/// what to do. Adding the clause to the query is a fix only when the query needs no other rows.
pub fn partial_index_decline(index: &PgSearchRelation) -> String {
    let index_name = root_index_name(index);
    let recreate = format!("recreate index \"{index_name}\" without its WHERE clause");
    match index_predicate(index) {
        Some(predicate) => format!(
            "index \"{index_name}\" is a partial index with WHERE {predicate}. The WHERE clause \
             of this query does not imply {predicate}, so the index may be missing rows that the \
             query needs. If the query needs only the rows where {predicate}, add {predicate} to \
             its WHERE clause. Otherwise, {recreate}"
        ),
        None => format!(
            "index \"{index_name}\" is a partial index. The WHERE clause of this query does not \
             imply the WHERE clause of the index, so the index may be missing rows that the query \
             needs. If the query needs only the rows in the index, add the WHERE clause of the \
             index to the query. Otherwise, {recreate}"
        ),
    }
}

/// The WHERE clause of `index` as SQL.
fn index_predicate(index: &PgSearchRelation) -> Option<String> {
    let heap = index.heap_relation()?;
    let relname = CString::new(heap.name()).ok()?;
    unsafe {
        let predicate = pg_sys::RelationGetIndexPredicate(index.as_ptr());
        if predicate.is_null() {
            return None;
        }
        let context = pg_sys::deparse_context_for(relname.as_ptr(), heap.oid());
        let sql = pg_sys::deparse_expression(
            pg_sys::make_ands_explicit(predicate).cast(),
            context,
            false,
            false,
        );
        (!sql.is_null()).then(|| CStr::from_ptr(sql).to_string_lossy().into_owned())
    }
}
