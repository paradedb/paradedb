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

use crate::gucs::{PlannerWarnings, planner_warnings};
use crate::nodecast;
use crate::postgres::catalog::lookup_namespace;
use crate::postgres::planner_warnings::{ExplainMode, explain_mode};
use pgrx::pg_sys::panic::ErrorReport;
use pgrx::{PgList, PgLogLevel, PgSqlErrorCode, pg_guard, pg_sys};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{CStr, c_void};

enum FeatureRequestLink {
    Omit,
    Include,
}

enum Action {
    V1(&'static str),
    RemoveIndexOption { ignored: bool },
}

struct MigrationHint {
    action: Action,
    text: &'static str,
    link: FeatureRequestLink,
}

impl MigrationHint {
    const fn v1(action: &'static str, text: &'static str) -> Self {
        Self {
            action: Action::V1(action),
            text,
            link: FeatureRequestLink::Omit,
        }
    }

    fn message(&self, feature: &str) -> String {
        match self.action {
            Action::V1(action) => {
                format!("{feature} uses the deprecated ParadeDB V1 API. {action}")
            }
            Action::RemoveIndexOption { ignored } => {
                let status = if ignored {
                    "is deprecated and has no effect"
                } else {
                    "is deprecated"
                };
                format!("{feature} {status}. Remove {feature} from the WITH clause.")
            }
        }
    }

    fn grouped_hint(&self, feature: &str) -> String {
        match self.action {
            Action::RemoveIndexOption { .. } => format!(
                "{feature}: Remove {feature} from the WITH clause. {}",
                self.text
            ),
            Action::V1(_) => format!("{feature}: {}", self.text),
        }
    }

