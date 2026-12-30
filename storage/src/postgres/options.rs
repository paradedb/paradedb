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

use crate::index::remote;
use std::cell::{Cell, Ref, RefCell};
use std::ffi::{CStr, c_char};
use std::mem::offset_of;
use std::num::NonZeroUsize;
use std::ptr::null;
use std::rc::Rc;

use crate::api::{CTID_FIELD_NAME, FieldName, HashMap};
use crate::gucs;
use crate::index::synonym_index::is_synonym_index_relation;
use crate::parallel_worker::WorkerStyle;
use crate::postgres::catalog::synonym_rule_typoid;
use crate::postgres::utils::{ExtractedFieldAttribute, extract_field_attributes};
use crate::schema::{SearchFieldConfig, SearchFieldType, VectorQuantizationConfig};

use crate::gucs::{global_enable_background_merging, global_target_segment_count};
use anyhow::Result;
use pgrx::pg_sys::AsPgCStr;
use pgrx::*;
use serde::{Deserialize, Serialize};
use serde_json::Map;
use tokenizers::SearchTokenizer;
/* ADDING OPTIONS
 * in init(), call pg_sys::add_{type}_reloption (check postgres docs for what args you need)
 * add the corresponding entries to SearchIndexOptionsData struct definition
 * in amoptions(), add a relopt_parse_elt entry to the options array and change NUM_REL_OPTS
 * Note that for string options, postgres will give you the offset of the string, and you have to read the string
 * yourself (see get_tokenizer)
 */

/* READING OPTIONS
 * options are placed in relation.rd_options
 * As in ambuild(), cast relation.rd_options into SearchIndexOptionsData using PgBox
 * (because SearchIndexOptionsData is a postgres-allocated object) and use getters and setters
 */

const MIN_TARGET_SEGMENT_COUNT: usize = 4;
/// A partitioned build keeps one spill file buffer per partition open outside the worker budget,
/// and every partition carries its own segments as the index grows, so a count in the thousands
/// costs more than its pruning could pay back. The global GUC shares this bound.
pub const MAX_TARGET_SEGMENT_COUNT: i32 = 1024;

static mut RELOPT_KIND_PDB: pg_sys::relopt_kind::Type = 0;

#[allow(clippy::identity_op)]
pub const DEFAULT_FOREGROUND_LAYER_SIZES: &[u64] = &[];

#[allow(clippy::identity_op)]
pub const DEFAULT_BACKGROUND_LAYER_SIZES: &[u64] = &[
    100 * 1024,          // 100KB
    1 * 1024 * 1024,     // 1MB
    10 * 1024 * 1024,    // 10MB
    100 * 1024 * 1024,   // 100MB
    1000 * 1024 * 1024,  // 1GB
    10000 * 1024 * 1024, // 10GB
];

const DEFAULT_S3_MIN_SEGMENT_SIZE: u64 = 100 * 1024;
pub const DEFAULT_MUTABLE_SEGMENT_ROWS: usize = 1000;
pub const MAX_MUTABLE_SEGMENT_ROWS: usize = 10000;

pub const DEFAULT_TARGET_LEAF_SIZE: i32 = 400;
/// `0` chooses the training sample from `target_leaf_size` and `maintenance_work_mem`.
pub const DEFAULT_TRAINING_SAMPLE_RATIO: f64 = 0.32;
/// Default `replication`: every vector of a quantized IVF field in two clusters.
pub const DEFAULT_REPLICATION: i32 = 2;
/// Largest `replication` the IVF writer supports.
pub const MAX_REPLICATION: i32 = 2;

#[pg_guard]
extern "C-unwind" fn validate_text_fields(value: *const std::os::raw::c_char) {
    let json_str = cstr_to_rust_str(value);
    if json_str.is_empty() {
        return;
    }
    deserialize_config_fields(json_str, &SearchFieldConfig::text_from_json);
}

#[pg_guard]
extern "C-unwind" fn validate_inet_fields(value: *const std::os::raw::c_char) {
    let json_str = cstr_to_rust_str(value);
    if json_str.is_empty() {
        return;
    }
    deserialize_config_fields(json_str, &SearchFieldConfig::inet_from_json);
}

#[pg_guard]
extern "C-unwind" fn validate_numeric_fields(value: *const std::os::raw::c_char) {
    let json_str = cstr_to_rust_str(value);
    if json_str.is_empty() {
        return;
    }
    deserialize_config_fields(json_str, &SearchFieldConfig::numeric_from_json);
}

#[pg_guard]
extern "C-unwind" fn validate_boolean_fields(value: *const std::os::raw::c_char) {
    let json_str = cstr_to_rust_str(value);
    if json_str.is_empty() {
        return;
    }
    deserialize_config_fields(json_str, &SearchFieldConfig::boolean_from_json);
}

#[pg_guard]
extern "C-unwind" fn validate_json_fields(value: *const std::os::raw::c_char) {
    let json_str = cstr_to_rust_str(value);
    if json_str.is_empty() {
        return;
    }
    deserialize_config_fields(json_str, &SearchFieldConfig::json_from_json);
}

#[pg_guard]
extern "C-unwind" fn validate_range_fields(value: *const std::os::raw::c_char) {
    let json_str = cstr_to_rust_str(value);
    if json_str.is_empty() {
        return;
    }
    deserialize_config_fields(json_str, &SearchFieldConfig::range_from_json);
}

#[pg_guard]
extern "C-unwind" fn validate_datetime_fields(value: *const std::os::raw::c_char) {
    let json_str = cstr_to_rust_str(value);
    if json_str.is_empty() {
        return;
    }
    deserialize_config_fields(json_str, &SearchFieldConfig::date_from_json);
}

#[pg_guard]
extern "C-unwind" fn validate_quantization(value: *const std::os::raw::c_char) {
    if value.is_null() {
        return;
    }
    VectorQuantizationConfig::parse(&cstr_to_rust_str(value)).unwrap_or_else(|e| panic!("{e}"));
}

#[pg_guard]
extern "C-unwind" fn validate_sort_by(value: *const std::os::raw::c_char) {
    let sort_by_str = cstr_to_rust_str(value);
    if sort_by_str.is_empty() {
        return;
    }
    // Parse and validate the sort_by string (panics on invalid input)
    let _ = parse_sort_by_string(&sort_by_str);
}

#[pg_guard]
extern "C-unwind" fn validate_partition_by(value: *const std::os::raw::c_char) {
    let partition_by_str = cstr_to_rust_str(value);
    if partition_by_str.is_empty() {
        return;
    }

    let mut fields = 0;
    for part in partition_by_str.split(',') {
        if !part.trim().is_empty() {
            fields += 1;
        }
    }

    if fields == 0 {
        panic!("invalid partition_by value: must specify at least one field");
    }
}

#[pg_guard]
extern "C-unwind" fn validate_search_tokenizer(value: *const std::os::raw::c_char) {
    let s = cstr_to_rust_str(value);
    if s.is_empty() {
        return;
    }
    crate::api::tokenizers::tokenizer_from_expression(&s)
        .unwrap_or_else(|| panic!("invalid search_tokenizer: '{s}'"));
}

#[pg_guard]
extern "C-unwind" fn validate_layer_sizes(value: *const std::os::raw::c_char) {
    if value.is_null() {
        // a NULL value means we're to use whatever our defaults are
        return;
    }
    let cstr = unsafe { CStr::from_ptr(value) };
    let _ = get_layer_sizes(cstr.to_str().expect("`layer_sizes` must be valid UTF-8"))
        .collect::<Vec<_>>();
}

fn size_in_bytes(value: &str) -> i64 {
    unsafe {
        direct_function_call::<i64>(pg_sys::pg_size_bytes, &[value.into_datum()])
            .expect("`pg_size_bytes()` should not return NULL")
    }
}

fn get_layer_sizes(s: &str) -> impl Iterator<Item = u64> + use<'_> {
    s.split(",").filter_map(|part| {
        let size = u64::try_from(size_in_bytes(part)).ok();

        match size {
            Some(b) if b > 0 => Some(b),
            Some(0) => None,
            _ => panic!("a single layer size must be non-negative"),
        }
    })
}

#[inline]
fn cstr_to_rust_str(value: *const std::os::raw::c_char) -> String {
    if value.is_null() {
        return "".to_string();
    }

    unsafe { CStr::from_ptr(value) }
        .to_str()
        .expect("failed to parse fields as utf-8")
        .to_string()
}

