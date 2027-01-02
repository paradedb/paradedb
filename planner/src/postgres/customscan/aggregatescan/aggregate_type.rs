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
#![allow(clippy::missing_safety_doc, unsafe_op_in_unsafe_fn)]

use std::sync::Arc;

use crate::api::{
    AggVisibility, CTID_FIELD_NAME, CountLimit, FieldName, HashSet, is_agg_funcoid, pdb_agg_spec,
};
use crate::customscan::builders::custom_path::RestrictInfoType;
use crate::customscan::solve_expr::SolvePostgresExpressions;
use crate::nodecast;
use crate::postgres::customscan::aggregatescan::groupby::GroupingColumn;
use crate::postgres::customscan::joinscan::build::lookup_base_rel_info;
use crate::postgres::customscan::opexpr::UnwrapFromExpr;
use crate::postgres::customscan::pullup::{Access, ResTarget, SourceContext};
use crate::postgres::customscan::qual_inspect::{
    PlannerContext, QualExtractState, expr_is_securely_promotable, extract_quals,
};
use crate::postgres::index::is_partitioned_index;
use crate::postgres::node::NodeExt;
use crate::postgres::pdb_owned_value::PdbOwnedValue;
use crate::postgres::rel_get_paradedb_index;
use crate::postgres::types::{ConstNode, TantivyValue};
use crate::postgres::var::{VarContext, fieldname_from_var, find_one_fieldname};
use crate::query::{QueryError, SearchQueryInput};
use crate::schema::{SearchFieldType, SearchIndexSchema};
use anyhow::{Context, bail};
use pgrx::PgList;
use pgrx::pg_sys::{
    F_AVG_FLOAT4, F_AVG_FLOAT8, F_AVG_INT2, F_AVG_INT4, F_AVG_INT8, F_AVG_NUMERIC, F_COUNT_,
    F_COUNT_ANY, F_MAX_DATE, F_MAX_FLOAT4, F_MAX_FLOAT8, F_MAX_INT2, F_MAX_INT4, F_MAX_INT8,
    F_MAX_NUMERIC, F_MAX_TIME, F_MAX_TIMESTAMP, F_MAX_TIMESTAMPTZ, F_MAX_TIMETZ, F_MIN_DATE,
    F_MIN_FLOAT4, F_MIN_FLOAT8, F_MIN_INT2, F_MIN_INT4, F_MIN_INT8, F_MIN_MONEY, F_MIN_NUMERIC,
    F_MIN_TIME, F_MIN_TIMESTAMP, F_MIN_TIMESTAMPTZ, F_MIN_TIMETZ, F_SUM_FLOAT4, F_SUM_FLOAT8,
    F_SUM_INT2, F_SUM_INT4, F_SUM_INT8, F_SUM_NUMERIC,
};
use pgrx::prelude::*;
use tantivy::aggregation::agg_req::{Aggregation, AggregationVariants};
use tantivy::aggregation::bucket::FilterAggregation;
use tantivy::aggregation::metric::{
    AverageAggregation, CountAggregation, MaxAggregation, MinAggregation, SingleMetricResult,
    SumAggregation,
};

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum AggregateType {
    CountAny {
        filter: Option<Arc<SearchQueryInput>>,
        indexrelid: pg_sys::Oid,
    },
    Count {
        field: String,
        missing: Option<f64>,
        filter: Option<Arc<SearchQueryInput>>,
        indexrelid: pg_sys::Oid,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        group_key: Option<usize>,
    },
    Sum {
        field: String,
        missing: Option<f64>,
        filter: Option<Arc<SearchQueryInput>>,
        indexrelid: pg_sys::Oid,
    },
    Avg {
        field: String,
        missing: Option<f64>,
        filter: Option<Arc<SearchQueryInput>>,
        indexrelid: pg_sys::Oid,
    },
    Min {
        field: String,
        missing: Option<f64>,
        filter: Option<Arc<SearchQueryInput>>,
        indexrelid: pg_sys::Oid,
    },
    Max {
        field: String,
        missing: Option<f64>,
        filter: Option<Arc<SearchQueryInput>>,
        indexrelid: pg_sys::Oid,
    },
    Custom {
        agg_json: serde_json::Value,
        filter: Option<Arc<SearchQueryInput>>,
        indexrelid: pg_sys::Oid,
        mvcc_visibility: AggVisibility,
    },
}

impl SolvePostgresExpressions for AggregateType {
    fn has_postgres_expressions(&mut self) -> bool {
        self.filter_expr_mut()
            .as_mut()
            .is_some_and(|filter| filter.has_postgres_expressions())
    }

    fn has_parameters(&mut self) -> bool {
        self.filter_expr_mut()
            .as_mut()
            .is_some_and(|filter| filter.has_parameters())
    }

    fn init_postgres_expressions(&mut self, planstate: *mut pg_sys::PlanState) {
        if let Some(filter) = self.filter_expr_mut() {
            filter.init_postgres_expressions(planstate);
        }
    }

    /// Does not reset `expr_context`: the aggregate scan resets it once before solving its query
    /// and every aggregate's `FILTER` in the same pass (rule 2 in `solve_expr.rs`).
    fn solve_postgres_expressions(&mut self, expr_context: *mut pg_sys::ExprContext) {
        if let Some(filter) = self.filter_expr_mut() {
            filter.solve_postgres_expressions_no_reset(expr_context);
        }
    }
}

