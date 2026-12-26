// Copyright (c) 2023-2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0-or-later

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tantivy::collector::TopNComputer;
use tantivy::collector::sort_key::{Comparator, ComparatorEnum, NaturalComparator};
use tantivy::index::Bm25Params;
use tantivy::query::{Bm25StatisticsProvider, EnableScoring, Query};
use tantivy::schema::{Field, Schema, Type};
use tantivy::{COLLECT_BLOCK_BUFFER_LEN, DocId, Searcher, TERMINATED, TantivyError, Term};

use super::filter::SegmentFilter;
use super::{QueryPlan, ScanReader};
use crate::{MAX_FRAME, Visibility};

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct Hit {
    pub doc: DocId,
    pub ctid: u64,
    pub score: f32,
    pub key: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Order {
    Score(Statistics),
    Field {
        name: String,
        descending: bool,
        nulls_first: bool,
    },
}

impl Order {
    pub fn field(schema: &Schema, name: &str, descending: bool, nulls_first: bool) -> Option<Self> {
        let field = schema.get_field_entry(schema.get_field(name).ok()?);
        if !field.is_fast()
            || !matches!(
                field.field_type().value_type(),
                Type::U64 | Type::I64 | Type::F64 | Type::Bool | Type::Date
            )
        {
            return None;
        }
        Some(Self::Field {
            name: name.to_owned(),
            descending,
            nulls_first,
        })
    }

    fn comparator(&self) -> ComparatorEnum {
        match self {
            Self::Score(_) => ComparatorEnum::Natural,
            Self::Field {
                descending,
                nulls_first,
                ..
            } => match (descending, nulls_first) {
                (true, true) => ComparatorEnum::NaturalNoneHigher,
                (true, false) => ComparatorEnum::Natural,
                (false, true) => ComparatorEnum::Reverse,
                (false, false) => ComparatorEnum::ReverseNoneLower,
            },
        }
    }

    /// Best first. Resolve ties in the coordinator's original segment and document order.
    pub fn compare(&self, a: &Hit, b: &Hit) -> Ordering {
        match self {
            Self::Score(_) => NaturalComparator.compare(&b.score, &a.score),
            Self::Field { .. } => self.comparator().compare(&b.key, &a.key),
        }
    }
}

/// All workers score against the same corpus, including the local segments.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Statistics {
    docs: u64,
    tokens: BTreeMap<Field, u64>,
    frequencies: BTreeMap<Term, (u64, Bm25Params)>,
}

impl Statistics {
    pub fn capture(searcher: &Searcher, query: &dyn Query) -> Result<Self> {
        let mut terms = BTreeSet::new();
        if let Some(segment) = searcher.segment_readers().first() {
            query.query_terms(Field::from_field_id(0), segment, &mut |term, _| {
                terms.insert(term.clone());
            });
        }
        let mut tokens = BTreeMap::new();
        let mut frequencies = BTreeMap::new();
        let counts = searcher.doc_freqs(&terms.iter().collect::<Vec<_>>())?;
        for (term, count) in terms.into_iter().zip(counts) {
            if let Entry::Vacant(entry) = tokens.entry(term.field()) {
                entry.insert(searcher.total_num_tokens(term.field())?);
            }
            let params = searcher.bm25_params_for_term(&term);
            frequencies.insert(term, (count, params));
        }
        Ok(Self {
            docs: searcher.total_num_docs()?,
            tokens,
            frequencies,
        })
    }

    pub fn merge(&mut self, other: Self) -> Result<()> {
        ensure!(
            self.frequencies.keys().eq(other.frequencies.keys())
                && self.tokens.keys().eq(other.tokens.keys()),
            "different queries supplied to BM25 statistics merge"
        );
        self.docs += other.docs;
        for (field, tokens) in other.tokens {
            *self.tokens.get_mut(&field).unwrap() += tokens;
        }
        for (term, (count, params)) in other.frequencies {
            let (total, configured) = self.frequencies.get_mut(&term).unwrap();
            ensure!(*configured == params, "inconsistent BM25 parameters");
            *total += count;
        }
        Ok(())
    }
}