thread_local! {
    static S3_OPTIONS_ALLOWED: Cell<bool> = const { Cell::new(false) };
}

// DefineIndex switches to the table owner before validating reloptions.
pub struct S3OptionsGuard(bool);

impl S3OptionsGuard {
    pub fn new(allowed: bool) -> Self {
        Self(S3_OPTIONS_ALLOWED.replace(allowed))
    }

    fn check() {
        if !S3_OPTIONS_ALLOWED.get() {
            pgrx::error!("changing S3 settings requires a superuser");
        }
    }
}

// We intentionally do NOT use `impl_safe_drop!` here because the thread-local permission must reset during unwinding.
impl Drop for S3OptionsGuard {
    fn drop(&mut self) {
        S3_OPTIONS_ALLOWED.set(self.0);
    }
}

#[pg_guard]
extern "C-unwind" fn validate_s3_profile(value: *const c_char) {
    if value.is_null() {
        return;
    }
    S3OptionsGuard::check();
    let name = cstr_to_rust_str(value);
    remote::profile(&name).unwrap_or_else(|e| pgrx::error!("{e}"));
}

#[pg_guard]
extern "C-unwind" fn validate_s3_min_segment_size(value: *const c_char) {
    if value.is_null() {
        return;
    }
    S3OptionsGuard::check();
    if size_in_bytes(&cstr_to_rust_str(value)) < 0 {
        pgrx::error!("s3_min_segment_size must be non-negative");
    }
}

const NUM_REL_OPTS: usize = 22;
#[pg_guard]
pub unsafe extern "C-unwind" fn amoptions(
    reloptions: pg_sys::Datum,
    validate: bool,
) -> *mut pg_sys::bytea {
    let options: [pg_sys::relopt_parse_elt; NUM_REL_OPTS] = [
        pg_sys::relopt_parse_elt {
            optname: "text_fields".as_pg_cstr(),
            opttype: pg_sys::relopt_type::RELOPT_TYPE_STRING,
            offset: std::mem::offset_of!(BM25IndexOptionsData, text_fields_offset) as i32,
            #[cfg(feature = "pg18")]
            isset_offset: 0,
        },
        pg_sys::relopt_parse_elt {
            optname: "inet_fields".as_pg_cstr(),
            opttype: pg_sys::relopt_type::RELOPT_TYPE_STRING,
            offset: std::mem::offset_of!(BM25IndexOptionsData, inet_fields_offset) as i32,
            #[cfg(feature = "pg18")]
            isset_offset: 0,
        },
        pg_sys::relopt_parse_elt {
            optname: "numeric_fields".as_pg_cstr(),
            opttype: pg_sys::relopt_type::RELOPT_TYPE_STRING,
            offset: std::mem::offset_of!(BM25IndexOptionsData, numeric_fields_offset) as i32,
            #[cfg(feature = "pg18")]
            isset_offset: 0,
        },
        pg_sys::relopt_parse_elt {
            optname: "boolean_fields".as_pg_cstr(),
            opttype: pg_sys::relopt_type::RELOPT_TYPE_STRING,
            offset: std::mem::offset_of!(BM25IndexOptionsData, boolean_fields_offset) as i32,
            #[cfg(feature = "pg18")]
            isset_offset: 0,
        },
        pg_sys::relopt_parse_elt {
            optname: "json_fields".as_pg_cstr(),
            opttype: pg_sys::relopt_type::RELOPT_TYPE_STRING,
            offset: std::mem::offset_of!(BM25IndexOptionsData, json_fields_offset) as i32,
            #[cfg(feature = "pg18")]
            isset_offset: 0,
        },
        pg_sys::relopt_parse_elt {
            optname: "range_fields".as_pg_cstr(),
            opttype: pg_sys::relopt_type::RELOPT_TYPE_STRING,
            offset: std::mem::offset_of!(BM25IndexOptionsData, range_fields_offset) as i32,
            #[cfg(feature = "pg18")]
            isset_offset: 0,
        },
        pg_sys::relopt_parse_elt {
            optname: "datetime_fields".as_pg_cstr(),
            opttype: pg_sys::relopt_type::RELOPT_TYPE_STRING,
            offset: std::mem::offset_of!(BM25IndexOptionsData, datetime_fields_offset) as i32,
            #[cfg(feature = "pg18")]
            isset_offset: 0,
        },
        pg_sys::relopt_parse_elt {
            optname: "quantization".as_pg_cstr(),
            opttype: pg_sys::relopt_type::RELOPT_TYPE_STRING,
            offset: std::mem::offset_of!(BM25IndexOptionsData, quantization_offset) as i32,
            #[cfg(feature = "pg18")]
            isset_offset: 0,
        },
        pg_sys::relopt_parse_elt {
            optname: "key_field".as_pg_cstr(),
            opttype: pg_sys::relopt_type::RELOPT_TYPE_STRING,
            offset: std::mem::offset_of!(BM25IndexOptionsData, key_field_offset) as i32,
            #[cfg(feature = "pg18")]
            isset_offset: 0,
        },
        pg_sys::relopt_parse_elt {
            optname: "s3_profile".as_pg_cstr(),
            opttype: pg_sys::relopt_type::RELOPT_TYPE_STRING,
            offset: offset_of!(BM25IndexOptionsData, s3_profile_offset) as i32,
            #[cfg(feature = "pg18")]
            isset_offset: 0,
        },
        pg_sys::relopt_parse_elt {
            optname: "s3_min_segment_size".as_pg_cstr(),
            opttype: pg_sys::relopt_type::RELOPT_TYPE_STRING,
            offset: offset_of!(BM25IndexOptionsData, s3_min_segment_size_offset) as i32,
            #[cfg(feature = "pg18")]
            isset_offset: 0,
        },
        pg_sys::relopt_parse_elt {
            optname: "layer_sizes".as_pg_cstr(),
            opttype: pg_sys::relopt_type::RELOPT_TYPE_STRING,
            offset: std::mem::offset_of!(BM25IndexOptionsData, layer_sizes_offset) as i32,
            #[cfg(feature = "pg18")]
            isset_offset: 0,
        },
        pg_sys::relopt_parse_elt {
            optname: "vector_router_quantization".as_pg_cstr(),
            opttype: pg_sys::relopt_type::RELOPT_TYPE_BOOL,
            offset: std::mem::offset_of!(BM25IndexOptionsData, vector_router_quantization) as i32,
            #[cfg(feature = "pg18")]
            isset_offset: 0,
        },
        pg_sys::relopt_parse_elt {
            optname: "replication".as_pg_cstr(),
            opttype: pg_sys::relopt_type::RELOPT_TYPE_INT,
            offset: std::mem::offset_of!(BM25IndexOptionsData, replication) as i32,
            #[cfg(feature = "pg18")]
            isset_offset: 0,
        },
        pg_sys::relopt_parse_elt {
            optname: "target_segment_count".as_pg_cstr(),
            opttype: pg_sys::relopt_type::RELOPT_TYPE_INT,
            offset: std::mem::offset_of!(BM25IndexOptionsData, target_segment_count) as i32,
            #[cfg(feature = "pg18")]
            isset_offset: 0,
        },
        pg_sys::relopt_parse_elt {
            optname: "background_layer_sizes".as_pg_cstr(),
            opttype: pg_sys::relopt_type::RELOPT_TYPE_STRING,
            offset: std::mem::offset_of!(BM25IndexOptionsData, background_layer_sizes_offset)
                as i32,
            #[cfg(feature = "pg18")]
            isset_offset: 0,
        },
        pg_sys::relopt_parse_elt {
            optname: "mutable_segment_rows".as_pg_cstr(),
            opttype: pg_sys::relopt_type::RELOPT_TYPE_INT,
            offset: std::mem::offset_of!(BM25IndexOptionsData, mutable_segment_rows) as i32,
            #[cfg(feature = "pg18")]
            isset_offset: 0,
        },
        pg_sys::relopt_parse_elt {
            optname: "sort_by".as_pg_cstr(),
            opttype: pg_sys::relopt_type::RELOPT_TYPE_STRING,
            offset: std::mem::offset_of!(BM25IndexOptionsData, sort_by_offset) as i32,
            #[cfg(feature = "pg18")]
            isset_offset: 0,
        },
        pg_sys::relopt_parse_elt {
            optname: "search_tokenizer".as_pg_cstr(),
            opttype: pg_sys::relopt_type::RELOPT_TYPE_STRING,
            offset: std::mem::offset_of!(BM25IndexOptionsData, search_tokenizer_offset) as i32,
            #[cfg(feature = "pg18")]
            isset_offset: 0,
        },
        pg_sys::relopt_parse_elt {
            optname: "target_leaf_size".as_pg_cstr(),
            opttype: pg_sys::relopt_type::RELOPT_TYPE_INT,
            offset: std::mem::offset_of!(BM25IndexOptionsData, target_leaf_size) as i32,
            #[cfg(feature = "pg18")]
            isset_offset: 0,
        },
        pg_sys::relopt_parse_elt {
            optname: "training_sample_ratio".as_pg_cstr(),
            opttype: pg_sys::relopt_type::RELOPT_TYPE_REAL,
            offset: std::mem::offset_of!(BM25IndexOptionsData, training_sample_ratio) as i32,
            #[cfg(feature = "pg18")]
            isset_offset: 0,
        },
        pg_sys::relopt_parse_elt {
            optname: "partition_by".as_pg_cstr(),
            opttype: pg_sys::relopt_type::RELOPT_TYPE_STRING,
            offset: std::mem::offset_of!(BM25IndexOptionsData, partition_by_offset) as i32,
            #[cfg(feature = "pg18")]
            isset_offset: 0,
        },
    ];
    build_relopts(reloptions, validate, options)
}