impl AggregateType {
    pub unsafe fn try_from(
        aggref: *mut pg_sys::Aggref,
        root: *mut pg_sys::PlannerInfo,
        qual_state: &mut QualExtractState,
        source_context: &SourceContext,
    ) -> anyhow::Result<Self> {
        let index = source_context
            .indexrel
            .as_ref()
            .expect("index should always exist at this point");
        let schema = index.schema().expect("should always have a valid shcema");
        let aggfnoid = (*aggref).aggfnoid.to_u32();

        let args = PgList::<pg_sys::TargetEntry>::from_pg((*aggref).args);

        let filter_expr = if (*aggref).aggfilter.is_null() {
            None
        } else {
            let context = PlannerContext::from_planner(root);
            Some(
                extract_quals(
                    &context,
                    source_context.heap_rti,
                    (*aggref).aggfilter as *mut pg_sys::Node,
                    RestrictInfoType::BaseRelation,
                    index,
                    false,
                    qual_state,
                    true,
                )
                // An inextractable FILTER has to decline the scan, as an
                // inextractable WHERE does; treating it as "no filter" would
                // aggregate every row.
                .context("could not extract search query from the aggregate FILTER")?,
            )
        };
        // SECURITY: PostgreSQL evaluates FILTER after RLS; as a heap filter it would run first.
        if qual_state.uses_heap_expr
            && !expr_is_securely_promotable(
                root,
                source_context.heap_rti,
                (*aggref).aggfilter.cast(),
            )
        {
            bail!(
                "aggregate FILTER has a predicate that must be evaluated after row-level security policies"
            );
        }
        let filter_query = filter_expr.map(|qual| Arc::new(SearchQueryInput::from(&qual)));

        // Check for pdb.agg() custom aggregate (any overload)
        if is_agg_funcoid(aggfnoid) {
            // Without the spec the scan declines, and Postgres runs the
            // aggregate itself.
            let arg = args.get_ptr(0).expect("pdb.agg missing argument");
            let (mut json_value, mvcc_visibility) = pdb_agg_spec(
                aggfnoid,
                (*arg).expr as *mut pg_sys::Node,
                args.get_ptr(1).map(|arg| (*arg).expr as *mut pg_sys::Node),
            )
            .context("pdb.agg argument must be a constant for aggregate pushdown")?;

            // A spec written for a join names its fields `alias.field`, and the
            // planner can reduce that join to this one relation. A qualifier
            // naming it is dropped so the spec runs the same on either path.
            if let Some((_, Some(alias), _)) = lookup_base_rel_info(root, source_context.heap_rti) {
                strip_relation_qualifier(&mut json_value, &alias, &schema);
            }

            // Check if any existing fields in the custom aggregate are NUMERIC
            // NUMERIC fields do not support aggregate pushdown
            // Note: Non-existent fields are caught by validate_fields() with proper error
            let mut fields = HashSet::default();
            extract_fields_from_agg_json(&json_value, &mut fields);
            for field_name in &fields {
                // Only check NUMERIC support if field exists in schema
                if schema.search_field(field_name).is_some()
                    && !schema.supports_tantivy_aggregate(field_name)
                {
                    if is_uuid_bytes(&schema, field_name) {
                        return Err(QueryError::uuid_has_no_text(&schema, field_name).into());
                    }
                    bail!(
                        "field '{}' does not support aggregate pushdown (NUMERIC)",
                        field_name
                    );
                }
            }

            return Ok(AggregateType::Custom {
                agg_json: json_value,
                filter: filter_query,
                indexrelid: index.oid(),
                mvcc_visibility,
            });
        }

        if aggfnoid == F_COUNT_ && (*aggref).aggstar {
            return Ok(AggregateType::CountAny {
                filter: filter_query,
                indexrelid: index.oid(),
            });
        }

        if args.is_empty() {
            bail!("aggregate missing arguments");
        }

        let first_arg = args.get_ptr(0).context("aggregate missing argument")?;
        let aggregate_field = ParsedAggregateField::from_index(
            (*first_arg).expr.cast(),
            VarContext::from_planner(root),
            source_context,
        )?;
        let field = aggregate_field.field_name().clone();
        let missing = aggregate_field.missing_for(aggfnoid, || Some(schema.clone()))?;

        // Check if aggregate pushdown is supported for this field type on the
        // Tantivy backend. NUMERIC fields are not supported here; standard SQL
        // aggregates over them route to the DataFusion backend at path
        // creation time and never reach this classifier.
        if !index.supports_tantivy_aggregate(&field).unwrap_or(false) {
            if source_context.can_index(ResTarget::Field(&field)) {
                return Err(QueryError::NonIndexedField(field).into());
            }
            bail!(uuid_argument_error(&schema, &field).unwrap_or_else(|| {
                format!("field '{}' does not support aggregate pushdown", field)
            }));
        }

        let agg_type = Self::from_oid(aggfnoid, field, missing, filter_query, index.oid())
            .with_context(|| {
                if let Some(n) = crate::postgres::catalog::lookup_fully_qualified_func_name(
                    pg_sys::Oid::from(aggfnoid),
                ) {
                    format!("unsupported aggregate function: {}", n)
                } else {
                    format!("unsupported aggregate function OID: {}", aggfnoid)
                }
            })?;

        Ok(agg_type)
    }

