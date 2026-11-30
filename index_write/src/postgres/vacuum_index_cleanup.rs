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

//! VACUUM skips `ambulkdelete` and the heap pass after it when fewer than 2% of the heap pages
//! have dead items, unless the table has `vacuum_index_cleanup = on`. The skipped pages cannot
//! become all-visible. This hook sets the option for a table that gets a ParadeDB index.

use crate::postgres::rel::PgSearchRelation;
use crate::postgres::utils::pg_search_extension_installed;
use common::gucs;
use pgrx::pg_sys::panic::ErrorReport;
use pgrx::{PgList, PgLogLevel, PgSqlErrorCode, function_name, pg_guard, pg_sys};
use std::ffi::{CStr, CString, c_char};
use std::ptr::null_mut;

const OPTION: &CStr = c"vacuum_index_cleanup";
const ACCESS_METHODS: [&CStr; 2] = [c"paradedb", c"bm25"];

static mut PREV_PROCESS_UTILITY_HOOK: pg_sys::ProcessUtility_hook_type = None;

pub fn register() {
    unsafe {
        PREV_PROCESS_UTILITY_HOOK = pg_sys::ProcessUtility_hook;
        pg_sys::ProcessUtility_hook = Some(process_utility_hook);
    }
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
    let new_partitions = before_statement((*pstmt).utilityStmt, top_level);

    if let Some(prev_hook) = PREV_PROCESS_UTILITY_HOOK {
        prev_hook(pstmt, query_string, read_only_tree, context, params, query_env, dest, qc);
    } else {
        pg_sys::standard_ProcessUtility(pstmt, query_string, read_only_tree, context, params, query_env, dest, qc);
    }

    for partition in new_partitions {
        let relid = lookup(partition, pg_sys::NoLock as _);
        if relid != pg_sys::InvalidOid {
            set_option(relid, true, has_paradedb_index);
        }
    }
}

