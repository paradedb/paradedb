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

//! Resolves the `pdb.json_dynamic` rule that applies to a JSON path.
//!
//! Matching is delegated to tantivy's own [`JsonDynamicMapping`], built from the same field
//! config the schema was built from, so pg_search (converting values, building query terms) and
//! tantivy (indexing, parsing query strings) always agree on which rule a path hits.

use crate::schema::{JsonDynamicLeaf, SearchFieldConfig};
use tantivy::schema::{JsonDynamicMapping, JsonObjectOptions, ResolvedLeaf};
use tantivy_common::JsonPathWriter;

/// The per-path rules of one `pdb.json_dynamic` field.
#[derive(Debug, Clone)]
pub struct JsonDynamicResolver {
    mapping: JsonDynamicMapping,
    rules: Vec<JsonDynamicLeaf>,
    expand_dots: bool,
}

impl JsonDynamicResolver {
    /// The resolver of a field config, or `None` for any field without rules.
    pub fn from_config(config: &SearchFieldConfig) -> Option<Self> {
        let rules = config.json_dynamic();
        if rules.is_empty() {
            return None;
        }
        let SearchFieldConfig::Json { expand_dots, .. } = config else {
            return None;
        };
        let options = JsonObjectOptions::from(config.clone());
        let mapping = options.get_dynamic_mapping()?.clone();
        Some(Self {
            mapping,
            rules: rules.iter().map(|rule| rule.leaf.clone()).collect(),
            expand_dots: *expand_dots,
        })
    }

    pub fn expand_dots(&self) -> bool {
        self.expand_dots
    }

    /// A path writer configured like the one tantivy indexes this field with.
    pub fn path_writer(&self) -> JsonPathWriter {
        JsonPathWriter::with_expand_dots(self.expand_dots)
    }

    /// The leaf type for a path in tantivy's internal form (segments separated by
    /// `JSON_PATH_SEGMENT_SEP`, no field name). `None` means the type is inferred from the value.
    pub fn resolve_internal(&self, internal_path: &str) -> Option<&JsonDynamicLeaf> {
        match self.mapping.resolve(internal_path) {
            ResolvedLeaf::Rule(idx) => self.rules.get(idx),
            // No fallback is ever configured: leaves matching no rule are inferred.
            ResolvedLeaf::Fallback | ResolvedLeaf::Inferred => None,
        }
    }

    /// The leaf type for a dotted path as users write it (`a.b_int`, with `\.` escaping a dot
    /// inside a key), relative to the field. `None` means the type is inferred from the value.
    pub fn resolve(&self, user_path: &str) -> Option<&JsonDynamicLeaf> {
        let mut writer = self.path_writer();
        for segment in tantivy::json_utils::split_json_path(user_path) {
            writer.push(&segment);
        }
        self.resolve_internal(writer.as_str())
    }
}