    fn with_link(&self) -> String {
        match self.link {
            FeatureRequestLink::Omit => self.text.to_owned(),
            FeatureRequestLink::Include => {
                format!("{} {}", self.text, feature_request("this feature"))
            }
        }
    }
}

fn feature_request(features: &str) -> String {
    format!(
        "To request support for {features}, open a GitHub issue with your SQL and index definition at https://github.com/paradedb/paradedb/issues/new?template=feature_request.yml"
    )
}

const REWRITE_OPERATOR: &str = "Rewrite this predicate using the operator shown in the HINT.";
const REWRITE_COMPARISON: &str =
    "Rewrite this predicate using the SQL comparison shown in the HINT.";
const REPLACE_SEARCH_EXPRESSION: &str =
    "Replace this call with the search expression shown in the HINT.";
const REPLACE_FUNCTION: &str = "Replace this call with the pdb function shown in the HINT.";
const APPLY_SCORING_CAST: &str =
    "Apply the scoring cast shown in the HINT to the individual search operand.";
const MOVE_FIELD_SETTINGS: &str =
    "Move the supported field settings into the index column list as shown in the HINT.";

const LEGACY_QUERY_TYPE: &str = "paradedb.searchqueryinput";
const LEGACY_QUERY_HINT: MigrationHint = MigrationHint::v1(
    "Rewrite this query value using the search operators or query builder shown in the HINT.",
    "Rewrite the query using search operators such as ||| (any token), &&& (all tokens), === (exact token), or ### (phrase). Use a pdb query builder where no operator fits.",
);

fn migration_hint(name: &str) -> Option<MigrationHint> {
    Some(match name {
        "all" => MigrationHint::v1(
            REPLACE_SEARCH_EXPRESSION,
            "Use table_alias @@@ pdb.all(). To keep a score of zero, use pdb.all()::pdb.const(0).",
        ),
        "empty" => MigrationHint::v1(
            REPLACE_SEARCH_EXPRESSION,
            "Use table_alias @@@ pdb.empty().",
        ),
        "parse" => MigrationHint::v1(
            REPLACE_SEARCH_EXPRESSION,
            "Use table_alias @@@ pdb.parse(query_string, lenient, conjunction_mode).",
        ),
        "parse_with_field" => MigrationHint::v1(
            REPLACE_SEARCH_EXPRESSION,
            "Use field @@@ query_string. To set lenient or conjunction_mode, use field @@@ pdb.parse_with_field(query_string, lenient, conjunction_mode).",
        ),
        "boolean" => MigrationHint {
            action: Action::V1(
                "Rewrite the matching clauses using the SQL conditions in the HINT. Check whether optional clauses affect scoring.",
            ),
            text: "Combine required and excluded predicates with SQL AND, OR, and NOT. For minimum_should_match, write the accepted combinations with AND and OR. Optional clauses that affect only scoring have no direct replacement.",
            link: FeatureRequestLink::Include,
        },
        "boost" => MigrationHint {
            action: Action::V1(APPLY_SCORING_CAST),
            text: "Cast an individual search operand to pdb.boost, such as field ||| value::pdb.boost(factor). A compound query cannot be boosted.",
            link: FeatureRequestLink::Include,
        },
        "const_score" => MigrationHint {
            action: Action::V1(APPLY_SCORING_CAST),
            text: "Cast an individual search operand to pdb.const, such as field ||| value::pdb.const(score). A compound query cannot take a constant score.",
            link: FeatureRequestLink::Include,
        },
        "disjunction_max" => MigrationHint {
            action: Action::V1(
                "Check whether this query requires DisMax scoring before using the alternative in the HINT.",
            ),
            text: "DisMax scoring and its tie_breaker have no direct replacement. SQL OR can match the same rows with different scores.",
            link: FeatureRequestLink::Include,
        },
        "exists" => MigrationHint::v1(REWRITE_COMPARISON, "Use field IS NOT NULL."),
        "fuzzy_term" => MigrationHint::v1(
            REWRITE_OPERATOR,
            "Use field === value::pdb.fuzzy(distance, prefix, transposition_cost_one). Set distance and transposition_cost_one explicitly. paradedb.fuzzy_term defaults them to 2 and true, and the cast defaults transposition_cost_one to false.",
        ),
        "match" => MigrationHint::v1(
            REWRITE_OPERATOR,
            "Use field ||| value, or field &&& value for conjunction_mode. For a tokenizer, cast the value, such as value::pdb.whitespace. For the fuzzy options, use value::pdb.fuzzy(distance, prefix, transposition_cost_one). paradedb.match defaults transposition_cost_one to true, and the cast defaults it to false.",
        ),
        "match_conjunction" => MigrationHint::v1(REWRITE_OPERATOR, "Use field &&& value."),
        "match_disjunction" => MigrationHint::v1(REWRITE_OPERATOR, "Use field ||| value."),
        "phrase" => MigrationHint::v1(
            REWRITE_OPERATOR,
            "Use field ### phrase with the phrase as one text value, such as field ### 'running shoes'. A text array on the right side is not tokenized. For slop, use field ### phrase::pdb.slop(slop).",
        ),
        "phrase_array" => MigrationHint::v1(
            REWRITE_OPERATOR,
            "Use field ### tokens, where tokens is a text array.",
        ),
        "phrase_prefix" => MigrationHint::v1(
            REPLACE_SEARCH_EXPRESSION,
            "Use field @@@ pdb.phrase_prefix(phrases, max_expansion).",
        ),
        "proximity" => MigrationHint::v1(
            REWRITE_OPERATOR,
            "Use field @@@ (left_term ## distance ## right_term).",
        ),
        "proximity_in_order" => MigrationHint::v1(
            REWRITE_OPERATOR,
            "Use field @@@ (left_term ##> distance ##> right_term).",
        ),
        "range" => MigrationHint::v1(
            REWRITE_COMPARISON,
            "Use the SQL comparison operators on the column, such as field >= lower AND field < upper.",
        ),
        "range_term" => MigrationHint::v1(
            REPLACE_SEARCH_EXPRESSION,
            "Use field @@@ pdb.range_term(value) or field @@@ pdb.range_term(range, relation).",
        ),
        "regex" => MigrationHint::v1(
            REPLACE_SEARCH_EXPRESSION,
            "Use field @@@ pdb.regex(pattern).",
        ),
        "regex_phrase" => MigrationHint::v1(
            REPLACE_SEARCH_EXPRESSION,
            "Use field @@@ pdb.regex_phrase(regexes, slop, max_expansions).",
        ),
        "term" => MigrationHint::v1(
            REWRITE_OPERATOR,
            "Use field === value for an indexed text token. For other column types, use field = value.",
        ),
        "term_set" => MigrationHint {
            action: Action::V1(
                "Rewrite the term set using the per-field predicates in the HINT. Check scoring when combining fields.",
            ),
            text: "For a single field, use field === tokens for indexed text tokens, where tokens is a text array, or field IN (...) for other column types. For terms spanning multiple fields, combine per-field predicates with SQL OR. This can change scores.",
            link: FeatureRequestLink::Include,
        },
        "term_with_operator" => MigrationHint::v1(
            REWRITE_COMPARISON,
            "Use the SQL comparison operators =, <>, <, <=, > and >= on the column. To match an indexed text token, use field === value.",
        ),
        "terms_with_operator" => MigrationHint::v1(
            REWRITE_COMPARISON,
            "Use SQL comparisons with ANY(array) or ALL(array) for column values. To match any indexed token in a text array, use field === tokens.",
        ),
        "to_search_query_input" => MigrationHint::v1(
            REPLACE_SEARCH_EXPRESSION,
            "Use field @@@ query for a pdb.query value. Use the table alias for an unfielded query.",
        ),
        "with_index" => MigrationHint {
            action: Action::V1(
                "Apply the predicate to the indexed table or column as shown in the HINT.",
            ),
            text: "Apply the search predicate to the indexed table or column. ParadeDB selects the index automatically.",
            link: FeatureRequestLink::Include,
        },
        "score" => MigrationHint::v1(
            REPLACE_FUNCTION,
            "Use pdb.score(...) with the same arguments.",
        ),
        "snippet" => MigrationHint::v1(
            REPLACE_FUNCTION,
            "Use pdb.snippet(...) with the same arguments. For multiple snippets, use pdb.snippets(...).",
        ),
        "snippets" => MigrationHint::v1(
            REPLACE_FUNCTION,
            "Use pdb.snippets(...) with the same arguments.",
        ),
        "snippet_positions" => MigrationHint::v1(
            REPLACE_FUNCTION,
            "Use pdb.snippet_positions(...) with the same arguments.",
        ),
        "schema" => MigrationHint::v1(
            REPLACE_FUNCTION,
            "Use pdb.schema(...) with the same arguments.",
        ),
        "index_fields" => MigrationHint::v1(
            REPLACE_FUNCTION,
            "Use pdb.index_fields(...) with the same arguments.",
        ),
        "index_info" => MigrationHint::v1(
            REPLACE_FUNCTION,
            "Use pdb.index_info(...) with the same arguments.",
        ),
        "vector_info" => MigrationHint::v1(
            REPLACE_FUNCTION,
            "Use pdb.vector_info(...) with the same arguments.",
        ),
        "vector_config" => MigrationHint::v1(
            REPLACE_FUNCTION,
            "Use pdb.vector_config(...) with the same arguments.",
        ),
        "vector_clusters" => MigrationHint::v1(
            REPLACE_FUNCTION,
            "Use pdb.vector_clusters(...) with the same arguments.",
        ),
        "vector_estimator_info" => MigrationHint::v1(
            REPLACE_FUNCTION,
            "Use pdb.vector_estimator_info(...) with the same arguments.",
        ),
        "vector_dims" => MigrationHint::v1(
            REPLACE_FUNCTION,
            "Use pdb.vector_dims(...) with the same arguments.",
        ),
        "merge_info" => MigrationHint::v1(
            REPLACE_FUNCTION,
            "Use pdb.merge_info(...) with the same arguments.",
        ),
        "vacuum_info" => MigrationHint::v1(
            REPLACE_FUNCTION,
            "Use pdb.vacuum_info(...) with the same arguments.",
        ),
        "layer_sizes" => MigrationHint::v1(
            REPLACE_FUNCTION,
            "Use pdb.layer_sizes(...) with the same arguments.",
        ),
        "background_layer_sizes" => MigrationHint::v1(
            REPLACE_FUNCTION,
            "Use pdb.background_layer_sizes(...) with the same arguments.",
        ),
        "combined_layer_sizes" => MigrationHint::v1(
            REPLACE_FUNCTION,
            "Use pdb.combined_layer_sizes(...) with the same arguments.",
        ),
        "storage_info" => MigrationHint::v1(
            REPLACE_FUNCTION,
            "Use pdb.storage_info(...) with the same arguments.",
        ),
        "page_info" => MigrationHint::v1(
            REPLACE_FUNCTION,
            "Use pdb.page_info(...) with the same arguments.",
        ),
        "find_ctid" => MigrationHint::v1(
            REPLACE_FUNCTION,
            "Use pdb.find_ctid(...) with the same arguments.",
        ),
        "index_created_at" => MigrationHint::v1(
            REPLACE_FUNCTION,
            "Use pdb.index_created_at(...) with the same arguments.",
        ),
        "index_created_by" => MigrationHint::v1(
            REPLACE_FUNCTION,
            "Use pdb.index_created_by(...) with the same arguments.",
        ),
        "version_info" => MigrationHint::v1(REPLACE_FUNCTION, "Use pdb.version_info()."),
        "merge_lock_garbage_collect" => MigrationHint::v1(
            REPLACE_FUNCTION,
            "Use pdb.merge_lock_garbage_collect(...) with the same arguments.",
        ),
        "is_merging" => MigrationHint::v1(
            "Replace this call with the EXISTS query shown in the HINT.",
            "Use EXISTS (SELECT 1 FROM pdb.merge_info(index)).",
        ),
        "validate_checksum" => MigrationHint::v1(REPLACE_FUNCTION, "Use pdb.verify_index(index)."),
        "force_merge" => MigrationHint::v1(
            "Use VACUUM on the table as shown in the HINT.",
            "Run VACUUM on the table.",
        ),
        "fsm_info" => MigrationHint::v1(
            REPLACE_FUNCTION,
            "Use pdb.fsm_info(...) with the same arguments.",
        ),
        "fsm_size" => MigrationHint::v1(
            REPLACE_FUNCTION,
            "Use pdb.fsm_size(...) with the same arguments.",
        ),
        "reset_bgworker_state" => MigrationHint::v1(
            REPLACE_FUNCTION,
            "Use pdb.reset_bgworker_state(...) with the same arguments.",
        ),
        "bgmerger_state" => MigrationHint::v1(
            REPLACE_FUNCTION,
            "Use pdb.bgmerger_state(...) with the same arguments.",
        ),
        "random_words" => MigrationHint::v1(
            REPLACE_FUNCTION,
            "Use pdb.random_words(...) with the same arguments.",
        ),
        "create_paradedb_test_table" => MigrationHint::v1(
            "Use the pdb procedure shown in the HINT.",
            "Use CALL pdb.create_paradedb_test_table(...) with the same arguments.",
        ),
        "field" => MigrationHint {
            action: Action::V1(
                "Move the field configuration into the index column list as shown in the HINT.",
            ),
            text: "Configure fields in the CREATE INDEX column list. Use tokenizer casts for text and JSON, with the alias, columnar, record and expand_dots options, and omit stored. indexed=false has no direct replacement.",
            link: FeatureRequestLink::Include,
        },
        "tokenizer" => MigrationHint {
            action: Action::V1(
                "Replace this tokenizer configuration using the index-time or query-time form shown in the HINT.",
            ),
            text: "Use a pdb tokenizer cast, such as field::pdb.simple('stemmer=english'). For a query-time override, cast the search text, such as value::pdb.whitespace. Tokenizer casts do not support custom stopword lists. For a query-time list, pass tokenizer JSON to pdb.match.",
            link: FeatureRequestLink::Include,
        },
        "tokenize" => MigrationHint {
            action: Action::V1(
                "Use the tokenizer cast shown in the HINT and check whether the caller needs token positions.",
            ),
            text: "Use input_text::pdb.simple::text[] with the corresponding tokenizer and options. Tokenizer casts return tokens without their original positions.",
            link: FeatureRequestLink::Include,
        },
        "tokenizers" => MigrationHint {
            action: Action::V1(
                "Use the tokenizer reference linked in the HINT to look up available tokenizers.",
            ),
            text: "See https://www.paradedb.com/docs/reference/tokenizers/overview for available tokenizer casts.",
            link: FeatureRequestLink::Include,
        },
        "jsonb_to_searchqueryinput" | "searchqueryinput_in" => LEGACY_QUERY_HINT,
        _ => return None,
    })
}

thread_local! {
    static LOGGED_FEATURES: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
}

fn deprecation_report(message: String, hint: String) -> ErrorReport {
    ErrorReport::new(
        PgSqlErrorCode::ERRCODE_WARNING_DEPRECATED_FEATURE,
        message,
        pgrx::function_name!(),
    )
    .set_hint(hint)
}

fn report_v1_deprecations<F: AsRef<str>>(
    mode: PlannerWarnings,
    found: impl IntoIterator<Item = (F, MigrationHint)>,
) {
    let found = found.into_iter().collect::<Vec<_>>();
    if mode == PlannerWarnings::Off || found.is_empty() {
        return;
    }

    if mode == PlannerWarnings::Error && explain_mode() != ExplainMode::PlanOnly {
        // One error for the whole statement, so the user does not need a run per feature.
        let (message, hint) = match found.as_slice() {
            [(feature, hint)] => (hint.message(feature.as_ref()), hint.with_link()),
            _ => {
                let features = found
                    .iter()
                    .map(|(feature, _)| feature.as_ref())
                    .collect::<Vec<_>>();
                let mut hints = found
                    .iter()
                    .map(|(feature, hint)| hint.grouped_hint(feature.as_ref()))
                    .collect::<Vec<_>>();
                let requestable = found
                    .iter()
                    .filter(|(_, hint)| matches!(hint.link, FeatureRequestLink::Include))
                    .map(|(feature, _)| feature.as_ref())
                    .collect::<Vec<_>>();
                if !requestable.is_empty() {
                    hints.push(feature_request(&requestable.join(" or ")));
                }
                (
                    format!(
                        "This statement uses deprecated ParadeDB V1 features: {}. Review each feature and apply the migration guidance in the HINT.",
                        features.join(", ")
                    ),
                    hints.join("\n"),
                )
            }
        };
        deprecation_report(message, hint).report(PgLogLevel::ERROR);
    } else {
        for (feature, hint) in found {
            let feature = feature.as_ref();
            let first_in_backend =
                LOGGED_FEATURES.with_borrow_mut(|logged| logged.insert(feature.to_owned()));
            // The client gets the hint for every statement. The server log gets it once per
            // backend, because a busy application would write one entry per statement.
            let level = if first_in_backend {
                PgLogLevel::WARNING
            } else {
                PgLogLevel::WARNING_CLIENT_ONLY
            };
            deprecation_report(hint.message(feature), hint.with_link()).report(level);
        }
    }
}

/// The planner writes a call to one of these when a search predicate runs as a scan filter.
const SCAN_FILTER_FUNCTIONS: [&str; 4] = [
    "search_with_query_input_ctid",
    "search_with_query_input_ctid_strict",
    "search_with_query_input_ctid_or_row",
    "search_with_query_input_ctid_or_row_strict",
];

struct QueryCalls {
    extension: pg_sys::Oid,
    namespace: pg_sys::Oid,
    query_types: Option<[pg_sys::Oid; 2]>,
    seen_functions: HashMap<pg_sys::Oid, bool>,
    found: BTreeMap<String, MigrationHint>,
}

impl QueryCalls {
    /// Records a deprecated function. Returns true for a scan filter function.
    unsafe fn function(&mut self, oid: pg_sys::Oid) -> bool {
        if oid.to_u32() < pg_sys::FirstNormalObjectId {
            return false;
        }
        if let Some(scan_filter) = self.seen_functions.get(&oid) {
            return *scan_filter;
        }
        let scan_filter = self.check_function(oid);
        self.seen_functions.insert(oid, scan_filter);
        scan_filter
    }

