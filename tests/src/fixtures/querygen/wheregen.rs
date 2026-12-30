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

use std::fmt::{Debug, Display};

use proptest::prelude::*;

use crate::fixtures::querygen::Column;

#[derive(Clone, Debug)]
pub enum Expr {
    Atom {
        name: String,
        value: String,
        sql_type: String,
        is_indexed: bool,
    },
    All {
        table: String,
        key_col: String,
    },
    IsNull(String),
    IsNotNull(String),
    Not(Box<Expr>),
    And(Box<Expr>, Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
}

impl Expr {
    pub fn to_sql(&self, indexed_op: &str) -> String {
        match self {
            Expr::Atom { name, value, .. } => {
                if indexed_op == "@@@" && self.has_search_operator() {
                    format!("{name} === {value}")
                } else {
                    format!("{name} = {value}")
                }
            }
            Expr::All { table, key_col } => {
                if indexed_op == "@@@" {
                    format!("{table}.{key_col} @@@ pdb.all()")
                } else {
                    format!("{table}.{key_col} IS NOT NULL")
                }
            }
            Expr::IsNull(name) => {
                format!("{name} IS NULL")
            }
            Expr::IsNotNull(name) => {
                format!("{name} IS NOT NULL")
            }
            Expr::Not(e) => {
                format!("NOT ({})", e.to_sql(indexed_op))
            }
            Expr::And(l, r) => {
                format!("({}) AND ({})", l.to_sql(indexed_op), r.to_sql(indexed_op))
            }
            Expr::Or(l, r) => {
                format!("({}) OR ({})", l.to_sql(indexed_op), r.to_sql(indexed_op))
            }
        }
    }

    pub fn referenced_tables(&self) -> std::collections::BTreeSet<String> {
        let mut tables = std::collections::BTreeSet::new();
        self.collect_tables(&mut tables);
        tables
    }

    fn collect_tables(&self, tables: &mut std::collections::BTreeSet<String>) {
        match self {
            Expr::Atom { name, .. } | Expr::IsNull(name) | Expr::IsNotNull(name) => {
                if let Some((tbl, _)) = name.split_once('.') {
                    tables.insert(tbl.to_string());
                }
            }
            Expr::All { table, .. } => {
                tables.insert(table.clone());
            }
            Expr::Not(e) => e.collect_tables(tables),
            Expr::And(l, r) | Expr::Or(l, r) => {
                l.collect_tables(tables);
                r.collect_tables(tables);
            }
        }
    }

    /// Check if this expression contains at least one ParadeDB search operator.
    pub fn has_search_operator(&self) -> bool {
        match self {
            Expr::Atom {
                is_indexed,
                sql_type,
                ..
            } => {
                *is_indexed
                    && matches!(
                        sql_type.as_str(),
                        "TEXT" | "VARCHAR" | "TEXT[]" | "VARCHAR[]"
                    )
            }
            Expr::All { .. } => true,
            Expr::IsNull(_) | Expr::IsNotNull(_) => false,
            Expr::Not(e) => e.has_search_operator(),
            Expr::And(l, r) | Expr::Or(l, r) => l.has_search_operator() || r.has_search_operator(),
        }
    }

    /// Check if this expression contains an OR where the operands reference different tables.
    pub fn has_cross_table_or(&self) -> bool {
        match self {
            Expr::Atom { .. } | Expr::All { .. } | Expr::IsNull(_) | Expr::IsNotNull(_) => false,
            Expr::Not(e) => e.has_cross_table_or(),
            Expr::And(l, r) => l.has_cross_table_or() || r.has_cross_table_or(),
            Expr::Or(l, r) => {
                let l_tables = l.referenced_tables();
                let r_tables = r.referenced_tables();
                l_tables != r_tables || l.has_cross_table_or() || r.has_cross_table_or()
            }
        }
    }

    /// Check if this expression contains a null-testing predicate (`IS NULL` or `IS NOT NULL`).
    pub fn has_null_predicate(&self) -> bool {
        match self {
            Expr::Atom { .. } | Expr::All { .. } => false,
            Expr::IsNull(_) | Expr::IsNotNull(_) => true,
            Expr::Not(e) => e.has_null_predicate(),
            Expr::And(l, r) | Expr::Or(l, r) => l.has_null_predicate() || r.has_null_predicate(),
        }
    }

