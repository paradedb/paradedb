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

use proptest::prelude::*;
use std::collections::HashSet;
use std::fmt::Debug;

/// Represents an item in the SELECT list
#[derive(Clone, Debug, PartialEq)]
pub enum SelectItem {
    Column(String),
    Aggregate(String),
}

/// Represents a GROUP BY expression with an explicit target list
#[derive(Clone, Debug)]
pub struct GroupByExpr {
    pub group_by_columns: Vec<String>,
    pub target_list: Vec<SelectItem>,
    pub having: Option<String>,
}

impl GroupByExpr {
    pub fn to_sql(&self) -> String {
        if self.group_by_columns.is_empty() {
            if let Some(ref having) = self.having {
                format!("HAVING {}", having)
            } else {
                String::new()
            }
        } else {
            let mut result = format!("GROUP BY {}", self.group_by_columns.join(", "));
            if let Some(ref having) = self.having {
                result.push_str(&format!(" HAVING {}", having));
            }
            result
        }
    }

    pub fn to_select_list(&self) -> String {
        self.target_list
            .iter()
            .map(|item| match item {
                SelectItem::Column(col) => col.clone(),
                SelectItem::Aggregate(agg) => agg.clone(),
            })
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// Generate an optional HAVING clause ~30% of the time when aggregates are available.
/// The HAVING clause references an aggregate already in the SELECT list.
fn arb_having(aggregates: Vec<String>) -> impl Strategy<Value = Option<String>> {
    if aggregates.is_empty() {
        Just(None).boxed()
    } else {
        // ~30% chance of generating a HAVING clause
        proptest::bool::weighted(0.3)
            .prop_flat_map(move |include_having| {
                if include_having {
                    let aggs = aggregates.clone();
                    proptest::sample::select(aggs)
                        .prop_map(|agg| {
                            // COUNT(*) always returns a non-negative integer
                            if agg == "COUNT(*)" {
                                Some(format!("{} > 0", agg))
                            } else {
                                // SUM, AVG, MIN, MAX can return NULL for empty groups,
                                // so use IS NOT NULL as a safe HAVING predicate
                                Some(format!("{} IS NOT NULL", agg))
                            }
                        })
                        .boxed()
                } else {
                    Just(None).boxed()
                }
            })
            .boxed()
    }
}

/// Generate arbitrary GROUP BY expressions with random target list ordering
pub fn arb_group_by(
    columns: Vec<impl AsRef<str>>,
    aggregates: Vec<impl AsRef<str>>,
) -> impl Strategy<Value = GroupByExpr> {
    let columns = columns
        .into_iter()
        .map(|c| c.as_ref().to_string())
        .collect::<Vec<_>>();
    let aggregates = aggregates
        .into_iter()
        .map(|a| a.as_ref().to_string())
        .collect::<Vec<_>>();

    // Generate 0-3 grouping columns from the available columns
    proptest::sample::subsequence(columns, 0..3).prop_flat_map(move |selected_columns| {
        // Generate 0-3 aggregates from the available aggregates
        let max_aggregates = std::cmp::min(aggregates.len(), 3);
        let agg_range = if selected_columns.is_empty() {
            // No GROUP BY - need at least one aggregate
            1..=max_aggregates
        } else {
            // GROUP BY - can have 0 to max_aggregates
            0..=max_aggregates
        };

        proptest::sample::subsequence(aggregates.clone(), agg_range).prop_flat_map(
            move |selected_aggregates| {
                if selected_columns.is_empty() {
                    // No GROUP BY - just aggregates
                    let target_list: Vec<SelectItem> = selected_aggregates
                        .iter()
                        .map(|agg| SelectItem::Aggregate(agg.clone()))
                        .collect();

                    // Optionally generate HAVING ~30% of the time when aggregates exist
                    let having_aggs: Vec<String> = target_list
                        .iter()
                        .filter_map(|item| match item {
                            SelectItem::Aggregate(agg) => Some(agg.clone()),
                            _ => None,
                        })
                        .collect();
                    let target_list_clone = target_list.clone();

                    arb_having(having_aggs)
                        .prop_map(move |having| GroupByExpr {
                            group_by_columns: vec![],
                            target_list: target_list_clone.clone(),
                            having,
                        })
                        .boxed()
                } else {
                    // GROUP BY - aggregates and columns.
                    // Choose a subset of columns for grouping
                    let aggregates_clone = selected_aggregates.clone();
                    // Create select items for columns and aggregates
                    let mut select_items = Vec::new();

                    // Add all selected columns as SelectItem::Column
                    for col in &selected_columns {
                        select_items.push(SelectItem::Column(col.clone()));
                    }

                    // Add all aggregates as SelectItem::Aggregate
                    for agg in &aggregates_clone {
                        select_items.push(SelectItem::Aggregate(agg.clone()));
                    }

                    let selected_columns_clone = selected_columns.clone();

                    // Collect aggregate strings for HAVING generation
                    let having_aggs: Vec<String> = select_items
                        .iter()
                        .filter_map(|item| match item {
                            SelectItem::Aggregate(agg) => Some(agg.clone()),
                            _ => None,
                        })
                        .collect();

                    // Generate a random permutation of the target list
                    (Just(select_items).prop_shuffle(), arb_having(having_aggs))
                        .prop_map(move |(permuted_target_list, having)| GroupByExpr {
                            group_by_columns: selected_columns_clone.clone(),
                            target_list: permuted_target_list,
                            having,
                        })
                        .boxed()
                }
            },
        )
    })
}

/// Whether an aggregate produces an exact integer result (safe to format via `::text`,
/// `jsonb_build_object`, `to_timestamp`, `bytea`, etc. without floating-point representation
/// differences between Tantivy and PostgreSQL).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AggExactness {
    ExactInt,
    ApproximateOrDecimal,
}

/// A GROUP BY / aggregate query with arbitrary SQL projection wrappers, compound expressions,
/// and optional ungrouped upper-plan shapes (`DISTINCT`, window functions over aggregates).
#[derive(Clone, Debug)]
pub struct ProjectedGroupBy {
    pub distinct: bool,
    pub group_by_columns: Vec<String>,
    pub select_items: Vec<String>,
    pub having: Option<String>,
}

impl ProjectedGroupBy {
    pub fn select_keyword(&self) -> &'static str {
        if self.distinct {
            "SELECT DISTINCT"
        } else {
            "SELECT"
        }
    }