unsafe fn build_relopts(
    reloptions: pg_sys::Datum,
    validate: bool,
    options: [pg_sys::relopt_parse_elt; NUM_REL_OPTS],
) -> *mut pg_sys::bytea {
    let rdopts = pg_sys::build_reloptions(
        reloptions,
        validate,
        RELOPT_KIND_PDB,
        std::mem::size_of::<BM25IndexOptionsData>(), // TODO: proper size calculator
        options.as_ptr(),
        NUM_REL_OPTS as i32,
    );

    rdopts as *mut pg_sys::bytea
}

#[derive(Debug, Clone, Default)]
struct LazyInfo {
    // these are ordered in an order that's likely most common to least common
    text: Rc<RefCell<Option<HashMap<FieldName, SearchFieldConfig>>>>,
    numeric: Rc<RefCell<Option<HashMap<FieldName, SearchFieldConfig>>>>,
    datetime: Rc<RefCell<Option<HashMap<FieldName, SearchFieldConfig>>>>,
    boolean: Rc<RefCell<Option<HashMap<FieldName, SearchFieldConfig>>>>,
    json: Rc<RefCell<Option<HashMap<FieldName, SearchFieldConfig>>>>,
    range: Rc<RefCell<Option<HashMap<FieldName, SearchFieldConfig>>>>,
    inet: Rc<RefCell<Option<HashMap<FieldName, SearchFieldConfig>>>>,

    attributes: Rc<RefCell<HashMap<FieldName, ExtractedFieldAttribute>>>,
    synonym_rule_field: Rc<RefCell<Option<Option<FieldName>>>>,
}

/// Identifies a PostgreSQL heap column (`(relid, attnum)`) in `pg_statistic`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeapStatTarget {
    pub relid: pg_sys::Oid,
    pub attnum: pg_sys::AttrNumber,
}

#[derive(Clone, Debug)]
pub struct BM25IndexOptions {
    indexrel: pg_sys::Relation,
    lazy: LazyInfo,
}

impl BM25IndexOptions {
    pub unsafe fn from_relation(indexrel: pg_sys::Relation) -> Self {
        assert!(!indexrel.is_null());
        Self {
            indexrel,
            lazy: LazyInfo::default(),
        }
    }

    pub fn s3_profile(&self) -> Option<String> {
        let data = self.options_data();
        (data.s3_profile_offset != 0).then(|| data.get_str(data.s3_profile_offset, String::new()))
    }

    pub fn s3_min_segment_size(&self) -> u64 {
        let data = self.options_data();
        if data.s3_min_segment_size_offset == 0 {
            return DEFAULT_S3_MIN_SEGMENT_SIZE;
        }
        let value = data.get_str(data.s3_min_segment_size_offset, String::new());
        u64::try_from(size_in_bytes(&value)).expect("s3_min_segment_size must be non-negative")
    }

    pub fn foreground_layer_sizes(&self) -> Vec<u64> {
        self.options_data().foreground_layer_sizes()
    }

    pub fn background_layer_sizes(&self) -> Vec<u64> {
        if !global_enable_background_merging() {
            return vec![];
        }

        self.options_data().background_layer_sizes()
    }

    /// Whether new vector segments use one-bit router codes and exact reranking.
    /// Captured in stored index settings during creation or rebuilding.
    pub fn vector_router_quantization(&self) -> bool {
        self.options_data().vector_router_quantization
    }

    /// Number of IVF clusters new quantized IVF segments assign each vector to: 1, or 2 with a
    /// second cluster. Captured in stored index settings during creation or rebuilding.
    pub fn replication(&self) -> u8 {
        self.options_data().replication as u8
    }

    pub(super) fn default_target_segment_count(&self) -> usize {
        default_target_segment_count(WorkerStyle::Query.max(), self.partition_by().len())
    }

    /// The setting alone. `PgSearchRelation::explicit_target_segment_count` also knows the kind
    /// of the index.
    pub(super) fn explicit_target_segment_count(&self) -> Option<usize> {
        let global_tsc = global_target_segment_count();
        if global_tsc != 0 {
            return Some(global_tsc as usize);
        }
        self.options_data()
            .target_segment_count()
            .map(|count| count as usize)
    }

    /// The setting alone. `PgSearchRelation::mutable_segment_rows` also knows the kind of the
    /// index.
    pub(super) fn mutable_segment_rows(&self) -> Option<NonZeroUsize> {
        match gucs::global_mutable_segment_rows() {
            Some(rows) if rows > 0 => NonZeroUsize::new(rows),
            Some(0) => None,
            _ => self.options_data().mutable_segment_rows(),
        }
    }

    /// Returns the configured target vectors per clustering leaf on the full
    /// dataset. Tantivy scales this by `training_sample_ratio` during training.
    pub fn target_leaf_size(&self) -> usize {
        self.options_data().target_leaf_size()
    }

    /// Configured `training_sample_ratio`: `None` when `0` (automatic), or `Some(ratio)` when
    /// explicitly set above `0`.
    pub fn training_sample_ratio(&self) -> Option<f32> {
        self.options_data().training_sample_ratio()
    }

    /// Returns the sort_by configuration.
    /// - Not specified: defaults to `ctid ASC NULLS FIRST`
    /// - "none": returns empty vec (no sorting)
    /// - Otherwise: returns parsed sort fields
    pub fn sort_by(&self) -> Vec<SortByField> {
        self.options_data().sort_by()
    }

    pub fn partition_by(&self) -> Vec<FieldName> {
        let options = self.options_data();
        if options.partition_by_offset != 0 {
            return options.partition_by();
        }
        self.attributes()
            .iter()
            .filter(|(_, attr)| matches!(attr.tantivy_type, SearchFieldType::Vector(..)))
            .map(|(name, _)| name.clone())
            .collect()
    }

    pub fn search_tokenizer(&self) -> Option<SearchTokenizer> {
        self.options_data().search_tokenizer()
    }

    /// The rule column of a synonym index, its one key column, typed `pdb.synonym_rule`.
    pub fn synonym_rule_field(&self) -> Option<FieldName> {
        if self.lazy.synonym_rule_field.borrow().is_none() {
            let field = unsafe { is_synonym_index_relation(self.indexrel) }
                .then(|| self.synonym_rule_columns().into_iter().next())
                .flatten();
            *self.lazy.synonym_rule_field.borrow_mut() = Some(field);
        }
        self.lazy.synonym_rule_field.borrow().clone().flatten()
    }