    unsafe fn check_function(&mut self, oid: pg_sys::Oid) -> bool {
        if pg_sys::get_func_namespace(oid) != self.namespace {
            return false;
        }
        let name = pg_sys::get_func_name(oid);
        if name.is_null() {
            return false;
        }
        let name_str = CStr::from_ptr(name).to_str().unwrap_or_default();
        let scan_filter = SCAN_FILTER_FUNCTIONS.contains(&name_str);
        let hint = migration_hint(name_str);
        let ours = (scan_filter || hint.is_some())
            && pg_sys::getExtensionOfObject(pg_sys::ProcedureRelationId, oid) == self.extension;
        if ours && let Some(hint) = hint {
            let feature = match name_str {
                "jsonb_to_searchqueryinput" | "searchqueryinput_in" => LEGACY_QUERY_TYPE.to_owned(),
                _ => format!("paradedb.{name_str}()"),
            };
            self.found.insert(feature, hint);
        }
        pg_sys::pfree(name.cast());
        ours && scan_filter
    }

    unsafe fn is_legacy_query_type(&mut self, oid: pg_sys::Oid) -> bool {
        if oid.to_u32() < pg_sys::FirstNormalObjectId {
            return false;
        }
        let query_types = self.query_types.get_or_insert_with(|| {
            let tuple = pg_sys::SearchSysCache2(
                pg_sys::SysCacheIdentifier::TYPENAMENSP as _,
                pg_sys::Datum::from(c"searchqueryinput".as_ptr()),
                pg_sys::Datum::from(self.namespace.to_u32()),
            );
            if tuple.is_null() {
                return [pg_sys::InvalidOid; 2];
            }
            let form = pgrx::GETSTRUCT!(tuple)
                .get()
                .cast::<pg_sys::FormData_pg_type>();
            let types = [(*form).oid, (*form).typarray];
            pg_sys::ReleaseSysCache(tuple);
            types
        });
        query_types.contains(&oid)
    }