    pub fn from_oid(
        aggfnoid: u32,
        field: FieldName,
        missing: Option<f64>,
        filter: Option<Arc<SearchQueryInput>>,
        indexrelid: pg_sys::Oid,
    ) -> Option<Self> {
        let field = field.into_inner();

        match aggfnoid {
            // A non-null default makes every row count, and a string column would drop it.
            F_COUNT_ANY if missing.is_some() => Some(Self::CountAny { filter, indexrelid }),
            F_COUNT_ANY => Some(Self::Count {
                field,
                missing,
                filter,
                indexrelid,
                group_key: None,
            }),
            F_AVG_INT8 | F_AVG_INT4 | F_AVG_INT2 | F_AVG_NUMERIC | F_AVG_FLOAT4 | F_AVG_FLOAT8 => {
                Some(Self::Avg {
                    field,
                    missing,
                    filter,
                    indexrelid,
                })
            }
            F_SUM_INT8 | F_SUM_INT4 | F_SUM_INT2 | F_SUM_FLOAT4 | F_SUM_FLOAT8 | F_SUM_NUMERIC => {
                Some(Self::Sum {
                    field,
                    missing,
                    filter,
                    indexrelid,
                })
            }
            F_MAX_INT8 | F_MAX_INT4 | F_MAX_INT2 | F_MAX_FLOAT4 | F_MAX_FLOAT8 | F_MAX_DATE
            | F_MAX_TIME | F_MAX_TIMETZ | F_MAX_TIMESTAMP | F_MAX_TIMESTAMPTZ | F_MAX_NUMERIC => {
                Some(Self::Max {
                    field,
                    missing,
                    filter,
                    indexrelid,
                })
            }
            F_MIN_INT8 | F_MIN_INT4 | F_MIN_INT2 | F_MIN_FLOAT4 | F_MIN_FLOAT8 | F_MIN_DATE
            | F_MIN_TIME | F_MIN_TIMETZ | F_MIN_MONEY | F_MIN_TIMESTAMP | F_MIN_TIMESTAMPTZ
            | F_MIN_NUMERIC => Some(Self::Min {
                field,
                missing,
                filter,
                indexrelid,
            }),
            _ => {
                pgrx::debug1!("Unknown aggregate function OID: {}", aggfnoid);
                None
            }
        }
    }

    /// True when the bucket's `doc_count` stands in for this aggregate's metric. For a
    /// `COUNT(group_key)` the value is NOT always `doc_count`: the NULL bucket must read 0.
    /// Callers that rank or filter buckets by `doc_count` must not use this.
    pub fn can_use_doc_count(&self) -> bool {
        matches!(
            self,
            AggregateType::CountAny { .. }
                | AggregateType::Count {
                    group_key: Some(_),
                    ..
                }
        ) && !self.has_filter()
    }

    /// A non-NULL bucket of a `GROUP BY` key has a value in every row, so its `doc_count` is
    /// `COUNT(field)`. A `FILTER` changes which rows count. Only a key whose NULL bucket gets a
    /// string sentinel qualifies: a numeric or timestamp key can hold a real value equal to its
    /// sentinel, such as `'infinity'` or `i64::MAX`.
    pub fn mark_group_key(&mut self, grouping_columns: &[GroupingColumn]) {
        if let AggregateType::Count {
            field,
            filter: None,
            group_key,
            ..
        } = self
        {
            *group_key = grouping_columns
                .iter()
                .position(|gc| gc.field_name == *field && gc.string_null_sentinel);
        }
    }

    /// Get the field name for field-based aggregates (None for COUNT and Custom)
    pub fn field_name(&self) -> Option<String> {
        match self {
            AggregateType::CountAny { .. } => None,
            AggregateType::Count { field, .. } => Some(field.clone()),
            AggregateType::Sum { field, .. } => Some(field.clone()),
            AggregateType::Avg { field, .. } => Some(field.clone()),
            AggregateType::Min { field, .. } => Some(field.clone()),
            AggregateType::Max { field, .. } => Some(field.clone()),
            AggregateType::Custom { .. } => None,
        }
    }

    pub fn indexrelid(&self) -> pg_sys::Oid {
        match self {
            AggregateType::CountAny { indexrelid, .. } => *indexrelid,
            AggregateType::Count { indexrelid, .. } => *indexrelid,
            AggregateType::Sum { indexrelid, .. } => *indexrelid,
            AggregateType::Avg { indexrelid, .. } => *indexrelid,
            AggregateType::Min { indexrelid, .. } => *indexrelid,
            AggregateType::Max { indexrelid, .. } => *indexrelid,
            AggregateType::Custom { indexrelid, .. } => *indexrelid,
        }
    }

    pub fn missing(&self) -> Option<f64> {
        match self {
            AggregateType::CountAny { .. } => None,
            AggregateType::Count { missing, .. } => *missing,
            AggregateType::Sum { missing, .. } => *missing,
            AggregateType::Avg { missing, .. } => *missing,
            AggregateType::Min { missing, .. } => *missing,
            AggregateType::Max { missing, .. } => *missing,
            AggregateType::Custom { .. } => None,
        }
    }

    pub fn nullish(&self) -> SingleMetricResult {
        match self {
            AggregateType::CountAny { .. } | AggregateType::Count { .. } => {
                SingleMetricResult { value: Some(0.0) }
            }
            AggregateType::Sum { .. }
            | AggregateType::Avg { .. }
            | AggregateType::Min { .. }
            | AggregateType::Max { .. }
            | AggregateType::Custom { .. } => SingleMetricResult { value: None },
        }
    }

