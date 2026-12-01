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
#![allow(unsafe_op_in_unsafe_fn)]

//! Without `vacuum_index_cleanup = on`, VACUUM skips `ambulkdelete` and the heap pass after it
//! when fewer than 2% of the heap pages have dead items. Those pages cannot become all-visible.

use crate::postgres::catalog::{
    PgClassRow, create_index_is_noop, create_table_is_noop, is_paradedb_am_name,
    lookup_created_relation, lookup_pg_class, lookup_relation,
};
use crate::postgres::rel::PgSearchRelation;
use crate::postgres::utils::pg_search_extension_installed;
use common::gucs;
use pgrx::pg_sys::panic::ErrorReport;
use pgrx::spi::quote_qualified_identifier;
use pgrx::{PgList, PgLogLevel, PgSqlErrorCode, Spi, function_name, pg_guard, pg_sys};
use std::ffi::{CStr, c_char};
use std::ptr::null_mut;

const OPTION: &str = "vacuum_index_cleanup";

static mut PREV_PROCESS_UTILITY_HOOK: pg_sys::ProcessUtility_hook_type = None;

pub fn register() {
    unsafe {
        PREV_PROCESS_UTILITY_HOOK = pg_sys::ProcessUtility_hook;
        pg_sys::ProcessUtility_hook = Some(process_utility_hook);
    }
}

/// A table that the statement makes a partition. Postgres builds its indexes while the statement
/// runs, so the hook sets the option after it.
#[derive(Clone, Copy)]
enum NewPartition {
    Created(*const pg_sys::RangeVar),
    Attached(*const pg_sys::RangeVar),
}

#[allow(clippy::too_many_arguments)]
#[rustfmt::skip]
#[pg_guard]
unsafe extern "C-unwind" fn process_utility_hook(
    pstmt: *mut pg_sys::PlannedStmt,
    query_string: *const c_char,
    read_only_tree: bool,
    context: pg_sys::ProcessUtilityContext::Type,
    params: pg_sys::ParamListInfo,
    query_env: *mut pg_sys::QueryEnvironment,
    dest: *mut pg_sys::DestReceiver,
    qc: *mut pg_sys::QueryCompletion,
) {
    let top_level = context == pg_sys::ProcessUtilityContext::PROCESS_UTILITY_TOPLEVEL;
    let new_partition = before_statement((*pstmt).utilityStmt, top_level);

    if let Some(prev_hook) = PREV_PROCESS_UTILITY_HOOK {
        prev_hook(pstmt, query_string, read_only_tree, context, params, query_env, dest, qc);
    } else {
        pg_sys::standard_ProcessUtility(pstmt, query_string, read_only_tree, context, params, query_env, dest, qc);
    }

    if let Some(new_partition) = new_partition {
        after_statement(new_partition);
    }
}

unsafe fn before_statement(stmt: *mut pg_sys::Node, top_level: bool) -> Option<NewPartition> {
    if stmt.is_null() {
        return None;
    }
    match (*stmt).type_ {
        pg_sys::NodeTag::T_IndexStmt => {
            before_create_index(&*stmt.cast::<pg_sys::IndexStmt>(), top_level);
            None
        }
        pg_sys::NodeTag::T_CreateStmt => {
            let stmt = &*stmt.cast::<pg_sys::CreateStmt>();
            let creates = !stmt.partbound.is_null() && enabled() && !create_table_is_noop(stmt);
            creates.then_some(NewPartition::Created(stmt.relation))
        }
        pg_sys::NodeTag::T_AlterTableStmt => {
            let stmt = &*stmt.cast::<pg_sys::AlterTableStmt>();
            if stmt.objtype != pg_sys::ObjectType::OBJECT_TABLE {
                return None;
            }
            PgList::<pg_sys::AlterTableCmd>::from_pg(stmt.cmds)
                .iter_ptr()
                .find(|&cmd| (*cmd).subtype == pg_sys::AlterTableType::AT_AttachPartition)
                .filter(|_| enabled())
                // `ALTER TABLE IF EXISTS` does nothing when the parent does not exist.
                .filter(|_| lookup_relation(stmt.relation, pg_sys::NoLock as _).is_some())
                .map(|cmd| {
                    NewPartition::Attached((*(*cmd).def.cast::<pg_sys::PartitionCmd>()).name)
                })
        }
        _ => None,
    }
}

unsafe fn enabled() -> bool {
    gucs::auto_set_vacuum_index_cleanup()
        // `pg_upgrade` must restore each table with the options it had.
        && !pg_sys::IsBinaryUpgrade
        // The statement itself fails in a read-only transaction and in a parallel operation.
        && !pg_sys::XactReadOnly
        && !pg_sys::IsInParallelMode()
        && pg_search_extension_installed()
}

