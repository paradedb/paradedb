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
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::fmt::{Debug, Formatter};

use crate::gucs::{self, PlannerWarnings};
use crate::node_to_string;
use crate::postgres::customscan::CustomScan;
use crate::postgres::rel::PgSearchRelation;
use crate::query::SearchQueryInput;
use pgrx::{PgList, pg_sys};

pub struct Args {
    pub root: *mut pg_sys::PlannerInfo,
    pub rel: *mut pg_sys::RelOptInfo,
    pub best_path: *mut pg_sys::CustomPath,
    pub tlist: PgList<pg_sys::TargetEntry>,
    pub clauses: *mut pg_sys::List,
    pub custom_plans: *mut pg_sys::List,
}

impl Debug for Args {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Args")
            .field("root", &self.root)
            .field("rel", &self.rel)
            .field("best_path", &self.best_path)
            .field(
                "tlist",
                &self
                    .tlist
                    .iter_ptr()
                    .map(|te| unsafe { node_to_string(te.cast()) }.unwrap_or("<null>"))
                    .collect::<Vec<_>>(),
            )
            .field("clauses", &self.clauses)
            .field("custom_plans", &self.custom_plans)
            .finish()
    }
}

pub struct CustomScanBuilder<CS: CustomScan> {
    args: Args,

    custom_scan_node: pg_sys::CustomScan,
    custom_private: CS::PrivateData,
}

impl<CS: CustomScan> CustomScanBuilder<CS> {
    pub fn new(
        root: *mut pg_sys::PlannerInfo,
        rel: *mut pg_sys::RelOptInfo,
        best_path: *mut pg_sys::CustomPath,
        tlist: *mut pg_sys::List,
        clauses: *mut pg_sys::List,
        custom_plans: *mut pg_sys::List,
    ) -> Self {
        let scan = {
            let best_path = unsafe { &*best_path };
            let rel = unsafe { &*rel };
            pg_sys::CustomScan {
                flags: best_path.flags,
                custom_private: best_path.custom_private,
                custom_plans,
                methods: CS::custom_scan_methods(),
                scan: pg_sys::Scan {
                    plan: pg_sys::Plan {
                        type_: pg_sys::NodeTag::T_CustomScan,
                        targetlist: tlist,
                        startup_cost: best_path.path.startup_cost,
                        total_cost: best_path.path.total_cost,
                        plan_rows: best_path.path.rows,
                        parallel_aware: best_path.path.parallel_aware,
                        parallel_safe: best_path.path.parallel_safe,
                        ..Default::default()
                    },
                    scanrelid: rel.relid,
                },
                ..Default::default()
            }
        };

        let custom_private = CS::PrivateData::from(scan.custom_private);
        CustomScanBuilder {
            args: Args {
                root,
                rel,
                best_path,
                tlist: unsafe { PgList::from_pg(tlist) },
                clauses,
                custom_plans,
            },
            custom_scan_node: scan,
            custom_private,
        }
    }

    pub fn args(&self) -> &Args {
        &self.args
    }

    pub fn custom_private(&self) -> &CS::PrivateData {
        &self.custom_private
    }

    pub fn custom_private_mut(&mut self) -> &mut CS::PrivateData {
        &mut self.custom_private
    }

    ///
    /// Override the RTI of the relation to be scanned.
    ///
    /// NOTE: `scanrelid` is a misnomer: it is actually an RTI.
    ///
    pub fn set_scanrelid(&mut self, scanrelid: pg_sys::Index) {
        self.custom_scan_node.scan.scanrelid = scanrelid;
    }

    pub fn custom_plans(&self) -> *mut pg_sys::List {
        self.custom_scan_node.custom_plans
    }

    pub fn set_custom_plans(&mut self, custom_plans: *mut pg_sys::List) {
        self.custom_scan_node.custom_plans = custom_plans;
    }

    pub fn build(self) -> pg_sys::CustomScan {
        warn_uncovered_heap_filters::<CS>(&self.custom_private);
        let mut node = self.custom_scan_node;
        node.custom_private = self.custom_private.into();
        node
    }
}

/// One warning per heap relation, after the scan's queries are final.
fn warn_uncovered_heap_filters<CS: CustomScan>(private_data: &CS::PrivateData) {
    if gucs::planner_warnings() == PlannerWarnings::Off {
        return;
    }

    let mut heaprelids = Vec::new();
    CS::visit_plan_queries(private_data, &mut |heaprelid, _| {
        if !heaprelids.contains(&heaprelid) {
            heaprelids.push(heaprelid);
        }
    });
    for heaprelid in heaprelids {
        SearchQueryInput::warn_uncovered_heap_filters(
            || PgSearchRelation::open(heaprelid).name().to_string(),
            |collect| {
                CS::visit_plan_queries(private_data, &mut |oid, query| {
                    if oid == heaprelid {
                        collect(query);
                    }
                });
            },
        );
    }
}