    /// Check if this aggregate has a filter
    pub fn has_filter(&self) -> bool {
        match self {
            AggregateType::CountAny { filter, .. } => filter.is_some(),
            AggregateType::Count { filter, .. } => filter.is_some(),
            AggregateType::Sum { filter, .. } => filter.is_some(),
            AggregateType::Avg { filter, .. } => filter.is_some(),
            AggregateType::Min { filter, .. } => filter.is_some(),
            AggregateType::Max { filter, .. } => filter.is_some(),
            AggregateType::Custom { filter, .. } => filter.is_some(),
        }
    }

    /// Get the filter expression if present
    pub fn filter_expr(&self) -> Option<Arc<SearchQueryInput>> {
        match self {
            AggregateType::CountAny { filter, .. } => filter.clone(),
            AggregateType::Count { filter, .. } => filter.clone(),
            AggregateType::Sum { filter, .. } => filter.clone(),
            AggregateType::Avg { filter, .. } => filter.clone(),
            AggregateType::Min { filter, .. } => filter.clone(),
            AggregateType::Max { filter, .. } => filter.clone(),
            AggregateType::Custom { filter, .. } => filter.clone(),
        }
    }

    pub fn filter_expr_mut(&mut self) -> Option<&mut SearchQueryInput> {
        match self {
            AggregateType::CountAny { filter, .. } => filter.as_mut().map(Arc::make_mut),
            AggregateType::Count { filter, .. } => filter.as_mut().map(Arc::make_mut),
            AggregateType::Sum { filter, .. } => filter.as_mut().map(Arc::make_mut),
            AggregateType::Avg { filter, .. } => filter.as_mut().map(Arc::make_mut),
            AggregateType::Min { filter, .. } => filter.as_mut().map(Arc::make_mut),
            AggregateType::Max { filter, .. } => filter.as_mut().map(Arc::make_mut),
            AggregateType::Custom { filter, .. } => filter.as_mut().map(Arc::make_mut),
        }
    }

    /// The spec and the visibility setting of a `pdb.agg()` call. Standard SQL aggregates
    /// have neither.
    pub fn pdb_agg_call(&self) -> Option<(&serde_json::Value, &AggVisibility)> {
        match self {
            AggregateType::Custom {
                agg_json,
                mvcc_visibility,
                ..
            } => Some((agg_json, mvcc_visibility)),
            AggregateType::CountAny { .. }
            | AggregateType::Count { .. }
            | AggregateType::Sum { .. }
            | AggregateType::Avg { .. }
            | AggregateType::Min { .. }
            | AggregateType::Max { .. } => None,
        }
    }

    /// The cap on this aggregate's count. Only a `pdb.agg()` count can have one.
    pub fn count_limit(&self) -> Option<CountLimit> {
        let (spec, _) = self.pdb_agg_call()?;
        CountLimit::of(spec)
    }

    pub fn result_type_oid(&self) -> pg_sys::Oid {
        match &self {
            AggregateType::CountAny { .. } | AggregateType::Count { .. } => pg_sys::INT8OID,
            AggregateType::Sum { .. }
            | AggregateType::Avg { .. }
            | AggregateType::Min { .. }
            | AggregateType::Max { .. } => pg_sys::FLOAT8OID,
            AggregateType::Custom { .. } => pg_sys::JSONBOID,
        }
    }

    /// Validate that fields referenced by this aggregate exist in the schema
    /// and are supported for aggregate pushdown.
    ///
    /// Returns an error if:
    /// - Any referenced field doesn't exist in the index
    /// - Any referenced field is a NUMERIC type (not supported for aggregation)
    ///
    /// TODO: remove field existence check once Tantivy aggregation validation is fixed.
    /// <https://github.com/quickwit-oss/tantivy/issues/2767>
    pub fn validate_fields(&self, schema: &SearchIndexSchema) -> Result<(), String> {
        // Check NUMERIC field support for standard aggregates
        if let Some(field) = self.field_name()
            && !schema.supports_tantivy_aggregate(&field)
        {
            return Err(uuid_argument_error(schema, &field).unwrap_or_else(|| {
                format!(
                    "Aggregate on NUMERIC field '{}' cannot be pushed down. \
                     NUMERIC columns do not support aggregate pushdown.",
                    field
                )
            }));
        }

        // For Custom aggregates, validate field existence and NUMERIC support
        if let AggregateType::Custom { agg_json, .. } = self {
            validate_agg_json_fields(agg_json, schema)?;
        }
        Ok(())
    }

    pub fn custom_agg_json(&self) -> Option<&serde_json::Value> {
        if let Self::Custom { agg_json, .. } = self {
            Some(agg_json)
        } else {
            None
        }
    }
}

fn is_uuid_bytes(schema: &SearchIndexSchema, field: &str) -> bool {
    schema
        .search_field(field)
        .is_some_and(|search_field| search_field.is_uuid_bytes())
}

fn uuid_aggregate_error(schema: &SearchIndexSchema, field: &str) -> Option<String> {
    is_uuid_bytes(schema, field).then(|| QueryError::uuid_has_no_text(schema, field).to_string())
}

// A standard aggregate cannot take the text field of the column, so this error gives no advice.
fn uuid_argument_error(schema: &SearchIndexSchema, field: &str) -> Option<String> {
    is_uuid_bytes(schema, field).then(|| {
        format!("field '{field}' is a uuid stored as bytes, which this aggregate cannot read")
    })
}