    unsafe fn input_type(&mut self, oid: pg_sys::Oid) {
        if self.is_legacy_query_type(oid) {
            self.found
                .insert(LEGACY_QUERY_TYPE.into(), LEGACY_QUERY_HINT);
        }
    }
}

unsafe fn walk_node(root: *mut pg_sys::Node, calls: &mut QueryCalls) {
    #[pg_guard]
    unsafe extern "C-unwind" fn push_child(node: *mut pg_sys::Node, context: *mut c_void) -> bool {
        if !node.is_null() {
            (*context.cast::<Vec<*mut pg_sys::Node>>()).push(node);
        }
        false
    }

    // Row-value IN lists can be deeply nested before planner rewrites.
    let mut pending = vec![root];
    while let Some(node) = pending.pop() {
        match (*node).type_ {
            pg_sys::NodeTag::T_Query => {
                pg_sys::query_tree_walker(
                    node.cast(),
                    Some(push_child),
                    std::ptr::from_mut(&mut pending).cast(),
                    0,
                );
                continue;
            }
            pg_sys::NodeTag::T_FuncExpr => {
                let function = &*node.cast::<pg_sys::FuncExpr>();
                if calls.function(function.funcid) {
                    // The planner made the query argument. A statement that has this call is a
                    // replay of a scan filter, for example on a Citus worker.
                    pending.extend(
                        PgList::<pg_sys::Node>::from_pg(function.args)
                            .iter_ptr()
                            .enumerate()
                            .filter_map(|(i, arg)| (i != 1).then_some(arg)),
                    );
                    continue;
                }
            }
            // Parsed V1 literals can be constants. V2 builders can return the same type.
            pg_sys::NodeTag::T_Const => calls.input_type((*node.cast::<pg_sys::Const>()).consttype),
            pg_sys::NodeTag::T_Param => {
                let param = &*node.cast::<pg_sys::Param>();
                if param.paramkind == pg_sys::ParamKind::PARAM_EXTERN {
                    calls.input_type(param.paramtype);
                }
            }
            pg_sys::NodeTag::T_CoerceViaIO => {
                calls.input_type((*node.cast::<pg_sys::CoerceViaIO>()).resulttype)
            }
            _ => {}
        }
        pg_sys::expression_tree_walker(
            node,
            Some(push_child),
            std::ptr::from_mut(&mut pending).cast(),
        );
    }
}

/// Check V1 usage before the planner adds internal calls.
///
/// The planner inlines some SQL functions after this check, so their bodies are not checked.
pub(crate) unsafe fn warn_query(query: *mut pg_sys::Query, extension: pg_sys::Oid) {
    let mode = planner_warnings();
    if mode == PlannerWarnings::Off {
        return;
    }
    if pg_sys::creating_extension && pg_sys::CurrentExtensionObject == extension {
        return;
    }
    warn_calls(mode, query.cast(), extension);
}

unsafe fn warn_calls(mode: PlannerWarnings, node: *mut pg_sys::Node, extension: pg_sys::Oid) {
    let Some(namespace) = lookup_namespace(c"paradedb") else {
        return;
    };
    let mut calls = QueryCalls {
        extension,
        namespace,
        query_types: None,
        seen_functions: HashMap::new(),
        found: BTreeMap::new(),
    };
    walk_node(node, &mut calls);
    report_v1_deprecations(mode, calls.found);
}

unsafe fn legacy_options(options: *mut pg_sys::List) -> Vec<(&'static str, MigrationHint)> {
    PgList::<pg_sys::DefElem>::from_pg(options)
        .iter_ptr()
        .filter_map(|option| {
            if !(*option).defnamespace.is_null() {
                return None;
            }
            Some(match CStr::from_ptr((*option).defname).to_bytes() {
                b"key_field" => (
                    "key_field",
                    MigrationHint {
                        action: Action::RemoveIndexOption { ignored: true },
                        text: "Indexed columns can appear in any order. A primary key is optional.",
                        link: FeatureRequestLink::Omit,
                    },
                ),
                b"text_fields" => (
                    "text_fields",
                    MigrationHint {
                        action: Action::V1(MOVE_FIELD_SETTINGS),
                        text: "Configure text columns using tokenizer casts, such as field::pdb.simple. Use alias, columnar and record for aliases, columnar storage and record modes. Tokenizer casts do not support custom stopword lists.",
                        link: FeatureRequestLink::Include,
                    },
                ),
                b"json_fields" => (
                    "json_fields",
                    MigrationHint {
                        action: Action::V1(MOVE_FIELD_SETTINGS),
                        text: "Index the JSON column directly or use a tokenizer cast, such as metadata::pdb.unicode_words('expand_dots=false'). Tokenizer casts take the alias, columnar, record and expand_dots options, but not custom stopword lists.",
                        link: FeatureRequestLink::Include,
                    },
                ),
                b"numeric_fields" => ("numeric_fields", SCALAR_OPTIONS_HINT),
                b"boolean_fields" => ("boolean_fields", SCALAR_OPTIONS_HINT),
                b"range_fields" => ("range_fields", SCALAR_OPTIONS_HINT),
                b"datetime_fields" => (
                    "datetime_fields",
                    MigrationHint {
                        action: Action::RemoveIndexOption { ignored: false },
                        text: "List date and timestamp columns directly in the index column list.",
                        link: FeatureRequestLink::Omit,
                    },
                ),
                _ => return None,
            })
        })
        .collect()
}

const SCALAR_OPTIONS_HINT: MigrationHint = MigrationHint {
    action: Action::V1(
        "List the columns directly in the index definition and review the storage settings described in the HINT.",
    ),
    text: "List the columns directly in CREATE INDEX. ParadeDB infers their types and applies the default index settings. Some legacy per-field storage settings have no direct replacement.",
    link: FeatureRequestLink::Include,
};

unsafe fn is_paradedb_am(am: pg_sys::Oid) -> bool {
    if am == pg_sys::InvalidOid {
        return false;
    }
    let extension = pg_sys::getExtensionOfObject(pg_sys::AccessMethodRelationId, am);
    extension != pg_sys::InvalidOid
        && extension == pg_sys::get_extension_oid(c"pg_search".as_ptr(), true)
}

unsafe fn alter_index_am(relation: *mut pg_sys::RangeVar) -> pg_sys::Oid {
    let relid = pg_sys::RangeVarGetRelidExtended(
        relation,
        pg_sys::NoLock as _,
        pg_sys::RVROption::RVR_MISSING_OK,
        None,
        std::ptr::null_mut(),
    );
    let tuple = pg_sys::SearchSysCache1(
        pg_sys::SysCacheIdentifier::RELOID as _,
        pg_sys::Datum::from(relid.to_u32()),
    );
    if tuple.is_null() {
        return pg_sys::InvalidOid;
    }
    let form = pgrx::GETSTRUCT!(tuple)
        .get()
        .cast::<pg_sys::FormData_pg_class>();
    let am = (*form).relam;
    pg_sys::ReleaseSysCache(tuple);
    am
}

unsafe fn warn_utility(node: *mut pg_sys::Node) {
    let mode = planner_warnings();
    if mode == PlannerWarnings::Off || node.is_null() || pg_sys::creating_extension {
        return;
    }

    if let Some(index) = nodecast!(IndexStmt, node) {
        let index = &*index;
        // Copying an index can generate a transformed statement.
        if index.transformed || index.accessMethod.is_null() {
            return;
        }
        let am = CStr::from_ptr(index.accessMethod);
        if !matches!(am.to_bytes(), b"bm25" | b"paradedb") {
            return;
        }
        if !is_paradedb_am(pg_sys::get_index_am_oid(am.as_ptr(), true)) {
            return;
        }
        let mut found = Vec::new();
        if am == c"bm25" {
            found.push((
                "USING bm25",
                MigrationHint::v1(
                    "Replace USING bm25 with USING paradedb in the index definition.",
                    "Use USING paradedb.",
                ),
            ));
        }
        found.extend(legacy_options(index.options));
        report_v1_deprecations(mode, found);
    } else if let Some(alter) = nodecast!(AlterTableStmt, node)
        && (*alter).objtype == pg_sys::ObjectType::OBJECT_INDEX
    {
        let options = PgList::<pg_sys::AlterTableCmd>::from_pg((*alter).cmds)
            .iter_ptr()
            .filter(|cmd| (**cmd).subtype == pg_sys::AlterTableType::AT_SetRelOptions)
            .flat_map(|cmd| legacy_options((*cmd).def.cast()))
            .collect::<Vec<_>>();
        if !options.is_empty() && is_paradedb_am(alter_index_am((*alter).relation)) {
            report_v1_deprecations(mode, options);
        }
    } else if let Some(call) = nodecast!(CallStmt, node)
        && !(*call).funcexpr.is_null()
    {
        // The planner hook does not get the procedure and the arguments of a `CALL`.
        let extension = pg_sys::get_extension_oid(c"pg_search".as_ptr(), true);
        if extension != pg_sys::InvalidOid {
            warn_calls(mode, (*call).funcexpr.cast(), extension);
        }
    }
}

static mut PREV_PROCESS_UTILITY_HOOK: pg_sys::ProcessUtility_hook_type = None;

#[pg_guard]
#[allow(clippy::too_many_arguments)]
unsafe extern "C-unwind" fn process_utility(
    plan: *mut pg_sys::PlannedStmt,
    query_string: *const std::ffi::c_char,
    read_only_tree: bool,
    context: pg_sys::ProcessUtilityContext::Type,
    params: pg_sys::ParamListInfo,
    query_env: *mut pg_sys::QueryEnvironment,
    dest: *mut pg_sys::DestReceiver,
    qc: *mut pg_sys::QueryCompletion,
) {
    warn_utility((*plan).utilityStmt);
    if let Some(previous) = PREV_PROCESS_UTILITY_HOOK {
        pg_sys::ffi::pg_guard_ffi_boundary(|| {
            previous(
                plan,
                query_string,
                read_only_tree,
                context,
                params,
                query_env,
                dest,
                qc,
            )
        });
    } else {
        pg_sys::standard_ProcessUtility(
            plan,
            query_string,
            read_only_tree,
            context,
            params,
            query_env,
            dest,
            qc,
        );
    }
}

pub(crate) unsafe fn register_utility_hook() {
    PREV_PROCESS_UTILITY_HOOK = pg_sys::ProcessUtility_hook;
    pg_sys::ProcessUtility_hook = Some(process_utility);
}
