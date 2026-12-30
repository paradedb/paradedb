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

//! Display of the dynamic filters a scan received, for `EXPLAIN`.

use std::fmt::Write;
use std::sync::Arc;

use datafusion::physical_expr::PhysicalExpr;

/// The most values of an `IN` list that a displayed dynamic filter shows. A `HashJoinExec`
/// pushes every build-side key into its filter, which can be thousands.
const MAX_DISPLAYED_IN_LIST_VALUES: usize = 10;

/// Displays `filters` as `[DynamicFilter [ ... ], ...]`, each with its current value, or
/// `DynamicFilter [ empty ]` until its producer publishes one.
pub(crate) fn display_dynamic_filters(filters: &[Arc<dyn PhysicalExpr>]) -> String {
    let rendered: Vec<String> = filters
        .iter()
        .map(|filter| truncate_in_lists(&filter.to_string(), MAX_DISPLAYED_IN_LIST_VALUES))
        .collect();
    format!("[{}]", rendered.join(", "))
}

/// Shortens every `IN ([...])` and `IN (SET) ([...])` list in `expr` to its first `max_values`
/// values followed by `... N more`.
///
/// This works on the displayed text: values are split on top-level `, `, so a string value that
/// itself contains `, ` counts as several. It only affects how many values are shown.
fn truncate_in_lists(expr: &str, max_values: usize) -> String {
    const MARKERS: [&str; 2] = ["IN (SET) ([", "IN (["];

    let mut out = String::with_capacity(expr.len().min(1024));
    let mut rest = expr;
    loop {
        let next = MARKERS
            .iter()
            .filter_map(|marker| rest.find(marker).map(|at| (at, marker.len())))
            .min_by_key(|&(at, _)| at);
        let Some((at, marker_len)) = next else {
            out.push_str(rest);
            return out;
        };
        let list_start = at + marker_len;
        out.push_str(&rest[..list_start]);

        let Some(list_len) = list_end(&rest[list_start..]) else {
            // Unbalanced brackets: leave the remainder as is.
            out.push_str(&rest[list_start..]);
            return out;
        };
        let values = split_top_level(&rest[list_start..list_start + list_len]);
        if values.len() > max_values {
            out.push_str(&values[..max_values].join(", "));
            let _ = write!(out, ", ... {} more", values.len() - max_values);
        } else {
            out.push_str(&rest[list_start..list_start + list_len]);
        }
        rest = &rest[list_start + list_len..];
    }
}

/// The length of the list starting at `s`, up to (not including) the `]` that closes it.
fn list_end(s: &str) -> Option<usize> {
    let mut depth = 0usize;
    for (i, c) in s.char_indices() {
        match c {
            '[' | '(' => depth += 1,
            ']' | ')' if depth > 0 => depth -= 1,
            ']' => return Some(i),
            _ => {}
        }
    }
    None
}

/// Splits `list` on the `, ` separators that are not nested in brackets or parentheses.
fn split_top_level(list: &str) -> Vec<&str> {
    let mut values = Vec::new();
    let mut depth = 0usize;
    let mut start = 0;
    let bytes = list.as_bytes();
    for (i, c) in list.char_indices() {
        match c {
            '[' | '(' => depth += 1,
            ']' | ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 && bytes.get(i + 1) == Some(&b' ') => {
                values.push(&list[start..i]);
                start = i + 2;
            }
            _ => {}
        }
    }
    if start < list.len() || !values.is_empty() {
        values.push(&list[start..]);
    }
    values
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_lists_are_unchanged() {
        let expr = "fk@1 >= 1 AND fk@1 <= 3 AND fk@1 IN (SET) ([1, 2, 3])";
        assert_eq!(truncate_in_lists(expr, 10), expr);
    }

    #[test]
    fn long_lists_are_truncated() {
        let values: Vec<String> = (1..=1100).map(|i| i.to_string()).collect();
        let expr = format!("fk@1 IN (SET) ([{}])", values.join(", "));
        assert_eq!(
            truncate_in_lists(&expr, 3),
            "fk@1 IN (SET) ([1, 2, 3, ... 1097 more])"
        );
    }

    #[test]
    fn every_list_is_truncated() {
        let expr = "DynamicFilter [ a@0 IN ([1, 2, 3]) OR b@1 IN (SET) ([4, 5, 6]) ]";
        assert_eq!(
            truncate_in_lists(expr, 2),
            "DynamicFilter [ a@0 IN ([1, 2, ... 1 more]) OR b@1 IN (SET) ([4, 5, ... 1 more]) ]"
        );
    }

    #[test]
    fn nested_values_count_once() {
        let expr = "a@0 IN ([Struct(1, 2), Struct(3, 4), Struct(5, 6)])";
        assert_eq!(
            truncate_in_lists(expr, 2),
            "a@0 IN ([Struct(1, 2), Struct(3, 4), ... 1 more])"
        );
    }

    #[test]
    fn expressions_without_lists_are_unchanged() {
        for expr in [
            "DynamicFilter [ empty ]",
            "id@2 < 10",
            "a@0 >= 2 AND hash_lookup",
        ] {
            assert_eq!(truncate_in_lists(expr, 2), expr);
        }
    }

    #[test]
    fn unbalanced_lists_are_left_alone() {
        let expr = "a@0 IN ([1, 2, 3";
        assert_eq!(truncate_in_lists(expr, 1), expr);
    }
}