    /// The fields that read a `pdb.synonym_rule` column, in any index.
    pub fn synonym_rule_columns(&self) -> Vec<FieldName> {
        let Some(typoid) = synonym_rule_typoid() else {
            return Vec::new();
        };
        // A tokenizer cast hides the domain in the field's types, so the type comes from the heap
        // column the field reads.
        let heaprelid = unsafe { (*(*self.indexrel).rd_index).indrelid };
        self.attributes()
            .iter()
            .filter(|(_, attr)| {
                attr.source.heap_attno().is_some_and(|attno| {
                    let attnum = (attno + 1) as pg_sys::AttrNumber;
                    unsafe { pg_sys::get_atttype(heaprelid, attnum) == typoid }
                })
            })
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// Returns the OID of the heap relation indexed by this ParadeDB index, when backed by a live
    /// PostgreSQL index relation.
    pub(crate) fn heap_relid(&self) -> Option<pg_sys::Oid> {
        if self.indexrel.is_null() {
            return None;
        }
        let rd_index = unsafe { (*self.indexrel).rd_index };
        if rd_index.is_null() {
            return None;
        }
        let relid = unsafe { (*rd_index).indrelid };
        (relid != pg_sys::InvalidOid).then_some(relid)
    }

    /// Returns either the config explicitly set in the CREATE INDEX WITH options,
    /// falling back to the default config for the field type.
    pub fn field_config_or_default(&self, field_name: &FieldName) -> SearchFieldConfig {
        let mut config = self.field_config_or_type_default(field_name);
        if self.synonym_rule_field().as_ref() == Some(field_name) {
            config.set_synonym_rule_options();
        }
        config
    }

    fn field_config_or_type_default(&self, field_name: &FieldName) -> SearchFieldConfig {
        let field_type = self.get_field_type(field_name);
        match self.field_config(field_name) {
            Some(config) => match field_type {
                Some(SearchFieldType::Vector(_, dims, _)) => config.resolve_vector_defaults(dims),
                _ => config,
            },
            None => {
                let field_type = field_type.unwrap_or_else(|| {
                    panic!(
                        "field `{field_name}` is not configured in the CREATE INDEX WITH options"
                    )
                });
                field_type.default_config()
            }
        }
    }

    pub fn text_config(&self) -> Ref<'_, Option<HashMap<FieldName, SearchFieldConfig>>> {
        if self.lazy.text.borrow().is_none() {
            *self.lazy.text.borrow_mut() = Some(self.options_data().text_configs());
        }
        self.lazy.text.borrow()
    }

    pub fn numeric_config(&self) -> Ref<'_, Option<HashMap<FieldName, SearchFieldConfig>>> {
        if self.lazy.numeric.borrow().is_none() {
            *self.lazy.numeric.borrow_mut() = Some(self.options_data().numeric_configs());
        }
        self.lazy.numeric.borrow()
    }

    pub fn datetime_config(&self) -> Ref<'_, Option<HashMap<FieldName, SearchFieldConfig>>> {
        if self.lazy.datetime.borrow().is_none() {
            *self.lazy.datetime.borrow_mut() = Some(self.options_data().datetime_configs());
        }
        self.lazy.datetime.borrow()
    }

    pub fn boolean_config(&self) -> Ref<'_, Option<HashMap<FieldName, SearchFieldConfig>>> {
        if self.lazy.boolean.borrow().is_none() {
            *self.lazy.boolean.borrow_mut() = Some(self.options_data().boolean_configs());
        }
        self.lazy.boolean.borrow()
    }

    pub fn json_config(&self) -> Ref<'_, Option<HashMap<FieldName, SearchFieldConfig>>> {
        if self.lazy.json.borrow().is_none() {
            *self.lazy.json.borrow_mut() = Some(self.options_data().json_configs());
        }
        self.lazy.json.borrow()
    }

    pub fn range_config(&self) -> Ref<'_, Option<HashMap<FieldName, SearchFieldConfig>>> {
        if self.lazy.range.borrow().is_none() {
            *self.lazy.range.borrow_mut() = Some(self.options_data().range_configs());
        }
        self.lazy.range.borrow()
    }

    pub fn inet_config(&self) -> Ref<'_, Option<HashMap<FieldName, SearchFieldConfig>>> {
        if self.lazy.inet.borrow().is_none() {
            *self.lazy.inet.borrow_mut() = Some(self.options_data().inet_configs());
        }
        self.lazy.inet.borrow()
    }

    pub fn quantization(&self) -> Option<VectorQuantizationConfig> {
        self.options_data().quantization()
    }

    /// Resolves indexed types and explicit field options.
    fn field_config(&self, field_name: &FieldName) -> Option<SearchFieldConfig> {
        if field_name.is_ctid() {
            return Some(SearchFieldConfig::Numeric {
                indexed: true,
                fast: true,
                scale: None,
            });
        }

        let field_type = self.get_field_type(field_name);

        if matches!(field_type, Some(SearchFieldType::Vector(..))) {
            return Some(SearchFieldConfig::Vector {
                quantization: self.quantization(),
            });
        }

        if let Some(SearchFieldType::Tokenized(tokenizer_oid, typmod, inner_typoid)) = field_type {
            return SearchFieldConfig::from_tokenized_type(tokenizer_oid, typmod, inner_typoid);
        }

        self.text_config()
            .as_ref()
            .unwrap()
            .get(field_name)
            .cloned()
            .or_else(|| {
                self.numeric_config()
                    .as_ref()
                    .unwrap()
                    .get(field_name)
                    .cloned()
            })
            .or_else(|| {
                // `datetime_fields` only applies to fields stored as tantivy Date. Indexes
                // created by v0.24.1+ store datetimes as i64, where the option is deprecated
                // and must be discarded: its `SearchFieldConfig::Date` cannot be converted to
                // the tantivy options of an i64 field. The available options (fast) are already on
                // by default for i64 anyways.
                if !matches!(
                    self.get_field_type(field_name),
                    Some(SearchFieldType::Date(_))
                ) {
                    return None;
                }
                self.datetime_config()
                    .as_ref()
                    .unwrap()
                    .get(field_name)
                    .cloned()
            })
            .or_else(|| {
                self.boolean_config()
                    .as_ref()
                    .unwrap()
                    .get(field_name)
                    .cloned()
            })
            .or_else(|| {
                self.json_config()
                    .as_ref()
                    .unwrap()
                    .get(field_name)
                    .cloned()
            })
            .or_else(|| {
                self.range_config()
                    .as_ref()
                    .unwrap()
                    .get(field_name)
                    .cloned()
            })
            .or_else(|| {
                self.inet_config()
                    .as_ref()
                    .unwrap()
                    .get(field_name)
                    .cloned()
            })
    }

    /// Returns a `Vec` of aliased text field names and their configs.
    pub fn aliased_text_configs(&self) -> Vec<(FieldName, SearchFieldConfig)> {
        if self.lazy.text.borrow().is_none() {
            *self.lazy.text.borrow_mut() = Some(self.options_data().text_configs());
        }

        self.lazy
            .text
            .borrow()
            .iter()
            .flatten()
            .filter_map(|(field_name, config)| {
                let alias = config.alias()?;
                match self
                    .attributes()
                    .get(&FieldName::from(alias.to_string())) {
                    None => None,
                    Some(ExtractedFieldAttribute { tantivy_type, ..}) => {
                        assert!(
                            matches!(tantivy_type, SearchFieldType::Text(_)),
                            "unexpected type `{tantivy_type:?}` for `{field_name}` aliasing `{alias}`.  Expecting `SearchFieldType::Text`"
                        );
                        Some((field_name.clone(), config.clone()))
                    }
                }
            })
            .collect()
    }

    /// Returns a `Vec` of aliased JSON field names and their configs.
    pub fn aliased_json_configs(&self) -> Vec<(FieldName, SearchFieldConfig)> {
        if self.lazy.json.borrow().is_none() {
            *self.lazy.json.borrow_mut() = Some(self.options_data().json_configs());
        }
        self.lazy
            .json
            .borrow()
            .iter()
            .flatten()
            .filter_map(|(field_name, config)| {
                let alias = config.alias()?;
                match self
                    .attributes()
                    .get(&FieldName::from(alias.to_string())) {
                    None => None,
                    Some(ExtractedFieldAttribute { tantivy_type, ..}) => {
                        assert!(
                            matches!(tantivy_type, SearchFieldType::Json(_)),
                            "unexpected type `{tantivy_type:?}` for `{field_name}` aliasing `{alias}`.  Expecting `SearchFieldType::Json`"
                        );
                        Some((field_name.clone(), config.clone()))
                    }
                }
            })
            .collect()
    }

    pub fn get_field_type(&self, field_name: &FieldName) -> Option<SearchFieldType> {
        if field_name.is_ctid() {
            // the "ctid" field isn't an attribute, per se, in the index itself
            // it's one we add directly, so we need to account for it here
            return Some(SearchFieldType::U64(pg_sys::TIDOID));
        }
        self.attributes()
            .get(field_name)
            .map(|ExtractedFieldAttribute { tantivy_type, .. }| *tantivy_type)
            // account for aliased fields
            .or_else(|| self.get_aliased_field_type(field_name))
    }

    fn get_aliased_field_type(&self, field_name: &FieldName) -> Option<SearchFieldType> {
        // this is an expensive thing to do
        for (aliased_field_name, config) in self
            .aliased_text_configs()
            .into_iter()
            .chain(self.aliased_json_configs())
        {
            if &aliased_field_name == field_name
                && let Some(alias) = config.alias()
            {
                return self.get_field_type(&FieldName::from(alias.to_string()));
            }
        }

        None
    }

    pub fn attributes(&self) -> Ref<'_, HashMap<FieldName, ExtractedFieldAttribute>> {
        if self.lazy.attributes.borrow().is_empty() {
            *self.lazy.attributes.borrow_mut() = unsafe { extract_field_attributes(self.indexrel) };
        }
        self.lazy.attributes.borrow()
    }

    pub fn is_multi_valued(&self, field_name: &FieldName) -> bool {
        if field_name.is_ctid() {
            return false;
        }

        let mut current_name = field_name.clone();
        loop {
            if let Some(attr) = self.attributes().get(&current_name) {
                let (_, is_array) = crate::postgres::utils::resolve_base_type(
                    PgOid::from_untagged(attr.inner_typoid),
                )
                .unwrap_or_else(|| panic!("failed to resolve base type for `{current_name}`"));

                return is_array
                    || matches!(
                        attr.tantivy_type,
                        SearchFieldType::Json(_) | SearchFieldType::Range(_)
                    );
            }

            let mut found_alias = false;
            for (aliased_name, config) in self
                .aliased_text_configs()
                .into_iter()
                .chain(self.aliased_json_configs())
            {
                if aliased_name == current_name
                    && let Some(alias) = config.alias()
                {
                    current_name = FieldName::from(alias.to_string());
                    found_alias = true;
                    break;
                }
            }

            if !found_alias {
                return false;
            }
        }
    }

    #[inline(always)]
    fn options_data(&self) -> &BM25IndexOptionsData {
        unsafe {
            if (*self.indexrel).rd_options.is_null() {
                &DEFAULT_INDEX_OPTIONS
            } else {
                &*((*self.indexrel).rd_options as *const BM25IndexOptionsData)
            }
        }
    }
}

