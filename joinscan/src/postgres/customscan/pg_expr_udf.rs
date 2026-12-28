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
#![allow(unsafe_op_in_unsafe_fn)]

//! PgExprUdf — a DataFusion ScalarUDF wrapping PostgreSQL's ExecEvalExpr.
//!
//! This UDF takes one or more Arrow columns (the expression's input variables),
//! and for each row:
//! 1. Populates a Virtual tuple slot with the input values
//! 2. Calls ExecEvalExpr
//! 3. Collects the result into an output Arrow array
//!
//! The PG expression state is lazily initialized on the first invocation via
//! `OnceLock` and reused for all subsequent calls.
//!
//! All Datum↔Arrow conversion logic is delegated to
//! [`crate::postgres::types_arrow`] — this module is a consumer, not an
//! implementer of type conversions.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::OnceLock;

use datafusion::arrow::array::*;
use datafusion::arrow::datatypes::*;
use datafusion::common::{DataFusionError, Result};
use datafusion::logical_expr::{
    ColumnarValue, ScalarUDFImpl, Signature, TypeSignature, Volatility,
};
use pgrx::PgMemoryContexts;

use crate::postgres::customscan::datafusion::pdb_agg_udaf::debug_assert_single_document;
use crate::postgres::node::NodeExt;
use crate::postgres::types_arrow::udf_pg_type_to_arrow;
use pgrx::pg_sys;
use serde::{Deserialize, Serialize};

use super::expr_eval::{InputVarInfo, PreparedPgExpr};
use crate::postgres::types_arrow;
use crate::schema::SearchFieldType;

/// Prefix for PgExprUdf names. UDF names follow the pattern `{PREFIX}{index}`.
pub const PG_EXPR_UDF_PREFIX: &str = "pdb_eval_expr_";

/// How one UDF input column converts to a Datum when populating the
/// evaluation slot.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum InputDecode {
    /// Plain by-type conversion driven by the input var's `type_oid`.
    Plain,
    /// A storage-encoded column: a window-aggregate value (joinscan sentinel
    /// input) or a NUMERIC fast-field column. Values arrive in the storage
    /// encoding — native Int64/Float64, scaled i64, decimal bytes, or the
    /// numeric AVG count+sum blob — and route through
    /// `datafusion_agg_to_datum` instead of the plain conversion.
    StorageEncoded {
        is_avg: bool,
        field_type: Option<SearchFieldType>,
    },
    /// A `pdb.agg()` window value (joinscan sentinel input): the document as
    /// text, which reads back as the jsonb the expression takes. The plain
    /// conversion would make a jsonb string of it.
    JsonDocument,
}

/// Volatility classification of a wrapped PostgreSQL expression, mapped 1-to-1
/// onto DataFusion's [`Volatility`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum PgExprVolatility {
    #[default]
    Immutable,
    Stable,
    Volatile,
}

impl From<PgExprVolatility> for Volatility {
    fn from(volatility: PgExprVolatility) -> Self {
        match volatility {
            PgExprVolatility::Immutable => Volatility::Immutable,
            PgExprVolatility::Stable => Volatility::Stable,
            PgExprVolatility::Volatile => Volatility::Volatile,
        }
    }
}

/// A DataFusion ScalarUDF that wraps PostgreSQL's ExecEvalExpr.
#[derive(Serialize, Deserialize)]
pub struct PgExprUdf {
    name: String,
    /// Serialized PostgreSQL expression tree (from nodeToString)
    pg_expr_string: String,
    /// Input variable metadata with resolved type info from planning time
    input_vars: Vec<InputVarInfo>,
    /// Per-input conversion, aligned with `input_vars`.
    input_decodes: Vec<InputDecode>,
    /// PostgreSQL result type OID
    result_type_oid: pg_sys::Oid,
    /// PostgreSQL volatility classification (derived via `contain_volatile_functions`
    /// / `contain_mutable_functions`), used to build DataFusion's [`Signature`].
    #[serde(default)]
    volatility: PgExprVolatility,
    /// Arrow return type for UDF OUTPUT (preserves PG expression result type)
    #[serde(skip, default = "PgExprUdf::default_return_type")]
    return_type: DataType,
    /// Pre-computed DataFusion Signature (input types match Tantivy widening)
    #[serde(skip, default = "PgExprUdf::default_signature")]
    signature: Signature,
    /// Lazily initialized PG expression evaluation state, bound to the Postgres main thread.
    #[serde(skip)]
    initialized_state: OnceLock<crate::postgres::customscan::mpp::MainThread<PgExprState>>,
}

