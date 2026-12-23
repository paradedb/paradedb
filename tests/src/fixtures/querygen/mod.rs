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

pub mod crossrelgen;
pub mod distinctgen;
pub mod groupbygen;
pub mod joingen;
pub mod mutationgen;
pub mod numericgen;
pub mod opexprgen;
pub mod orderbygen;
pub mod pagegen;
pub mod pdbagggen;
pub mod wheregen;
pub mod windowgen;

use std::fmt::{Debug, Write};
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use futures::executor::block_on;
use proptest::prelude::*;
use rand::rngs::StdRng;
use rand::{RngExt, SeedableRng};
use sqlx::{Connection, PgConnection};

use crate::fixtures::ConnExt;
use crate::fixtures::db::Query;
use crate::fixtures::fault_grace::{QgenConnectionPool, TransientKind, classify_transient};
use crossrelgen::CrossRelExpr;
use joingen::{JoinExpr, JoinType};
use opexprgen::{ArrayQuantifier, Operator};
use wheregen::Expr;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexExpression {
    Literal,
    UnicodeWordsColumnar,
    Upper,
    LiteralNormalized,
    /// An arithmetic OpExpr over the column, e.g. `(age * 10)`
    Multiply {
        factor: i64,
    },
    VectorCosine,
}

impl IndexExpression {
    /// Generate the column definition for `CREATE INDEX ... USING paradedb(...)`
    pub fn to_index_sql(&self, column_name: &str) -> String {
        match self {
            Self::Literal => format!("({column_name}::pdb.literal)"),
            Self::UnicodeWordsColumnar => {
                format!("({column_name}::pdb.unicode_words('columnar=true'))")
            }
            Self::Upper => format!("(upper({column_name})::pdb.literal)"),
            Self::LiteralNormalized => format!("({column_name}::pdb.literal_normalized)"),
            Self::Multiply { factor } => {
                format!("(({column_name} * {factor})::pdb.alias('{column_name}_x{factor}'))")
            }
            Self::VectorCosine => format!("{column_name} vector_cosine_ops"),
        }
    }

    /// True when the indexed value is the column itself (just a tokenizer cast), so
    /// `GROUP BY col` / `ORDER BY col` can use the fast field.
    pub const fn indexes_bare_column(&self) -> bool {
        matches!(
            self,
            Self::Literal | Self::UnicodeWordsColumnar | Self::LiteralNormalized
        )
    }
}

#[derive(Debug, Clone)]
pub struct Column {
    pub name: &'static str,
    pub sql_type: &'static str,
    pub sample_value: &'static str,
    pub is_primary_key: bool,
    pub is_groupable: bool,
    pub is_whereable: bool,
    pub is_indexed: bool,
    pub is_orderable: Option<bool>,
    pub random_generator_sql: &'static str,
    pub index_expression: Option<IndexExpression>,
}

impl Column {
    pub const fn new(
        name: &'static str,
        sql_type: &'static str,
        sample_value: &'static str,
    ) -> Self {
        Self {
            name,
            sql_type,
            sample_value,
            is_primary_key: false,
            is_groupable: true,
            is_whereable: true,
            is_indexed: true,
            is_orderable: None,
            random_generator_sql: "NULL",
            index_expression: None,
        }
    }

    pub const fn primary_key(mut self) -> Self {
        self.is_primary_key = true;
        self
    }

    pub const fn groupable(mut self, is_groupable: bool) -> Self {
        assert!(
            !is_groupable || self.is_indexed,
            "unindexed columns exist only to test heap-filter pushdown and cannot be grouped on",
        );
        self.is_groupable = is_groupable;
        self
    }

    pub const fn whereable(mut self, is_whereable: bool) -> Self {
        self.is_whereable = is_whereable;
        self
    }

    /// Whether this column is included in the ParadeDB index.
    ///
    /// Columns are marked unindexed almost exclusively to exercise heap-filter
    /// pushdown in `WHERE` clauses. Because ParadeDB's aggregate backends read
    /// grouping keys and aggregate inputs from indexed columnar fast fields,
    /// marking a column unindexed also marks it non-groupable.
    pub const fn indexed(mut self, is_indexed: bool) -> Self {
        self.is_indexed = is_indexed;
        if !is_indexed {
            self.is_groupable = false;
        }
        self
    }

    pub const fn orderable(mut self, is_orderable: bool) -> Self {
        self.is_orderable = Some(is_orderable);
        self
    }

    pub fn is_orderable(&self) -> bool {
        if let Some(orderable) = self.is_orderable {
            return orderable;
        }
        let ty = self.sql_type.to_ascii_uppercase();
        ty.starts_with("INT")
            || ty.starts_with("SERIAL")
            || ty.starts_with("BIGINT")
            || ty.starts_with("SMALLINT")
            || ty.starts_with("NUMERIC")
            || ty.starts_with("DECIMAL")
            || ty.starts_with("FLOAT")
            || ty.starts_with("REAL")
            || ty.starts_with("DOUBLE")
            || ty.starts_with("DATE")
            || ty.starts_with("TIME")
    }

    /// Note: should use only the `random()` function to generate random data.
    pub const fn random_generator_sql(mut self, random_generator_sql: &'static str) -> Self {
        self.random_generator_sql = random_generator_sql;
        self
    }

    pub const fn index_expression(mut self, expression: IndexExpression) -> Self {
        self.index_expression = Some(expression);
        self
    }

    /// Whether this column has an array SQL type (e.g. "TEXT[]", "INTEGER[]").
    pub const fn is_array(&self) -> bool {
        let bytes = self.sql_type.as_bytes();
        bytes.len() >= 2 && bytes[bytes.len() - 2] == b'[' && bytes[bytes.len() - 1] == b']'
    }
}

#[derive(Debug, Clone)]
pub struct SetupScript {
    /// The schema, its rows, and the churn the run applied on top of them. Every case queries
    /// this one heap, so the script replays a failure whole.
    pub sql: String,
    pub tables: Vec<String>,
    pub qgen_seed: Option<u64>,
    /// Whether the indexes were built with `paradedb.plain_uuid_columns` on.
    pub plain_uuid: bool,
}

impl SetupScript {
    pub fn new(sql: String, tables: Vec<String>) -> Self {
        Self {
            sql,
            tables,
            qgen_seed: None,
            plain_uuid: false,
        }
    }

    pub fn drop_tables_sql(&self) -> String {
        self.tables
            .iter()
            .map(|t| format!("DROP TABLE {t};"))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

impl std::fmt::Display for SetupScript {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.sql)
    }
}

