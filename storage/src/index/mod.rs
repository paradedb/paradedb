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

pub use common::index::*;

pub mod ctid_map;
pub mod directory;
pub mod kdtree;
pub mod search;
pub use search::*;
pub mod segment_component;
pub mod stats;
pub mod synonym_index;
pub mod writer;

pub use directory::*;

use crate::api::FieldName;
use crate::index::mvcc::MVCCDirectory;
use crate::postgres::options::BM25IndexOptions;
use crate::schema::SearchIndexSchema;
use anyhow::Result;
use std::sync::Arc;
use tantivy::columnar::CodecType;
use tantivy::directory::error::Incompatibility;
use tantivy::schema::FieldType;
use tantivy::vector::VectorQuantizationConfig;
use tantivy::vector::clustering::SuperKMeansClusterer;
use tantivy::{Index, IndexSettings};

/// Opens the tantivy index behind `directory` with the index's IVF clusterer installed.
pub fn open_index(directory: MVCCDirectory) -> tantivy::Result<Index> {
    let indexrel = directory.indexrel().clone();
    let mut index = Index::open(directory)?;
    let memory_limit =
        (unsafe { pgrx::pg_sys::maintenance_work_mem as usize }).saturating_mul(1024);
    set_ivf_clusterer(&mut index, indexrel.options(), memory_limit);
    Ok(index)
}

/// Whether this build must rebuild the index before it can read the vectors `error` came from.
pub fn needs_rebuild(error: &tantivy::TantivyError) -> bool {
    matches!(
        error,
        tantivy::TantivyError::IncompatibleIndex(
            Incompatibility::VectorFormatMismatch { .. }
                | Incompatibility::CentroidFormatMismatch { .. }
                | Incompatibility::VectorRouterMismatch { .. },
        )
    )
}

pub fn set_ivf_clusterer(index: &mut Index, options: &BM25IndexOptions, memory_limit: usize) {
    // Override legacy stored thresholds so every merge output participates in routing.
    index.settings_mut().vector_clustering_threshold = 0;
    let clusterer = SuperKMeansClusterer::new()
        .with_target_leaf_size(options.target_leaf_size())
        .with_training_sample_ratio(options.training_sample_ratio())
        .with_memory_limit(memory_limit.max(1));
    index.set_ivf_clusterer(Arc::new(clusterer));
}

pub fn index_settings(
    options: &BM25IndexOptions,
    schema: &tantivy::schema::Schema,
) -> Result<IndexSettings> {
    let mut vector_quantization = Vec::new();
    for (_, field_entry) in schema.fields() {
        let FieldType::Vector(vector_options) = field_entry.field_type() else {
            continue;
        };
        let field_name = field_entry.name();
        let field_config = options.field_config_or_default(&FieldName::from(field_name));
        let Some(bits) = field_config.quantization_layers() else {
            continue;
        };
        vector_quantization.push(VectorQuantizationConfig::with_random_seeds(
            field_name.to_string(),
            vector_options,
            &bits,
        )?);
    }

    Ok(IndexSettings {
        sort_by_field: SearchIndexSchema::build_sort_by_field(&options.sort_by(), schema),
        docstore_compress_dedicated_thread: false,
        codec_types: vec![CodecType::Bitpacked, CodecType::BlockwiseLinearV2],
        vector_clustering_threshold: 0,
        vector_centroid_quantization: options.vector_router_quantization(),
        vector_replication: options.replication(),
        vector_quantization,
        ..IndexSettings::default()
    })
}
