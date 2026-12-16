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

use crate::api::{HashSet, OrderByInfo};
use crate::customscan::builders::custom_path::{CustomPathBuilder, OrderByStyle};
use crate::customscan::{CreateUpperPathsHookArgs, CustomScan};
use crate::postgres::customscan::aggregatescan::{CustomScanBuildError, CustomScanClause};
use crate::postgres::customscan::orderby::{
    PathKeyInfo, extract_pathkey_styles_with_sortability_check,
};
use crate::postgres::customscan::pullup::{Access, ResTarget, SourceContext};
use crate::postgres::var::{VarContext, find_one_fieldname};
use pgrx::PgList;
use pgrx::pg_sys;

#[derive(Default, Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct OrderByClause {
    /// The pathkeys that the path declares as its order: the leading
    /// `query_pathkeys` that name a field of the query's `ORDER BY`.
    /// `query_pathkeys` can also hold the order that a `GROUP BY`, a set
    /// operation or a merge join wants, and the scan does not sort by it (#6616).
    #[serde(skip)]
    pushed_pathkeys: Vec<OrderByStyle>,
    orderby_info: Vec<OrderByInfo>,
    has_orderby: bool,
}

impl OrderByClause {
    /// Creates an OrderByClause that indicates there is an ORDER BY clause,
    /// but we couldn't extract it for pushdown (e.g., ORDER BY on aggregates)
    pub fn unpushable() -> Self {
        Self {
            pushed_pathkeys: Vec::new(),
            orderby_info: Vec::new(),
            has_orderby: true,
        }
    }

    pub fn has_orderby(&self) -> bool {
        self.has_orderby
    }

    pub fn orderby_info(&self) -> Vec<OrderByInfo> {
        self.orderby_info.clone()
    }
}

impl CustomScanClause for OrderByClause {
    type Args = CreateUpperPathsHookArgs;

    fn add_to_custom_path<CS: CustomScan<Args = Self::Args>>(
        &self,
        mut builder: CustomPathBuilder<CS>,
    ) -> CustomPathBuilder<CS> {
        for pathkey_style in &self.pushed_pathkeys {
            builder = builder.add_path_key(pathkey_style);
        }

        builder
    }

    fn from_pg(args: &Self::Args, context: &SourceContext) -> Result<Self, CustomScanBuildError> {
        let parse = args.root().parse;

        let sort_clause =
            unsafe { PgList::<pg_sys::SortGroupClause>::from_pg((*parse).sortClause) };

        let sort_fields = unsafe {
            sort_clause
                .iter_ptr()
                .filter_map(|sort_clause| {
                    let expr = pg_sys::get_sortgroupclause_expr(sort_clause, (*parse).targetList);
                    let var_context = VarContext::from_planner(args.root);
                    find_one_fieldname(var_context, expr)
                        .map(|f| f.into_inner())
                        .or_else(|| {
                            context
                                .resolve_fast_field(ResTarget::Expr(expr), Access::Scalar)
                                .map(|r| r.field.name())
                        })
                })
                .collect::<HashSet<String>>()
        };

        let pathkeys = unsafe {
            extract_pathkey_styles_with_sortability_check(
                args.root,
                context,
                |f| f.is_fast(),
                |_| false,
            )
        };

        let pushed_pathkeys = leading_pathkeys_in_sort_clause(&pathkeys, &sort_fields);
        let orderby_info = OrderByStyle::extract_orderby_info(Some(&pushed_pathkeys));

        let has_orderby = unsafe { !parse.is_null() && !(*parse).sortClause.is_null() };

        if unsafe { !(*parse).groupClause.is_null() } && orderby_info.len() != sort_clause.len() {
            return Err(
                "could not extract all ORDER BY clauses (fields might not be sortable or fast)"
                    .into(),
            );
        }

        Ok(Self {
            pushed_pathkeys,
            orderby_info,
            has_orderby,
        })
    }
}

/// The leading pathkeys that name a field of the query's `ORDER BY`. The scan
/// sorts by those fields only, so it cannot declare any pathkey after the first
/// one that is not such a field.
fn leading_pathkeys_in_sort_clause(
    pathkeys: &PathKeyInfo,
    sort_fields: &HashSet<String>,
) -> Vec<OrderByStyle> {
    let Some(pathkeys) = pathkeys.pathkeys() else {
        return Vec::new();
    };
    pathkeys
        .iter()
        .take_while(|style| is_sort_clause_field(style, sort_fields))
        .cloned()
        .collect()
}

fn is_sort_clause_field(style: &OrderByStyle, sort_fields: &HashSet<String>) -> bool {
    match style {
        OrderByStyle::Field { name, .. } => sort_fields.contains(name.as_ref()),
        _ => false,
    }
}
