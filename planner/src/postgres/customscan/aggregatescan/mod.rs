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

pub mod aggregate_type;
pub mod build;
pub mod exec;
pub mod explain;
pub mod filterquery;
pub mod groupby;
pub mod join_targetlist;
pub mod json_rewrite;
pub mod limit_offset;
pub mod orderby;
pub mod searchquery;
pub mod targetlist;

pub use aggregate_type::AggregateType;
pub use groupby::{GroupByClause, GroupingColumn};

use crate::postgres::columnar_remedy::UnreadableField;
use crate::postgres::customscan::CustomScan;
use crate::postgres::customscan::builders::custom_path::CustomPathBuilder;
use crate::postgres::customscan::pullup::SourceContext;
use crate::postgres::deparse::deparse_expr;
use crate::postgres::index::root_index_name;
use crate::postgres::planner_warnings::WarningText;
use crate::postgres::rel::PgSearchRelation;
use pgrx::pg_sys;

/// Why AggregateScan cannot preserve PostgreSQL's grouping semantics.
///
/// These are planner-level eligibility failures: plain aggregates fall back to
/// PostgreSQL, while `pdb.agg()` queries error at plan time with the reason.
pub enum GroupingPushdownDeclineReason {
    GroupingSets,
    MissingPathKeys,
    NondeterministicCollation,
    NondeterministicAggregateKey,
}

impl GroupingPushdownDeclineReason {
    pub fn detail(&self) -> &'static str {
        match self {
            Self::GroupingSets => "GROUPING SETS are not supported",
            Self::MissingPathKeys => "could not verify GROUP BY semantics",
            Self::NondeterministicCollation => "GROUP BY uses a nondeterministic collation",
            Self::NondeterministicAggregateKey => {
                "an aggregate has a DISTINCT or ORDER BY key with a nondeterministic collation"
            }
        }
    }
}

/// A collection of index information that is necessary for making result-rewriting decisions
pub struct AggIndexInfo {
    pub created_by_version: Option<crate::api::version::Version>,
    pub schema: crate::schema::SearchIndexSchema,
}
impl From<&crate::postgres::rel::PgSearchRelation> for AggIndexInfo {
    fn from(value: &crate::postgres::rel::PgSearchRelation) -> Self {
        Self {
            created_by_version: value.created_by_version(),
            schema: value.schema().expect("schema should be initialized by now"),
        }
    }
}

pub enum CustomScanBuildError {
    NotInteresting,
    Incompatible(String),
    /// The reason tells the user what to change or links to an issue, so there is no HINT.
    Fixable(String),
    NotColumnar(UnreadableField),
    /// The query does not imply the WHERE clause of this partial index.
    PartialIndex(PgSearchRelation),
}

impl CustomScanBuildError {
    /// The message that `wrap` makes from the reason, with the remedy in its HINT.
    pub fn text(&self, wrap: impl Fn(&str) -> String) -> WarningText {
        match self {
            Self::NotInteresting => wrap("the query has no ParadeDB operator").into(),
            Self::Incompatible(reason) => WarningText::from(wrap(reason)).or_feature_request(),
            Self::Fixable(reason) => wrap(reason).into(),
            Self::NotColumnar(field) => field.text(wrap),
            Self::PartialIndex(index) => {
                let name = root_index_name(index);
                let predicate = deparse_expr(None, index, unsafe {
                    pg_sys::make_ands_explicit(pg_sys::RelationGetIndexPredicate(index.as_ptr()))
                        .cast()
                });
                WarningText {
                    message: wrap(&format!(
                        "index \"{name}\" is a partial index with WHERE {predicate}. The WHERE \
                         clause of this query does not imply {predicate}, so the index may be \
                         missing rows that the query needs. Recreate the index without its WHERE \
                         clause as shown in the HINT."
                    )),
                    hint: Some(format!(
                        "Recreate index \"{name}\" without WHERE {predicate}."
                    )),
                }
            }
        }
    }
}

impl From<String> for CustomScanBuildError {
    fn from(s: String) -> Self {
        CustomScanBuildError::Incompatible(s)
    }
}

impl From<&str> for CustomScanBuildError {
    fn from(s: &str) -> Self {
        CustomScanBuildError::Incompatible(s.to_string())
    }
}

pub trait CustomScanClause {
    type Args;

    fn from_pg(args: &Self::Args, context: &SourceContext) -> Result<Self, CustomScanBuildError>
    where
        Self: Sized;

    fn add_to_custom_path<CS: CustomScan<Args = Self::Args>>(
        &self,
        builder: CustomPathBuilder<CS>,
    ) -> CustomPathBuilder<CS>;

    fn explain_output(&self) -> Box<dyn Iterator<Item = (String, String)>> {
        Box::new(std::iter::empty())
    }
}
