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

use crate::query::proximity::ProximityClause;
use pgrx::{extension_sql, pg_extern};

pub use pdb::*;

#[pgrx::pg_schema]
pub mod pdb {
    use crate::api::Regex;
    use crate::query::pdb_query::pdb;
    use crate::query::proximity::{ProximityClause, ProximityDistance};
    use macros::builder_fn;
    use pgrx::{VariadicArray, default, pg_extern};

    #[pg_extern(immutable, parallel_safe)]
    pub fn prox_term(term: String) -> ProximityClause {
        ProximityClause::Term(term)
    }

    #[pg_extern(immutable, parallel_safe, requires = [ProximityClause])]
    pub fn prox_regex(regex: String, max_expansions: default!(i32, 50)) -> ProximityClause {
        let max_expansions: usize = max_expansions
            .try_into()
            .ok()
            .filter(|&max_expansions| max_expansions >= 1)
            .expect("max_expansions should be between 1 and u32::MAX");
        ProximityClause::Regex {
            pattern: Regex::new(&regex).unwrap_or_else(|e| panic!("{e}")),
            max_expansions,
        }
    }

    #[pg_extern(immutable, parallel_safe)]
    pub fn prox_array(clauses: VariadicArray<ProximityClause>) -> ProximityClause {
        ProximityClause::Clauses(clauses.into_iter().flatten().collect())
    }

    #[pg_extern(immutable, parallel_safe)]
    pub fn prox_clause(
        left: ProximityClause,
        distance: i32,
        right: ProximityClause,
    ) -> ProximityClause {
        ProximityClause::Proximity {
            left: Box::new(left),
            distance: ProximityDistance::AnyOrder(
                distance
                    .try_into()
                    .expect("distance should be between zero and u32::MAX"),
            ),
            right: Box::new(right),
        }
    }

    #[pg_extern(immutable, parallel_safe)]
    pub fn prox_clause_in_order(
        left: ProximityClause,
        distance: i32,
        right: ProximityClause,
    ) -> ProximityClause {
        ProximityClause::Proximity {
            left: Box::new(left),
            distance: ProximityDistance::InOrder(
                distance
                    .try_into()
                    .expect("distance should be between zero and u32::MAX"),
            ),
            right: Box::new(right),
        }
    }

    /// The matches of `include` that no match of `exclude` overlaps or comes close to. A `NULL`
    /// distance only rejects an overlapping exclusion on that side; `n` also rejects one with up
    /// to `n` tokens between it and the match. Non-strict so that a `NULL` distance is accepted,
    /// but a `NULL` clause still gives `NULL`.
    #[pg_extern(immutable, parallel_safe)]
    pub fn prox_not(
        include: Option<ProximityClause>,
        exclude: Option<ProximityClause>,
        pre_distance: default!(Option<i32>, "NULL"),
        post_distance: default!(Option<i32>, "NULL"),
    ) -> Option<ProximityClause> {
        let (include, exclude) = (include?, exclude?);
        if include.is_incomplete() || exclude.is_incomplete() {
            panic!("prox_not requires complete include and exclude proximity clauses");
        }
        let distance = |distance: Option<i32>, name: &str| {
            distance.map(|distance| {
                u32::try_from(distance)
                    .unwrap_or_else(|_| panic!("{name} should be NULL or at least 0"))
            })
        };
        Some(ProximityClause::Not {
            include: Box::new(include),
            exclude: Box::new(exclude),
            pre_distance: distance(pre_distance, "pre_distance"),
            post_distance: distance(post_distance, "post_distance"),
        })
    }

    #[builder_fn]
    #[pg_extern(immutable, parallel_safe, name = "proximity")]
    pub fn proximity(prox: crate::query::proximity::ProximityClause) -> pdb::Query {
        if !crate::query::proximity::ProximityClause::is_query(&prox) {
            panic!("prox must be a complete ProximityClause");
        }
        pdb::Query::Proximity { clause: prox }
    }

    #[builder_fn]
    #[pg_extern(immutable, parallel_safe, name = "proximity")]
    pub fn proximity_pair(
        left: crate::query::proximity::ProximityClause,
        distance: i32,
        right: crate::query::proximity::ProximityClause,
    ) -> pdb::Query {
        let distance: u32 = distance
            .try_into()
            .expect("distance should not be out of bounds `[0..]`");
        pdb::Query::Proximity {
            clause: crate::query::proximity::ProximityClause::Proximity {
                left: Box::new(left),
                distance: ProximityDistance::AnyOrder(distance),
                right: Box::new(right),
            },
        }
    }

    #[builder_fn]
    #[pg_extern(immutable, parallel_safe, name = "proximity_in_order")]
    pub fn proximity_in_order(
        left: crate::query::proximity::ProximityClause,
        distance: i32,
        right: crate::query::proximity::ProximityClause,
    ) -> pdb::Query {
        let distance: u32 = distance
            .try_into()
            .expect("distance should not be out of bounds `[0..]`");
        pdb::Query::Proximity {
            clause: crate::query::proximity::ProximityClause::Proximity {
                left: Box::new(left),
                distance: ProximityDistance::InOrder(distance),
                right: Box::new(right),
            },
        }
    }
}

#[pg_extern(schema = "pdb", immutable, parallel_safe)]
pub fn text_to_prox_clause(t: String) -> ProximityClause {
    ProximityClause::Term(t)
}

#[pg_extern(schema = "pdb", immutable, parallel_safe)]
pub fn text_array_to_prox_clause(t: Vec<String>) -> ProximityClause {
    ProximityClause::Clauses(t.into_iter().map(text_to_prox_clause).collect())
}

extension_sql!(
    r#"
        CREATE CAST (text AS pdb.proximityclause) WITH FUNCTION pdb.text_to_prox_clause AS IMPLICIT;
        CREATE CAST (text[] AS pdb.proximityclause) WITH FUNCTION pdb.text_array_to_prox_clause AS IMPLICIT;
    "#,
    name = "proximity_clause_casts",
    requires = [text_to_prox_clause, text_array_to_prox_clause]
);