impl std::fmt::Debug for PgExprUdf {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PgExprUdf")
            .field("name", &self.name)
            .field("pg_expr_string", &self.pg_expr_string)
            .field("result_type_oid", &self.result_type_oid)
            .field("volatility", &self.volatility)
            .finish()
    }
}

impl PartialEq for PgExprUdf {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
            && self.pg_expr_string == other.pg_expr_string
            && self.result_type_oid == other.result_type_oid
            && self.volatility == other.volatility
    }
}

impl Eq for PgExprUdf {}

impl std::hash::Hash for PgExprUdf {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.name.hash(state);
        self.pg_expr_string.hash(state);
        self.result_type_oid.hash(state);
        self.volatility.hash(state);
    }
}

/// Cached PostgreSQL expression evaluation state.
/// Allocated in TopTransactionContext to survive across DataFusion batch boundaries, and wrapped
/// in [`crate::postgres::customscan::mpp::MainThread`] so it is only accessed or dropped on
/// the Postgres main thread.
struct PgExprState {
    expr_state: *mut pg_sys::ExprState,
    estate: *mut pg_sys::EState,
    econtext: *mut pg_sys::ExprContext,
    slot: *mut pg_sys::TupleTableSlot,
    owner: crate::postgres::resowner::ResourceOwnerStamp,
    json_doc_datums: RefCell<HashMap<usize, (pg_sys::Datum, bool)>>,
}

crate::impl_safe_drop!(PgExprState, |self| {
    let slot = self.slot;
    let econtext = self.econtext;
    let estate = self.estate;
    let mut cleaned = false;
    self.owner.run_if_live(|| unsafe {
        pg_sys::ExecDropSingleTupleTableSlot(slot);
        pg_sys::FreeExprContext(econtext, true);
        pg_sys::FreeExecutorState(estate);
        cleaned = true;
    });
    // We intentionally call `IsTransactionState()` here (rather than `ResourceOwnerStamp`) because
    // this fallback only runs after `self.owner.run_if_live(...)` saw that the originating
    // `ResourceOwner` was already released (e.g. a subtransaction or cursor failed), while
    // `TopTransactionContext` is still live: reclaim the `TopTransactionContext` allocations
    // without running `isCommit=true` `ExprContext` callbacks or `ResourceOwner` tupledesc
    // release.
    if !cleaned && unsafe { crate::postgres::utils::IsTransactionState() } {
        unsafe {
            pg_sys::FreeExprContext(econtext, false);
            pg_sys::MemoryContextDelete((*estate).es_query_cxt);
            pg_sys::pfree(slot.cast());
        }
    }
});

impl PgExprUdf {
    fn default_return_type() -> DataType {
        DataType::Utf8
    }

    /// Inputs are decoded per-column in `populate_slot`, so accept any arg
    /// types. `Nullary` covers UDFs over only constants (no input Vars),
    /// which `VariadicAny` alone rejects.
    fn signature_for(volatility: PgExprVolatility) -> Signature {
        Signature::one_of(
            vec![TypeSignature::VariadicAny, TypeSignature::Nullary],
            volatility.into(),
        )
    }

    fn default_signature() -> Signature {
        Self::signature_for(PgExprVolatility::default())
    }