// Postgres handles string options by placing each option offset bytes from the start of rdopts and
// plops the offset in the struct
#[repr(C)]
struct BM25IndexOptionsData {
    // varlena header (needed bc postgres treats this as bytea)
    vl_len_: i32,
    text_fields_offset: i32,
    numeric_fields_offset: i32,
    boolean_fields_offset: i32,
    json_fields_offset: i32,
    range_fields_offset: i32,
    datetime_fields_offset: i32,
    quantization_offset: i32,
    key_field_offset: i32, // Accepted for compatibility; never read.
    s3_profile_offset: i32,
    s3_min_segment_size_offset: i32,
    layer_sizes_offset: i32,
    inet_fields_offset: i32,
    target_segment_count: i32,
    background_layer_sizes_offset: i32,
    mutable_segment_rows: i32,
    sort_by_offset: i32,
    search_tokenizer_offset: i32,
    target_leaf_size: i32,
    training_sample_ratio: f64,
    partition_by_offset: i32,
    vector_router_quantization: bool,
    replication: i32,
}

static DEFAULT_INDEX_OPTIONS: BM25IndexOptionsData = BM25IndexOptionsData {
    vl_len_: 0,
    text_fields_offset: 0,
    numeric_fields_offset: 0,
    boolean_fields_offset: 0,
    json_fields_offset: 0,
    range_fields_offset: 0,
    datetime_fields_offset: 0,
    quantization_offset: 0,
    key_field_offset: 0,
    s3_profile_offset: 0,
    s3_min_segment_size_offset: 0,
    layer_sizes_offset: 0,
    inet_fields_offset: 0,
    target_segment_count: 0,
    background_layer_sizes_offset: 0,
    mutable_segment_rows: DEFAULT_MUTABLE_SEGMENT_ROWS as i32,
    sort_by_offset: 0,
    search_tokenizer_offset: 0,
    target_leaf_size: DEFAULT_TARGET_LEAF_SIZE,
    training_sample_ratio: DEFAULT_TRAINING_SAMPLE_RATIO,
    partition_by_offset: 0,
    vector_router_quantization: true,
    replication: DEFAULT_REPLICATION,
};

impl BM25IndexOptionsData {
    /// Returns the configured `layer_sizes`, split into a [`Vec<u64>`] of byte sizes.
    ///
    /// If none is applied to the index, the specified `default` sizes are used.
    pub fn foreground_layer_sizes(&self) -> Vec<u64> {
        let foreground_layer_sizes_str = self.get_str(self.layer_sizes_offset, Default::default());
        if foreground_layer_sizes_str.trim().is_empty() {
            return DEFAULT_FOREGROUND_LAYER_SIZES.to_vec();
        }
        get_layer_sizes(&foreground_layer_sizes_str).collect()
    }

    pub fn background_layer_sizes(&self) -> Vec<u64> {
        let background_layer_sizes_str =
            self.get_str(self.background_layer_sizes_offset, Default::default());
        if background_layer_sizes_str.trim().is_empty() {
            return DEFAULT_BACKGROUND_LAYER_SIZES.to_vec();
        }
        get_layer_sizes(&background_layer_sizes_str).collect()
    }

    pub fn target_segment_count(&self) -> Option<i32> {
        if self.target_segment_count == 0 {
            None
        } else {
            Some(self.target_segment_count)
        }
    }

    pub fn mutable_segment_rows(&self) -> Option<NonZeroUsize> {
        if self.mutable_segment_rows > 0 {
            NonZeroUsize::new(self.mutable_segment_rows as usize)
        } else {
            None
        }
    }

    /// Returns the configured target vectors per clustering leaf on the full
    /// dataset. Tantivy scales this by `training_sample_ratio` during training.
    pub fn target_leaf_size(&self) -> usize {
        self.target_leaf_size as usize
    }

    /// Returns the explicit fraction of vectors sampled for IVF training, or `None` when `0`
    /// selects automatic sizing.
    pub fn training_sample_ratio(&self) -> Option<f32> {
        (self.training_sample_ratio > 0.0).then_some(self.training_sample_ratio as f32)
    }

    /// Returns the sort_by configuration.
    /// - Empty string (not specified): defaults to `ctid ASC NULLS FIRST`
    /// - "none": returns empty vec (no sorting)
    /// - Otherwise: returns parsed sort fields
    ///
    /// Note: This is only called during index build, so the allocation for the
    /// default case is acceptable and not worth optimizing with a static.
    pub fn sort_by(&self) -> Vec<SortByField> {
        let sort_by_str = self.get_str(self.sort_by_offset, "".to_string());
        if sort_by_str.is_empty() {
            // Default: sort segments by ctid ascending so they're laid out in
            // heap (tid) order unless the user explicitly opts out with 'none'.
            return vec![SortByField::new(
                FieldName::from(CTID_FIELD_NAME),
                SortByDirection::Asc,
            )];
        }
        parse_sort_by_string(&sort_by_str)
    }

    pub fn partition_by(&self) -> Vec<FieldName> {
        let pb_str = self.get_str(self.partition_by_offset, "".to_string());
        if pb_str.is_empty() {
            vec![]
        } else {
            pb_str
                .split(',')
                .filter(|s| !s.trim().is_empty())
                .map(|s| FieldName::from(s.trim().to_string()))
                .collect()
        }
    }

    pub fn search_tokenizer(&self) -> Option<SearchTokenizer> {
        let expr = self.get_str(self.search_tokenizer_offset, "".to_string());
        if expr.is_empty() {
            return None;
        }
        crate::api::tokenizers::tokenizer_from_expression(&expr)
    }

    pub fn text_configs(&self) -> HashMap<FieldName, SearchFieldConfig> {
        self.deserialize_configs(self.text_fields_offset, &SearchFieldConfig::text_from_json)
    }

    fn inet_configs(&self) -> HashMap<FieldName, SearchFieldConfig> {
        self.deserialize_configs(self.inet_fields_offset, &SearchFieldConfig::inet_from_json)
    }

