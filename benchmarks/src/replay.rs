// Copyright (c) 2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0

use crate::{fingerprint::to_hex, is_statement_timeout};
use anyhow::Result;
use serde_json::{Value, json};
use sha2::{Digest, Sha256, digest::Output};
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::keywords::Keyword;
use sqlparser::tokenizer::{Token, Tokenizer};
use sqlx::postgres::PgRow;
use sqlx::{AssertSqlSafe, Column, PgConnection, Row, raw_sql};

const SAMPLE_ROWS: usize = 100;
const MAX_FIELD_BYTES: usize = 128;

fn ordered(sql: &str) -> Result<bool> {
    let mut depth = 0;
    let mut order = false;
    for token in Tokenizer::new(&PostgreSqlDialect {}, sql).tokenize()? {
        match token {
            Token::Whitespace(_) => continue,
            Token::LParen => depth += 1,
            Token::RParen => depth -= 1,
            Token::Word(word) if depth == 0 => {
                if order && word.keyword == Keyword::BY {
                    return Ok(true);
                }
                order = word.keyword == Keyword::ORDER;
                continue;
            }
            _ => {}
        }
        order = false;
    }
    Ok(false)
}

fn tie_breaker(query_type: &str, sql: &str) -> Option<String> {
    let family = query_type.split(" - ").next()?.trim_end_matches(" (cold)");
    let column = match family {
        "aggregate_topk_count" => "p.title",
        "join_aggregate_window_facet" => "c.id",
        "join_semi_filter" => "p.id",
        "paging_string_median" | "paging_string_min" | "top_k_numeric_lowcard" | "top_k_string" => {
            "id"
        }
        name if name.starts_with("join_permissioned_search_") => "p.id",
        name if name.starts_with("top_k_score_desc_range_filter_") => "id",
        _ => return None,
    };
    let (prefix, limit) = sql.rsplit_once(" LIMIT ")?;
    Some(format!("{prefix}, {column} LIMIT {limit}"))
}

pub(super) fn result_digest(mut hashes: impl AsMut<[Output<Sha256>]>, ordered: bool) -> String {
    let hashes = hashes.as_mut();
    if !ordered {
        hashes.sort_unstable();
    }
    let mut hash = Sha256::new();
    for row in hashes {
        hash.update(row);
    }
    to_hex(&hash.finalize())
}

fn append(hash: &mut Sha256, value: Option<&str>) {
    if let Some(value) = value {
        hash.update((value.len() as u64).to_le_bytes());
        hash.update(value.as_bytes());
    } else {
        hash.update(u64::MAX.to_le_bytes());
    }
}

fn paired_digest(ids: &[Output<Sha256>], fields: &[Output<Sha256>]) -> Option<String> {
    let mut pairs: Vec<_> = ids.iter().zip(fields).collect();
    if pairs.is_empty() {
        return None;
    }
    pairs.sort_unstable();
    let mut hash = Sha256::new();
    for (id, field) in pairs {
        hash.update(id);
        hash.update(field);
    }
    Some(to_hex(&hash.finalize()))
}