    /// Returns the Arrow `DataType` for a PG result type OID if `PgExprUdf`
    /// can evaluate it, or `None` if unsupported. This is the single gate for
    /// whether an expression can be UDF-wrapped.
    pub fn get_result_type_to_arrow(oid: pg_sys::Oid) -> Option<DataType> {
        udf_pg_type_to_arrow(oid)
    }

    /// Hash the expression structure, constant values, and dynamically assigned
    /// catalog OIDs separately so UDF names are deterministic across platforms,
    /// databases, and PostgreSQL versions.
    ///
    /// Built-in `pg_catalog` OIDs (`< FirstNormalObjectId`) are hashed via
    /// `nodeToString` as-is; dynamically assigned OIDs (`>= FirstNormalObjectId`)
    /// are resolved to their schema-qualified catalog names and zeroed on the
    /// copy before `nodeToString`.
    ///
    /// # Safety
    /// `expr` must be a valid, non-null PostgreSQL expression tree.
    pub unsafe fn stable_name(tag: &str, expr: *mut pg_sys::Node) -> String {
        use std::hash::{Hash, Hasher};

        use crate::postgres::catalog::{CatalogObjectKind, lookup_stable_catalog_name};

        fn normalize_dynamic_oid(
            oid: &mut pg_sys::Oid,
            kind: CatalogObjectKind,
            hasher: &mut rustc_hash::FxHasher,
        ) {
            if oid.to_u32() < pg_sys::FirstNormalObjectId {
                return;
            }
            if let Some(name) = lookup_stable_catalog_name(kind, *oid) {
                (kind.tag(), name).hash(hasher);
                *oid = pg_sys::InvalidOid;
            }
        }

        let mut hasher = rustc_hash::FxHasher::default();
        let expr = pg_sys::copyObjectImpl(expr.cast()).cast::<pg_sys::Node>();
        expr.visit(|node| {
            if let Some(constant) = crate::nodecast!(Const, node) {
                let constant = &mut *constant;
                constant.constisnull.hash(&mut hasher);
                if !constant.constisnull {
                    pg_sys::datum_image_hash(
                        constant.constvalue,
                        constant.constbyval,
                        constant.constlen,
                    )
                    .hash(&mut hasher);
                    constant.constisnull = true;
                }
                normalize_dynamic_oid(
                    &mut constant.consttype,
                    CatalogObjectKind::Type,
                    &mut hasher,
                );
                normalize_dynamic_oid(
                    &mut constant.constcollid,
                    CatalogObjectKind::Collation,
                    &mut hasher,
                );
            } else if let Some(var) = crate::nodecast!(Var, node) {
                let var = &mut *var;
                normalize_dynamic_oid(&mut var.vartype, CatalogObjectKind::Type, &mut hasher);
                normalize_dynamic_oid(
                    &mut var.varcollid,
                    CatalogObjectKind::Collation,
                    &mut hasher,
                );
            } else if let Some(func) = crate::nodecast!(FuncExpr, node) {
                let func = &mut *func;
                normalize_dynamic_oid(&mut func.funcid, CatalogObjectKind::Func, &mut hasher);
                normalize_dynamic_oid(
                    &mut func.funcresulttype,
                    CatalogObjectKind::Type,
                    &mut hasher,
                );
                normalize_dynamic_oid(
                    &mut func.funccollid,
                    CatalogObjectKind::Collation,
                    &mut hasher,
                );
                normalize_dynamic_oid(
                    &mut func.inputcollid,
                    CatalogObjectKind::Collation,
                    &mut hasher,
                );
            } else if let Some(op) = crate::nodecast!(OpExpr, node)
                .or_else(|| crate::nodecast!(DistinctExpr, node))
                .or_else(|| crate::nodecast!(NullIfExpr, node))
            {
                let op = &mut *op;
                normalize_dynamic_oid(&mut op.opno, CatalogObjectKind::Operator, &mut hasher);
                normalize_dynamic_oid(&mut op.opfuncid, CatalogObjectKind::Func, &mut hasher);
                normalize_dynamic_oid(&mut op.opresulttype, CatalogObjectKind::Type, &mut hasher);
                normalize_dynamic_oid(&mut op.opcollid, CatalogObjectKind::Collation, &mut hasher);
                normalize_dynamic_oid(
                    &mut op.inputcollid,
                    CatalogObjectKind::Collation,
                    &mut hasher,
                );
            } else if let Some(saop) = crate::nodecast!(ScalarArrayOpExpr, node) {
                let saop = &mut *saop;
                normalize_dynamic_oid(&mut saop.opno, CatalogObjectKind::Operator, &mut hasher);
                normalize_dynamic_oid(&mut saop.opfuncid, CatalogObjectKind::Func, &mut hasher);
                normalize_dynamic_oid(&mut saop.hashfuncid, CatalogObjectKind::Func, &mut hasher);
                #[cfg(not(any(feature = "pg15", feature = "pg16")))]
                normalize_dynamic_oid(&mut saop.negfuncid, CatalogObjectKind::Func, &mut hasher);
                normalize_dynamic_oid(
                    &mut saop.inputcollid,
                    CatalogObjectKind::Collation,
                    &mut hasher,
                );
            } else if let Some(relabel) = crate::nodecast!(RelabelType, node) {
                let relabel = &mut *relabel;
                normalize_dynamic_oid(
                    &mut relabel.resulttype,
                    CatalogObjectKind::Type,
                    &mut hasher,
                );
                normalize_dynamic_oid(
                    &mut relabel.resultcollid,
                    CatalogObjectKind::Collation,
                    &mut hasher,
                );
            } else if let Some(coerce) = crate::nodecast!(CoerceViaIO, node) {
                let coerce = &mut *coerce;
                normalize_dynamic_oid(&mut coerce.resulttype, CatalogObjectKind::Type, &mut hasher);
                normalize_dynamic_oid(
                    &mut coerce.resultcollid,
                    CatalogObjectKind::Collation,
                    &mut hasher,
                );
            } else if let Some(coerce) = crate::nodecast!(ArrayCoerceExpr, node) {
                let coerce = &mut *coerce;
                normalize_dynamic_oid(&mut coerce.resulttype, CatalogObjectKind::Type, &mut hasher);
                normalize_dynamic_oid(
                    &mut coerce.resultcollid,
                    CatalogObjectKind::Collation,
                    &mut hasher,
                );
            } else if let Some(coerce) = crate::nodecast!(CoerceToDomain, node) {
                let coerce = &mut *coerce;
                normalize_dynamic_oid(&mut coerce.resulttype, CatalogObjectKind::Type, &mut hasher);
                normalize_dynamic_oid(
                    &mut coerce.resultcollid,
                    CatalogObjectKind::Collation,
                    &mut hasher,
                );
            } else if let Some(collate) = crate::nodecast!(CollateExpr, node) {
                let collate = &mut *collate;
                normalize_dynamic_oid(
                    &mut collate.collOid,
                    CatalogObjectKind::Collation,
                    &mut hasher,
                );
            } else if let Some(case_expr) = crate::nodecast!(CaseExpr, node) {
                let case_expr = &mut *case_expr;
                normalize_dynamic_oid(
                    &mut case_expr.casetype,
                    CatalogObjectKind::Type,
                    &mut hasher,
                );
                normalize_dynamic_oid(
                    &mut case_expr.casecollid,
                    CatalogObjectKind::Collation,
                    &mut hasher,
                );
            } else if let Some(coalesce) = crate::nodecast!(CoalesceExpr, node) {
                let coalesce = &mut *coalesce;
                normalize_dynamic_oid(
                    &mut coalesce.coalescetype,
                    CatalogObjectKind::Type,
                    &mut hasher,
                );
                normalize_dynamic_oid(
                    &mut coalesce.coalescecollid,
                    CatalogObjectKind::Collation,
                    &mut hasher,
                );
            } else if let Some(minmax) = crate::nodecast!(MinMaxExpr, node) {
                let minmax = &mut *minmax;
                normalize_dynamic_oid(&mut minmax.minmaxtype, CatalogObjectKind::Type, &mut hasher);
                normalize_dynamic_oid(
                    &mut minmax.minmaxcollid,
                    CatalogObjectKind::Collation,
                    &mut hasher,
                );
                normalize_dynamic_oid(
                    &mut minmax.inputcollid,
                    CatalogObjectKind::Collation,
                    &mut hasher,
                );
            } else if let Some(arr) = crate::nodecast!(ArrayExpr, node) {
                let arr = &mut *arr;
                normalize_dynamic_oid(&mut arr.array_typeid, CatalogObjectKind::Type, &mut hasher);
                normalize_dynamic_oid(
                    &mut arr.element_typeid,
                    CatalogObjectKind::Type,
                    &mut hasher,
                );
                normalize_dynamic_oid(
                    &mut arr.array_collid,
                    CatalogObjectKind::Collation,
                    &mut hasher,
                );
            } else if let Some(row) = crate::nodecast!(RowExpr, node) {
                let row = &mut *row;
                normalize_dynamic_oid(&mut row.row_typeid, CatalogObjectKind::Type, &mut hasher);
            }
        });
        crate::postgres::deparse::node_to_string_owned(expr).hash(&mut hasher);
        let short_hash = hasher.finish() as u32;
        format!("{PG_EXPR_UDF_PREFIX}{tag}_{short_hash:08x}")
    }

