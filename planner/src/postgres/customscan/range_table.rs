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
#![allow(
    clippy::missing_safety_doc,
    clippy::not_unsafe_ptr_arg_deref,
    unsafe_op_in_unsafe_fn
)]

use pgrx::pg_sys;

/// Check if an RTE represents a plain table (not a view, subquery, etc.)
/// Returns the relid if it's a plain relation (RELKIND_RELATION or RELKIND_MATVIEW).
pub fn get_plain_relation_relid(rte: *mut pg_sys::RangeTblEntry) -> Option<pg_sys::Oid> {
    if rte.is_null() {
        return None;
    }
    let rte = unsafe { &*rte };

    // Must be a plain relation RTE
    if rte.rtekind != pg_sys::RTEKind::RTE_RELATION {
        return None;
    }

    // An inheritance parent stands for itself plus its children, but its index
    // covers only its own rows. Scanning it would drop every child row.
    // `FROM ONLY parent` clears `inh` and stays eligible.
    if rte.inh {
        return None;
    }

    let relid = rte.relid;
    let relkind = unsafe { pg_sys::get_rel_relkind(relid) } as u8;

    // Only support regular tables and materialized views
    if relkind != pg_sys::RELKIND_RELATION && relkind != pg_sys::RELKIND_MATVIEW {
        return None;
    }

    Some(relid)
}

/// True for the parent of an inheritance tree that the query names without `ONLY`.
/// PostgreSQL reads such a table with one scan per table of the tree, and its index
/// holds only its own rows. The parser sets `inh` on every table named without `ONLY`,
/// so this also checks that the table has children. A partitioned table returns false.
pub unsafe fn is_inheritance_parent(rte: *mut pg_sys::RangeTblEntry) -> bool {
    !rte.is_null()
        && (*rte).rtekind == pg_sys::RTEKind::RTE_RELATION
        && (*rte).inh
        && pg_sys::get_rel_relkind((*rte).relid) as u8 == pg_sys::RELKIND_RELATION
        && pg_sys::has_subclass((*rte).relid)
}

/// If the given Bitmapset has exactly one member, return it.
pub unsafe fn bms_exactly_one_member(bms: *mut pg_sys::Bitmapset) -> Option<pg_sys::Index> {
    let mut members = bms_iter(bms);
    let first_member = members.next()?;
    if members.next().is_some() {
        // There is more than one member.
        None
    } else {
        // There is only one member.
        Some(first_member)
    }
}

/// Helper function to create an iterator over Bitmapset members
pub unsafe fn bms_iter(bms: *mut pg_sys::Bitmapset) -> impl Iterator<Item = pg_sys::Index> {
    let mut set_bit: i32 = -1;
    std::iter::from_fn(move || {
        set_bit = pg_sys::bms_next_member(bms, set_bit);
        if set_bit < 0 {
            None
        } else {
            Some(set_bit as pg_sys::Index)
        }
    })
}

/// Returns the partitioned table that `rel` is a partition of, at any depth, or `rel` itself if it
/// isn't a partition.
///
/// Partitions don't appear in the query's base relids or its jointree. Only the partitioned table
/// named in the query does, so checks against either one need that relation.
pub unsafe fn partitioned_root_rel(
    root: *mut pg_sys::PlannerInfo,
    rel: *mut pg_sys::RelOptInfo,
) -> *mut pg_sys::RelOptInfo {
    let mut parent_rti = 0;
    if !pg_sys::bms_get_singleton_member((*rel).top_parent_relids, &mut parent_rti) {
        return rel;
    }

    // Inheritance and UNION ALL children have a top parent too.
    let rte = pgrx::rt_fetch!(parent_rti as pg_sys::Index, (*(*root).parse).rtable).get();
    if (*rte).relkind as u8 != pg_sys::RELKIND_PARTITIONED_TABLE {
        return rel;
    }

    pg_sys::find_base_rel(root, parent_rti)
}

/// Get the RangeTblEntry for the given index from the given array.
///
/// Note that range tables are always 1-indexed, so the 0th element is wasted in the given array.
pub unsafe fn get_rte(
    rt_size: usize,
    rt: *mut *mut pg_sys::RangeTblEntry,
    index: pg_sys::Index,
) -> Option<*mut pg_sys::RangeTblEntry> {
    let index = index as usize;

    if index > rt_size {
        return None;
    }
    let ptr_to_nth_rte_ptr = rt.add(index);
    let nth_rte_ptr = *ptr_to_nth_rte_ptr;
    if nth_rte_ptr.is_null() {
        return None;
    }
    Some(nth_rte_ptr)
}

pub unsafe fn rte_is_partitioned(root: *mut pg_sys::PlannerInfo, rti: pg_sys::Index) -> bool {
    let rtable = (*(*root).parse).rtable;
    let rte = pgrx::rt_fetch!(rti, rtable).get();
    (*rte).relkind as u8 == pg_sys::RELKIND_PARTITIONED_TABLE
}

pub unsafe fn rte_is_parent(
    root: *mut pg_sys::PlannerInfo,
    parent: pg_sys::Index,
    child: pg_sys::Index,
) -> bool {
    if (*root).simple_rel_array.is_null() || child > (*root).simple_rel_array_size as pg_sys::Index
    {
        return false;
    }

    let parent_rel_info_ptr = *(*root).simple_rel_array.add(child as usize);
    if parent_rel_info_ptr.is_null() {
        return false;
    }

    let parent_rel_info = &*parent_rel_info_ptr;
    if parent_rel_info.all_partrels.is_null() {
        return false;
    }

    pg_sys::bms_is_member(parent as i32, parent_rel_info.all_partrels)
}