/// Validate that all fields referenced in a JSON aggregation request exist in the
/// index schema and are supported for aggregate pushdown.
///
/// Returns an error if:
/// - Any referenced field doesn't exist in the index
/// - Any referenced field is a NUMERIC type (not supported for aggregation)
/// - Any `top_hits.sort` key has a type Tantivy's sort accessor does not support
///   (only `I64` / `U64` / `F64` / `Date` / `Numeric64` are accepted)
pub fn validate_agg_json_fields(
    agg_json: &serde_json::Value,
    schema: &SearchIndexSchema,
) -> Result<(), String> {
    let mut fields = HashSet::default();
    extract_fields_from_agg_json(agg_json, &mut fields);
    // top_hits.sort keys are object keys inside the sort array rather than values under a
    // "field" key, so extract_fields_from_agg_json will not see them. Collect them here so
    // the existence check below covers them and validate_top_hits_sort_fields can rely on
    // schema.get_field_type() returning Some.
    collect_top_hits_sort_field_names(agg_json, &mut fields);
    let indexed_fields: HashSet<String> = schema
        .fields()
        .map(|(_, entry)| entry.name().to_string())
        .collect();

    for field in &fields {
        // Check field exists
        if !indexed_fields.contains(field) {
            let mut available: Vec<_> = indexed_fields
                .iter()
                .filter(|f| *f != CTID_FIELD_NAME)
                .cloned()
                .collect();
            available.sort();
            return Err(format!(
                "Aggregation references invalid field '{}'. Available indexed fields are: [{}]",
                field,
                available.join(", ")
            ));
        }
    }

    // A `uuid` sort key must get the sort error, because its text field cannot be a sort
    // key either.
    validate_top_hits_sort_fields(agg_json, schema)?;
    for field in &fields {
        // Check NUMERIC support
        if !schema.supports_tantivy_aggregate(field) {
            return Err(uuid_aggregate_error(schema, field).unwrap_or_else(|| {
                format!(
                    "Aggregation references NUMERIC field '{}' which cannot be aggregated. \
                     NUMERIC columns do not support aggregate pushdown.",
                    field
                )
            }));
        }
    }

    Ok(())
}