    /// Rebuild derived fields after deserialization.
    pub fn fixup_after_deserialize(&mut self) {
        self.return_type = types_arrow::udf_pg_type_to_arrow(self.result_type_oid)
            .expect("should always be a valid type");
        self.signature = Self::signature_for(self.volatility);
    }

    pub fn new(
        name: String,
        pg_expr_string: String,
        input_vars: Vec<InputVarInfo>,
        input_decodes: Vec<InputDecode>,
        result_type_oid: pg_sys::Oid,
        volatility: PgExprVolatility,
    ) -> Option<Self> {
        debug_assert_eq!(input_vars.len(), input_decodes.len());
        let return_type = types_arrow::udf_pg_type_to_arrow(result_type_oid)?;
        let signature = Self::signature_for(volatility);

        Some(Self {
            name,
            pg_expr_string,
            input_vars,
            input_decodes,
            result_type_oid,
            volatility,
            return_type,
            signature,
            initialized_state: OnceLock::new(),
        })
    }

    /// Lazily initialize PG expression state on first call.
    fn get_or_init_state(
        &self,
        token: crate::postgres::customscan::mpp::MainThreadToken,
    ) -> &PgExprState {
        self.initialized_state
            .get_or_init(|| {
                unsafe {
                    PgMemoryContexts::TopTransactionContext.switch_to(|_| {
                        let prepared =
                            PreparedPgExpr::from_serialized(&self.pg_expr_string, &self.input_vars);

                        let tupdesc = build_tupdesc_for_inputs(&self.input_vars);

                        // SAFETY: tupdesc is valid, TTSOpsVirtual is a static PG global.
                        let slot =
                            pg_sys::MakeSingleTupleTableSlot(tupdesc, &pg_sys::TTSOpsVirtual);

                        let estate = pg_sys::CreateExecutorState();
                        let econtext = pg_sys::CreateExprContext(estate);

                        // Use ecxt_innertuple because Var nodes are rewritten to INNER_VAR.
                        (*econtext).ecxt_innertuple = slot;

                        // SAFETY: expr_node is a valid deserialized+rewritten Node.
                        let expr_state =
                            pg_sys::ExecInitExpr(prepared.as_ptr(), std::ptr::null_mut());

                        let owner = crate::postgres::resowner::ResourceOwnerStamp::current();
                        let json_doc_datums = RefCell::new(HashMap::new());
                        crate::postgres::customscan::mpp::MainThread::new(PgExprState {
                            expr_state,
                            estate,
                            econtext,
                            slot,
                            owner,
                            json_doc_datums,
                        })
                    })
                }
            })
            .get(token)
    }
}

