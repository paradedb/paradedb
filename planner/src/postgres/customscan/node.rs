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

use crate::nodecast;
use crate::postgres::customscan::basescan::projections::snippet::{
    snippet_funcoids, snippet_positions_funcoids, snippets_funcoids,
};
use crate::postgres::customscan::collation_semantics::{CollationOperation, collation_supports};
use crate::postgres::customscan::{explain_score_funcoid, score_funcoids};
use crate::postgres::node::NodeExt;
use pgrx::{PgList, pg_sys};

pub trait CustomScanNodeExt: NodeExt {
    fn contains_score(self) -> bool {
        self.any(|node| {
            unsafe { nodecast!(FuncExpr, node) }
                .is_some_and(|expr| score_funcoids().contains(&unsafe { (*expr).funcid }))
        })
    }

    fn contains_snippet(self) -> bool {
        let funcoids = [
            snippet_funcoids(),
            snippets_funcoids(),
            snippet_positions_funcoids(),
        ]
        .concat();
        self.any(|node| {
            unsafe { nodecast!(FuncExpr, node) }
                .is_some_and(|expr| funcoids.contains(&unsafe { (*expr).funcid }))
        })
    }

    fn contains_score_for_relation(
        self,
        score_funcoids: [pg_sys::Oid; 2],
        rti: pg_sys::Index,
    ) -> bool {
        self.any(|node| {
            if let Some(funcexpr) = unsafe { nodecast!(FuncExpr, node) }
                && score_funcoids.contains(&unsafe { (*funcexpr).funcid })
            {
                let args = unsafe { PgList::<pg_sys::Node>::from_pg((*funcexpr).args) };
                assert!(args.len() == 1, "score function must have 1 argument");
                return unsafe { nodecast!(Var, args.get_ptr(0).unwrap()) }
                    .is_some_and(|var| unsafe { (*var).varno } == rti as i32);
            }
            false
        })
    }

    fn contains_explain_score_for_relation(self, rti: pg_sys::Index) -> bool {
        self.contains_score_for_relation([explain_score_funcoid(); 2], rti)
    }

    fn maybe_needs_const_projections(self) -> bool {
        let score_funcoids = score_funcoids();
        let explain_score_funcoid = explain_score_funcoid();
        let snippet_funcoids = snippet_funcoids();
        let snippet_positions_funcoids = snippet_positions_funcoids();
        self.any(|node| {
            unsafe { nodecast!(FuncExpr, node) }.is_some_and(|expr| {
                let funcid = unsafe { (*expr).funcid };
                score_funcoids.contains(&funcid)
                    || funcid == explain_score_funcoid
                    || snippet_funcoids.contains(&funcid)
                    || snippet_positions_funcoids.contains(&funcid)
            })
        })
    }

    fn has_unsupported_collation(self) -> bool {
        self.any(|node| {
            let Some(op_expr) = (unsafe { nodecast!(OpExpr, node) }) else {
                return false;
            };
            let op_expr = unsafe { &*op_expr };
            let collid = op_expr.inputcollid;
            if collid == pg_sys::Oid::INVALID {
                return false;
            }
            let op_name_ptr = unsafe { pg_sys::get_opname(op_expr.opno) };
            (!op_name_ptr.is_null())
                .then(|| {
                    unsafe { std::ffi::CStr::from_ptr(op_name_ptr) }
                        .to_str()
                        .ok()
                })
                .flatten()
                .and_then(|op_str| match op_str {
                    "=" | "<>" | "!=" => Some(CollationOperation::Equality),
                    "<" | "<=" | ">" | ">=" => Some(CollationOperation::Ordering),
                    _ => None,
                })
                .is_some_and(|op_type| !unsafe { collation_supports(collid, op_type) })
        })
    }
}

impl<T: NodeExt> CustomScanNodeExt for T {}
