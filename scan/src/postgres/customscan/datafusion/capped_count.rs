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

//! `pdb_capped_count`: a count of rows that is exact up to a limit.
//!
//! A `{"count": {"up_to": N}}` over a join runs as `pdb_capped_count(N)`. It
//! counts every row it is given, with `count`'s accumulators: the limit is its
//! argument so that it stays with the count through planning and plan
//! serialization. [`CappedCountsRule`] reads it to end the input of an
//! aggregate of these counts once every count is above its limit. A count
//! above its limit is only known to be above it.
//!
//! It is emitted only by the planner, never from user SQL.
//!
//! [`CappedCountsRule`]: crate::scan::capped_counts_rule::CappedCountsRule

use std::sync::{Arc, LazyLock};

use arrow_schema::{DataType, Field, FieldRef};
use datafusion::common::ScalarValue;
use datafusion::error::Result;
use datafusion::functions_aggregate::count::Count;
use datafusion::logical_expr::function::{AccumulatorArgs, StateFieldsArgs};
use datafusion::logical_expr::utils::AggregateOrderSensitivity;
use datafusion::logical_expr::{
    Accumulator, AggregateUDF, AggregateUDFImpl, Signature, Volatility,
};
use datafusion::physical_expr::aggregate::AggregateFunctionExpr;
use datafusion::physical_expr::expressions::Literal;

use super::reject_distinct;

pub const CAPPED_COUNT_NAME: &str = "pdb_capped_count";

static CAPPED_COUNT: LazyLock<Arc<AggregateUDF>> =
    LazyLock::new(|| Arc::new(AggregateUDF::from(CappedCount::default())));

pub fn capped_count_udaf() -> Arc<AggregateUDF> {
    Arc::clone(&CAPPED_COUNT)
}

/// The limit of `aggregate`, when it is a `pdb_capped_count`.
pub fn up_to(aggregate: &AggregateFunctionExpr) -> Option<u64> {
    if aggregate.fun().name() != CAPPED_COUNT_NAME {
        return None;
    }
    let arguments = aggregate.expressions();
    match arguments.first()?.downcast_ref::<Literal>()?.value() {
        ScalarValue::UInt64(up_to) => *up_to,
        _ => None,
    }
}

#[derive(Debug, PartialEq, Eq, Hash)]
pub struct CappedCount {
    signature: Signature,
    inner: Count,
}

impl Default for CappedCount {
    fn default() -> Self {
        Self {
            signature: Signature::exact(vec![DataType::UInt64], Volatility::Immutable),
            inner: Count::default(),
        }
    }
}

impl AggregateUDFImpl for CappedCount {
    fn name(&self) -> &str {
        CAPPED_COUNT_NAME
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, arg_types: &[DataType]) -> Result<DataType> {
        self.inner.return_type(arg_types)
    }

    fn return_field(&self, _arg_fields: &[FieldRef]) -> Result<FieldRef> {
        Ok(Arc::new(Field::new(self.name(), DataType::Int64, false)))
    }

    fn state_fields(&self, args: StateFieldsArgs) -> Result<Vec<FieldRef>> {
        self.inner.state_fields(args)
    }

    fn default_value(&self, data_type: &DataType) -> Result<ScalarValue> {
        self.inner.default_value(data_type)
    }

    fn accumulator(&self, args: AccumulatorArgs) -> Result<Box<dyn Accumulator>> {
        reject_distinct(&args, CAPPED_COUNT_NAME)?;
        self.inner.accumulator(args)
    }

    fn order_sensitivity(&self) -> AggregateOrderSensitivity {
        AggregateOrderSensitivity::Insensitive
    }
}