/// Populate a virtual tuple slot from Arrow input columns for one row.
///
/// # Safety
/// Caller must ensure `pg_state` pointers are valid and `row_idx` is in bounds.
unsafe fn populate_slot(
    pg_state: &PgExprState,
    args: &[ColumnarValue],
    input_vars: &[InputVarInfo],
    input_decodes: &[InputDecode],
    row_idx: usize,
) -> Result<()> {
    pg_sys::ExecClearTuple(pg_state.slot);
    for (col_idx, arg) in args.iter().enumerate() {
        let (val, null) = match &input_decodes[col_idx] {
            InputDecode::Plain => arrow_value_to_datum(arg, row_idx, input_vars[col_idx].type_oid)?,
            InputDecode::StorageEncoded { is_avg, field_type } => storage_value_to_datum(
                arg,
                row_idx,
                *is_avg,
                field_type.as_ref(),
                input_vars[col_idx].type_oid,
            )?,
            InputDecode::JsonDocument => {
                if let ColumnarValue::Array(array) = arg {
                    debug_assert_single_document(array.as_ref());
                }
                let mut cached = pg_state.json_doc_datums.borrow_mut();
                match cached.get(&col_idx) {
                    Some(res) => *res,
                    None => {
                        // Reused across batches, so it must outlive the current context:
                        // allocate in this state's own query context, which
                        // FreeExecutorState releases.
                        let res = PgMemoryContexts::For((*pg_state.estate).es_query_cxt)
                            .switch_to(|_| json_document_value_to_datum(arg, row_idx))?;
                        cached.insert(col_idx, res);
                        res
                    }
                }
            }
        };
        (*pg_state.slot).tts_values.add(col_idx).write(val);
        (*pg_state.slot).tts_isnull.add(col_idx).write(null);
    }
    (*pg_state.slot).tts_nvalid = args.len() as i16;
    pg_sys::ExecStoreVirtualTuple(pg_state.slot);
    Ok(())
}

