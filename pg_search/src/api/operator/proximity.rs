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

//! The proximity operators `##` and `##>`.

use crate::query::proximity::{ProximityClause, ProximityDistance};
use pgrx::{extension_sql, pg_extern};

#[pg_extern(schema = "pdb", immutable, parallel_safe)]
fn lhs_prox(left: ProximityClause, distance: i32) -> ProximityClause {
    ProximityClause::Proximity {
        left: Box::new(left),
        distance: ProximityDistance::AnyOrder(
            distance
                .try_into()
                .expect("distance should not be out of bounds `[0..]`"),
        ),
        right: Box::new(ProximityClause::Uninitialized),
    }
}

#[pg_extern(schema = "pdb", immutable, parallel_safe)]
fn rhs_prox(left: ProximityClause, right: ProximityClause) -> ProximityClause {
    match left {
        ProximityClause::Proximity {
            left,
            distance: distance @ ProximityDistance::AnyOrder(_),
            right: original_right,
        } if matches!(original_right.as_ref(), ProximityClause::Uninitialized) => {
            ProximityClause::Proximity {
                left,
                distance,
                right: Box::new(right),
            }
        }
        _ => panic!(
            "left hand side of `##` must be a `<token-expression> ## <distance>`, see https://www.paradedb.com/docs/documentation/full-text/proximity"
        ),
    }
}

#[pg_extern(schema = "pdb", immutable, parallel_safe)]
fn lhs_prox_in_order(left: ProximityClause, distance: i32) -> ProximityClause {
    ProximityClause::Proximity {
        left: Box::new(left),
        distance: ProximityDistance::InOrder(
            distance
                .try_into()
                .expect("distance should not be out of bounds `[0..]`"),
        ),
        right: Box::new(ProximityClause::Uninitialized),
    }
}

#[pg_extern(schema = "pdb", immutable, parallel_safe)]
fn rhs_prox_in_order(left: ProximityClause, right: ProximityClause) -> ProximityClause {
    match left {
        ProximityClause::Proximity {
            left,
            distance: distance @ ProximityDistance::InOrder(_),
            right: original_right,
        } if matches!(original_right.as_ref(), ProximityClause::Uninitialized) => {
            ProximityClause::Proximity {
                left,
                distance,
                right: Box::new(right),
            }
        }
        _ => panic!(
            "left hand side of `##>` must be a `<token-expression> ##> <distance>`, see https://www.paradedb.com/docs/documentation/full-text/proximity"
        ),
    }
}

extension_sql!(
    r#"
        CREATE OPERATOR pg_catalog.## (PROCEDURE = pdb.lhs_prox, LEFTARG = pdb.proximityclause, RIGHTARG = integer);
        CREATE OPERATOR pg_catalog.## (PROCEDURE = pdb.rhs_prox, LEFTARG = pdb.proximityclause, RIGHTARG = pdb.proximityclause);
        CREATE OPERATOR pg_catalog.##> (PROCEDURE = pdb.lhs_prox_in_order, LEFTARG = pdb.proximityclause, RIGHTARG = integer);
        CREATE OPERATOR pg_catalog.##> (PROCEDURE = pdb.rhs_prox_in_order, LEFTARG = pdb.proximityclause, RIGHTARG = pdb.proximityclause);
    "#,
    name = "proximity_operators",
    requires = [lhs_prox, rhs_prox, lhs_prox_in_order, rhs_prox_in_order]
);
