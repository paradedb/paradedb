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
#![allow(clippy::not_unsafe_ptr_arg_deref)]

//! A value that is either known at planning time (a SQL `Const`) or deferred
//! to execution time (a SQL `Param` from `EState::es_param_list_info`).
//!
//! # When to use which method
//!
//! | Situation | Method | Why |
//! |-----------|--------|-----|
//! | You own the value (`&mut self`) and will read it again later | `resolve_mut` | Converts Param → Static in place. All subsequent reads are zero-cost borrows. |
//! | You don't own the value (HashMap key, shared reference) | `resolve` | Returns an owned clone. Costs a heap alloc for String/complex types per call. |
//! | Planning time only, need the value if it's known | `static_value` | No EState needed. Returns `None` for Params — use `planning_estimate()` on `LimitOffset` for cost math. |
//!
//! # Rules of thumb
//!
//! 1. **Prefer `resolve_mut` in exec method `init()`.** TopK, Columnar,
//!    and JoinScan all have `&mut` access to their `LimitOffset`. Call
//!    `resolve_mut` once during init — every later access (EXPLAIN,
//!    iteration, batch sizing) gets the cached Static value for free.
//!
//! 2. **Use `resolve` only when `&mut` is unavailable.** The main case
//!    is `SnippetType` used as a HashMap key — you can't mutate a key.
//!    For everything else, prefer `resolve_mut`.
//!
//! 3. **Never call `resolve` in a per-tuple loop if you can help it.**
//!    For types like `String`, each call clones. If you're in a loop,
//!    either resolve once before the loop, or restructure so `resolve_mut`
//!    is viable.
//!
//! 4. **At planning time, don't try to resolve Params.** There's no
//!    EState yet. Use `static_value()` / `static_fetch()` and handle
//!    the `None` case (parameterized) with a fallback like
//!    `planning_estimate()`.
//!
//! 5. **Watch out for `nodecast!(Const, ...)` in new code.**
//!    If you're extracting a value from a PG expression node at planning
//!    time, ask: "will this work in GENERIC mode?" If the node could be a
//!    `Param`, use `ParameterizedValue::from_node` instead of `nodecast!`.
//!    If you genuinely need a compile-time constant (like
//!    `is_minmax_implicit_limit` checking for PG's `LIMIT 1` rewrite),
//!    `nodecast!` is correct — document why.

use crate::nodecast;
use crate::postgres::utils::strip_relabel;
use pgrx::{FromDatum, PgList, pg_sys};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::hash::{Hash, Hasher};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ParameterizedValue<T>
where
    T: Clone,
{
    Static(T),
    Param { param_id: i32 },
}

impl<T> fmt::Display for ParameterizedValue<T>
where
    T: Clone + fmt::Display,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ParameterizedValue::Static(v) => write!(f, "{v}"),
            ParameterizedValue::Param { param_id } => write!(f, "${param_id}"),
        }
    }
}

impl<T> ParameterizedValue<T>
where
    T: Clone + FromDatum,
{
    /// Extract a `ParameterizedValue<T>` from a Postgres expression node.
    ///
    /// Returns `None` if the node is null or cannot be interpreted as either
    /// a `Const` of type `T` or an extern `Param`.
    ///
    /// Recurses through `FuncExpr` (single arg), `RelabelType`, and
    /// `CoerceViaIO` wrappers — these are commonly inserted by the parser
    /// around LIMIT/OFFSET expressions for type coercion.
    pub fn from_node(node: *mut pg_sys::Node) -> Option<Self> {
        if node.is_null() {
            return None;
        }

        if let Some(const_node) = unsafe { nodecast!(Const, node) } {
            let value = unsafe {
                T::from_polymorphic_datum(
                    (*const_node).constvalue,
                    (*const_node).constisnull,
                    (*const_node).consttype,
                )?
            };
            return Some(ParameterizedValue::Static(value));
        }

        unwrap_to_extern_param_id(node).map(|param_id| ParameterizedValue::Param { param_id })
    }

    /// [`Self::from_node`] for a value that must be the node's own: a `Const` or
    /// an extern `Param`, under `RelabelType` wrappers only.
    ///
    /// Returns `None` for a parameter under a function call or a cast that
    /// converts it, whose result is not the parameter's value.
    pub fn from_bare_node(node: *mut pg_sys::Node) -> Option<Self> {
        let node = unsafe { strip_relabel(node) };
        let bare = unsafe { nodecast!(Const, node).is_some() || nodecast!(Param, node).is_some() };
        bare.then(|| Self::from_node(node)).flatten()
    }

    /// Resolve at execution time using the executor's parameter list.
    ///
    /// `Static(v)` returns `Some(v.clone())`.
    /// `Param { param_id }` reads the parameter from `estate.es_param_list_info`
    /// with [`fetch_extern_param`].
    /// Returns `None` if the parameter is null or out of range.
    pub fn resolve(&self, estate: *mut pg_sys::EState) -> Option<T> {
        match self {
            ParameterizedValue::Static(v) => Some(v.clone()),
            ParameterizedValue::Param { param_id } => {
                if estate.is_null() {
                    return None;
                }
                let param = fetch_extern_param(unsafe { (*estate).es_param_list_info }, *param_id)?;
                unsafe { T::from_polymorphic_datum(param.value, param.isnull, param.ptype) }
            }
        }
    }

    /// Returns the static value if this is `Static`, otherwise `None`.
    pub fn static_value(&self) -> Option<&T> {
        match self {
            ParameterizedValue::Static(v) => Some(v),
            _ => None,
        }
    }

    /// Returns true if this value is a `Param` (deferred to execution time).
    pub fn is_param(&self) -> bool {
        matches!(self, ParameterizedValue::Param { .. })
    }

    /// Resolve and convert `Param` → `Static` in place. Returns `&T`.
    ///
    /// On first call for a `Param`, resolves from `EState` and replaces
    /// `self` with `Static(value)`. Subsequent calls hit the static path
    /// at zero cost. Use this when `&mut self` is available (TopK,
    /// Columnar, JoinScan). Snippet configs use `resolve()` instead
    /// because `SnippetType` is a `HashMap` key and only `&self` is
    /// available there.
    pub fn resolve_mut(&mut self, estate: *mut pg_sys::EState) -> Option<&T> {
        if self.is_param() {
            let value = self.resolve(estate)?;
            *self = ParameterizedValue::Static(value);
        }
        self.static_value()
    }
}