unsafe fn before_create_index(stmt: &pg_sys::IndexStmt, top_level: bool) {
    // `OidExt::is_paradedb_am` keeps the OIDs it first reads, and this hook also runs for the
    // indexes that `CREATE EXTENSION` creates. So it compares the access method name.
    if stmt.relation.is_null()
        || stmt.accessMethod.is_null()
        || !is_paradedb_am_name(CStr::from_ptr(stmt.accessMethod))
        || !enabled()
    {
        return;
    }
    // `CREATE INDEX CONCURRENTLY` fails in a transaction block, in a function and for a
    // partitioned table.
    if stmt.concurrent && (!top_level || pg_sys::IsTransactionBlock()) {
        return;
    }
    let recurse = (*stmt.relation).inh && !stmt.concurrent;

    // Most tables have the option already. Those statements must not take a stronger lock.
    let Some(relid) = lookup_relation(stmt.relation, pg_sys::NoLock as _) else {
        return;
    };
    if create_index_is_noop(stmt, relid)
        || tables_to_set(relid, recurse, pg_sys::NoLock as _).is_empty()
    {
        return;
    }

    // This lock mode covers `ALTER TABLE` and the `CREATE INDEX` after it. So the session waits
    // for writers once, before it holds a lock on the table.
    let lockmode = if stmt.concurrent {
        pg_sys::ShareUpdateExclusiveLock
    } else {
        pg_sys::ShareRowExclusiveLock
    } as pg_sys::LOCKMODE;
    if let Some(relid) = lookup_relation(stmt.relation, lockmode) {
        for (table, row) in tables_to_set(relid, recurse, lockmode) {
            set_option(table, &row);
        }
    }
}

unsafe fn after_statement(new_partition: NewPartition) {
    let relid = match new_partition {
        // Postgres can run the statement on a copy of the parse tree. This name then has no
        // schema, and the search path can find another relation.
        NewPartition::Created(name) => lookup_created_relation(name),
        NewPartition::Attached(name) => lookup_relation(name, pg_sys::NoLock as _),
    };
    let Some(relid) = relid else {
        return;
    };
    // The statement holds `AccessExclusiveLock` on the new partition and on its partitions.
    for (table, row) in tables_to_set(relid, true, pg_sys::NoLock as _) {
        if PgSearchRelation::open(table).has_paradedb_index() {
            set_option(table, &row);
        }
    }
}

/// An explicit `on`, `off` or `auto` is the user's choice.
fn needs_option(table: &PgClassRow) -> bool {
    let has_storage =
        table.relkind == pg_sys::RELKIND_RELATION || table.relkind == pg_sys::RELKIND_MATVIEW;
    has_storage && table.owned_by_current_user() && !table.has_reloption(OPTION)
}

/// The tables that an index on `relid` covers and that need the option. The caller locks `relid`.
/// This function locks its partitions with `lockmode`.
unsafe fn tables_to_set(
    relid: pg_sys::Oid,
    recurse: bool,
    lockmode: pg_sys::LOCKMODE,
) -> Vec<(pg_sys::Oid, PgClassRow)> {
    let Some(root) = lookup_pg_class(relid) else {
        return Vec::new();
    };
    // `CREATE INDEX` fails for a table of another owner, so the hook must not wait on its lock.
    if !root.owned_by_current_user() {
        return Vec::new();
    }
    // A partitioned table has no storage options. Its leaf partitions hold the rows.
    let tables = if root.relkind != pg_sys::RELKIND_PARTITIONED_TABLE {
        vec![relid]
    } else if recurse {
        // `CREATE INDEX` locks the partitions in the same order.
        let partitions = pg_sys::find_all_inheritors(relid, lockmode, null_mut());
        PgList::<pg_sys::Oid>::from_pg(partitions)
            .iter_oid()
            .collect()
    } else {
        Vec::new()
    };
    tables
        .into_iter()
        .filter_map(|table| Some((table, lookup_pg_class(table).filter(needs_option)?)))
        .collect()
}

unsafe fn set_option(table: pg_sys::Oid, row: &PgClassRow) {
    let name = quote_qualified_identifier(&row.namespace, &row.name);
    let sql = format!("ALTER TABLE {name} SET ({OPTION} = on)");

    // `ATTACH PARTITION` accepts a table that this session still uses. `ALTER TABLE ... SET` on
    // that table fails.
    if PgSearchRelation::open(table).is_in_use() {
        ErrorReport::new(
            PgSqlErrorCode::ERRCODE_WARNING,
            format!("{OPTION} = on was not set for table {name} because this session uses it"),
            function_name!(),
        )
        .set_hint(format!("Run {sql} after this transaction."))
        .report(PgLogLevel::WARNING);
        return;
    }

    ErrorReport::new(
        PgSqlErrorCode::ERRCODE_SUCCESSFUL_COMPLETION,
        format!("setting {OPTION} = on for table {name}"),
        function_name!(),
    )
    .set_hint("Set paradedb.auto_set_vacuum_index_cleanup = off to leave table options unchanged.")
    .report(PgLogLevel::NOTICE);

    Spi::run(&sql).unwrap_or_else(|e| pgrx::error!("could not set {OPTION} for {name}: {e}"));
}
