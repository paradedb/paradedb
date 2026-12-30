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

use crate::index::remote;
use crate::postgres::catalog::{OidExt, PgClassRow, is_paradedb_am_name};
use crate::postgres::options::S3OptionsGuard;
use crate::postgres::rel::PgSearchRelation;
use crate::postgres::utils::pg_search_extension_installed;
use common::gucs;
use pgrx::pg_sys::panic::ErrorReport;
use pgrx::spi::quote_qualified_identifier;
use pgrx::{
    PgBox, PgList, PgLogLevel, PgMemoryContexts, PgSqlErrorCode, function_name, pg_guard, pg_sys,
};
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
    Created {
        namespace: pg_sys::Oid,
        relname: *const c_char,
    },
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
    // The hook writes schemas into the statement and reads its names again after the statement.
    // `standard_ProcessUtility` copies a read-only tree anyway, so the hook makes that copy.
    let (pstmt, read_only_tree) = if read_only_tree && may_change((*pstmt).utilityStmt) {
        (pg_sys::copyObjectImpl(pstmt.cast()).cast::<pg_sys::PlannedStmt>(), false)
    } else {
        (pstmt, read_only_tree)
    };
    let top_level = context == pg_sys::ProcessUtilityContext::PROCESS_UTILITY_TOPLEVEL;
    let new_partition = before_statement((*pstmt).utilityStmt, top_level);
    let (allowed, profile_index) = s3_ddl((*pstmt).utilityStmt);
    let _s3_guard = S3OptionsGuard::new(allowed);

    if let Some(prev_hook) = PREV_PROCESS_UTILITY_HOOK {
        prev_hook(pstmt, query_string, read_only_tree, context, params, query_env, dest, qc);
    } else {
        pg_sys::standard_ProcessUtility(pstmt, query_string, read_only_tree, context, params, query_env, dest, qc);
    }

    if let Some(oid) = profile_index {
        remote::validate_index(&PgSearchRelation::open(oid)).unwrap_or_else(|e| panic!("{e:#}"));
    }
    if let Some(new_partition) = new_partition {
        after_statement(new_partition);
    }
}

unsafe fn s3_ddl(statement: *mut pg_sys::Node) -> (bool, Option<pg_sys::Oid>) {
    if statement.is_null() {
        return (false, None);
    }
    match (*statement).type_ {
        pg_sys::NodeTag::T_IndexStmt | pg_sys::NodeTag::T_CreateStmt => {
            return (pg_sys::superuser(), None);
        }
        pg_sys::NodeTag::T_AlterTableStmt => {}
        _ => return (false, None),
    }
    let stmt = &*statement.cast::<pg_sys::AlterTableStmt>();
    let mut options_only = true;
    let mut changing_s3 = false;
    for cmd in PgList::<pg_sys::AlterTableCmd>::from_pg(stmt.cmds).iter_ptr() {
        if !matches!(
            (*cmd).subtype,
            pg_sys::AlterTableType::AT_SetRelOptions | pg_sys::AlterTableType::AT_ResetRelOptions
        ) {
            options_only = false;
            continue;
        }
        changing_s3 |= PgList::<pg_sys::DefElem>::from_pg((*cmd).def.cast())
            .iter_ptr()
            .any(|opt| {
                [c"s3_profile", c"s3_min_segment_size"].contains(&CStr::from_ptr((*opt).defname))
            });
    }
    // SET and RESET revalidate the entire options list, including unchanged values.
    if !changing_s3 {
        return (options_only || pg_sys::superuser(), None);
    }
    let Some(oid) = resolve_relation(stmt.relation, pg_sys::AccessShareLock as _) else {
        return (false, None);
    };
    qualify(stmt.relation, oid);
    let index = PgSearchRelation::open(oid);
    if !(*index.rd_rel).relam.is_paradedb_am() {
        return (false, None);
    }
    if !pg_sys::superuser() {
        pgrx::error!("changing S3 settings requires a superuser");
    }
    remote::defer_profile_change(&index);
    (true, Some(oid))
}

