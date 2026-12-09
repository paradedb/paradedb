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

pub mod ctid_map;
#[cfg(any(test, feature = "pg_test"))]
mod directory_tests;
pub mod fast_fields_helper;
pub mod reader;
pub use storage::index::{
    directory, index_settings, kdtree, needs_rebuild, open_index, search, set_ivf_clusterer, writer,
};
pub mod segment_pruning;
pub mod stats;
pub(crate) mod synonym_cache;
pub mod synonym_index;

pub use directory::*;
pub use search::*;