/// Recursively walk `agg_json` and validate that every `top_hits.sort` field is a type
/// Tantivy's sort accessor supports (see [`crate::schema::SearchFieldType::supports_top_hits_sort`]).
///
/// A text / uuid / inet / ltree / json / range / vector sort key would fall back to an empty
/// accessor and every hit would silently get `"sort": [null]` with no ordering applied
/// (issue #5710). Raising a clear planning-time error is friendlier than silent wrong
/// results.
///
/// Elasticsearch-style pseudo fields prefixed with `_` (`_score`, `_doc`) are skipped:
/// they do not resolve to schema fields and have their own accessor path in Tantivy.
fn validate_top_hits_sort_fields(
    agg_json: &serde_json::Value,
    schema: &SearchIndexSchema,
) -> Result<(), String> {
    match agg_json {
        serde_json::Value::Object(map) => {
            if let Some(sort) = map
                .get("top_hits")
                .and_then(|v| v.as_object())
                .and_then(|top_hits| top_hits.get("sort"))
                .and_then(|v| v.as_array())
            {
                for entry in sort {
                    let Some(sort_obj) = entry.as_object() else {
                        continue;
                    };
                    for field_name in sort_obj.keys() {
                        if field_name.starts_with('_') {
                            continue;
                        }
                        let root = FieldName::from(field_name.as_str()).root();
                        // Existence is guaranteed by the fields loop in
                        // validate_agg_json_fields (which now includes top_hits.sort keys via
                        // collect_top_hits_sort_field_names). Panic loudly if that invariant
                        // is ever broken so the failure is not silent.
                        let field_type = schema.get_field_type(&root).expect(
                            "top_hits.sort field existence should have been validated by the \
                             indexed_fields loop in validate_agg_json_fields",
                        );
                        if !field_type.supports_top_hits_sort() {
                            return Err(format!(
                                "top_hits.sort field '{}' has an unsupported type for sorting. \
                                 Only numeric and date fields can be used as top_hits.sort keys.",
                                field_name
                            ));
                        }
                    }
                }
            }

            for value in map.values() {
                validate_top_hits_sort_fields(value, schema)?;
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                validate_top_hits_sort_fields(item, schema)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Recursively walk `json` and add every `top_hits.sort` field key to `fields`. Sort keys
/// appear as object keys inside the sort array (`{"field_name": "asc"}`), so
/// [`extract_fields_from_agg_json`] does not see them. Elasticsearch-style pseudo fields
/// (`_score`, `_doc`) are skipped since they do not resolve to schema fields.
fn collect_top_hits_sort_field_names(json: &serde_json::Value, fields: &mut HashSet<String>) {
    match json {
        serde_json::Value::Object(map) => {
            if let Some(sort) = map
                .get("top_hits")
                .and_then(|v| v.as_object())
                .and_then(|top_hits| top_hits.get("sort"))
                .and_then(|v| v.as_array())
            {
                for entry in sort {
                    let Some(sort_obj) = entry.as_object() else {
                        continue;
                    };
                    for field_name in sort_obj.keys() {
                        if field_name.starts_with('_') {
                            continue;
                        }
                        let field_name = FieldName::from(field_name.as_str());
                        fields.insert(field_name.root());
                    }
                }
            }
            for value in map.values() {
                collect_top_hits_sort_field_names(value, fields);
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                collect_top_hits_sort_field_names(item, fields);
            }
        }
        _ => {}
    }
}

/// Rewrite every `"field": "alias.name"` to `"name"` when `alias.name` is no
/// index field itself and `name` is.
fn strip_relation_qualifier(json: &mut serde_json::Value, alias: &str, schema: &SearchIndexSchema) {
    match json {
        serde_json::Value::Object(map) => {
            if let Some(serde_json::Value::String(field)) = map.get_mut("field")
                && schema
                    .search_field(FieldName::from(field.as_str()).root())
                    .is_none()
                && let Some((prefix, rest)) = field.split_once('.')
                && prefix == alias
                && schema.search_field(FieldName::from(rest).root()).is_some()
            {
                *field = rest.to_string();
            }
            for value in map.values_mut() {
                strip_relation_qualifier(value, alias, schema);
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                strip_relation_qualifier(item, alias, schema);
            }
        }
        _ => {}
    }
}

pub(crate) fn extract_fields_from_agg_json(json: &serde_json::Value, fields: &mut HashSet<String>) {
    match json {
        serde_json::Value::Object(map) => {
            // Check for a "field" key at this level
            if let Some(serde_json::Value::String(f)) = map.get("field") {
                let field_name = FieldName::from(f);
                fields.insert(field_name.root());
            }

            // Recurse into all values
            for value in map.values() {
                extract_fields_from_agg_json(value, fields);
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                extract_fields_from_agg_json(item, fields);
            }
        }
        _ => {}
    }
}

impl std::fmt::Display for AggregateType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AggregateType::CountAny { .. } => write!(f, "COUNT(*)"),
            AggregateType::Count { .. } => write!(f, "COUNT({})", self.field_name().unwrap()),
            AggregateType::Sum { .. } => write!(f, "SUM({})", self.field_name().unwrap()),
            AggregateType::Avg { .. } => write!(f, "AVG({})", self.field_name().unwrap()),
            AggregateType::Min { .. } => write!(f, "MIN({})", self.field_name().unwrap()),
            AggregateType::Max { .. } => write!(f, "MAX({})", self.field_name().unwrap()),
            AggregateType::Custom { agg_json, .. } => write!(f, "CUSTOM_AGG({})", agg_json),
        }
    }
}

/// The request node of an aggregate. A `pdb.agg()` spec carries its own `aggs`,
/// which only survive here and not in a bare [`AggregationVariants`].
impl From<AggregateType> for Aggregation {
    fn from(val: AggregateType) -> Self {
        match val {
            AggregateType::Custom { agg_json, .. } => serde_json::from_value(agg_json)
                .unwrap_or_else(|e| panic!("Failed to deserialize custom aggregate: {}", e)),
            other => Aggregation {
                agg: other.into(),
                sub_aggregation: Default::default(),
            },
        }
    }
}

impl From<AggregateType> for AggregationVariants {
    fn from(val: AggregateType) -> Self {
        match val {
            AggregateType::CountAny { .. } => {
                AggregationVariants::Filter(FilterAggregation::new("*".to_string()))
            }
            AggregateType::Count { field, missing, .. } => {
                AggregationVariants::Count(CountAggregation { field, missing })
            }
            AggregateType::Sum { field, missing, .. } => AggregationVariants::Sum(SumAggregation {
                field,
                missing,
                none_if_no_match: Some(true),
            }),
            AggregateType::Avg { field, missing, .. } => {
                AggregationVariants::Average(AverageAggregation { field, missing })
            }
            AggregateType::Min { field, missing, .. } => {
                AggregationVariants::Min(MinAggregation { field, missing })
            }
            AggregateType::Max { field, missing, .. } => {
                AggregationVariants::Max(MaxAggregation { field, missing })
            }
            AggregateType::Custom { agg_json, .. } => {
                // For Custom aggregates, deserialize the JSON directly into AggregationVariants
                serde_json::from_value(agg_json)
                    .unwrap_or_else(|e| panic!("Failed to deserialize custom aggregate: {}", e))
            }
        }
    }
}

trait F64Lossless {
    fn to_f64_lossless(self) -> Option<f64>;
}

impl F64Lossless for u64 {
    fn to_f64_lossless(self) -> Option<f64> {
        let f = self as f64;
        (f as u128 == u128::from(self)).then_some(f)
    }
}

impl F64Lossless for i64 {
    fn to_f64_lossless(self) -> Option<f64> {
        let f = self as f64;
        (f as i128 == i128::from(self)).then_some(f)
    }
}

/// A supported aggregate argument together with the Tantivy field it resolves to.
/// The resolved name may come from a direct column, a JSON subpath, or a matching indexed
/// expression, while the original expression is retained to derive `COALESCE` semantics.
pub struct ParsedAggregateField {
    expression: AggregateFieldExpression,
    field_name: FieldName,
}

impl ParsedAggregateField {
    pub unsafe fn from_query(expr: *mut pg_sys::Node, context: VarContext) -> anyhow::Result<Self> {
        let expression = AggregateFieldExpression::from_node(expr)?;
        let field_name = if let Some(var) = nodecast!(Var, expression.field_expression())
            && (*var).varlevelsup == 0
            && let (relid, attno) = context.var_relation(var)
            && attno > 0
            && let Some((heap, index)) = rel_get_paradedb_index(relid)
            && !is_partitioned_index(index.oid())
        {
            // Even when varno refers to a subquery, the Attno lookup uses
            // the same varno for the synthetic Var and the index expression.
            let source = SourceContext::new((*var).varno as pg_sys::Index, heap, Some(index), None);
            source
                .resolve_fast_field(ResTarget::Attno(attno), Access::Scalar)
                .map(|ff| FieldName::from(ff.field.name()))
                .or_else(|| {
                    // Let the scan report the missing columnar storage and its remedy.
                    let hf = source.non_columnar_field(ResTarget::Attno(attno))?;
                    (!hf.data.is_array).then(|| hf.field.field_name().clone())
                })
                .context("no scalar field for the window aggregate")?
        } else {
            expression.field_name(context)?
        };

        Ok(Self {
            expression,
            field_name,
        })
    }

    pub unsafe fn from_index(
        expr: *mut pg_sys::Node,
        context: VarContext,
        source: &SourceContext,
    ) -> anyhow::Result<Self> {
        let expression = AggregateFieldExpression::from_node(expr)?;
        let field_expr = expression.field_expression();

        let field_name = if let Some(resolved) =
            source.resolve_fast_field(ResTarget::Expr(field_expr), Access::Scalar)
        {
            FieldName::from(resolved.field.name())
        } else {
            expression.field_name(context)?
        };

        Ok(Self {
            expression,
            field_name,
        })
    }

    pub fn field_name(&self) -> &FieldName {
        &self.field_name
    }

    pub(crate) unsafe fn count_has_default(expr: *mut pg_sys::Node) -> anyhow::Result<bool> {
        if nodecast!(CoalesceExpr, expr).is_none() {
            return Ok(false);
        }
        let arg = AggregateFieldExpression::from_node(expr)?;
        Ok(nodecast!(Var, arg.field_expression()).is_some() && Self::missing(&arg)?.is_some())
    }

    /// Returns the Tantivy `missing` value for `COALESCE(field, default)` aggregates.
    /// Tantivy substitutes this value when a document has no value for the field, preserving the
    /// SQL `COALESCE` behavior during aggregate pushdown. Direct fields and `COALESCE(..., NULL)`
    /// do not need a substitution and return `None`.
    unsafe fn missing(expression: &AggregateFieldExpression) -> anyhow::Result<Option<f64>> {
        let AggregateFieldExpression::Coalesce { default, .. } = expression else {
            return Ok(None);
        };
        let const_node = ConstNode::unwrap_from_expr(*default as *mut pg_sys::Expr)
            .context("second argument of COALESCE must resolve to a constant")?;

        Ok(match TantivyValue::try_from(const_node) {
            Ok(TantivyValue(PdbOwnedValue::U64(missing))) => Some(
                missing
                    .to_f64_lossless()
                    .context("COALESCE default value cannot be represented losslessly as f64")?,
            ),
            Ok(TantivyValue(PdbOwnedValue::I64(missing))) => Some(
                missing
                    .to_f64_lossless()
                    .context("COALESCE default value cannot be represented losslessly as f64")?,
            ),
            Ok(TantivyValue(PdbOwnedValue::F64(missing))) => Some(missing),
            Ok(TantivyValue(PdbOwnedValue::Null)) => None,
            Ok(TantivyValue(PdbOwnedValue::Str(s))) => Some(
                s.parse::<f64>()
                    .context("unsupported constant type in COALESCE default value")?,
            ),
            _ => bail!("unsupported constant type in COALESCE default value"),
        })
    }

    /// Returns the `missing` value for `aggfnoid`, and fails when Tantivy would change the default
    /// for a column the field can have. `schema` is opened only when there is a default to check.
    pub unsafe fn missing_for(
        &self,
        aggfnoid: u32,
        schema: impl FnOnce() -> Option<SearchIndexSchema>,
    ) -> anyhow::Result<Option<f64>> {
        let missing = Self::missing(&self.expression)?;
        // `from_oid` turns a `COUNT` with a default into `CountAny`, which never reads the column.
        if aggfnoid == F_COUNT_ANY {
            return Ok(missing);
        }
        let Some(missing) = missing else {
            return Ok(None);
        };
        let field_type = schema()
            .and_then(|schema| schema.search_field(&self.field_name))
            .map(|search_field| search_field.field_type());
        if !missing_fits_every_column(&self.field_name, field_type, missing) {
            bail!(
                "COALESCE default {} for '{}' does not fit the field's column type",
                missing,
                self.field_name
            );
        }
        Ok(Some(missing))
    }

    pub unsafe fn heaprelid(&self, context: VarContext) -> Option<pg_sys::Oid> {
        let var = self
            .expression
            .field_expression()
            .find_single_node::<pg_sys::Var>()?;
        Some(context.var_relation(var).0)
    }
}

/// Tantivy casts `missing` to each segment's column type before it aggregates. An `i64` column
/// drops a fraction, and a `u64` column also turns a negative into zero. A declared field has the
/// same column type in every segment. A JSON path can get an `i64`, `u64` or `f64` column from its
/// values, and an empty `u64` column where no document has the path, so only a non-negative
/// integer that fits in `i64` is exact there. The plan's JSON has no encoding for a non-finite
/// default, so it would arrive as no default at all.
fn missing_fits_every_column(
    field: &FieldName,
    field_type: Option<SearchFieldType>,
    missing: f64,
) -> bool {
    if !missing.is_finite() {
        return false;
    }
    let is_integer = missing.fract() == 0.0;
    let fits_every_integer_column = is_integer && missing >= 0.0 && missing < i64::MAX as f64;
    if field.path().is_some() {
        return fits_every_integer_column;
    }
    match field_type {
        Some(SearchFieldType::F64(_)) => true,
        Some(SearchFieldType::I64(_)) => {
            is_integer && missing >= i64::MIN as f64 && missing < i64::MAX as f64
        }
        _ => fits_every_integer_column,
    }
}

/// The SQL expression shapes supported as aggregate arguments.
/// `Coalesce` keeps the field and constant default separate so they can become the Tantivy field
/// and `missing` value independently.
enum AggregateFieldExpression {
    Direct(*mut pg_sys::Node),
    Coalesce {
        field: *mut pg_sys::Node,
        default: *mut pg_sys::Node,
    },
}

impl AggregateFieldExpression {
    unsafe fn from_node(expr: *mut pg_sys::Node) -> anyhow::Result<Self> {
        // Tantivy counts array elements, but SQL COUNT(array) counts non-NULL rows.
        // Empty and all-NULL arrays have no stored values, so even a field-exists
        // filter cannot recover the SQL count. Leave these aggregates to Postgres.
        // TODO(https://github.com/paradedb/paradedb/issues/7187): Re-enable COUNT(array)
        // pushdown once outer array presence is preserved in fast fields.
        if pg_sys::get_base_element_type(pg_sys::exprType(expr)) != pg_sys::InvalidOid {
            bail!("aggregate pushdown is not supported for array columns");
        }

        let Some(coalesce) = nodecast!(CoalesceExpr, expr) else {
            return Ok(Self::Direct(expr));
        };

        let args = PgList::<pg_sys::Node>::from_pg((*coalesce).args);
        let field = args
            .get_ptr(0)
            .context("COALESCE expression missing first argument")?;
        let default = args
            .get_ptr(1)
            .context("COALESCE expression missing second argument")?;

        Ok(Self::Coalesce { field, default })
    }

    fn field_expression(&self) -> *mut pg_sys::Node {
        match self {
            Self::Direct(field) | Self::Coalesce { field, .. } => *field,
        }
    }

    unsafe fn field_name(&self, context: VarContext) -> anyhow::Result<FieldName> {
        let expression = self.field_expression();
        if let Some(field_name) = find_one_fieldname(context, expression) {
            return Ok(field_name);
        }

        let Self::Coalesce { .. } = self else {
            bail!(
                "argument to aggregate function is neither a direct column reference nor a COALESCE expression"
            );
        };
        let var = <*mut pg_sys::Var>::unwrap_from_expr(expression as *mut pg_sys::Expr)
            .context("first argument of COALESCE must resolve to a field")?;
        let (heaprelid, varattno) = context.var_relation(var);
        fieldname_from_var(heaprelid, varattno)
            .context("first argument of COALESCE must resolve to a field")
    }
}

#[cfg(test)]
mod tests {
    use super::{F64Lossless, missing_fits_every_column};
    use crate::api::FieldName;
    use crate::schema::SearchFieldType;
    use pgrx::pg_sys;

    #[test]
    fn test_missing_fits_every_column() {
        const TWO_POW_63: f64 = 9_223_372_036_854_775_808.0;
        let float = Some(SearchFieldType::F64(pg_sys::FLOAT8OID));
        let int = Some(SearchFieldType::I64(pg_sys::INT8OID));
        let json = Some(SearchFieldType::Json(pg_sys::JSONBOID));
        let fits = |field: &str, field_type: Option<SearchFieldType>, missing: f64| {
            missing_fits_every_column(&FieldName::from(field), field_type, missing)
        };

        for missing in [1.5, -1.5, -1.0, 0.0, TWO_POW_63] {
            assert!(fits("x", float, missing), "{missing}");
        }
        for missing in [2.0, -1.0, -0.0, i64::MIN as f64, TWO_POW_63 / 2.0] {
            assert!(fits("n", int, missing), "{missing}");
        }
        for missing in [1.5, -0.5, TWO_POW_63] {
            assert!(!fits("n", int, missing), "{missing}");
        }
        for (field, field_type) in [("metadata.score", json), ("n", None)] {
            for missing in [0.0, 2.0, TWO_POW_63 / 2.0] {
                assert!(fits(field, field_type, missing), "{field} {missing}");
            }
            for missing in [-1.0, 1.5, TWO_POW_63] {
                assert!(!fits(field, field_type, missing), "{field} {missing}");
            }
        }
        // A JSON path's column comes from its values, whatever type the root field has.
        assert!(!fits("metadata.score", float, 1.5));
        for field_type in [float, int, json, None] {
            for missing in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
                assert!(!fits("x", field_type, missing), "{missing}");
            }
        }
    }

    #[test]
    fn test_f64_lossless_integer_boundaries() {
        for value in [0_u64, 1 << 53, (1 << 53) + 2, 1 << 63] {
            assert_eq!(value.to_f64_lossless(), Some(value as f64));
        }
        for value in [(1_u64 << 53) + 1, u64::MAX] {
            assert_eq!(value.to_f64_lossless(), None);
        }
        for value in [0_i64, 1 << 53, -(1 << 53), i64::MIN] {
            assert_eq!(value.to_f64_lossless(), Some(value as f64));
        }
        for value in [(1_i64 << 53) + 1, -((1 << 53) + 1), i64::MAX] {
            assert_eq!(value.to_f64_lossless(), None);
        }
    }
}