/// Builds the schema every generator queries against and returns the SQL as a reproduction
/// script, retrying transient faults per [`crate::fixtures::fault_grace`] (under a plain
/// `cargo test` the first error panics). Each attempt runs in one transaction so a connection
/// killed midway rolls back cleanly. If the connection is lost during `COMMIT`, the
/// retry checks whether the fixture already committed before running its DDL again.
/// `BEGIN`/`COMMIT` are kept out of the returned reproduction script.
///
/// The seed also decides whether the ParadeDB indexes are `partition_by` (see `pick_partition_by`)
/// and whether their `uuid` columns have the plain codec.
pub fn generated_queries_setup(
    pool: &QgenConnectionPool,
    tables: &[(&str, usize)],
    columns_def: &[Column],
) -> SetupScript {
    setup_with_uuid_codec(pool, tables, columns_def, None)
}

/// Like [`generated_queries_setup`], but every seed builds dictionary `uuid` columns. A test
/// that needs Top K on a `uuid` field uses it.
pub fn generated_queries_setup_dictionary_uuid(
    pool: &QgenConnectionPool,
    tables: &[(&str, usize)],
    columns_def: &[Column],
) -> SetupScript {
    setup_with_uuid_codec(pool, tables, columns_def, Some(false))
}

fn setup_with_uuid_codec(
    pool: &QgenConnectionPool,
    tables: &[(&str, usize)],
    columns_def: &[Column],
    plain_uuid: Option<bool>,
) -> SetupScript {
    use crate::fixtures::fault_grace::{RetryError, sql_attempt};
    let mut pending_commit: Option<SetupScript> = None;
    let mut attempt = |conn: &mut PgConnection| -> Result<SetupScript, sqlx::Error> {
        // Each generator owns its test database. The fixture tables commit together,
        // so the first table tells us whether the previous attempt committed.
        if let Some(table) = pending_commit
            .as_ref()
            .and_then(|script| script.tables.first())
        {
            let committed = block_on(
                sqlx::query_scalar::<_, bool>("SELECT to_regclass($1) IS NOT NULL")
                    .bind(table)
                    .fetch_one(&mut *conn),
            )?;
            if committed {
                return Ok(pending_commit.take().expect("setup attempted a commit"));
            }
        }
        pending_commit = None;

        "BEGIN;".execute_result(conn)?;
        let result = generated_queries_setup_inner(conn, tables, columns_def, plain_uuid).and_then(
            |script| {
                if let Err(error) = "COMMIT;".execute_result(conn) {
                    pending_commit = Some(script);
                    return Err(error);
                }
                Ok(script)
            },
        );
        if result.is_err() {
            // Best effort: if the connection is gone PostgreSQL ends the transaction.
            let _ = "ROLLBACK;".execute_result(conn);
        }
        result
    };
    match crate::fixtures::fault_grace::retry_transient(pool, "generated queries setup", |conn| {
        sql_attempt(attempt(conn))
    }) {
        Ok(Ok(setup_script)) => setup_script,
        Ok(Err(e)) => panic!("generated queries setup should succeed: {e:#?}"),
        Err(RetryError::TimedOutUnderPause(e)) => {
            panic!("generated queries setup timed out while faults were paused: {e}")
        }
        Err(RetryError::GraceExpired(reason)) => panic!("{reason}"),
    }
}