/// Convert one row of a storage-encoded input column to a Datum of its PG
/// type, using the same decode as the scan's direct aggregate-output path.
unsafe fn storage_value_to_datum(
    arg: &ColumnarValue,
    row_idx: usize,
    is_avg: bool,
    field_type: Option<&SearchFieldType>,
    type_oid: pg_sys::Oid,
) -> Result<(pg_sys::Datum, bool)> {
    use crate::postgres::customscan::aggregatescan::datafusion_project::datafusion_agg_to_datum;

    let maybe_datum = match arg {
        ColumnarValue::Array(array) => {
            datafusion_agg_to_datum(is_avg, field_type, type_oid, array.as_ref(), row_idx)
        }
        ColumnarValue::Scalar(scalar) => {
            let array = scalar.to_array()?;
            datafusion_agg_to_datum(is_avg, field_type, type_oid, array.as_ref(), 0)
        }
    }
    .map_err(|e| DataFusionError::Internal(format!("storage-encoded input decode failed: {e}")))?;
    Ok(match maybe_datum {
        Some(datum) => (datum, false),
        None => (pg_sys::Datum::null(), true),
    })
}

/// Convert one row of a `pdb.agg()` document column to a jsonb Datum.
unsafe fn json_document_value_to_datum(
    arg: &ColumnarValue,
    row_idx: usize,
) -> Result<(pg_sys::Datum, bool)> {
    use crate::postgres::customscan::datafusion::pdb_agg_udaf::json_document_to_datum;

    let maybe_datum = match arg {
        ColumnarValue::Array(array) => json_document_to_datum(array.as_ref(), row_idx),
        ColumnarValue::Scalar(scalar) => {
            let array = scalar.to_array()?;
            json_document_to_datum(array.as_ref(), 0)
        }
    }
    .map_err(|e| DataFusionError::Internal(format!("pdb.agg document decode failed: {e}")))?;
    Ok(match maybe_datum {
        Some(datum) => (datum, false),
        None => (pg_sys::Datum::null(), true),
    })
}