    pub fn numeric_configs(&self) -> HashMap<FieldName, SearchFieldConfig> {
        self.deserialize_configs(
            self.numeric_fields_offset,
            &SearchFieldConfig::numeric_from_json,
        )
    }

    pub fn boolean_configs(&self) -> HashMap<FieldName, SearchFieldConfig> {
        self.deserialize_configs(
            self.boolean_fields_offset,
            &SearchFieldConfig::boolean_from_json,
        )
    }

    pub fn json_configs(&self) -> HashMap<FieldName, SearchFieldConfig> {
        self.deserialize_configs(self.json_fields_offset, &SearchFieldConfig::json_from_json)
    }

    pub fn range_configs(&self) -> HashMap<FieldName, SearchFieldConfig> {
        self.deserialize_configs(
            self.range_fields_offset,
            &SearchFieldConfig::range_from_json,
        )
    }

    pub fn datetime_configs(&self) -> HashMap<FieldName, SearchFieldConfig> {
        self.deserialize_configs(
            self.datetime_fields_offset,
            &SearchFieldConfig::date_from_json,
        )
    }

    fn quantization(&self) -> Option<VectorQuantizationConfig> {
        if self.quantization_offset == 0 {
            return None;
        }
        let value = self.get_str(self.quantization_offset, String::new());
        Some(VectorQuantizationConfig::parse(&value).unwrap_or_else(|e| panic!("{e}")))
    }

    fn deserialize_configs(
        &self,
        offset: i32,
        parser: &dyn Fn(serde_json::Value) -> Result<SearchFieldConfig>,
    ) -> HashMap<FieldName, SearchFieldConfig> {
        let mut configs = HashMap::default();
        let config = self.get_str(offset, "".to_string());
        if !config.is_empty() {
            let mut deserialized = deserialize_config_fields(config, parser);
            for (field_name, config) in deserialized.drain() {
                configs.insert(field_name, config);
            }
        }
        configs
    }

    fn get_str(&self, offset: i32, default: String) -> String {
        if offset == 0 {
            default
        } else {
            let opts = self as *const _ as void_ptr as usize;
            let value =
                unsafe { CStr::from_ptr((opts + offset as usize) as *const std::os::raw::c_char) };

            value
                .to_str()
                .expect("value should be valid utf-8")
                .to_owned()
        }
    }
}

// it adds the tokenizer option to the list of relation options so we can parse it in amoptions
pub unsafe fn init() {
    // adding our own relopt type because zombodb does, but one of the built-in Postgres ones might be more appropriate
    RELOPT_KIND_PDB = pg_sys::add_reloption_kind();
    remote::init();
    pg_sys::add_string_reloption(
        RELOPT_KIND_PDB,
        "s3_profile".as_pg_cstr(),
        "Administrator-managed S3 storage profile".as_pg_cstr(),
        null(),
        Some(validate_s3_profile),
        pg_sys::AccessExclusiveLock as pg_sys::LOCKMODE,
    );
    pg_sys::add_string_reloption(
        RELOPT_KIND_PDB,
        "s3_min_segment_size".as_pg_cstr(),
        "Minimum immutable segment size to store in S3".as_pg_cstr(),
        null(),
        Some(validate_s3_min_segment_size),
        pg_sys::AccessExclusiveLock as pg_sys::LOCKMODE,
    );
    pg_sys::add_string_reloption(
        RELOPT_KIND_PDB,
        "text_fields".as_pg_cstr(),
        "JSON string specifying how text fields should be indexed".as_pg_cstr(),
        std::ptr::null(),
        Some(validate_text_fields),
        pg_sys::AccessExclusiveLock as pg_sys::LOCKMODE,
    );
    pg_sys::add_string_reloption(
        RELOPT_KIND_PDB,
        "numeric_fields".as_pg_cstr(),
        "JSON string specifying how numeric fields should be indexed".as_pg_cstr(),
        std::ptr::null(),
        Some(validate_numeric_fields),
        pg_sys::AccessExclusiveLock as pg_sys::LOCKMODE,
    );
    pg_sys::add_string_reloption(
        RELOPT_KIND_PDB,
        "boolean_fields".as_pg_cstr(),
        "JSON string specifying how boolean fields should be indexed".as_pg_cstr(),
        std::ptr::null(),
        Some(validate_boolean_fields),
        pg_sys::AccessExclusiveLock as pg_sys::LOCKMODE,
    );
    pg_sys::add_string_reloption(
        RELOPT_KIND_PDB,
        "json_fields".as_pg_cstr(),
        "JSON string specifying how JSON fields should be indexed".as_pg_cstr(),
        std::ptr::null(),
        Some(validate_json_fields),
        pg_sys::AccessExclusiveLock as pg_sys::LOCKMODE,
    );
    pg_sys::add_string_reloption(
        RELOPT_KIND_PDB,
        "range_fields".as_pg_cstr(),
        "JSON string specifying how range fields should be indexed".as_pg_cstr(),
        std::ptr::null(),
        Some(validate_range_fields),
        pg_sys::AccessExclusiveLock as pg_sys::LOCKMODE,
    );
    pg_sys::add_string_reloption(
        RELOPT_KIND_PDB,
        "datetime_fields".as_pg_cstr(),
        "JSON string specifying how date fields should be indexed".as_pg_cstr(),
        std::ptr::null(),
        Some(validate_datetime_fields),
        pg_sys::AccessExclusiveLock as pg_sys::LOCKMODE,
    );
    pg_sys::add_string_reloption(
        RELOPT_KIND_PDB,
        "quantization".as_pg_cstr(),
        "Quantization layer widths for all vector fields (default [1,1]); 0 disables quantization"
            .as_pg_cstr(),
        std::ptr::null(),
        Some(validate_quantization),
        pg_sys::AccessExclusiveLock as pg_sys::LOCKMODE,
    );
    pg_sys::add_string_reloption(
        RELOPT_KIND_PDB,
        "key_field".as_pg_cstr(),
        "Deprecated compatibility option; ignored".as_pg_cstr(),
        std::ptr::null(),
        None,
        pg_sys::AccessExclusiveLock as pg_sys::LOCKMODE,
    );
    pg_sys::add_string_reloption(
        RELOPT_KIND_PDB,
        "layer_sizes".as_pg_cstr(),
        "The sizes of each layer to merge in the foreground".as_pg_cstr(),
        std::ptr::null(),
        Some(validate_layer_sizes),
        pg_sys::AccessExclusiveLock as pg_sys::LOCKMODE,
    );
    pg_sys::add_bool_reloption(
        RELOPT_KIND_PDB,
        "vector_router_quantization".as_pg_cstr(),
        "Use one-bit centroid routing with exact reranking when creating or rebuilding the index"
            .as_pg_cstr(),
        true,
        pg_sys::AccessExclusiveLock as pg_sys::LOCKMODE,
    );
    pg_sys::add_int_reloption(
        RELOPT_KIND_PDB,
        "replication".as_pg_cstr(),
        "Number of IVF clusters each vector is assigned to. 2 adds a second cluster chosen to cover \
         queries the first misses; roughly doubles the quantized rows and index build time. \
         Full-precision rows are not duplicated."
            .as_pg_cstr(),
        DEFAULT_REPLICATION,
        1,
        MAX_REPLICATION,
        pg_sys::AccessExclusiveLock as pg_sys::LOCKMODE,
    );
    pg_sys::add_int_reloption(
        RELOPT_KIND_PDB,
        "target_segment_count".as_pg_cstr(),
        "When creating or reindexing, how many segments should be created".as_pg_cstr(),
        0,
        0,
        MAX_TARGET_SEGMENT_COUNT,
        pg_sys::AccessExclusiveLock as pg_sys::LOCKMODE,
    );
    pg_sys::add_int_reloption(
        RELOPT_KIND_PDB,
        "mutable_segment_rows".as_pg_cstr(),
        "The size of mutable segments.".as_pg_cstr(),
        DEFAULT_MUTABLE_SEGMENT_ROWS as i32,
        0,
        MAX_MUTABLE_SEGMENT_ROWS as i32,
        pg_sys::AccessExclusiveLock as pg_sys::LOCKMODE,
    );
    pg_sys::add_string_reloption(
        RELOPT_KIND_PDB,
        "background_layer_sizes".as_pg_cstr(),
        "The sizes of each layer to merge in the background".as_pg_cstr(),
        std::ptr::null(),
        Some(validate_layer_sizes),
        pg_sys::AccessExclusiveLock as pg_sys::LOCKMODE,
    );
    pg_sys::add_string_reloption(
        RELOPT_KIND_PDB,
        "sort_by".as_pg_cstr(),
        "Comma-separated list of fields to sort segments by (e.g., 'field1 ASC, field2 DESC NULLS LAST')".as_pg_cstr(),
        std::ptr::null(),
        Some(validate_sort_by),
        pg_sys::AccessExclusiveLock as pg_sys::LOCKMODE,
    );
    pg_sys::add_string_reloption(
        RELOPT_KIND_PDB,
        "search_tokenizer".as_pg_cstr(),
        "Default search-time tokenizer for text/JSON fields".as_pg_cstr(),
        std::ptr::null(),
        Some(validate_search_tokenizer),
        pg_sys::AccessExclusiveLock as pg_sys::LOCKMODE,
    );
    pg_sys::add_int_reloption(
        RELOPT_KIND_PDB,
        "target_leaf_size".as_pg_cstr(),
        "Target training vectors per leaf in hierarchical IVF clustering".as_pg_cstr(),
        DEFAULT_TARGET_LEAF_SIZE,
        1,
        i32::MAX,
        pg_sys::AccessExclusiveLock as pg_sys::LOCKMODE,
    );
    pg_sys::add_real_reloption(
        RELOPT_KIND_PDB,
        "training_sample_ratio".as_pg_cstr(),
        "Fraction of vectors sampled for IVF training. 0 chooses it from target_leaf_size and maintenance_work_mem".as_pg_cstr(),
        DEFAULT_TRAINING_SAMPLE_RATIO,
        0.0,
        1.0,
        pg_sys::AccessExclusiveLock as pg_sys::LOCKMODE,
    );
    pg_sys::add_string_reloption(
        RELOPT_KIND_PDB,
        "partition_by".as_pg_cstr(),
        "Comma-separated list of fields to partition index data by".as_pg_cstr(),
        std::ptr::null(),
        Some(validate_partition_by),
        pg_sys::AccessExclusiveLock as pg_sys::LOCKMODE,
    );
}

