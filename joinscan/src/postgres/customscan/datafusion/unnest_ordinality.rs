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

//! `pdb_list_ordinals(list)`: for every input list of length `n`, returns the
//! list `[1, 2, ..., n]` (a NULL list stays NULL).
//!
//! DataFusion's `Unnest` has no `WITH ORDINALITY` option. `LATERAL unnest(arr)
//! WITH ORDINALITY` is planned by computing `pdb_list_ordinals(arr)` next to
//! `arr` and unnesting both columns together: DataFusion zips the lists of a
//! multi-column unnest row by row, so each element is paired with its 1-based
//! position, exactly like PostgreSQL's ordinality column (`bigint`).

use std::sync::{Arc, LazyLock};

use arrow_array::builder::{Int64Builder, ListBuilder};
use arrow_array::cast::AsArray;
use arrow_array::{Array, ArrayRef};
use datafusion::arrow::datatypes::{DataType, Field};
use datafusion::common::{Result, ScalarValue};
use datafusion::error::DataFusionError;
use datafusion::logical_expr::{
    ColumnarValue, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature, Volatility,
};

pub const LIST_ORDINALS_UDF_NAME: &str = "pdb_list_ordinals";

fn ordinals_type() -> DataType {
    DataType::List(Arc::new(Field::new_list_field(DataType::Int64, true)))
}

/// Length of each row's list, or `None` for a NULL list.
fn list_lengths(array: &dyn Array) -> Result<Vec<Option<usize>>> {
    let lengths = match array.data_type() {
        DataType::List(_) => {
            let list = array.as_list::<i32>();
            (0..list.len())
                .map(|i| (!list.is_null(i)).then(|| list.value_length(i) as usize))
                .collect()
        }
        DataType::LargeList(_) => {
            let list = array.as_list::<i64>();
            (0..list.len())
                .map(|i| (!list.is_null(i)).then(|| list.value_length(i) as usize))
                .collect()
        }
        DataType::FixedSizeList(_, size) => {
            let list = array.as_fixed_size_list();
            (0..list.len())
                .map(|i| (!list.is_null(i)).then_some(*size as usize))
                .collect()
        }
        DataType::Null => vec![None; array.len()],
        other => {
            return Err(DataFusionError::Internal(format!(
                "{LIST_ORDINALS_UDF_NAME} expects a list argument, got {other}"
            )));
        }
    };
    Ok(lengths)
}

fn list_ordinals(array: &dyn Array) -> Result<ArrayRef> {
    let lengths = list_lengths(array)?;
    let total: usize = lengths.iter().flatten().sum();
    let mut builder = ListBuilder::with_capacity(Int64Builder::with_capacity(total), lengths.len());
    for length in lengths {
        match length {
            Some(n) => {
                for ordinal in 1..=n as i64 {
                    builder.values().append_value(ordinal);
                }
                builder.append(true);
            }
            None => builder.append_null(),
        }
    }
    Ok(Arc::new(builder.finish()))
}

#[derive(Debug, PartialEq, Eq, Hash)]
pub struct ListOrdinalsUdf {
    signature: Signature,
}

impl ScalarUDFImpl for ListOrdinalsUdf {
    fn name(&self) -> &str {
        LIST_ORDINALS_UDF_NAME
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        Ok(ordinals_type())
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let [arg] = args.args.as_slice() else {
            return Err(DataFusionError::Internal(format!(
                "{LIST_ORDINALS_UDF_NAME} expects one argument, got {}",
                args.args.len()
            )));
        };
        match arg {
            ColumnarValue::Array(array) => Ok(ColumnarValue::Array(list_ordinals(array)?)),
            ColumnarValue::Scalar(scalar) => {
                let array = list_ordinals(scalar.to_array_of_size(1)?.as_ref())?;
                Ok(ColumnarValue::Scalar(ScalarValue::try_from_array(
                    array.as_ref(),
                    0,
                )?))
            }
        }
    }
}

static LIST_ORDINALS_UDF: LazyLock<Arc<ScalarUDF>> = LazyLock::new(|| {
    Arc::new(ScalarUDF::new_from_impl(ListOrdinalsUdf {
        signature: Signature::any(1, Volatility::Immutable),
    }))
});

pub fn list_ordinals_udf() -> Arc<ScalarUDF> {
    Arc::clone(&LIST_ORDINALS_UDF)
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow_array::types::Int32Type;
    use arrow_array::{Int64Array, ListArray};

    fn ordinals_of(input: ListArray) -> Vec<Option<Vec<i64>>> {
        let out = list_ordinals(&input).unwrap();
        let out = out.as_list::<i32>();
        (0..out.len())
            .map(|i| {
                (!out.is_null(i)).then(|| {
                    let v = out.value(i);
                    let v = v.as_any().downcast_ref::<Int64Array>().unwrap();
                    v.values().to_vec()
                })
            })
            .collect()
    }

    #[test]
    fn positions_follow_list_lengths() {
        let input = ListArray::from_iter_primitive::<Int32Type, _, _>(vec![
            Some(vec![Some(20), Some(10), Some(20)]),
            Some(vec![]),
            None,
            Some(vec![None, Some(30)]),
        ]);
        assert_eq!(
            ordinals_of(input),
            vec![Some(vec![1, 2, 3]), Some(vec![]), None, Some(vec![1, 2])]
        );
    }
}