fn generated_queries_setup_inner(
    conn: &mut PgConnection,
    tables: &[(&str, usize)],
    columns_def: &[Column],
    plain_uuid: Option<bool>,
) -> Result<SetupScript, sqlx::Error> {
    "CREATE EXTENSION IF NOT EXISTS vector;".execute_result(conn)?;
    "CREATE EXTENSION IF NOT EXISTS pg_search;".execute_result(conn)?;
    "SET log_error_verbosity TO VERBOSE;".execute_result(conn)?;
    "SET log_min_duration_statement TO 1000;".execute_result(conn)?;

    let qgen_seed = qgen_seed().unwrap_or_else(|| rand::rng().random::<u64>());
    let mut rng = StdRng::seed_from_u64(qgen_seed);
    let pg_seed: f64 = rng.random_range(-1.0..=1.0);
    let bulk_inserts = pick_bulk_inserts(&mut rng);
    let partition_by = pick_partition_by(&mut rng, columns_def);
    // The parity of the seed picks the codec, so a replay with a `PARADEDB_QGEN_*` override
    // builds the same columns.
    let plain_uuid = plain_uuid.unwrap_or(qgen_seed % 2 == 1);

    let seed_sql = format!("SET seed TO {pg_seed};\n");
    seed_sql.as_str().execute_result(conn)?;

    let mut setup_sql = seed_sql;
    setup_sql.push_str(&format!("-- PARADEDB_QGEN_SEED: {qgen_seed}\n"));
    setup_sql.push_str(&format!("-- qgen bulk inserts: {bulk_inserts}\n"));
    setup_sql.push_str(&format!(
        "-- qgen partition_by: {}\n",
        partition_by.as_deref().unwrap_or("none")
    ));

    let codec_sql = format!(
        "SET paradedb.plain_uuid_columns = {};\n",
        if plain_uuid { "on" } else { "off" }
    );
    codec_sql.as_str().execute_result(conn)?;
    setup_sql.push_str(&codec_sql);

    // An index with a vector field builds with a scalar `partition_by` only while
    // `paradedb.vector_allow_scalar_partition` is on.
    let has_vector_field = columns_def
        .iter()
        .any(|c| c.is_indexed && c.index_expression == Some(IndexExpression::VectorCosine));
    if partition_by.is_some() && has_vector_field {
        let allow_sql = "SET paradedb.vector_allow_scalar_partition = on;\n";
        allow_sql.execute_result(conn)?;
        setup_sql.push_str(allow_sql);
    }

    let column_definitions = columns_def
        .iter()
        .map(|col| {
            if col.is_primary_key {
                format!("{} {} NOT NULL PRIMARY KEY", col.name, col.sql_type)
            } else {
                format!("{} {}", col.name, col.sql_type)
            }
        })
        .collect::<Vec<_>>()
        .join(", \n");

    let index_columns = columns_def
        .iter()
        .filter(|c| c.is_indexed)
        .map(|c| {
            if let Some(expr) = c.index_expression {
                expr.to_index_sql(c.name)
            } else {
                c.name.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(", ");

    // Find the first indexed numeric/date fast field for sort_by (Tantivy doesn't support Str).
    let sortable_types = [
        "INT",
        "BIGINT",
        "SMALLINT",
        "REAL",
        "FLOAT",
        "DOUBLE",
        "NUMERIC",
        "DATE",
        "TIMESTAMP",
    ];
    let sort_by_field = columns_def
        .iter()
        .filter(|c| c.is_indexed)
        .filter(|c| {
            sortable_types
                .iter()
                .any(|t| c.sql_type.to_uppercase().contains(t))
        })
        .map(|c| c.name)
        .next();

    // For INSERT statements
    let insert_columns = columns_def
        .iter()
        .filter(|c| !c.is_primary_key)
        .map(|c| c.name)
        .collect::<Vec<_>>()
        .join(", ");

    let sample_values = columns_def
        .iter()
        .filter(|c| !c.is_primary_key)
        .map(|c| c.sample_value)
        .collect::<Vec<_>>()
        .join(", ");

    let random_generators = columns_def
        .iter()
        .filter(|c| !c.is_primary_key)
        .map(|c| c.random_generator_sql)
        .collect::<Vec<_>>()
        .join(",\n      ");

    for (tname, row_count) in tables {
        // Build sort_by clause if we have a suitable field
        let sort_by_clause = sort_by_field
            .map(|field| format!(",\n    sort_by = '{field} DESC NULLS LAST'"))
            .unwrap_or_default();

        // In incremental mode this equals the insert-commit count, preventing the generated
        // segments from immediately merging together. A partitioned build gets two partitions:
        // more would leave segments of a handful of rows on these tables, and a segment in
        // which no row has a given JSON key trips the aggregate scan (#6353).
        let target_segments = if partition_by.is_some() {
            2
        } else {
            bulk_inserts.get() + 1
        };

        let partition_by_clause = partition_by
            .as_deref()
            .map(|fields| format!(",\n    partition_by = '{fields}'"))
            .unwrap_or_default();

        let bulk_insert_sql = build_bulk_inserts(
            tname,
            *row_count,
            &insert_columns,
            &random_generators,
            bulk_inserts,
        );

        let create_index_sql = format!(
            r#"CREATE INDEX idx{tname} ON {tname} USING paradedb ({index_columns}) WITH (
    target_segment_count = {target_segments}{sort_by_clause}{partition_by_clause}
);
"#,
        );
        // TODO(#5738): drop this toggle once partitioning also applies to rows inserted after
        // CREATE INDEX (partitioning M3); then every index can be created before the data.
        let (index_before_data, index_after_data) = if partition_by.is_some() {
            ("", create_index_sql.as_str())
        } else {
            (create_index_sql.as_str(), "")
        };

        let sql = format!(
            r#"
CREATE TABLE {tname} (
    {column_definitions}
);
-- Churn picks rows in heap order, so a background vacuum between a run and its replay would
-- hand the replay other rows.
ALTER TABLE {tname} SET (autovacuum_enabled = off);
{index_before_data}
SET paradedb.global_mutable_segment_rows = 0;

INSERT into {tname} ({insert_columns}) VALUES ({sample_values});

{bulk_insert_sql}

RESET paradedb.global_mutable_segment_rows;
{index_after_data}

{b_tree_indexes}

ANALYZE {tname};
"#,
            b_tree_indexes = columns_def
                .iter()
                .filter(|c| {
                    c.is_indexed && c.index_expression != Some(IndexExpression::VectorCosine)
                })
                .map(|c| format!(
                    "CREATE INDEX idx{tname}_{name} ON {tname} ({name});",
                    name = c.name
                ))
                .collect::<Vec<_>>()
                .join("\n")
        );

        (&sql).execute_result(conn)?;
        setup_sql.push_str(&sql);
    }

    // Delete a small fraction of each table to force the visibility map and heap resolution to be
    // more interesting.
    for (tname, _) in tables {
        let sql = format!("DELETE FROM {tname} WHERE random() < 0.01;\n");
        sql.as_str().execute_result(conn)?;
        setup_sql.push_str(&sql);
    }

    let table_names = tables
        .iter()
        .map(|(tname, _)| (*tname).to_string())
        .collect::<Vec<_>>();

    Ok(SetupScript {
        sql: setup_sql,
        tables: table_names,
        qgen_seed: Some(qgen_seed),
        plain_uuid,
    })
}

///
/// Generates arbitrary joins, where clauses, and optional cross-relation predicates
/// for the given tables and columns.
///
pub fn arb_joins_and_wheres<J, S>(
    join_types: J,
    tables: Vec<S>,
    columns: &[Column],
) -> impl Strategy<Value = (JoinExpr, Expr, Option<CrossRelExpr>)> + use<J, S>
where
    J: Strategy<Value = JoinType> + Clone,
    S: AsRef<str>,
{
    let table_names = tables
        .into_iter()
        .map(|tn| tn.as_ref().to_string())
        .collect::<Vec<_>>();

    let columns = columns.to_vec();
    let numeric_columns: Vec<String> = columns
        .iter()
        .filter(|c| c.sql_type == "INTEGER" && c.is_whereable)
        .map(|c| c.name.to_string())
        .collect();

    // Choose how many tables will be joined (at least 2).
    (2..=table_names.len())
        .prop_flat_map(move |join_size| {
            // Then choose tables for that join size.
            proptest::sample::subsequence(table_names.clone(), join_size)
        })
        .prop_flat_map(move |tables| {
            let cross_rel_strategy = if numeric_columns.is_empty() {
                proptest::strategy::Just(None).boxed()
            } else {
                proptest::option::of(crossrelgen::arb_cross_rel_expr(
                    tables.clone(),
                    numeric_columns.clone(),
                ))
                .boxed()
            };

            // Finally, choose the joins, where clauses, and optional cross-relation predicate for those tables.
            (
                joingen::arb_joins(join_types.clone(), tables.clone(), &columns),
                wheregen::arb_wheres(tables.clone(), &columns.to_vec()),
                cross_rel_strategy,
            )
        })
}

/// Controls `paradedb.hash_join_inlist_max_distinct_values`, switching DataFusion's
/// `HashJoinExec` dynamic filter between `InListExpr` and `HashTableLookupExpr`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum InListPushdownThreshold {
    /// `0`: every non-empty build side exceeds the cap and emits `HashTableLookupExpr`.
    Disabled,
    /// `7`: selective build sides emit `InListExpr`; larger ones emit `HashTableLookupExpr`.
    SmallCap,
    /// `DEFAULT` (`5000`): small property-test tables emit `InListExpr`.
    Default,
}

/// Controls `paradedb.term_set_bitset_max_density_{unique,multi}` so small property-test
/// segments exercise both `PreFilter` / `LinearScan` and index-driven `TermSetQuery` /
/// `BitsetFromPostings` pushdown on unsorted integer join keys.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum TermSetDensityPolicy {
    Default,
    Permissive,
}