impl Bm25StatisticsProvider for Statistics {
    fn total_num_docs(&self) -> tantivy::Result<u64> {
        Ok(self.docs)
    }
    fn total_num_tokens(&self, field: Field) -> tantivy::Result<u64> {
        self.tokens
            .get(&field)
            .copied()
            .ok_or_else(|| TantivyError::InvalidArgument("missing field statistics".into()))
    }
    fn doc_freq(&self, term: &Term) -> tantivy::Result<u64> {
        self.frequencies
            .get(term)
            .map(|(count, _)| *count)
            .ok_or_else(|| TantivyError::InvalidArgument("missing term statistics".into()))
    }
    fn bm25_params_for_term(&self, term: &Term) -> Bm25Params {
        self.frequencies
            .get(term)
            .map(|(_, params)| *params)
            .unwrap_or_default()
    }
}

impl ScanReader {
    fn hit(&self, doc: DocId, score: f32, key: Option<u64>) -> Result<Hit> {
        let ctid = self.ctids.first(doc).context("missing CTID")?;
        Ok(Hit {
            doc,
            ctid,
            score,
            key,
        })
    }

    pub(super) fn hits(
        &self,
        query: &QueryPlan,
        filter: &mut SegmentFilter<&Visibility>,
        limit: u32,
        order: Option<&Order>,
        after: Option<DocId>,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Vec<Hit>> {
        let reader = self.searcher.segment_reader(0);
        let limit = limit.min(reader.num_docs()) as usize;
        if limit == 0 {
            return Ok(Vec::new());
        }
        ensure!(
            limit <= MAX_FRAME / size_of::<Hit>(),
            "too many hits for one response"
        );
        match order {
            Some(Order::Score(stats)) => {
                let scoring =
                    EnableScoring::enabled_from_statistics_provider(stats, &self.searcher);
                let weight = query.query().weight(scoring)?;
                let mut scorer = weight.pruning_scorer(reader, 1.0, f32::NEG_INFINITY)?;
                let mut top = TopNComputer::new_with_comparator(limit, NaturalComparator);
                let mut batch = 0;
                while scorer.doc() != TERMINATED {
                    let doc = scorer.doc();
                    if !reader.is_deleted(doc) && filter.visible(doc) {
                        top.push(scorer.score(), doc);
                    }
                    batch += 1;
                    if batch == COLLECT_BLOCK_BUFFER_LEN {
                        check()?;
                        filter.prepare_batch(batch, check)?;
                        if let Some(threshold) = top.kth_best() {
                            scorer.set_threshold(threshold);
                        }
                        batch = 0;
                    }
                    scorer.advance();
                }
                top.into_sorted_vec()
                    .into_iter()
                    .map(|hit| self.hit(hit.doc, hit.sort_key, None))
                    .collect()
            }
            Some(
                order @ Order::Field {
                    name,
                    descending,
                    nulls_first,
                },
            ) => {
                ensure!(
                    Order::field(self.searcher.schema(), name, *descending, *nulls_first).is_some(),
                    "unsupported top-k field"
                );
                let (column, _) = reader
                    .fast_fields()
                    .u64_lenient(name)?
                    .context("sort column unavailable")?;
                let mut top = TopNComputer::new_with_comparator(limit, order.comparator());
                self.scan(query, filter, check, None, |docs| {
                    for &doc in docs {
                        top.push(column.first(doc), doc);
                    }
                    true
                })?;
                top.into_sorted_vec()
                    .into_iter()
                    .map(|hit| self.hit(hit.doc, 0.0, hit.sort_key))
                    .collect()
            }
            None => {
                let mut result = Vec::new();
                self.scan(query, filter, check, after, |docs| {
                    let available = (limit - result.len()).min(docs.len());
                    result.extend_from_slice(&docs[..available]);
                    result.len() < limit
                })?;
                result
                    .into_iter()
                    .map(|doc| self.hit(doc, 0.0, None))
                    .collect()
            }
        }
    }
}