    pub fn to_select_list(&self) -> String {
        self.select_items.join(", ")
    }

    pub fn to_sql(&self) -> String {
        if self.group_by_columns.is_empty() {
            if let Some(ref having) = self.having {
                format!("HAVING {having}")
            } else {
                String::new()
            }
        } else {
            let mut result = format!("GROUP BY {}", self.group_by_columns.join(", "));
            if let Some(ref having) = self.having {
                result.push_str(&format!(" HAVING {having}"));
            }
            result
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum ExactAggWrapper {
    Raw,
    TextArray,
    BigIntArray,
    JsonbObject,
    Timestamptz,
    Bytea,
    CoalesceZero,
    RawAndTextArray,
}

impl ExactAggWrapper {
    fn apply(self, agg: &str, out: &mut Vec<String>) {
        match self {
            Self::Raw => out.push(agg.to_string()),
            Self::TextArray => out.push(format!("ARRAY[({agg})::text]")),
            Self::BigIntArray => out.push(format!("ARRAY[({agg})::bigint]")),
            Self::JsonbObject => out.push(format!("jsonb_build_object('v', {agg})")),
            Self::Timestamptz => out.push(format!(
                "to_timestamp(COALESCE(({agg})::double precision, 0))"
            )),
            Self::Bytea => out.push(format!(
                "convert_to(COALESCE(({agg})::text, 'null'), 'UTF8')"
            )),
            Self::CoalesceZero => out.push(format!("COALESCE({agg}, 0)")),
            Self::RawAndTextArray => {
                out.push(agg.to_string());
                out.push(format!("ARRAY[({agg})::text]"));
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum ApproxAggWrapper {
    Raw,
    CoalesceZero,
}

impl ApproxAggWrapper {
    fn apply(self, agg: &str, out: &mut Vec<String>) {
        match self {
            Self::Raw => out.push(agg.to_string()),
            Self::CoalesceZero => out.push(format!("COALESCE({agg}, 0)")),
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum GroupColWrapper {
    Raw,
    TextArray,
    CoalesceText,
    RawAndTextArray,
}

impl GroupColWrapper {
    fn apply(self, col: &str, out: &mut Vec<String>) {
        match self {
            Self::Raw => out.push(col.to_string()),
            Self::TextArray => out.push(format!("ARRAY[({col})::text]")),
            Self::CoalesceText => out.push(format!("COALESCE(({col})::text, '<null>')")),
            Self::RawAndTextArray => {
                out.push(col.to_string());
                out.push(format!("ARRAY[({col})::text]"));
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum ExtraTargetItem {
    None,
    Constant,
    MultiAggSum,
    MultiAggArray,
    MixedGroupAndAgg,
}

#[derive(Clone, Copy, Debug)]
enum UngroupedUpperShape {
    Plain,
    Distinct,
    WindowOverAgg,
    DistinctAndWindow,
}

fn arb_exact_agg_wrapper() -> impl Strategy<Value = ExactAggWrapper> {
    prop_oneof![
        4 => Just(ExactAggWrapper::Raw),
        2 => Just(ExactAggWrapper::TextArray),
        1 => Just(ExactAggWrapper::BigIntArray),
        1 => Just(ExactAggWrapper::JsonbObject),
        1 => Just(ExactAggWrapper::Timestamptz),
        1 => Just(ExactAggWrapper::Bytea),
        1 => Just(ExactAggWrapper::CoalesceZero),
        1 => Just(ExactAggWrapper::RawAndTextArray),
    ]
}

fn arb_approx_agg_wrapper() -> impl Strategy<Value = ApproxAggWrapper> {
    prop_oneof![
        3 => Just(ApproxAggWrapper::Raw),
        1 => Just(ApproxAggWrapper::CoalesceZero),
    ]
}

fn arb_group_col_wrapper() -> impl Strategy<Value = GroupColWrapper> {
    prop_oneof![
        4 => Just(GroupColWrapper::Raw),
        1 => Just(GroupColWrapper::TextArray),
        1 => Just(GroupColWrapper::CoalesceText),
        1 => Just(GroupColWrapper::RawAndTextArray),
    ]
}

fn arb_extra_target_item(has_groups: bool) -> impl Strategy<Value = ExtraTargetItem> {
    if has_groups {
        prop_oneof![
            5 => Just(ExtraTargetItem::None),
            1 => Just(ExtraTargetItem::Constant),
            1 => Just(ExtraTargetItem::MultiAggSum),
            1 => Just(ExtraTargetItem::MultiAggArray),
            2 => Just(ExtraTargetItem::MixedGroupAndAgg),
        ]
        .boxed()
    } else {
        prop_oneof![
            5 => Just(ExtraTargetItem::None),
            1 => Just(ExtraTargetItem::Constant),
            1 => Just(ExtraTargetItem::MultiAggSum),
            1 => Just(ExtraTargetItem::MultiAggArray),
        ]
        .boxed()
    }
}

fn arb_ungrouped_upper_shape() -> impl Strategy<Value = UngroupedUpperShape> {
    prop_oneof![
        3 => Just(UngroupedUpperShape::Plain),
        1 => Just(UngroupedUpperShape::Distinct),
        1 => Just(UngroupedUpperShape::WindowOverAgg),
        1 => Just(UngroupedUpperShape::DistinctAndWindow),
    ]
}

/// Generate arbitrary GROUP BY / aggregate queries whose target lists exercise native
/// PostgreSQL projection (`ExecProject`) over `custom_scan_tlist`: non-primitive wrapped
/// return types (`text[]`, `int8[]`, `jsonb`, `timestamptz`, `bytea`), deduplicated
/// aggregates and grouping keys, multi-aggregate and mixed group+aggregate expressions,
/// constants, and ungrouped upper-node shapes (`DISTINCT` and window functions over
/// aggregates).
pub fn arb_projected_group_by(
    columns: Vec<impl AsRef<str>>,
    aggregates: Vec<(impl AsRef<str>, AggExactness)>,
    compound_agg_column: impl AsRef<str>,
) -> impl Strategy<Value = ProjectedGroupBy> {
    let exact_aggs: HashSet<String> = aggregates
        .iter()
        .filter(|(_, exactness)| *exactness == AggExactness::ExactInt)
        .map(|(expr, _)| expr.as_ref().to_string())
        .collect();
    let agg_names: Vec<String> = aggregates
        .into_iter()
        .map(|(expr, _)| expr.as_ref().to_string())
        .collect();
    let compound_agg_column = compound_agg_column.as_ref().to_string();

    arb_group_by(columns, agg_names).prop_flat_map(move |base| {
        let item_count = base.target_list.len();
        let has_groups = !base.group_by_columns.is_empty();
        let exact_aggs = exact_aggs.clone();
        let compound_agg_column = compound_agg_column.clone();

        let item_strategies = (
            proptest::collection::vec(arb_exact_agg_wrapper(), item_count),
            proptest::collection::vec(arb_approx_agg_wrapper(), item_count),
            proptest::collection::vec(arb_group_col_wrapper(), item_count),
            arb_extra_target_item(has_groups),
            if has_groups {
                Just(UngroupedUpperShape::Plain).boxed()
            } else {
                arb_ungrouped_upper_shape().boxed()
            },
        );

        item_strategies.prop_map(
            move |(exact_wrappers, approx_wrappers, col_wrappers, extra, upper_shape)| {
                let mut select_items = Vec::new();

                for (idx, item) in base.target_list.iter().enumerate() {
                    match item {
                        SelectItem::Column(col) => {
                            col_wrappers[idx].apply(col, &mut select_items);
                        }
                        SelectItem::Aggregate(agg) => {
                            if exact_aggs.contains(agg) {
                                exact_wrappers[idx].apply(agg, &mut select_items);
                            } else {
                                approx_wrappers[idx].apply(agg, &mut select_items);
                            }
                        }
                    }
                }

                match extra {
                    ExtraTargetItem::None => {}
                    ExtraTargetItem::Constant => {
                        select_items.push("'const_label'::text".to_string());
                    }
                    ExtraTargetItem::MultiAggSum => {
                        select_items.push(format!(
                            "COUNT(*) + COALESCE(MIN({compound_agg_column}), 0)"
                        ));
                    }
                    ExtraTargetItem::MultiAggArray => {
                        select_items.push(format!(
                            "ARRAY[(COUNT(*))::text, COALESCE((MAX({compound_agg_column}))::text, 'none')]"
                        ));
                    }
                    ExtraTargetItem::MixedGroupAndAgg => {
                        if let Some(first_col) = base.group_by_columns.first() {
                            select_items.push(format!(
                                "COALESCE(({first_col})::text, '<null>') || ':' || (COUNT(*))::text"
                            ));
                        }
                    }
                }

                let distinct = matches!(
                    upper_shape,
                    UngroupedUpperShape::Distinct | UngroupedUpperShape::DistinctAndWindow
                );
                if matches!(
                    upper_shape,
                    UngroupedUpperShape::WindowOverAgg | UngroupedUpperShape::DistinctAndWindow
                ) {
                    select_items.push("SUM(COUNT(*)) OVER ()".to_string());
                }

                ProjectedGroupBy {
                    distinct,
                    group_by_columns: base.group_by_columns.clone(),
                    select_items,
                    having: base.having.clone(),
                }
            },
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_group_by_expr_empty() {
        let expr = GroupByExpr {
            group_by_columns: vec![],
            target_list: vec![SelectItem::Aggregate("COUNT(*)".to_string())],
            having: None,
        };
        assert_eq!(expr.to_sql(), "");
        assert_eq!(expr.to_select_list(), "COUNT(*)");
    }

    #[test]
    fn test_group_by_expr_single_column_first() {
        let expr = GroupByExpr {
            group_by_columns: vec!["name".to_string()],
            target_list: vec![
                SelectItem::Column("name".to_string()),
                SelectItem::Aggregate("COUNT(*)".to_string()),
            ],
            having: None,
        };
        assert_eq!(expr.to_sql(), "GROUP BY name");
        assert_eq!(expr.to_select_list(), "name, COUNT(*)");
    }

    #[test]
    fn test_group_by_expr_single_aggregate_first() {
        let expr = GroupByExpr {
            group_by_columns: vec!["name".to_string()],
            target_list: vec![
                SelectItem::Aggregate("COUNT(*)".to_string()),
                SelectItem::Column("name".to_string()),
            ],
            having: None,
        };
        assert_eq!(expr.to_sql(), "GROUP BY name");
        assert_eq!(expr.to_select_list(), "COUNT(*), name");
    }

    #[test]
    fn test_group_by_expr_multiple_mixed_order() {
        let expr = GroupByExpr {
            group_by_columns: vec!["name".to_string(), "color".to_string()],
            target_list: vec![
                SelectItem::Aggregate("COUNT(*)".to_string()),
                SelectItem::Column("name".to_string()),
                SelectItem::Column("color".to_string()),
            ],
            having: None,
        };
        assert_eq!(expr.to_sql(), "GROUP BY name, color");
        assert_eq!(expr.to_select_list(), "COUNT(*), name, color");
    }

    #[test]
    fn test_group_by_expr_with_having() {
        let expr = GroupByExpr {
            group_by_columns: vec!["name".to_string()],
            target_list: vec![
                SelectItem::Column("name".to_string()),
                SelectItem::Aggregate("COUNT(*)".to_string()),
            ],
            having: Some("COUNT(*) > 0".to_string()),
        };
        assert_eq!(expr.to_sql(), "GROUP BY name HAVING COUNT(*) > 0");
        assert_eq!(expr.to_select_list(), "name, COUNT(*)");
    }

    #[test]
    fn test_group_by_expr_having_without_group_by() {
        let expr = GroupByExpr {
            group_by_columns: vec![],
            target_list: vec![SelectItem::Aggregate("COUNT(*)".to_string())],
            having: Some("COUNT(*) > 0".to_string()),
        };
        assert_eq!(expr.to_sql(), "HAVING COUNT(*) > 0");
        assert_eq!(expr.to_select_list(), "COUNT(*)");
    }
}