#[derive(Copy, Clone, Debug)]
pub struct PgGucs {
    pub aggregate_custom_scan: bool,
    pub custom_scan: bool,
    pub custom_scan_without_operator: bool,
    pub filter_pushdown: bool,
    pub join_custom_scan: bool,
    pub seqscan: bool,
    pub indexscan: bool,
    pub parallel_workers: bool,
    /// Toggles Postgres' `parallel_leader_participation` GUC. When `false`,
    /// only background workers emit tuples — useful for shaking out parallel
    /// scans whose leader/worker partitioning is incorrect (e.g. issue #5024).
    pub parallel_leader_participation: bool,
    /// Enable columnar execution (ColumnarExecState).
    pub columnar_exec: bool,
    /// Enable range co-partitioning for joins whose indexes declare compatible `partition_by`
    /// fields.
    pub range_partitioned_join: bool,
    /// Enable `RankJoinExec` and lower `paradedb.rank_join_min_rows` to `0` so small property-test
    /// tables exercise `RankJoinExec`.
    pub rank_join: bool,
    pub inlist_pushdown: InListPushdownThreshold,
    pub term_set_density: TermSetDensityPolicy,
}

/// When `PARADEDB_FORCE_PARALLEL=1` (or `=true`), the proptest `Arbitrary` impl pins
/// `parallel_workers = true` and `PgGucs::set` additionally emits
/// `SET debug_parallel_query = on` so Postgres picks a parallel plan even on
/// the small property-test tables. Other GUCs continue to vary across cases.
fn force_parallel() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| {
        std::env::var("PARADEDB_FORCE_PARALLEL")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false)
    })
}

/// Chunk count used when `PARADEDB_QGEN_SEGMENTATION=multi`. Picked to be
/// larger than the typical Postgres parallel-worker count so the per-worker
/// segment-claim logic actually has work to split.
const MULTI_SEGMENT_CHUNKS: NonZeroUsize = NonZeroUsize::new(8).unwrap();

/// The "single" mode count: one combined bulk `INSERT` per table (plus the
/// always-present sample-row INSERT). A named constant so `pick_bulk_inserts`
/// returns a `NonZeroUsize` in either arm without repeating the literal.
const SINGLE_BULK_INSERT: NonZeroUsize = NonZeroUsize::new(1).unwrap();

/// Reads `PARADEDB_QGEN_SEED`, the optional u64 that pins both the Postgres
/// `SET seed` value and the bulk-insert chunk-count roll. Unset means
/// `generated_queries_setup_result` picks one fresh per call. Either way the seed
/// used lands in the reproduction script, so a failing run can be replayed
/// with `PARADEDB_QGEN_SEED=<n> PROPTEST_RNG_SEED=<m> cargo test ...`.
fn qgen_seed() -> Option<u64> {
    std::env::var("PARADEDB_QGEN_SEED").ok().map(|s| {
        s.parse::<u64>()
            .unwrap_or_else(|_| panic!("PARADEDB_QGEN_SEED must parse as u64; got '{s}'"))
    })
}

/// `PARADEDB_QGEN_PARTITION_BY` overrides the seeded choice. Only integer fields are candidates:
/// text fields would need a raw normalizer the fixture does not set.
///
/// A partitioned layout under a parallel join currently aborts the backend at plan time
/// (#6364). The roll stays on so the generators keep reaching that path; `none` is the
/// escape hatch until the fix lands.
fn pick_partition_by(rng: &mut impl RngExt, columns_def: &[Column]) -> Option<String> {
    let mode = std::env::var("PARADEDB_QGEN_PARTITION_BY")
        .ok()
        .unwrap_or_default();
    match mode.to_ascii_lowercase().as_str() {
        "none" => return None,
        "" | "random" => {}
        _ => {
            let names: Vec<&str> = columns_def.iter().map(|c| c.name).collect();
            if mode.split(',').all(|field| names.contains(&field)) {
                return Some(mode);
            }
        }
    }

    let integer_types = [
        "INT",
        "INTEGER",
        "BIGINT",
        "SMALLINT",
        "SERIAL8",
        "BIGSERIAL",
    ];
    let candidates = columns_def
        .iter()
        .filter(|c| c.is_indexed && c.index_expression.is_none())
        .filter(|c| integer_types.contains(&c.sql_type.to_uppercase().as_str()))
        .map(|c| c.name)
        .collect::<Vec<_>>();
    if candidates.is_empty() || rng.random_bool(1.0 / 3.0) {
        return None;
    }
    let first = rng.random_range(0..candidates.len());
    let mut fields = vec![candidates[first]];
    if candidates.len() > 1 && rng.random_bool(0.25) {
        let mut second = rng.random_range(0..candidates.len() - 1);
        if second >= first {
            second += 1;
        }
        fields.push(candidates[second]);
    }
    Some(fields.join(","))
}

/// Picks how many separate bulk `INSERT` statements the setup will emit per
/// table. Each chunk = one Tantivy writer commit = one segment, so the index
/// ends with `bulk_inserts + 1` segments (the +1 is the sample-row INSERT).
///
/// Honors `PARADEDB_QGEN_SEGMENTATION=single|multi|random` first, then falls
/// back to a coin flip on the supplied RNG. One call per
/// `generated_queries_setup_result`; every table built in the same call gets the
/// same count, different `#[test]` functions roll independently.
fn pick_bulk_inserts(rng: &mut impl RngExt) -> NonZeroUsize {
    let mode = std::env::var("PARADEDB_QGEN_SEGMENTATION")
        .ok()
        .unwrap_or_default();
    match mode.to_ascii_lowercase().as_str() {
        "single" => SINGLE_BULK_INSERT,
        "multi" => MULTI_SEGMENT_CHUNKS,
        "" | "random" => {
            if rng.random_bool(0.5) {
                MULTI_SEGMENT_CHUNKS
            } else {
                SINGLE_BULK_INSERT
            }
        }
        other => panic!(
            "PARADEDB_QGEN_SEGMENTATION must be 'single', 'multi', or 'random'; got '{other}'"
        ),
    }
}