    /// Whether PostgreSQL's `eval_const_expressions` (`negate_clause` in `clauses.c`)
    /// followed by `find_nonnullable_rels_walker` (`initsplan.c`) concludes that a
    /// single-table `WHERE` expression forces its relation to be non-nullable (enabling
    /// `reduce_outer_joins` to reduce `FULL JOIN` to `LEFT JOIN`).
    ///
    /// Before `reduce_outer_joins` runs, PostgreSQL's `negate_clause` pushes `NOT` down
    /// into Negation Normal Form (flipping `AND` <-> `OR`, `IS NULL` <-> `IS NOT NULL`,
    /// and cancelling `NOT (NOT x)`). Strict operators (`=`, `<>`, `===`, `@@@`) return
    /// `NULL` on `NULL` inputs regardless of negation (`NOT(NULL)` is still `NULL`), so
    /// they always mark their relation non-nullable. After NNF normalization, `IS NOT NULL`
    /// marks its relation non-nullable, `IS NULL` does not, `AND` takes the union (`||`),
    /// and `OR` takes the intersection (`&&`).
    pub fn forces_nonnullable(&self) -> bool {
        self.forces_nonnullable_inner(false)
    }

    fn forces_nonnullable_inner(&self, negated: bool) -> bool {
        match self {
            Expr::Atom { .. } | Expr::All { .. } => true,
            Expr::IsNotNull(_) => !negated,
            Expr::IsNull(_) => negated,
            Expr::Not(e) => e.forces_nonnullable_inner(!negated),
            Expr::And(l, r) => {
                if negated {
                    // De Morgan: NOT (l AND r) => (NOT l) OR (NOT r)
                    l.forces_nonnullable_inner(true) && r.forces_nonnullable_inner(true)
                } else {
                    l.forces_nonnullable_inner(false) || r.forces_nonnullable_inner(false)
                }
            }
            Expr::Or(l, r) => {
                if negated {
                    // De Morgan: NOT (l OR r) => (NOT l) AND (NOT r)
                    l.forces_nonnullable_inner(true) || r.forces_nonnullable_inner(true)
                } else {
                    l.forces_nonnullable_inner(false) && r.forces_nonnullable_inner(false)
                }
            }
        }
    }

    /// True when every leaf is an indexed search `Atom` (`===`) combined with `AND` / `OR` (no
    /// `NOT`, `IS NULL`, `IS NOT NULL`, or `pdb.all()`), guaranteeing a non-constant BM25 score
    /// in `ScanMode::Standard`.
    pub fn is_positive_indexed_search(&self) -> bool {
        match self {
            Expr::Atom { is_indexed, .. } => *is_indexed && self.has_search_operator(),
            Expr::And(l, r) | Expr::Or(l, r) => {
                l.is_positive_indexed_search() && r.is_positive_indexed_search()
            }
            _ => false,
        }
    }

    /// Upper bound on the planner's score estimate for a positive search predicate or a
    /// scalar filter pushed into the same index query.
    pub fn rank_join_score_bound(&self) -> usize {
        match self {
            Expr::Atom {
                is_indexed: true, ..
            }
            | Expr::IsNotNull(_) => 1,
            Expr::And(l, r) => l.rank_join_score_bound() + r.rank_join_score_bound(),
            Expr::Or(l, r) => l.rank_join_score_bound().max(r.rank_join_score_bound()),
            _ => 0,
        }
    }

    /// True when every leaf is an indexed search `Atom` (`===`) combined only with `OR`, so that
    /// when combined across tables in a disjunctive `WHERE`, the resulting tag filter is a pure
    /// `OR` of non-constant-score tag columns eligible for `with_elided_disjunctive_tags`.
    pub fn is_pure_or_indexed_search(&self) -> bool {
        match self {
            Expr::Atom { is_indexed, .. } => *is_indexed && self.has_search_operator(),
            Expr::Or(l, r) => l.is_pure_or_indexed_search() && r.is_pure_or_indexed_search(),
            _ => false,
        }
    }