/// Single-pass Datum→Arrow conversion: evaluate the PG expression for each row
/// and append the result directly to an Arrow builder. No intermediate `Vec<Datum>`.
///
/// Follows the `fetch_ff_column!` pattern from `fast_fields_helper.rs`.
///
/// KEEP IN SYNC with [`PgExprUdf::get_result_type_to_arrow`] — every PG type
/// accepted by that gate must have a matching arm here, and vice versa.
macro_rules! eval_expr_to_arrow {
    (
        $self_:expr, $num_rows:expr, $pg_state:expr, $args:expr, $input_vars:expr,
        $( $pg_type:pat => $convert:expr => $builder_init:expr ),* $(,)?
    ) => {
        match $self_.result_type_oid {
            $(
                $pg_type => {
                    let mut builder = $builder_init;
                    for row_idx in 0..$num_rows {
                        unsafe {
                            populate_slot(
                                $pg_state,
                                $args,
                                $input_vars,
                                &$self_.input_decodes,
                                row_idx,
                            )?;
                            let mut is_null = false;
                            let datum = pg_sys::ExecEvalExpr(
                                $pg_state.expr_state,
                                $pg_state.econtext,
                                &mut is_null,
                            );
                            if is_null {
                                builder.append_null();
                            } else {
                                builder.append_value($convert(datum));
                            }
                        }
                    }
                    std::sync::Arc::new(builder.finish()) as std::sync::Arc<dyn Array>
                }
            )*
            other => {
                debug_assert!(
                    Self::get_result_type_to_arrow(other).is_none(),
                    "PgExprUdf::get_result_type_to_arrow accepts OID {other} but \
                     eval_expr_to_arrow! has no branch for it — keep the two in sync"
                );
                return Err(DataFusionError::Internal(format!(
                    "PgExprUdf: unsupported result type OID {other} — \
                     PgExprUdf::get_result_type_to_arrow must gate wrapping before this point"
                )));
            }
        }
    };
}

impl ScalarUDFImpl for PgExprUdf {
    fn name(&self) -> &str {
        &self.name
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        Ok(self.return_type.clone())
    }

    /// NOTE: This must be kept in sync with `types_arrow::pg_type_to_arrow`
    fn invoke_with_args(
        &self,
        args: datafusion::logical_expr::ScalarFunctionArgs,
    ) -> Result<ColumnarValue> {
        crate::postgres::customscan::mpp::try_run_on_main_thread(|token| {
            let pg_state = self.get_or_init_state(token);

            // A UDF over only constants has no input Vars — that's valid.
            // ExecEvalExpr evaluates it with an empty slot.

            let n = args.number_rows;
            let arg_values = &args.args;

            let arrow_array = eval_expr_to_arrow!(
                self, n, pg_state, arg_values, &self.input_vars,
                pg_sys::BOOLOID   => |d: pg_sys::Datum| d.value() != 0                    => BooleanBuilder::with_capacity(n),
                pg_sys::INT2OID   => |d: pg_sys::Datum| d.value() as i16                  => Int16Builder::with_capacity(n),
                pg_sys::INT4OID   => |d: pg_sys::Datum| d.value() as i32                  => Int32Builder::with_capacity(n),
                pg_sys::INT8OID   => |d: pg_sys::Datum| d.value() as isize as i64         => Int64Builder::with_capacity(n),
                pg_sys::FLOAT4OID => |d: pg_sys::Datum| f32::from_bits(d.value() as u32)  => Float32Builder::with_capacity(n),
                pg_sys::FLOAT8OID => |d: pg_sys::Datum| f64::from_bits(d.value() as u64)  => Float64Builder::with_capacity(n),
                pg_sys::TEXTOID | pg_sys::VARCHAROID => |d: pg_sys::Datum| {
                    use pgrx::FromDatum;
                    String::from_datum(d, false).expect("non-null TEXT datum")
                } => StringBuilder::with_capacity(n, n * 32),
                pg_sys::NAMEOID => |d: pg_sys::Datum| {
                    pgrx::name_data_to_str(&*d.cast_mut_ptr::<pg_sys::NameData>())
                } => StringBuilder::with_capacity(n, n * 32),
            );

            Ok(ColumnarValue::Array(arrow_array))
        })
    }
}