// Manual Hash/Eq/PartialEq impls (rather than `derive`) so each trait bound is
// only required when the concrete `T` actually needs it. Several callers store
// `ParameterizedValue<T>` inside a `HashMap` key (e.g., snippet configs in
// `SnippetType`), so this is required for the type to be usable in those
// contexts. Two `Param { param_id: N }` values compare equal regardless of T,
// because the param ID is the only identity at planning time.
impl<T: Clone + PartialEq> PartialEq for ParameterizedValue<T> {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Static(a), Self::Static(b)) => a == b,
            (Self::Param { param_id: a }, Self::Param { param_id: b }) => a == b,
            _ => false,
        }
    }
}

impl<T: Clone + Eq> Eq for ParameterizedValue<T> {}

impl<T: Clone + Hash> Hash for ParameterizedValue<T> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        match self {
            Self::Static(v) => {
                0u8.hash(state);
                v.hash(state);
            }
            Self::Param { param_id } => {
                1u8.hash(state);
                param_id.hash(state);
            }
        }
    }
}

/// Read extern parameter `param_id` from `param_list` the way PostgreSQL's
/// `ExecEvalParamExtern` does: through the list's `paramFetch` hook when it
/// has one, else from its `params` array. PL/pgSQL's list has the hook and no
/// `params` array. Returns `None` if the list is null, `param_id` is out of
/// range, or the hook returns no parameter.
pub fn fetch_extern_param(
    param_list: pg_sys::ParamListInfo,
    param_id: i32,
) -> Option<pg_sys::ParamExternData> {
    if param_list.is_null() {
        return None;
    }
    let num_params = unsafe { (*param_list).numParams };
    if param_id < 1 || param_id > num_params {
        return None;
    }
    match unsafe { (*param_list).paramFetch } {
        Some(fetch) => {
            let mut workspace = pg_sys::ParamExternData::default();
            unsafe { fetch(param_list, param_id, false, &mut workspace).as_ref() }.copied()
        }
        None => {
            let params = unsafe { (*param_list).params.as_slice(num_params as usize) };
            Some(params[(param_id - 1) as usize])
        }
    }
}

/// Walk through commonly-inserted coercion wrappers to find an extern Param's
/// `paramid`. Returns `None` if the node is not (or does not wrap) a Param of
/// kind `PARAM_EXTERN`.
fn unwrap_to_extern_param_id(node: *mut pg_sys::Node) -> Option<i32> {
    if node.is_null() {
        return None;
    }

    if let Some(param) = unsafe { nodecast!(Param, node) } {
        let param = unsafe { &*param };
        if param.paramkind == pg_sys::ParamKind::PARAM_EXTERN {
            return Some(param.paramid);
        }
        return None;
    }

    if let Some(func_expr) = unsafe { nodecast!(FuncExpr, node) } {
        let args = unsafe { PgList::<pg_sys::Node>::from_pg((*func_expr).args) };
        if args.len() == 1 {
            return unwrap_to_extern_param_id(args.get_ptr(0).unwrap());
        }
    }

    if let Some(relabel) = unsafe { nodecast!(RelabelType, node) } {
        let relabel = unsafe { &*relabel };
        return unwrap_to_extern_param_id(relabel.arg.cast());
    }

    if let Some(coerce) = unsafe { nodecast!(CoerceViaIO, node) } {
        let coerce = unsafe { &*coerce };
        return unwrap_to_extern_param_id(coerce.arg.cast());
    }

    None
}