fn summarize(rows: &[PgRow], ordered: bool) -> Result<(String, Value)> {
    let columns: Vec<_> = rows
        .first()
        .into_iter()
        .flat_map(|row| row.columns().iter().map(Column::name))
        .collect();
    let plain_id = columns.contains(&"id");
    let mut hashes = Vec::with_capacity(rows.len());
    let mut ids = Vec::new();
    let mut scores = Vec::new();
    let mut values = Vec::new();
    let mut sample = Vec::new();
    for row in rows {
        let mut hash = Sha256::new();
        let mut id = None;
        let mut score = None;
        let mut value = None;
        let mut fields = Vec::new();
        for (column, &name) in columns.iter().enumerate() {
            // The simple protocol returns text. Duplicate names are significant in join results.
            let field = row.try_get_unchecked::<Option<&str>, _>(column)?;
            append(&mut hash, field);
            let projection = if name == "id"
                || (!plain_id && (name.ends_with("_id") || name.ends_with("_uuid")))
            {
                &mut id
            } else if matches!(name, "score" | "pdb_score" | "relevance" | "distance") {
                &mut score
            } else {
                &mut value
            };
            append(projection.get_or_insert_with(Sha256::new), field);
            if sample.len() < SAMPLE_ROWS {
                fields.push(match field {
                    Some(text) if text.len() > MAX_FIELD_BYTES => {
                        json!({"bytes": text.len(), "sha256": to_hex(&Sha256::digest(text))})
                    }
                    _ => json!(field),
                });
            }
        }
        ids.extend(id.map(Digest::finalize));
        scores.extend(score.map(Digest::finalize));
        values.extend(value.map(Digest::finalize));
        hashes.push(hash.finalize());
        if sample.len() < SAMPLE_ROWS {
            sample.push(json!({"values": fields}));
        }
    }
    let sequence = result_digest(&mut hashes, true);
    let multiset = result_digest(&mut hashes, false);
    hashes.dedup();
    let answer = if ordered { &sequence } else { &multiset };
    Ok((
        answer.clone(),
        json!({
            "ordered": ordered, "rows": rows.len(), "columns": columns, "sample": sample,
            "sequence": sequence, "multiset": multiset, "distinct_rows": hashes.len(),
            "distinct": result_digest(hashes, true),
            "id_scores": paired_digest(&ids, &scores),
            "id_values": paired_digest(&ids, &values),
            "id_sequence": (!ids.is_empty()).then(|| result_digest(&mut ids, true)),
            "ids": (!ids.is_empty()).then(|| result_digest(ids, false)),
            "scores": (!scores.is_empty()).then(|| result_digest(scores, false)),
            "values": (!values.is_empty()).then(|| result_digest(values, false)),
        }),
    ))
}

pub(super) async fn verify(
    conn: &mut PgConnection,
    query_type: &str,
    sql: &str,
) -> Result<(String, Value, usize)> {
    let rows = raw_sql(AssertSqlSafe(sql)).fetch_all(&mut *conn).await?;
    let count = rows.len();
    let (answer, mut replay) = summarize(&rows, ordered(sql)?)?;
    drop(rows);
    if let Some(supplemental) = tie_breaker(query_type, sql) {
        let mut control = match raw_sql(AssertSqlSafe(supplemental.as_str()))
            .fetch_all(conn)
            .await
        {
            Err(err) if is_statement_timeout(&err) => json!({"timed_out": true}),
            result => summarize(&result?, true)?.1,
        };
        control["query"] = Value::String(supplemental);
        replay["supplemental"] = control;
    }
    Ok((answer, replay, count))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::load_benchmark_queries;
    use std::path::Path;

    #[test]
    fn only_outer_order_by_counts() {
        for query in [
            "SELECT 'ORDER BY', \"order by\" FROM t",
            "SELECT row_number() OVER (ORDER BY id) FROM t",
            "SELECT array_agg(id ORDER BY id) FROM t",
            "WITH sorted AS (SELECT * FROM t ORDER BY id) SELECT * FROM sorted",
            "SELECT * FROM (SELECT * FROM t ORDER BY id) s /* ORDER BY */",
        ] {
            assert!(!ordered(query).unwrap(), "{query}");
            assert!(ordered(&format!("{query} order\nby 1")).unwrap(), "{query}");
        }
    }

    #[test]
    fn replay_recognizes_stackoverflow_queries_and_leaves_unique_controls_alone() {
        let fixtures = load_benchmark_queries(Path::new("datasets/stackoverflow/queries")).unwrap();
        let mut supplemental = false;
        let mut control = false;
        for query in fixtures {
            let ordered = ordered(&query.query).unwrap();
            let replay = tie_breaker(&query.query_type, &query.query);
            if query.query_type.ends_with(" - postgres_union_agg") {
                assert!(ordered && replay.is_none());
                control = true;
            }
            if query.query_type.starts_with("join_permissioned_search_") {
                assert!(ordered && replay.unwrap().contains(", p.id LIMIT "));
                supplemental = true;
            }
        }
        assert!(control && supplemental);
    }
}