/// Emit the bulk-INSERT block for one table. `row_count` rows are split into
/// `bulk_inserts` separate `INSERT ... generate_series` statements,
/// distributed as evenly as possible.
fn build_bulk_inserts(
    tname: &str,
    row_count: usize,
    insert_columns: &str,
    random_generators: &str,
    bulk_inserts: NonZeroUsize,
) -> String {
    let k = bulk_inserts.get();
    (0..k)
        .map(|i| (row_count + i) / k)
        .filter(|chunk| *chunk > 0)
        .map(|chunk| {
            format!(
                "INSERT into {tname} ({insert_columns}) SELECT {random_generators} FROM generate_series(1, {chunk});",
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Server-side `statement_timeout` (ms) emitted by `PgGucs::set`, so a hung query
/// surfaces as a failure instead of stalling the run. Override with
/// `PARADEDB_QGEN_STATEMENT_TIMEOUT_MS`; defaults to 60000.
fn statement_timeout_ms() -> u64 {
    static V: OnceLock<u64> = OnceLock::new();
    *V.get_or_init(|| {
        std::env::var("PARADEDB_QGEN_STATEMENT_TIMEOUT_MS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(60_000)
    })
}

impl Arbitrary for PgGucs {
    type Parameters = ();
    type Strategy = BoxedStrategy<Self>;

    fn arbitrary_with(_: Self::Parameters) -> Self::Strategy {
        (
            any::<[bool; 12]>(),
            prop_oneof![
                Just(InListPushdownThreshold::Disabled),
                Just(InListPushdownThreshold::SmallCap),
                Just(InListPushdownThreshold::Default),
            ],
            prop_oneof![
                Just(TermSetDensityPolicy::Default),
                Just(TermSetDensityPolicy::Permissive),
            ],
        )
            .prop_map(|(b, inlist_pushdown, term_set_density)| {
                let mut g = Self {
                    aggregate_custom_scan: b[0],
                    custom_scan: b[1],
                    custom_scan_without_operator: b[2],
                    filter_pushdown: b[3],
                    join_custom_scan: b[4],
                    seqscan: b[5],
                    indexscan: b[6],
                    parallel_workers: b[7],
                    parallel_leader_participation: b[8],
                    columnar_exec: b[9],
                    range_partitioned_join: b[10],
                    rank_join: b[11],
                    inlist_pushdown,
                    term_set_density,
                };
                if force_parallel() {
                    g.parallel_workers = true;
                }
                g
            })
            .boxed()
    }
}

impl PgGucs {
    /// Creates an instance of PgGucs with all pg_search scans disabled.
    pub fn pg_search_disabled() -> Self {
        Self {
            aggregate_custom_scan: false,
            custom_scan: false,
            custom_scan_without_operator: false,
            filter_pushdown: false,
            join_custom_scan: false,
            seqscan: true,
            indexscan: true,
            parallel_workers: true,
            parallel_leader_participation: true,
            columnar_exec: false,
            range_partitioned_join: false,
            rank_join: false,
            inlist_pushdown: InListPushdownThreshold::Default,
            term_set_density: TermSetDensityPolicy::Default,
        }
    }

    /// Session-level, for the two sides of a case: each one sets every GUC it cares about, so
    /// neither inherits the other's.
    pub fn set(&self) -> String {
        self.set_with("SET")
    }

    /// Transaction-local, for the churn: a fixture must leave nothing behind on the pooled
    /// session for the next case to inherit.
    pub fn set_local(&self) -> String {
        self.set_with("SET LOCAL")
    }

    fn set_with(&self, verb: &str) -> String {
        let PgGucs {
            aggregate_custom_scan,
            custom_scan,
            custom_scan_without_operator,
            filter_pushdown,
            join_custom_scan,
            seqscan,
            indexscan,
            parallel_workers,
            parallel_leader_participation,
            columnar_exec,
            range_partitioned_join,
            rank_join,
            inlist_pushdown,
            term_set_density,
        } = self;

        let max_parallel_workers = if *parallel_workers { 8 } else { 0 };
        let max_parallel_workers_per_gather = if *parallel_workers { 4 } else { 0 };

        let mut gucs = String::with_capacity(640);
        writeln!(
            gucs,
            "{verb} paradedb.enable_aggregate_custom_scan TO {aggregate_custom_scan};"
        )
        .unwrap();
        writeln!(gucs, "{verb} paradedb.enable_custom_scan TO {custom_scan};").unwrap();
        writeln!(
            gucs,
            "{verb} paradedb.enable_custom_scan_without_operator TO {custom_scan_without_operator};"
        )
        .unwrap();
        writeln!(
            gucs,
            "{verb} paradedb.enable_filter_pushdown TO {filter_pushdown};"
        )
        .unwrap();
        writeln!(
            gucs,
            "{verb} paradedb.enable_join_custom_scan TO {join_custom_scan};"
        )
        .unwrap();
        writeln!(gucs, "{verb} enable_seqscan TO {seqscan};").unwrap();
        writeln!(gucs, "{verb} enable_indexscan TO {indexscan};").unwrap();
        writeln!(
            gucs,
            "{verb} max_parallel_workers TO {max_parallel_workers};"
        )
        .unwrap();
        writeln!(
            gucs,
            "{verb} max_parallel_workers_per_gather TO {max_parallel_workers_per_gather};"
        )
        .unwrap();
        writeln!(
            gucs,
            "{verb} parallel_leader_participation TO {parallel_leader_participation};"
        )
        .unwrap();
        writeln!(gucs, "{verb} paradedb.add_doc_count_to_aggs TO true;").unwrap();
        writeln!(
            gucs,
            "{verb} paradedb.enable_columnar_exec TO {columnar_exec};"
        )
        .unwrap();
        writeln!(
            gucs,
            "{verb} paradedb.enable_range_partitioned_join TO {range_partitioned_join};"
        )
        .unwrap();
        writeln!(gucs, "{verb} paradedb.enable_rank_join TO {rank_join};").unwrap();
        if *rank_join {
            writeln!(gucs, "{verb} paradedb.rank_join_min_rows TO 0;").unwrap();
        } else {
            writeln!(gucs, "{verb} paradedb.rank_join_min_rows TO DEFAULT;").unwrap();
        }
        let inlist_max_distinct = match inlist_pushdown {
            InListPushdownThreshold::Disabled => "0",
            InListPushdownThreshold::SmallCap => "7",
            InListPushdownThreshold::Default => "DEFAULT",
        };
        writeln!(
            gucs,
            "{verb} paradedb.hash_join_inlist_max_distinct_values TO {inlist_max_distinct};"
        )
        .unwrap();
        let bitset_density = match term_set_density {
            TermSetDensityPolicy::Default => "DEFAULT",
            TermSetDensityPolicy::Permissive => "1.0",
        };
        writeln!(
            gucs,
            "{verb} paradedb.term_set_bitset_max_density_unique TO {bitset_density};"
        )
        .unwrap();
        writeln!(
            gucs,
            "{verb} paradedb.term_set_bitset_max_density_multi TO {bitset_density};"
        )
        .unwrap();
        // Pin `min_rows_per_worker` and `mpp_min_rows` low when we want parallel workers
        // (and MPP distributed execution) to be used on the small property-test tables.
        if *parallel_workers {
            writeln!(gucs, "{verb} paradedb.min_rows_per_worker TO 10;").unwrap();
            writeln!(gucs, "{verb} paradedb.mpp_min_rows TO 0;").unwrap();
        } else {
            writeln!(gucs, "{verb} paradedb.min_rows_per_worker TO DEFAULT;").unwrap();
            writeln!(gucs, "{verb} paradedb.mpp_min_rows TO DEFAULT;").unwrap();
        }
        // Lift `work_mem` so generated query shapes (including keyless joins with `pdb.agg()`
        // `cardinality` sketches and MPP shuffles) are not memory-constrained; spilling is
        // covered by dedicated parameterized tests instead.
        // TODO(https://github.com/apache/datafusion/issues/24768): Re-evaluate testing spilling
        // across generated query shapes once upstream DataFusion operators such as `HashJoinExec`
        // support spilling to disk.
        writeln!(gucs, "{verb} work_mem TO '1GB';").unwrap();
        writeln!(
            gucs,
            "{verb} statement_timeout TO {};",
            statement_timeout_ms()
        )
        .unwrap();
        if force_parallel() {
            writeln!(gucs, "{verb} debug_parallel_query TO on;").unwrap();
        }
        gucs
    }
}

/// Fully-resolved outcome of a single qgen comparison case: good, transient, or bad.
pub enum CaseOutcome {
    /// Good: baseline and candidate produced identical results.
    Match,
    /// Transient: a query hit a classified fault-induced error. Ride it out by retrying (see
    /// [`crate::fixtures::fault_grace::retry_transient`]); never a verdict.
    Transient(TransientKind, sqlx::Error),
    /// Bad: a result mismatch, a panic during comparison, or a hard SQL error. Carries a
    /// `TestCaseError` with the reproduction script embedded.
    Failure(TestCaseError),
}

impl CaseOutcome {
    pub fn into_test_result(self) -> Result<(), TestCaseError> {
        match self {
            CaseOutcome::Match => Ok(()),
            CaseOutcome::Failure(e) => Err(e),
            // Unreachable through the retrying path, and a plain `cargo test` never classifies
            // anything transient; kept total for direct `compare_outcome` callers.
            CaseOutcome::Transient(_, e) => Err(TestCaseError::fail(format!(
                "{e}: transient database fault"
            ))),
        }
    }
}

/// The session settings each side of a comparison runs under.
pub struct Sides {
    pub baseline: String,
    pub candidate: String,
}

impl Sides {
    /// Plain Postgres, the known-correct baseline, against the custom scans under `gucs`.
    pub fn postgres_vs(gucs: &PgGucs) -> Self {
        Self {
            baseline: PgGucs::pg_search_disabled().set(),
            candidate: gucs.set(),
        }
    }
}

/// Which side of a query comparison is currently being executed.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum QuerySide {
    Baseline,
    Candidate,
}

impl QuerySide {
    pub fn is_candidate(self) -> bool {
        self == Self::Candidate
    }

    pub fn is_baseline(self) -> bool {
        self == Self::Baseline
    }
}

/// Run one generated case on `conn`: execute `baseline_query` (custom scan off, the known-correct
/// baseline) and `candidate_query` (with `gucs`), then compare their results.
pub fn compare_outcome<R, F>(
    baseline_query: &str,
    candidate_query: &str,
    gucs: &PgGucs,
    conn: &mut PgConnection,
    setup: &SetupScript,
    run_query: F,
) -> CaseOutcome
where
    R: PartialEq + Debug,
    F: Fn(&str, QuerySide, &mut PgConnection) -> Result<R, sqlx::Error>,
{
    let sides = Sides::postgres_vs(gucs);
    compare_outcome_on(
        &sides,
        baseline_query,
        candidate_query,
        conn,
        setup,
        run_query,
    )
}

/// [`compare_outcome`] with the two sessions spelled out, for a baseline other than plain
/// Postgres, such as one backend of pg_search against another.
pub fn compare_outcome_on<R, F>(
    sides: &Sides,
    baseline_query: &str,
    candidate_query: &str,
    conn: &mut PgConnection,
    setup: &SetupScript,
    run_query: F,
) -> CaseOutcome
where
    R: PartialEq + Debug,
    F: Fn(&str, QuerySide, &mut PgConnection) -> Result<R, sqlx::Error>,
{
    // A panic (vs a returned sqlx::Error) still becomes a Failure, so it trips the oracle and
    // carries a repro script instead of aborting the driver.
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        compare_outcome_inner(
            sides,
            baseline_query,
            candidate_query,
            conn,
            setup,
            run_query,
        )
    }));
    match outcome {
        Ok(o) => o,
        Err(panic) => {
            let msg = if let Some(s) = panic.downcast_ref::<&str>() {
                format!("Panic: {s}")
            } else if let Some(s) = panic.downcast_ref::<String>() {
                format!("Panic: {s}")
            } else {
                "Panic occurred".to_string()
            };
            CaseOutcome::Failure(handle_compare_error(
                TestCaseError::fail(msg),
                baseline_query,
                candidate_query,
                sides,
                setup,
            ))
        }
    }
}

/// Runs one case, retrying transient faults until it completes, so every case in the proptest
/// budget ends in a real verdict. Bounding and liveness are [`crate::fixtures::fault_grace`]'s
/// job. Takes the pool because a fault usually kills the connection in use.
pub fn compare_outcome_retrying<R, F>(
    baseline_query: &str,
    candidate_query: &str,
    gucs: &PgGucs,
    pool: &QgenConnectionPool,
    setup: &SetupScript,
    run_query: F,
) -> CaseOutcome
where
    R: PartialEq + Debug,
    F: Fn(&str, QuerySide, &mut PgConnection) -> Result<R, sqlx::Error>,
{
    let sides = Sides::postgres_vs(gucs);
    compare_outcome_retrying_on(
        &sides,
        baseline_query,
        candidate_query,
        pool,
        setup,
        run_query,
    )
}

/// [`compare_outcome_retrying`] with the two sessions spelled out; see [`compare_outcome_on`].
pub fn compare_outcome_retrying_on<R, F>(
    sides: &Sides,
    baseline_query: &str,
    candidate_query: &str,
    pool: &QgenConnectionPool,
    setup: &SetupScript,
    run_query: F,
) -> CaseOutcome
where
    R: PartialEq + Debug,
    F: Fn(&str, QuerySide, &mut PgConnection) -> Result<R, sqlx::Error>,
{
    use crate::fixtures::fault_grace::{Attempt, RetryError};
    let fail = |msg: String| {
        CaseOutcome::Failure(handle_compare_error(
            TestCaseError::fail(msg),
            baseline_query,
            candidate_query,
            sides,
            setup,
        ))
    };
    let outcome = crate::fixtures::fault_grace::retry_transient(pool, "qgen case", |conn| {
        match compare_outcome_on(
            sides,
            baseline_query,
            candidate_query,
            conn,
            setup,
            &run_query,
        ) {
            CaseOutcome::Transient(kind, e) => Attempt::Transient(kind, e),
            verdict => Attempt::Done(verdict),
        }
    });
    match outcome {
        Ok(o) => o,
        Err(RetryError::TimedOutUnderPause(e)) => fail(format!(
            "statement timed out while faults were paused for the whole attempt \
             (the query cannot finish inside statement_timeout on a healthy database): {e}"
        )),
        Err(RetryError::GraceExpired(reason)) => fail(reason),
    }
}

/// Runs an EXPLAIN check on `candidate_query` under `gucs`, retrying transient faults, and asserts
/// that the resulting plan contains at least one of `expected_any`.
pub fn compare_plan_retrying(
    baseline_query: &str,
    candidate_query: &str,
    gucs: &PgGucs,
    pool: &QgenConnectionPool,
    setup: &SetupScript,
    expected_any: &[&str],
    forbidden_any: &[&str],
) -> CaseOutcome {
    let sides = Sides::postgres_vs(gucs);
    compare_plan_retrying_on(
        &sides,
        baseline_query,
        candidate_query,
        pool,
        setup,
        expected_any,
        forbidden_any,
    )
}

/// [`compare_plan_retrying`] with the two sessions spelled out; see [`compare_outcome_on`].
pub fn compare_plan_retrying_on(
    sides: &Sides,
    baseline_query: &str,
    candidate_query: &str,
    pool: &QgenConnectionPool,
    setup: &SetupScript,
    expected_any: &[&str],
    forbidden_any: &[&str],
) -> CaseOutcome {
    use crate::fixtures::fault_grace::{RetryError, retry_transient, sql_attempt};

    let fail = |msg: String| {
        CaseOutcome::Failure(handle_compare_error(
            TestCaseError::fail(msg),
            baseline_query,
            candidate_query,
            sides,
            setup,
        ))
    };

    // Use TEXT format rather than `FORMAT JSON` into `serde_json::Value`: `explain_physical_plan`
    // emits each physical-plan line under the key `"  "`, so `serde_json::Map` overwrites all
    // lines except the last one (hiding `DistributedExec` on the first line).
    let outcome = retry_transient(pool, "qgen plan check", |conn| {
        sql_attempt(
            sides
                .candidate
                .as_str()
                .execute_result(conn)
                .and_then(|()| {
                    format!("EXPLAIN {candidate_query}").fetch_result::<(String,)>(conn)
                }),
        )
    });

    let plan_rows = match outcome {
        Ok(Ok(rows)) => rows,
        Ok(Err(e)) => return fail(format!("{e}: EXPLAIN failed for '{candidate_query}'")),
        Err(RetryError::TimedOutUnderPause(e)) => {
            return fail(format!(
                "EXPLAIN timed out while faults were paused, for '{candidate_query}': {e}"
            ));
        }
        Err(RetryError::GraceExpired(reason)) => return fail(reason),
    };

    let plan_str = plan_rows
        .into_iter()
        .map(|(line,)| line)
        .collect::<Vec<_>>()
        .join("\n");
    if !expected_any
        .iter()
        .any(|expected| plan_str.contains(expected))
    {
        let expected_desc = expected_any.join(" or ");
        return fail(format!(
            "Query should use {expected_desc} but got plan:\n{plan_str}\nQuery: {candidate_query}"
        ));
    }

    if let Some(forbidden) = forbidden_any
        .iter()
        .find(|forbidden| plan_str.contains(**forbidden))
    {
        return fail(format!(
            "Query should not use {forbidden} but got plan:\n{plan_str}\nQuery: {candidate_query}"
        ));
    }

    crate::fixtures::ensure_dst_init();
    dst::observe!(|| {
        dst::assert_sometimes!(
            plan_str.contains("DistributedExec"),
            "qgen: custom scan produces a distributed MPP plan",
            &serde_json::json!({})
        );
    });

    CaseOutcome::Match
}

fn compare_outcome_inner<R, F>(
    sides: &Sides,
    baseline_query: &str,
    candidate_query: &str,
    conn: &mut PgConnection,
    setup: &SetupScript,
    run_query: F,
) -> CaseOutcome
where
    R: PartialEq + Debug,
    F: Fn(&str, QuerySide, &mut PgConnection) -> Result<R, sqlx::Error>,
{
    let mut queries = || -> Result<(R, R), sqlx::Error> {
        sides
            .baseline
            .as_str()
            .execute_result(conn)
            .and_then(|()| conn.deallocate_all())?;
        let baseline_result = run_query(baseline_query, QuerySide::Baseline, conn)?;

        sides
            .candidate
            .as_str()
            .execute_result(conn)
            .and_then(|()| conn.deallocate_all())?;
        let candidate_result = run_query(candidate_query, QuerySide::Candidate, conn)?;
        Ok((baseline_result, candidate_result))
    };
    let (baseline_result, candidate_result) = match queries() {
        Ok(results) => results,
        Err(e) => match classify_transient(&e) {
            Some(kind) => return CaseOutcome::Transient(kind, e),
            None => {
                return CaseOutcome::Failure(handle_compare_error(
                    TestCaseError::fail(format!("{e}: error in query execution")),
                    baseline_query,
                    candidate_query,
                    sides,
                    setup,
                ));
            }
        },
    };
    match assert_results_match(
        &baseline_result,
        &candidate_result,
        baseline_query,
        candidate_query,
        conn,
    ) {
        Ok(()) => CaseOutcome::Match,
        Err(e) => CaseOutcome::Failure(handle_compare_error(
            e,
            baseline_query,
            candidate_query,
            sides,
            setup,
        )),
    }
}

/// Assert the two result sets are equal, attaching the candidate plan to the failure message. The
/// EXPLAIN is built lazily inside the assert message so it runs only on mismatch, and best-effort
/// so a fault while composing it cannot itself panic.
fn assert_results_match<R>(
    baseline_result: &R,
    candidate_result: &R,
    baseline_query: &str,
    candidate_query: &str,
    conn: &mut PgConnection,
) -> Result<(), TestCaseError>
where
    R: PartialEq + Debug,
{
    prop_assert_eq!(
        baseline_result,
        candidate_result,
        "\nbaseline:\n  {}\ncandidate:\n  {}\nexplain:\n{}\n",
        baseline_query,
        candidate_query,
        format!("EXPLAIN {candidate_query}")
            .fetch_result::<(String,)>(conn)
            .map(|rows| rows
                .into_iter()
                .map(|(s,)| s)
                .collect::<Vec<_>>()
                .join("\n"))
            .unwrap_or_else(|e| format!("<EXPLAIN unavailable: {e}>"))
    );
    Ok(())
}

/// Panic-based comparison kept for the generator tests that run outside DST (`json_pushdown`,
/// `scalar_array_pushdown`), whose `run_query` closures panic on DB errors. Thin wrapper over
/// [`compare_outcome`].
pub fn compare<R, F>(
    baseline_query: &str,
    candidate_query: &str,
    gucs: &PgGucs,
    conn: &mut PgConnection,
    setup: &SetupScript,
    run_query: F,
) -> Result<(), TestCaseError>
where
    R: PartialEq + Debug,
    F: Fn(&str, &mut PgConnection) -> R,
{
    match compare_outcome(
        baseline_query,
        candidate_query,
        gucs,
        conn,
        setup,
        |query, _side, conn| Ok::<R, sqlx::Error>(run_query(query, conn)),
    ) {
        // run_query panics on DB errors here, so a `Transient` means the GUC set failed (and a
        // plain `cargo test` never classifies anything transient anyway).
        CaseOutcome::Transient(_, e) => Err(handle_compare_error(
            TestCaseError::fail(format!("{e}: error in query execution")),
            baseline_query,
            candidate_query,
            &Sides::postgres_vs(gucs),
            setup,
        )),
        verdict => verdict.into_test_result(),
    }
}

/// The fixture's seed: the rows, and the churn on top of them, replay under it.
fn fixture_seed(setup: &SetupScript) -> String {
    setup
        .qgen_seed
        .map(|s| s.to_string())
        .or_else(|| {
            setup
                .sql
                .lines()
                .find_map(|l| l.strip_prefix("-- PARADEDB_QGEN_SEED: "))
                .map(|s| s.to_string())
        })
        .unwrap_or_else(|| "<unknown>".to_string())
}

/// The seed of the case under test, which exists only once proptest has drawn one.
fn proptest_seed() -> String {
    std::env::var("PROPTEST_RNG_SEED")
        .ok()
        .unwrap_or_else(|| "<from proptest output above>".to_string())
}

/// A reproduction script for a failure in the fixture rather than in a query under test: the
/// schema, the churn that landed before it, and the statement that failed. No oracle ran, so
/// there is no pair of queries to print.
pub fn handle_setup_error(
    setup: &SetupScript,
    what: &str,
    detail: &str,
    sql: &str,
) -> TestCaseError {
    // The fixture is built before proptest draws a case, so its own seed is the whole replay.
    let qgen_seed = fixture_seed(setup);
    TestCaseError::fail(format!(
        r#"{what} failed: {detail}

-- ==== FIXTURE FAILURE REPRODUCTION SCRIPT ====
-- Copy and paste this entire block to reproduce the issue
--
-- Prerequisites: Ensure pg_search extension is available
CREATE EXTENSION IF NOT EXISTS vector;
CREATE EXTENSION IF NOT EXISTS pg_search;
--
-- Table and index setup
{setup_sql}
--
-- The statement that failed:
{sql}
--
-- Cleanup:
{drop_tables_sql}
--
-- ==== END REPRODUCTION SCRIPT ====

Replay this run end-to-end:
  PARADEDB_QGEN_SEED={qgen_seed} \
    cargo test --package tests --test qgen <test_fn_name>
"#,
        setup_sql = setup.sql,
        drop_tables_sql = setup.drop_tables_sql(),
    ))
}

/// Helper function to handle comparison errors and generate reproduction scripts
pub fn handle_compare_error(
    error: TestCaseError,
    baseline_query: &str,
    candidate_query: &str,
    sides: &Sides,
    setup: &SetupScript,
) -> TestCaseError {
    let error_msg = error.to_string();
    let failure_type = if error_msg.contains("Query should use")
        || error_msg.contains("EXPLAIN failed")
        || error_msg.contains("EXPLAIN timed out")
    {
        "PLANNING FAILURE"
    } else if error_msg.contains("error returned from database")
        || error_msg.contains("SQL execution error")
        || error_msg.contains("syntax error")
        || error_msg.contains("Panic")
    {
        "QUERY EXECUTION FAILURE"
    } else {
        "RESULT MISMATCH"
    };

    let (qgen_seed, proptest_seed) = (fixture_seed(setup), proptest_seed());

    let drop_tables_sql = setup.drop_tables_sql();

    let repro_script = format!(
        r#"
-- ==== {failure_type} REPRODUCTION SCRIPT ====
-- Copy and paste this entire block to reproduce the issue
--
-- Prerequisites: Ensure pg_search extension is available
CREATE EXTENSION IF NOT EXISTS vector;
CREATE EXTENSION IF NOT EXISTS pg_search;
--
-- Table and index setup
{setup_sql}
--
-- Baseline GUCs:
{baseline_gucs}
--
-- Baseline query:
{baseline_query};
--
-- Candidate GUCs:
{candidate_gucs}
--
-- Candidate explain:
EXPLAIN
{candidate_query};
--
-- Candidate query:
{candidate_query};
--
-- Cleanup:
{drop_tables_sql}
--
-- ==== END REPRODUCTION SCRIPT ====

Replay this proptest case end-to-end:
  PARADEDB_QGEN_SEED={qgen_seed} PROPTEST_RNG_SEED={proptest_seed} \
    cargo test --package tests --test qgen <test_fn_name>

Original error:
{error_msg}
"#,
        failure_type = failure_type,
        qgen_seed = qgen_seed,
        proptest_seed = proptest_seed,
        setup_sql = setup.sql,
        baseline_gucs = sides.baseline.trim_end(),
        candidate_gucs = sides.candidate.trim_end(),
        baseline_query = baseline_query,
        candidate_query = candidate_query,
        drop_tables_sql = drop_tables_sql,
        error_msg = error_msg
    );

    TestCaseError::fail(format!(
        "{}\n{repro_script}",
        match failure_type {
            "QUERY EXECUTION FAILURE" => "Query execution failed",
            "PLANNING FAILURE" => "Query plan did not match expectations",
            _ => "Results differ between baseline and candidate",
        }
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The churn lands in the fixture's own SQL, so every failure script rebuilds the heap the
    /// run queried without a second source of truth to keep in step.
    #[test]
    fn a_failure_script_carries_the_churn_and_the_seed() {
        let mut setup = SetupScript::new(
            "CREATE TABLE t (id int);\n-- churn\nBEGIN;\nDELETE FROM t WHERE id = 1;\nCOMMIT;"
                .to_string(),
            vec!["t".to_string()],
        );
        setup.qgen_seed = Some(42);

        let sides = Sides {
            baseline: format!(
                "{}SET paradedb.enable_rank_join TO off;\n",
                PgGucs::pg_search_disabled().set()
            ),
            candidate: format!(
                "{}SET paradedb.enable_rank_join TO on;\nSET paradedb.rank_join_min_rows TO 0;\n",
                PgGucs::pg_search_disabled().set()
            ),
        };

        let script = handle_compare_error(
            TestCaseError::fail("Results differ"),
            "SELECT 1",
            "SELECT 1",
            &sides,
            &setup,
        )
        .to_string();

        assert!(script.contains("DELETE FROM t WHERE id = 1;"), "{script}");
        assert!(script.contains("PARADEDB_QGEN_SEED=42"), "{script}");
        assert!(
            script.contains("SET paradedb.enable_rank_join TO off;"),
            "{script}"
        );
        assert!(
            script.contains("SET paradedb.rank_join_min_rows TO 0;"),
            "{script}"
        );
        assert!(script.contains("DROP TABLE t;"), "{script}");
    }
}
