// Copyright (c) 2023-2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0-or-later

use std::ops::Bound;

use serde::{Deserialize, Serialize};
use tantivy::Term;
use tantivy::query::{
    AllQuery, BooleanQuery, BoostQuery, ConstScoreQuery, EmptyQuery, Occur, PhraseQuery, Query,
    RangeQuery, SynonymQuery, TermQuery,
};
use tantivy::schema::IndexRecordOption;

/// Terms have already been analyzed and assigned a field by the coordinator.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum QueryPlan {
    All,
    Empty,
    Term(Term),
    Range(Bound<Term>, Bound<Term>),
    Phrase {
        terms: Vec<(usize, Term)>,
        slop: u32,
    },
    Synonyms(Vec<Term>),
    Boolean {
        clauses: Vec<Clause>,
        minimum: usize,
    },
    Boost(Box<QueryPlan>, f32),
    ConstScore(Box<QueryPlan>, f32),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Clause {
    Must(QueryPlan),
    Should(QueryPlan),
    MustNot(QueryPlan),
}

impl QueryPlan {
    pub fn compile(query: &dyn Query) -> Option<Self> {
        Self::compile_with(query, &|_| None)
    }

    pub fn compile_with(
        query: &dyn Query,
        extension: &dyn Fn(&dyn Query) -> Option<Self>,
    ) -> Option<Self> {
        let compile = |q: &dyn Query| Self::compile_with(q, extension);
        if query.is::<AllQuery>() {
            Some(Self::All)
        } else if query.is::<EmptyQuery>() {
            Some(Self::Empty)
        } else if let Some(term) = query.downcast_ref::<TermQuery>() {
            Some(Self::Term(term.term().clone()))
        } else if let Some(phrase) = query.downcast_ref::<PhraseQuery>() {
            Some(Self::Phrase {
                terms: phrase.phrase_terms_with_offsets().to_vec(),
                slop: phrase.slop(),
            })
        } else if let Some(synonyms) = query.downcast_ref::<SynonymQuery>() {
            Some(Self::Synonyms(synonyms.terms().to_vec()))
        } else if let Some(boolean) = query.downcast_ref::<BooleanQuery>() {
            let clauses = boolean
                .clauses()
                .iter()
                .map(|(occur, q)| {
                    let plan = compile(q.as_ref())?;
                    Some(match occur {
                        Occur::Must => Clause::Must(plan),
                        Occur::Should => Clause::Should(plan),
                        Occur::MustNot => Clause::MustNot(plan),
                    })
                })
                .collect::<Option<Vec<_>>>()?;
            Some(Self::Boolean {
                clauses,
                minimum: boolean.get_minimum_number_should_match(),
            })
        } else if let Some(q) = query.downcast_ref::<BoostQuery>() {
            Some(Self::Boost(
                Box::new(compile(q.query().as_ref())?),
                q.boost(),
            ))
        } else if let Some(q) = query.downcast_ref::<ConstScoreQuery>() {
            Some(Self::ConstScore(
                Box::new(compile(q.query().as_ref())?),
                q.score(),
            ))
        } else if let Some(q) = query.downcast_ref::<ConstScoreQuery<AllQuery>>() {
            Some(Self::ConstScore(Box::new(Self::All), q.score()))
        } else if let Some(q) = query.downcast_ref::<Box<dyn Query>>() {
            compile(q.as_ref())
        } else {
            extension(query)
        }
    }

    pub fn query(&self) -> Box<dyn Query> {
        match self {
            Self::All => Box::new(AllQuery),
            Self::Empty => Box::new(EmptyQuery),
            Self::Term(term) => {
                Box::new(TermQuery::new(term.clone(), IndexRecordOption::WithFreqs))
            }
            Self::Range(lower, upper) => Box::new(RangeQuery::new(lower.clone(), upper.clone())),
            Self::Phrase { terms, slop } => {
                Box::new(PhraseQuery::new_with_offset_and_slop(terms.clone(), *slop))
            }
            Self::Synonyms(terms) => Box::new(SynonymQuery::new(terms.clone())),
            Self::Boolean { clauses, minimum } => {
                let clauses = clauses
                    .iter()
                    .map(|clause| match clause {
                        Clause::Must(query) => (Occur::Must, query.query()),
                        Clause::Should(query) => (Occur::Should, query.query()),
                        Clause::MustNot(query) => (Occur::MustNot, query.query()),
                    })
                    .collect();
                Box::new(BooleanQuery::with_minimum_required_clauses(
                    clauses, *minimum,
                ))
            }
            Self::Boost(q, boost) => Box::new(BoostQuery::new(q.query(), *boost)),
            Self::ConstScore(q, score) => Box::new(ConstScoreQuery::new(q.query(), *score)),
        }
    }

    pub fn matches_all(&self) -> bool {
        match self {
            Self::All => true,
            Self::Boost(q, _) | Self::ConstScore(q, _) => q.matches_all(),
            _ => false,
        }
    }
}