/// As a SearchFieldConfig is an enum, for it to be correctly serialized the variant needs
/// to be present on the json object. This helper method will "wrap" the json object in
/// another object with the variant key, which is passed into the function. For example:
///
/// {"Text": { <actual_config> }}
///
/// This way, serde will know to deserialize the config as SearchFieldConfig::Text.
fn deserialize_config_fields(
    serialized: String,
    parser: &dyn Fn(serde_json::Value) -> Result<SearchFieldConfig>,
) -> HashMap<FieldName, SearchFieldConfig> {
    let config_map: Map<String, serde_json::Value> = serde_json::from_str(&serialized)
        .unwrap_or_else(|err| panic!("failed to deserialize field config: {err:?}"));

    config_map
        .into_iter()
        .map(|(field_name, field_config)| {
            (
                field_name.clone().into(),
                parser(field_config).unwrap_or_else(|err| {
                    panic!(
                        "field config should be valid for SearchFieldConfig::{field_name}: {err}"
                    )
                }),
            )
        })
        .collect()
}

/// Represents a single field in the sort_by specification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SortByField {
    pub field_name: FieldName,
    pub direction: SortByDirection,
}

/// Sort direction for sort_by fields
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum SortByDirection {
    #[default]
    Asc,
    Desc,
}

impl SortByField {
    pub fn new(field_name: FieldName, direction: SortByDirection) -> Self {
        Self {
            field_name,
            direction,
        }
    }
}

/// Parse a sort_by string like "field1 ASC, field2 DESC"
///
/// Grammar:
///   sort_by_value  ::= 'none' | sort_key { ',' sort_key }
///   sort_key       ::= field_name [ 'ASC' | 'DESC' ]
fn parse_sort_by_string(input: &str) -> Vec<SortByField> {
    let input = input.trim();

    // Handle 'none' case
    if input.eq_ignore_ascii_case("none") {
        return vec![];
    }

    let mut fields = Vec::new();

    for part in input.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }

        let field = parse_sort_key(part);
        fields.push(field);
    }

    if fields.is_empty() {
        panic!("invalid sort_by value: must specify at least one field or 'none'");
    }

    // Multi-field sorting is not yet supported
    if fields.len() > 1 {
        panic!(
            "sort_by specifies {} fields, but only single-field sorting is currently supported",
            fields.len()
        );
    }

    fields
}

/// Parse a single sort key like "field1 ASC NULLS FIRST" or "field1 DESC NULLS LAST"
///
/// NULLS ordering is REQUIRED to be explicit (to avoid confusion with PostgreSQL defaults).
/// Tantivy's NULL ordering is fixed:
/// - ASC: only NULLS FIRST is supported
/// - DESC: only NULLS LAST is supported
fn parse_sort_key(input: &str) -> SortByField {
    let input = input.trim();
    let mut tokens = input.split_whitespace();

    let field_name = tokens
        .next()
        .map(|s| FieldName::from(s.to_string()))
        .unwrap_or_else(|| panic!("invalid sort_by value: empty sort key"));

    let mut direction = SortByDirection::Asc; // Default: ASC
    let mut nulls_first: Option<bool> = None;

    while let Some(token) = tokens.next() {
        match token.to_uppercase().as_str() {
            "ASC" => direction = SortByDirection::Asc,
            "DESC" => direction = SortByDirection::Desc,
            "NULLS" => {
                let nulls_order = tokens.next().map(|s| s.to_uppercase()).unwrap_or_else(|| {
                    panic!("invalid sort_by value: expected FIRST or LAST after NULLS")
                });
                match nulls_order.as_str() {
                    "FIRST" => nulls_first = Some(true),
                    "LAST" => nulls_first = Some(false),
                    _ => panic!(
                        "invalid sort_by value: expected FIRST or LAST after NULLS, got: {}",
                        nulls_order
                    ),
                }
            }
            _ => panic!(
                "invalid sort_by value: unexpected token in sort key: {}",
                token
            ),
        }
    }

    // NULLS ordering is required to be explicit
    let Some(is_nulls_first) = nulls_first else {
        panic!(
            "invalid sort_by value: NULLS FIRST or NULLS LAST is required. \
             Supported: 'field ASC NULLS FIRST' or 'field DESC NULLS LAST'"
        )
    };

    // Validate NULLS ordering matches Tantivy's fixed behavior
    match (direction, is_nulls_first) {
        (SortByDirection::Asc, true) => {}   // ASC NULLS FIRST - OK
        (SortByDirection::Desc, false) => {} // DESC NULLS LAST - OK
        (SortByDirection::Asc, false) => {
            panic!(
                "invalid sort_by value: ASC only supports NULLS FIRST currently. \
                 Use 'field ASC NULLS FIRST'"
            )
        }
        (SortByDirection::Desc, true) => {
            panic!(
                "invalid sort_by value: DESC only supports NULLS LAST currently. \
                 Use 'field DESC NULLS LAST'"
            )
        }
    }

    SortByField::new(field_name, direction)
}

fn default_target_segment_count(query_workers: usize, partition_columns: usize) -> usize {
    query_workers.max(MIN_TARGET_SEGMENT_COUNT) * partition_columns.max(1)
}

#[cfg(test)]
mod target_segment_count_tests {
    use super::default_target_segment_count;
    use rstest::rstest;

    #[rstest]
    #[case::serial_unpartitioned(0, 0, 4)]
    #[case::serial_one_partition_column(0, 1, 4)]
    #[case::serial_two_partition_columns(0, 2, 8)]
    #[case::two_workers_unpartitioned(2, 0, 4)]
    #[case::two_workers_one_partition_column(2, 1, 4)]
    #[case::two_workers_two_partition_columns(2, 2, 8)]
    #[case::four_workers_unpartitioned(4, 0, 4)]
    #[case::four_workers_one_partition_column(4, 1, 4)]
    #[case::four_workers_two_partition_columns(4, 2, 8)]
    #[case::eight_workers_unpartitioned(8, 0, 8)]
    #[case::eight_workers_one_partition_column(8, 1, 8)]
    #[case::eight_workers_two_partition_columns(8, 2, 16)]
    #[case::sixteen_workers_unpartitioned(16, 0, 16)]
    #[case::sixteen_workers_one_partition_column(16, 1, 16)]
    #[case::sixteen_workers_two_partition_columns(16, 2, 32)]
    fn test_default_target_segment_count(
        #[case] workers: usize,
        #[case] partition_columns: usize,
        #[case] expected: usize,
    ) {
        assert_eq!(
            default_target_segment_count(workers, partition_columns),
            expected
        );
    }
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use super::*;
    use crate::postgres::rel::PgSearchRelation;
    use pgrx::pg_test;