// ---------------------------------------------------------------------------
// Helper functions
// ---------------------------------------------------------------------------

/// Build a TupleDescriptor matching the input variables.
///
/// # Safety
/// Caller must ensure PG memory context is suitable for allocation.
unsafe fn build_tupdesc_for_inputs(input_vars: &[InputVarInfo]) -> *mut pg_sys::TupleDescData {
    let natts = input_vars.len();
    let tupdesc = pg_sys::CreateTemplateTupleDesc(natts as i32);

    for (i, var_info) in input_vars.iter().enumerate() {
        pg_sys::TupleDescInitEntry(
            tupdesc,
            (i + 1) as pg_sys::AttrNumber,
            std::ptr::null(),
            var_info.type_oid,
            var_info.typmod,
            0,
        );
        pg_sys::TupleDescInitEntryCollation(
            tupdesc,
            (i + 1) as pg_sys::AttrNumber,
            var_info.collation,
        );
    }

    tupdesc
}

/// Convert an Arrow ColumnarValue at a given row to a PostgreSQL (Datum, is_null) pair.
///
/// This is DataFusion-specific (wraps ColumnarValue). The actual Arrow→Datum
/// conversion is delegated to [`types_arrow::arrow_array_to_datum`].
///
/// # Safety
/// Caller must ensure `row_idx` is in bounds for the array.
unsafe fn arrow_value_to_datum(
    col: &ColumnarValue,
    row_idx: usize,
    type_oid: pg_sys::Oid,
) -> Result<(pg_sys::Datum, bool)> {
    let pg_oid = pgrx::PgOid::from(type_oid);
    match col {
        ColumnarValue::Array(arr) => {
            if arr.is_null(row_idx) {
                Ok((pg_sys::Datum::from(0), true))
            } else {
                let datum = types_arrow::arrow_array_to_datum(arr.as_ref(), row_idx, pg_oid, None)
                    .map_err(|e| {
                        DataFusionError::Internal(format!("arrow_array_to_datum failed: {e}"))
                    })?
                    .ok_or_else(|| {
                        DataFusionError::Internal(format!(
                            "arrow_array_to_datum returned None for type OID {}",
                            type_oid
                        ))
                    })?;
                Ok((datum, false))
            }
        }
        ColumnarValue::Scalar(scalar) => {
            if scalar.is_null() {
                Ok((pg_sys::Datum::from(0), true))
            } else {
                let arr = scalar.to_array().map_err(|e| {
                    DataFusionError::Internal(format!("ScalarValue to array failed: {e}"))
                })?;
                let datum = types_arrow::arrow_array_to_datum(arr.as_ref(), 0, pg_oid, None)
                    .map_err(|e| {
                        DataFusionError::Internal(format!("arrow_array_to_datum failed: {e}"))
                    })?
                    .ok_or_else(|| {
                        DataFusionError::Internal(format!(
                            "arrow_array_to_datum returned None for type OID {}",
                            type_oid
                        ))
                    })?;
                Ok((datum, false))
            }
        }
    }
}