unsafe fn may_change(stmt: *const pg_sys::Node) -> bool {
    !stmt.is_null()
        && matches!(
            (*stmt).type_,
            pg_sys::NodeTag::T_IndexStmt | pg_sys::NodeTag::T_AlterTableStmt
        )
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
            if stmt.partbound.is_null() || !enabled() {
                return None;
            }
            // An event trigger can change `search_path` before Postgres reads it. So the hook
            // reads it once, here, and later acts only on a table that is new in this schema.
            let namespace = pg_sys::RangeVarGetCreationNamespace(stmt.relation);
            let relname = (*stmt.relation).relname;
            relation_in(namespace, relname)
                .is_none()
                .then_some(NewPartition::Created { namespace, relname })
        }
        pg_sys::NodeTag::T_AlterTableStmt => {
            let stmt = &*stmt.cast::<pg_sys::AlterTableStmt>();
            if stmt.objtype != pg_sys::ObjectType::OBJECT_TABLE {
                return None;
            }
            let cmd = PgList::<pg_sys::AlterTableCmd>::from_pg(stmt.cmds)
                .iter_ptr()
                .find(|&cmd| (*cmd).subtype == pg_sys::AlterTableType::AT_AttachPartition)?;
            if !enabled() {
                return None;
            }
            // `ALTER TABLE IF EXISTS` does nothing when the parent does not exist, and the
            // statement fails when the partition does not exist.
            let parent = resolve_relation(stmt.relation, pg_sys::NoLock as _)?;
            let partition = (*(*cmd).def.cast::<pg_sys::PartitionCmd>()).name;
            let relid = resolve_relation(partition, pg_sys::NoLock as _)?;
            qualify(stmt.relation, parent);
            qualify(partition, relid);
            Some(NewPartition::Attached(partition))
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

    // Most tables have the option already, and those statements must not take a stronger lock.
    // A change that commits after this unlocked check can only leave a table without the option.
    let Some(relid) = resolve_relation(stmt.relation, pg_sys::NoLock as _) else {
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
    if let Some(relid) = resolve_relation(stmt.relation, lockmode) {
        qualify(stmt.relation, relid);
        for (table, row) in tables_to_set(relid, recurse, lockmode) {
            set_option(table, &row);
        }
    }
}

unsafe fn after_statement(new_partition: NewPartition) {
    let relid = match new_partition {
        NewPartition::Created { namespace, relname } => relation_in(namespace, relname),
        NewPartition::Attached(name) => resolve_relation(name, pg_sys::NoLock as _),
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
    let Some(root) = PgClassRow::lookup(relid) else {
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
        .filter_map(|table| Some((table, PgClassRow::lookup(table).filter(needs_option)?)))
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

    run_subcommand(&sql);
}

/// Runs `sql` as a part of the user's statement, as `CREATE TABLE` runs the statements for a
/// `SERIAL` column. No event trigger fires for it, so a trigger can't change the rest of the
/// statement. Utility hooks such as Citus still see it, with `sql` as the query text.
unsafe fn run_subcommand(sql: &str) {
    let sql = PgMemoryContexts::CurrentMemoryContext.pstrdup(sql);
    let parsed = PgList::<pg_sys::RawStmt>::from_pg(pg_sys::raw_parser(
        sql,
        pg_sys::RawParseMode::RAW_PARSE_DEFAULT,
    ));
    let raw = parsed.get_ptr(0).expect("the statement should parse");
    let mut wrapper = PgBox::<pg_sys::PlannedStmt>::alloc_node(pg_sys::NodeTag::T_PlannedStmt);
    wrapper.commandType = pg_sys::CmdType::CMD_UTILITY;
    wrapper.canSetTag = false;
    wrapper.utilityStmt = (*raw).stmt;
    wrapper.stmt_location = (*raw).stmt_location;
    wrapper.stmt_len = (*raw).stmt_len;
    pg_sys::ProcessUtility(
        wrapper.into_pg(),
        sql,
        false,
        pg_sys::ProcessUtilityContext::PROCESS_UTILITY_SUBCOMMAND,
        null_mut(),
        null_mut(),
        pg_sys::None_Receiver,
        null_mut(),
    );
    pg_sys::CommandCounterIncrement();
}

/// The relation that `relation` names, locked with `lockmode`. It checks no privilege, so a
/// caller that passes a lock mode checks the owner first.
unsafe fn resolve_relation(
    relation: *const pg_sys::RangeVar,
    lockmode: pg_sys::LOCKMODE,
) -> Option<pg_sys::Oid> {
    let relid = pg_sys::RangeVarGetRelidExtended(
        relation,
        lockmode,
        pg_sys::RVROption::RVR_MISSING_OK,
        None,
        null_mut(),
    );
    (relid != pg_sys::InvalidOid).then_some(relid)
}

/// Writes the schema of `relid` into `relation`. Postgres then finds the table that the hook found,
/// also when an event trigger changes `search_path` in between.
unsafe fn qualify(relation: *mut pg_sys::RangeVar, relid: pg_sys::Oid) {
    if (*relation).schemaname.is_null() {
        (*relation).schemaname = pg_sys::get_namespace_name(pg_sys::get_rel_namespace(relid));
    }
}

unsafe fn relation_in(namespace: pg_sys::Oid, relname: *const c_char) -> Option<pg_sys::Oid> {
    let relid = pg_sys::get_relname_relid(relname, namespace);
    (relid != pg_sys::InvalidOid).then_some(relid)
}

/// True when `CREATE INDEX IF NOT EXISTS` on the table `relid` finds the name taken and builds
/// nothing. Postgres looks in the schema of the table.
unsafe fn create_index_is_noop(stmt: &pg_sys::IndexStmt, relid: pg_sys::Oid) -> bool {
    stmt.if_not_exists
        && !stmt.idxname.is_null()
        && relation_in(pg_sys::get_rel_namespace(relid), stmt.idxname).is_some()
}