    #[pg_test]
    fn test_target_segment_count() {
        Spi::run("CREATE TABLE segment_target (id bigint, tenant_id bigint);").unwrap();
        Spi::run(
            "CREATE INDEX segment_target_idx ON segment_target USING paradedb (id, tenant_id)
             WITH (partition_by = 'id, tenant_id');",
        )
        .unwrap();
        let oid = Spi::get_one::<pg_sys::Oid>("SELECT 'segment_target_idx'::regclass::oid;")
            .unwrap()
            .unwrap();
        let indexrel = PgSearchRelation::open(oid);
        Spi::run("SET max_parallel_workers_per_gather = 2;").unwrap();
        assert_eq!(indexrel.target_segment_count(), 8);
        Spi::run("SET max_parallel_workers_per_gather = 8;").unwrap();
        assert_eq!(indexrel.target_segment_count(), 16);
        drop(indexrel);

        Spi::run("ALTER INDEX segment_target_idx SET (target_segment_count = 3);").unwrap();
        let indexrel = PgSearchRelation::open(oid);
        assert_eq!(indexrel.target_segment_count(), 3);
        unsafe {
            pg_sys::SetConfigOption(
                c"paradedb.global_target_segment_count".as_ptr(),
                c"7".as_ptr(),
                pg_sys::GucContext::PGC_SIGHUP,
                pg_sys::GucSource::PGC_S_FILE,
            );
        }
        assert_eq!(indexrel.target_segment_count(), 7);
        unsafe {
            pg_sys::SetConfigOption(
                c"paradedb.global_target_segment_count".as_ptr(),
                c"0".as_ptr(),
                pg_sys::GucContext::PGC_SIGHUP,
                pg_sys::GucSource::PGC_S_FILE,
            );
        }
        assert_eq!(indexrel.target_segment_count(), 3);
    }

    #[pg_test]
    #[should_panic(expected = "NULLS FIRST or NULLS LAST is required")]
    fn test_parse_sort_by_without_nulls_error() {
        // NULLS is required - omitting it should fail
        parse_sort_by_string("created_at ASC");
    }

    #[pg_test]
    fn test_parse_sort_by_asc_nulls_first() {
        // ASC NULLS FIRST is valid (matches Tantivy's behavior)
        let result = parse_sort_by_string("created_at ASC NULLS FIRST");
        assert_eq!(result.len(), 1);
        assert_eq!(
            result[0].field_name,
            FieldName::from("created_at".to_string())
        );
        assert_eq!(result[0].direction, SortByDirection::Asc);
    }

    #[pg_test]
    fn test_parse_sort_by_desc_nulls_last() {
        // DESC NULLS LAST is valid (matches Tantivy's behavior)
        let result = parse_sort_by_string("score DESC NULLS LAST");
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].field_name, FieldName::from("score".to_string()));
        assert_eq!(result[0].direction, SortByDirection::Desc);
    }

    #[pg_test]
    #[should_panic(expected = "ASC only supports NULLS FIRST")]
    fn test_parse_sort_by_asc_nulls_last_error() {
        // ASC NULLS LAST is invalid (opposite of Tantivy's behavior)
        parse_sort_by_string("created_at ASC NULLS LAST");
    }

    #[pg_test]
    #[should_panic(expected = "DESC only supports NULLS LAST")]
    fn test_parse_sort_by_desc_nulls_first_error() {
        // DESC NULLS FIRST is invalid (opposite of Tantivy's behavior)
        parse_sort_by_string("score DESC NULLS FIRST");
    }

    #[pg_test]
    #[should_panic(expected = "only single-field sorting is currently supported")]
    fn test_parse_sort_by_multiple_fields_error() {
        // Multi-field sorting is not yet supported
        parse_sort_by_string("category ASC NULLS FIRST, created_at DESC NULLS LAST");
    }

    #[pg_test]
    fn test_parse_sort_by_none() {
        assert!(parse_sort_by_string("none").is_empty());
        assert!(parse_sort_by_string("NONE").is_empty());
        assert!(parse_sort_by_string("None").is_empty());
    }

    #[pg_test]
    fn test_parse_sort_by_case_insensitive_keywords() {
        let result = parse_sort_by_string("field asc nulls first");
        assert_eq!(result[0].direction, SortByDirection::Asc);

        let result = parse_sort_by_string("field Desc Nulls Last");
        assert_eq!(result[0].direction, SortByDirection::Desc);
    }

    #[pg_test]
    fn test_parse_sort_by_whitespace_handling() {
        // Test that extra whitespace is handled correctly
        let result = parse_sort_by_string("  field1  ASC  NULLS  FIRST  ");
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].field_name, FieldName::from("field1".to_string()));
        assert_eq!(result[0].direction, SortByDirection::Asc);
    }

    #[pg_test]
    #[should_panic(expected = "must specify at least one field")]
    fn test_parse_sort_by_empty_error() {
        parse_sort_by_string("");
    }

    #[pg_test]
    #[should_panic(expected = "must specify at least one field")]
    fn test_parse_sort_by_only_whitespace_error() {
        parse_sort_by_string("   ");
    }

    #[pg_test]
    #[should_panic(expected = "unexpected token")]
    fn test_parse_sort_by_unexpected_token() {
        parse_sort_by_string("field ASC INVALID");
    }

    #[pg_test]
    fn test_sort_by_field_new() {
        let field = SortByField::new(FieldName::from("test".to_string()), SortByDirection::Desc);
        assert_eq!(field.field_name, FieldName::from("test".to_string()));
        assert_eq!(field.direction, SortByDirection::Desc);
    }

    #[pg_test]
    fn test_sort_by_direction_default() {
        let dir = SortByDirection::default();
        assert_eq!(dir, SortByDirection::Asc);
    }

    #[pg_test]
    fn test_global_mutable_segment_rows() {
        use crate::gucs::global_mutable_segment_rows;
        use crate::postgres::rel::PgSearchRelation;

        // valid options
        Spi::run("SET paradedb.global_mutable_segment_rows = 1000;")
            .expect("mutable_segment_rows should be 1000");
        assert_eq!(global_mutable_segment_rows(), Some(1000));

        Spi::run("SET paradedb.global_mutable_segment_rows = 0;")
            .expect("mutable_segment_rows should be 0");
        assert_eq!(global_mutable_segment_rows(), Some(0));

        Spi::run("SET paradedb.global_mutable_segment_rows = -1;").unwrap();
        assert_eq!(global_mutable_segment_rows(), None);

        // invalid options
        assert!(
            std::panic::catch_unwind(|| Spi::run(
                "SET paradedb.global_mutable_segment_rows = 10001;"
            ))
            .is_err()
        );
        assert!(
            std::panic::catch_unwind(|| Spi::run("SET paradedb.global_mutable_segment_rows = -2;"))
                .is_err()
        );

        // global override
        Spi::run("CREATE TABLE t (id SERIAL, data TEXT);").unwrap();
        Spi::run("INSERT INTO t (data) VALUES ('test');").unwrap();
        Spi::run(
            "CREATE INDEX t_idx ON t USING paradedb (id, data) WITH (mutable_segment_rows = 500)",
        )
        .unwrap();
        let relation_oid: pg_sys::Oid =
            Spi::get_one("SELECT oid FROM pg_class WHERE relname = 't_idx' AND relkind = 'i';")
                .expect("spi should succeed")
                .unwrap();
        let indexrel = PgSearchRelation::open(relation_oid);
        let options = indexrel.options();

        Spi::run("SET paradedb.global_mutable_segment_rows = -1;").unwrap();
        assert_eq!(
            options.mutable_segment_rows(),
            Some(NonZeroUsize::new(500).unwrap())
        );

        Spi::run("SET paradedb.global_mutable_segment_rows = 0;").unwrap();
        assert_eq!(options.mutable_segment_rows(), None);

        Spi::run("SET paradedb.global_mutable_segment_rows = 1000;").unwrap();
        assert_eq!(
            options.mutable_segment_rows(),
            Some(NonZeroUsize::new(1000).unwrap())
        );
    }
}