    /// True when a row matches `self` only if it matches an `Atom` on `column`. With `=`, that
    /// `Atom` makes `column` a constant, and PostgreSQL removes a constant from an `ORDER BY`.
    pub fn requires_atom_on(&self, column: &str) -> bool {
        match self {
            Expr::Atom { name, .. } => name == column,
            Expr::And(l, r) => l.requires_atom_on(column) || r.requires_atom_on(column),
            _ => false,
        }
    }

    /// The indexed `Atom`s, as `table.column`, that every row matching `self` must match.
    pub fn required_indexed_atoms(&self) -> Vec<&str> {
        match self {
            Expr::Atom {
                name,
                is_indexed: true,
                ..
            } => vec![name.as_str()],
            Expr::And(l, r) => {
                let mut atoms = l.required_indexed_atoms();
                atoms.extend(r.required_indexed_atoms());
                atoms
            }
            _ => vec![],
        }
    }

    /// True when `self.to_sql(" = ")` lowers to a constant-score pushdown restriction accepted by
    /// `SearchQueryInput::is_pushdown_filter` (`=`, `IS NOT NULL`, or an `AND` of those on
    /// indexed literal/fast-field columns).
    pub fn is_pushdown_filter_shape(&self) -> bool {
        match self {
            Expr::Atom { is_indexed, .. } => *is_indexed,
            Expr::IsNotNull(_) | Expr::All { .. } => true,
            Expr::And(l, r) => l.is_pushdown_filter_shape() && r.is_pushdown_filter_shape(),
            _ => false,
        }
    }
}

/// Shape of positive indexed search predicates (no `NOT`, `IS NULL`, `IS NOT NULL`, or
/// `pdb.all()`) for generators that need non-constant BM25 scores across multiple joined tables
/// without relying on `arb_wheres` avoiding negation and null tests simultaneously on every table.
#[derive(Clone, Copy, Debug)]
pub enum PositiveWhereShape {
    /// 1..=3 indexed search atoms combined only with `OR` (`is_pure_or_indexed_search`).
    PureOr,
    /// 1..=2 `PureOr` clauses combined with `AND` (`is_positive_indexed_search`), keeping
    /// `must_sum <= 2` so multi-way BM25 score joins stay within `RankJoinRule`'s Gate 2
    /// score-balance threshold.
    AndOr,
}

/// Generate positive indexed search predicates (`===`) matching `shape`.
pub fn arb_positive_wheres<S: AsRef<str>>(
    tables: Vec<S>,
    columns: &[Column],
    shape: PositiveWhereShape,
) -> impl Strategy<Value = Expr> + use<S> {
    let tables = tables
        .into_iter()
        .map(|t| t.as_ref().to_owned())
        .collect::<Vec<_>>();
    let search_columns: Vec<_> = columns
        .iter()
        .filter(|c| {
            c.is_whereable
                && c.is_indexed
                && matches!(c.sql_type, "TEXT" | "VARCHAR" | "TEXT[]" | "VARCHAR[]")
        })
        .map(|c| {
            (
                c.name.to_owned(),
                c.sample_value.to_owned(),
                c.sql_type.to_owned(),
            )
        })
        .collect();
    assert!(
        !search_columns.is_empty(),
        "arb_positive_wheres requires at least one indexed whereable text column"
    );

    let atom = (
        proptest::sample::select(tables),
        proptest::sample::select(search_columns),
    )
        .prop_map(|(table, (col, val, sql_type))| Expr::Atom {
            name: format!("{table}.{col}"),
            value: val,
            sql_type,
            is_indexed: true,
        });

    let pure_or = proptest::collection::vec(atom, 1..=3).prop_map(|atoms| {
        atoms
            .into_iter()
            .reduce(|acc, next| Expr::Or(Box::new(acc), Box::new(next)))
            .expect("vec has at least 1 atom")
    });

    match shape {
        PositiveWhereShape::PureOr => pure_or.boxed(),
        PositiveWhereShape::AndOr => proptest::collection::vec(pure_or, 1..=2)
            .prop_map(|clauses| {
                clauses
                    .into_iter()
                    .reduce(|acc, next| Expr::And(Box::new(acc), Box::new(next)))
                    .expect("vec has at least 1 clause")
            })
            .boxed(),
    }
}

// `tables` is a named generic rather than `impl AsRef<str>` so the return type can use precise
// capturing: the strategy copies `columns` into owned data, and `use<S>` keeps it from capturing
// the `columns` lifetime, which edition 2024 would otherwise pull into the opaque type.
pub fn arb_wheres<S: AsRef<str>>(
    tables: Vec<S>,
    columns: &[Column],
) -> impl Strategy<Value = Expr> + use<S> {
    let tables = tables
        .into_iter()
        .map(|t| t.as_ref().to_owned())
        .collect::<Vec<_>>();
    let key_col = columns
        .iter()
        .find(|c| c.is_primary_key)
        .map(|c| c.name.to_owned())
        .unwrap_or_else(|| "id".to_string());
    let primary_table = tables[0].clone();
    let where_columns = columns
        .iter()
        .filter(|c| c.is_whereable)
        .map(|c| {
            (
                c.name.to_owned(),
                c.sample_value.to_owned(),
                c.sql_type.to_owned(),
                c.is_indexed,
                c.is_primary_key,
            )
        })
        .collect::<Vec<_>>();

    // leaves: atomic predicate. select a table and column.
    let atom = (
        proptest::sample::select(tables),
        proptest::sample::select(where_columns),
        prop_oneof![
            4 => Just(0),
            1 => Just(1),
            1 => Just(2),
        ],
    )
        .prop_map(
            move |(table, (col, val, sql_type, is_indexed, is_primary_key), kind)| {
                let name = format!("{table}.{col}");
                // Primary key columns are NOT NULL, so IS NULL is constant FALSE and IS NOT NULL is constant TRUE.
                // Inside an OR branch, `(search_op) OR (pk IS NOT NULL)` simplifies to TRUE, causing PostgreSQL
                // to strip the WHERE clause entirely during constant-folding. Only generate null tests for nullable columns.
                match kind {
                    1 if !is_primary_key => Expr::IsNull(name),
                    2 if !is_primary_key => Expr::IsNotNull(name),
                    _ => Expr::Atom {
                        name,
                        value: val,
                        sql_type,
                        is_indexed,
                    },
                }
            },
        );

    // inner nodes, wrapped so every expression is guaranteed to have at least one search operator
    atom.prop_recursive(
        5, // target depth
        8, // target total size
        3, // expected size of each node
        |child| {
            prop_oneof![
                child.clone().prop_map(|c| Expr::Not(Box::new(c.clone()))),
                (child.clone(), child.clone())
                    .prop_map(|(l, r)| Expr::And(Box::new(l), Box::new(r))),
                (child.clone(), child.clone())
                    .prop_map(|(l, r)| Expr::Or(Box::new(l), Box::new(r))),
            ]
        },
    )
    .prop_map(move |expr| {
        if !expr.has_search_operator() {
            Expr::And(
                Box::new(expr),
                Box::new(Expr::All {
                    table: primary_table.clone(),
                    key_col: key_col.clone(),
                }),
            )
        } else {
            expr
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::querygen::Column;

    #[test]
    fn test_null_test_sql() {
        let is_null = Expr::IsNull("products.color".to_string());
        assert_eq!(is_null.to_sql(" = "), "products.color IS NULL");
        assert_eq!(is_null.to_sql("@@@"), "products.color IS NULL");

        let is_not_null = Expr::IsNotNull("orders.quantity".to_string());
        assert_eq!(is_not_null.to_sql(" = "), "orders.quantity IS NOT NULL");
        assert_eq!(is_not_null.to_sql("@@@"), "orders.quantity IS NOT NULL");

        let combined = Expr::And(Box::new(is_null), Box::new(is_not_null));
        assert_eq!(
            combined.to_sql(" = "),
            "(products.color IS NULL) AND (orders.quantity IS NOT NULL)"
        );

        let tables = combined.referenced_tables();
        assert!(tables.contains("products"));
        assert!(tables.contains("orders"));
    }

    #[test]
    fn test_all_sql() {
        let all = Expr::All {
            table: "users".to_string(),
            key_col: "id".to_string(),
        };
        assert_eq!(all.to_sql(" = "), "users.id IS NOT NULL");
        assert_eq!(all.to_sql("@@@"), "users.id @@@ pdb.all()");
        assert!(all.has_search_operator());

        let is_null = Expr::IsNull("products.color".to_string());
        assert!(!is_null.has_search_operator());

        let combined = Expr::And(Box::new(is_null), Box::new(all));
        assert!(combined.has_search_operator());
    }

    #[test]
    fn test_has_null_predicate() {
        let atom = Expr::Atom {
            name: "users.name".to_string(),
            value: "'alice'".to_string(),
            sql_type: "TEXT".to_string(),
            is_indexed: false,
        };
        let all = Expr::All {
            table: "users".to_string(),
            key_col: "id".to_string(),
        };
        assert!(!atom.has_null_predicate());
        assert!(!all.has_null_predicate());

        let is_null = Expr::IsNull("products.color".to_string());
        let is_not_null = Expr::IsNotNull("orders.id".to_string());
        assert!(is_null.has_null_predicate());
        assert!(is_not_null.has_null_predicate());

        let not_is_not_null = Expr::Not(Box::new(is_not_null.clone()));
        assert!(not_is_not_null.has_null_predicate());

        let and_expr = Expr::And(Box::new(atom), Box::new(not_is_not_null));
        assert!(and_expr.has_null_predicate());
    }

    #[test]
    fn test_forces_nonnullable() {
        let atom = Expr::Atom {
            name: "users.name".to_string(),
            value: "'bob'".to_string(),
            sql_type: "TEXT".to_string(),
            is_indexed: true,
        };
        let is_null = Expr::IsNull("users.name".to_string());
        let is_not_null = Expr::IsNotNull("users.name".to_string());

        assert!(atom.forces_nonnullable());
        assert!(Expr::Not(Box::new(atom.clone())).forces_nonnullable());
        assert!(!is_null.forces_nonnullable());
        assert!(Expr::Not(Box::new(is_null.clone())).forces_nonnullable());
        assert!(is_not_null.forces_nonnullable());
        assert!(!Expr::Not(Box::new(is_not_null.clone())).forces_nonnullable());

        // (users.name === 'bob') OR (users.name IS NULL) does not reject NULLs
        let or_with_is_null = Expr::Or(Box::new(atom.clone()), Box::new(is_null.clone()));
        assert!(!or_with_is_null.forces_nonnullable());

        // De Morgan: NOT ((users.name === 'bob') OR (users.name IS NOT NULL))
        // becomes (NOT (users.name === 'bob')) AND (users.name IS NULL), which IS strict
        let not_or_with_is_not_null = Expr::Not(Box::new(Expr::Or(
            Box::new(atom.clone()),
            Box::new(is_not_null),
        )));
        assert!(not_or_with_is_not_null.forces_nonnullable());

        // De Morgan: NOT ((users.name === 'bob') AND (users.name IS NOT NULL))
        // becomes (NOT (users.name === 'bob')) OR (users.name IS NULL), which is NOT strict
        let not_and_with_is_not_null = Expr::Not(Box::new(Expr::And(
            Box::new(atom),
            Box::new(Expr::IsNotNull("users.name".to_string())),
        )));
        assert!(!not_and_with_is_not_null.forces_nonnullable());
    }

    proptest! {
        #[test]
        fn test_arb_wheres_generates_null_checks(
            expr in arb_wheres(vec!["users", "products"], &[
                Column::new("color", "VARCHAR", "'blue'").whereable(true),
                Column::new("quantity", "INTEGER", "4").whereable(true),
                Column::new("active", "BOOLEAN", "true").whereable(true),
            ])
        ) {
            let sql_pg = expr.to_sql(" = ");
            let sql_bm25 = expr.to_sql("@@@");
            assert!(!sql_pg.is_empty());
            assert!(!sql_bm25.is_empty());
            assert!(expr.has_search_operator());
            assert!(sql_bm25.contains("@@@") || sql_bm25.contains("==="));
            assert!(!sql_bm25.contains("pdb.term"));
        }
    }
}
