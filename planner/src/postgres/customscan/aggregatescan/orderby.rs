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

use crate::api::SortDirection;
use crate::customscan::builders::custom_path::{CustomPathBuilder, pathkey_direction};
use crate::customscan::{CreateUpperPathsHookArgs, CustomScan};
use crate::nodecast;
use crate::postgres::customscan::aggregatescan::GroupByClause;
use crate::postgres::customscan::collation_semantics::{CollationOperation, collation_supports};
use crate::postgres::utils::relabel_preserves_order;
use pgrx::{PgList, pg_sys};

/// A single leading `GROUP BY` level whose Tantivy `TermsAggregation` is sorted
/// by `_key` to satisfy `root->sort_pathkeys`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PushedGroupOrder {
    pub field_name: String,
    pub direction: SortDirection,
}

#[derive(Default, Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct OrderByClause {
    /// The `root->sort_pathkeys` entries pushed down to Tantivy's
    /// `TermsAggregation` and declared on `CustomPath.path.pathkeys`.
    ///
    /// Aligned 1-to-1 with `pushed_orders` and the leading prefix of
    /// `GroupByClause::grouping_columns`, so the declared path order and the
    /// executed bucket order agree by construction (#6616).
    #[serde(skip)]
    pushed_pathkeys: Vec<*mut pg_sys::PathKey>,
    pushed_orders: Vec<PushedGroupOrder>,
    has_orderby: bool,
}

impl OrderByClause {
    /// Creates an `OrderByClause` indicating there is an `ORDER BY` clause that
    /// cannot be pushed down to Tantivy's `TermsAggregation` key ordering
    /// (e.g., `ORDER BY` on aggregates, an unsafe collation, or a key order that
    /// does not match the leading grouping columns).
    pub fn unpushable() -> Self {
        Self {
            pushed_pathkeys: Vec::new(),
            pushed_orders: Vec::new(),
            has_orderby: true,
        }
    }

    pub fn has_orderby(&self) -> bool {
        self.has_orderby
    }

    pub fn has_pushed_orders(&self) -> bool {
        !self.pushed_orders.is_empty()
    }

    pub fn pushed_orders(&self) -> &[PushedGroupOrder] {
        &self.pushed_orders
    }

    pub fn add_to_custom_path<CS: CustomScan<Args = CreateUpperPathsHookArgs>>(
        &self,
        mut builder: CustomPathBuilder<CS>,
    ) -> CustomPathBuilder<CS> {
        for &pathkey in &self.pushed_pathkeys {
            builder = builder.add_path_key(pathkey);
        }

        builder
    }

    /// Match `root->sort_pathkeys` directly against the leading grouping columns
    /// of `groupby`.
    ///
    /// Unlike `root->query_pathkeys` (which holds `group_pathkeys` for a grouped
    /// query, plus aggregate-internal sort keys past `num_groupby_pathkeys` on
    /// PG 16+), `root->sort_pathkeys` represents only the query's `ORDER BY`.
    /// Matching all of `root->sort_pathkeys` against a prefix of `groupby`'s
    /// sortable columns ensures Tantivy only sorts and declares pathkeys that
    /// directly satisfy the query's `ORDER BY` (#6616).
    pub fn from_groupby(args: &CreateUpperPathsHookArgs, groupby: &GroupByClause) -> Self {
        let parse = args.root().parse;
        let has_orderby = unsafe { !parse.is_null() && !(*parse).sortClause.is_null() };
        if !has_orderby {
            return Self::default();
        }

        let sort_pathkeys =
            unsafe { PgList::<pg_sys::PathKey>::from_pg(args.root().sort_pathkeys) };
        if sort_pathkeys.is_empty() {
            // Every sort key was proven redundant (e.g. `ORDER BY 'const'`).
            return Self {
                pushed_pathkeys: Vec::new(),
                pushed_orders: Vec::new(),
                has_orderby,
            };
        }

        let group_count = groupby.grouping_columns().len();
        if group_count == 0 || sort_pathkeys.len() > group_count {
            return Self::unpushable();
        }

        let mut pushed_pathkeys = Vec::with_capacity(sort_pathkeys.len());
        let mut pushed_orders = Vec::with_capacity(sort_pathkeys.len());

        for (sort_pk, (column, group_pk)) in
            sort_pathkeys.iter_ptr().zip(groupby.sortable_columns())
        {
            let Some(group_pk) = group_pk else {
                return Self::unpushable();
            };
            if !unsafe { sort_pathkey_matches_group_pathkey(sort_pk, group_pk) } {
                return Self::unpushable();
            }
            let direction = pathkey_direction(sort_pk);
            pushed_pathkeys.push(sort_pk);
            pushed_orders.push(PushedGroupOrder {
                field_name: column.field_name.clone(),
                direction,
            });
        }

        Self {
            pushed_pathkeys,
            pushed_orders,
            has_orderby,
        }
    }
}

/// Returns true when `sort_pk` (from `root->sort_pathkeys`) orders the same
/// equivalence class and btree opfamily as `group_pk` (from
/// `args.group_by_pathkeys()`), is non-volatile, and has a byte-orderable
/// collation.
unsafe fn sort_pathkey_matches_group_pathkey(
    sort_pk: *mut pg_sys::PathKey,
    group_pk: *mut pg_sys::PathKey,
) -> bool {
    if sort_pk.is_null() || group_pk.is_null() {
        return false;
    }
    let sort_ec = (*sort_pk).pk_eclass;
    let group_ec = (*group_pk).pk_eclass;
    if sort_ec.is_null() || group_ec.is_null() {
        return false;
    }
    if (*sort_ec).ec_has_volatile {
        return false;
    }
    if sort_ec != group_ec || (*sort_pk).pk_opfamily != (*group_pk).pk_opfamily {
        return false;
    }
    // Tantivy sorts the buckets by the indexed column, so it can't sort by a cast that changes
    // the order of its values (`GROUP BY n::oid ORDER BY n::oid`).
    let members = PgList::<pg_sys::EquivalenceMember>::from_pg((*group_ec).ec_members);
    if members.iter_ptr().any(|member| {
        nodecast!(RelabelType, (*member).em_expr).is_some_and(|r| !relabel_preserves_order(r))
    }) {
        return false;
    }
    collation_supports((*sort_ec).ec_collation, CollationOperation::Ordering)
}