/// Sets the option before `CREATE INDEX` runs. Returns the partitions that the statement adds.
/// Those get their indexes while the statement runs, so the caller handles them after it.
unsafe fn before_statement(stmt: *mut pg_sys::Node, top_level: bool) -> Vec<*mut pg_sys::RangeVar> {
    let mut new_partitions = Vec::new();
    if stmt.is_null() {
        return new_partitions;
    }
    match (*stmt).type_ {
        pg_sys::NodeTag::T_IndexStmt if enabled() => {
            let stmt = &*stmt.cast::<pg_sys::IndexStmt>();
            // `CREATE INDEX CONCURRENTLY` fails in a transaction block and in a function.
            if !stmt.concurrent || (top_level && !pg_sys::IsTransactionBlock()) {
                before_create_index(stmt);
            }
        }
        pg_sys::NodeTag::T_CreateStmt => {
            let stmt = &*stmt.cast::<pg_sys::CreateStmt>();
            if !stmt.partbound.is_null() && enabled() && !table_exists(stmt) {
                new_partitions.push(stmt.relation);
            }
        }
        pg_sys::NodeTag::T_AlterTableStmt => {
            let stmt = &*stmt.cast::<pg_sys::AlterTableStmt>();
            new_partitions.extend(
                PgList::<pg_sys::AlterTableCmd>::from_pg(stmt.cmds)
                    .iter_ptr()
                    .filter(|&cmd| (*cmd).subtype == pg_sys::AlterTableType::AT_AttachPartition)
                    .map(|cmd| (*(*cmd).def.cast::<pg_sys::PartitionCmd>()).name),
            );
            if !new_partitions.is_empty() && !enabled() {
                new_partitions.clear();
            }
        }
        _ => {}
    }
    new_partitions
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

unsafe fn before_create_index(stmt: &pg_sys::IndexStmt) {
    if stmt.relation.is_null() || !is_paradedb_am(stmt.accessMethod) {
        return;
    }
    let recurse = (*stmt.relation).inh;

    // Most tables have the option already. Those statements must not wait for the lock below.
    let relid = lookup(stmt.relation, pg_sys::NoLock as _);
    if relid == pg_sys::InvalidOid
        || index_exists(stmt, relid)
        || tables_to_set(relid, recurse).is_empty()
    {
        return;
    }

    // `ALTER TABLE` needs this lock, and `CREATE INDEX` takes `ShareLock` next. In the opposite
    // order, two sessions that build an index on the same table deadlock.
    let relid = lookup(stmt.relation, pg_sys::ShareUpdateExclusiveLock as _);
    if relid != pg_sys::InvalidOid {
        set_option(relid, recurse, |_| true);
    }
}

/// `OidExt::is_paradedb_am` keeps the OIDs for the life of the backend. This hook also runs for
/// the indexes that `CREATE EXTENSION` creates, so it compares names and leaves that cache empty.
unsafe fn is_paradedb_am(name: *const c_char) -> bool {
    !name.is_null() && ACCESS_METHODS.contains(&CStr::from_ptr(name))
}

unsafe fn lookup(relation: *const pg_sys::RangeVar, lockmode: pg_sys::LOCKMODE) -> pg_sys::Oid {
    pg_sys::RangeVarGetRelidExtended(
        relation,
        lockmode,
        pg_sys::RVROption::RVR_MISSING_OK,
        None,
        null_mut(),
    )
}

/// True when `CREATE TABLE IF NOT EXISTS` finds the name taken and creates nothing.
unsafe fn table_exists(stmt: &pg_sys::CreateStmt) -> bool {
    stmt.if_not_exists && lookup(stmt.relation, pg_sys::NoLock as _) != pg_sys::InvalidOid
}

/// True when `CREATE INDEX IF NOT EXISTS` finds the name taken and builds nothing.
unsafe fn index_exists(stmt: &pg_sys::IndexStmt, relid: pg_sys::Oid) -> bool {
    stmt.if_not_exists
        && !stmt.idxname.is_null()
        && pg_sys::get_relname_relid(stmt.idxname, pg_sys::get_rel_namespace(relid))
            != pg_sys::InvalidOid
}

struct Table {
    relkind: u8,
    owned: bool,
    /// An explicit `on`, `off` or `auto` is the user's choice.
    has_option: bool,
    /// Schema-qualified and quoted, in the database encoding.
    name: CString,
}

impl Table {
    /// `None` when another session dropped the relation.
    unsafe fn lookup(relid: pg_sys::Oid) -> Option<Self> {
        let cache = pg_sys::SysCacheIdentifier::RELOID as i32;
        let tuple = pg_sys::SearchSysCache1(cache, relid.into());
        if tuple.is_null() {
            return None;
        }
        let class = &*pgrx::GETSTRUCT!(tuple)
            .get()
            .cast::<pg_sys::FormData_pg_class>();

        let mut is_null = false;
        let reloptions = pg_sys::SysCacheGetAttr(
            cache,
            tuple,
            pg_sys::Anum_pg_class_reloptions as _,
            &mut is_null,
        );
        let has_option = !is_null
            && PgList::<pg_sys::DefElem>::from_pg(pg_sys::untransformRelOptions(reloptions))
                .iter_ptr()
                .any(|option| CStr::from_ptr((*option).defname) == OPTION);

        let schema = pg_sys::get_namespace_name(class.relnamespace);
        let table = (!schema.is_null()).then(|| Self {
            relkind: class.relkind as u8,
            owned: pg_sys::has_privs_of_role(pg_sys::GetUserId(), class.relowner),
            has_option,
            name: CStr::from_ptr(pg_sys::quote_qualified_identifier(
                schema,
                class.relname.data.as_ptr(),
            ))
            .to_owned(),
        });
        pg_sys::ReleaseSysCache(tuple);
        table
    }

    fn needs_option(&self) -> bool {
        let has_storage =
            self.relkind == pg_sys::RELKIND_RELATION || self.relkind == pg_sys::RELKIND_MATVIEW;
        has_storage && self.owned && !self.has_option
    }
}

/// The tables that an index on `relid` covers and that need the option. Takes no lock.
unsafe fn tables_to_set(relid: pg_sys::Oid, recurse: bool) -> Vec<pg_sys::Oid> {
    let Some(root) = Table::lookup(relid) else {
        return Vec::new();
    };
    // `CREATE INDEX` fails for a table of another owner, so the hook must not wait on its lock.
    if !root.owned {
        return Vec::new();
    }
    // A partitioned table has no storage options. Its leaf partitions hold the rows.
    let tables = if root.relkind != pg_sys::RELKIND_PARTITIONED_TABLE {
        vec![relid]
    } else if recurse {
        let partitions = pg_sys::find_all_inheritors(relid, pg_sys::NoLock as _, null_mut());
        PgList::<pg_sys::Oid>::from_pg(partitions)
            .iter_oid()
            .collect()
    } else {
        Vec::new()
    };
    tables
        .into_iter()
        .filter(|&table| Table::lookup(table).is_some_and(|table| table.needs_option()))
        .collect()
}

unsafe fn set_option(relid: pg_sys::Oid, recurse: bool, wanted: impl Fn(pg_sys::Oid) -> bool) {
    for table in tables_to_set(relid, recurse) {
        pg_sys::LockRelationOid(table, pg_sys::ShareUpdateExclusiveLock as _);
        // Another session can change or drop the table before the lock is granted.
        let needs_option = Table::lookup(table).filter(Table::needs_option);
        if let Some(found) = needs_option.filter(|_| wanted(table)) {
            alter_table(&found.name);
        }
    }
}

fn has_paradedb_index(relid: pg_sys::Oid) -> bool {
    PgSearchRelation::open(relid)
        .indices(pg_sys::AccessShareLock as _)
        .any(|index| unsafe { is_paradedb_am(pg_sys::get_am_name((*index.rd_rel).relam)) })
}

unsafe fn alter_table(name: &CStr) {
    ErrorReport::new(
        PgSqlErrorCode::ERRCODE_SUCCESSFUL_COMPLETION,
        format!(
            "setting vacuum_index_cleanup = on for table {}",
            name.to_string_lossy()
        ),
        function_name!(),
    )
    .set_hint("Set paradedb.auto_set_vacuum_index_cleanup = off to leave table options unchanged.")
    .report(PgLogLevel::NOTICE);

    // `name` is not always valid UTF-8, so the statement is built from bytes.
    let sql = [
        b"ALTER TABLE ".as_slice(),
        name.to_bytes(),
        b" SET (vacuum_index_cleanup = on)",
    ]
    .concat();
    let sql = CString::new(sql).expect("a quoted identifier should have no NUL byte");
    if pg_sys::SPI_connect() != pg_sys::SPI_OK_CONNECT as i32
        || pg_sys::SPI_execute(sql.as_ptr(), false, 0) != pg_sys::SPI_OK_UTILITY as i32
    {
        pgrx::error!(
            "could not set vacuum_index_cleanup for table {}",
            name.to_string_lossy()
        );
    }
    pg_sys::SPI_finish();
}
