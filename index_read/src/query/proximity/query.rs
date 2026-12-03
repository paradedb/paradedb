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

use crate::query::proximity::ProximityClause;
use crate::query::proximity::spans::SpanSource;
use tantivy::fieldnorm::FieldNormReader;
use tantivy::query::{
    Bm25Weight, EmptyScorer, EnableScoring, Explanation, Query, Scorer, Weight, does_not_match,
};
use tantivy::schema::{Field, IndexRecordOption};
use tantivy::{DocId, DocSet, Score, SegmentReader, TERMINATED, TantivyError, Term};

/// Matches the documents in which a [`ProximityClause`] has at least one span.
#[derive(Debug, Clone)]
pub struct ProximityQuery {
    field: Field,
    clause: ProximityClause,
}

impl ProximityQuery {
    pub fn new(field: Field, clause: ProximityClause) -> Self {
        Self { field, clause }
    }

    fn terms<'a>(
        &'a self,
        segment_reader: Option<&'a SegmentReader>,
    ) -> tantivy::Result<impl Iterator<Item = Term> + 'a> {
        Ok(self
            .clause
            .terms(self.field, segment_reader)?
            .map(|t| Term::from_field_text(self.field, t.as_str())))
    }
}

impl Query for ProximityQuery {
    fn weight(&self, enable_scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let schema = enable_scoring.schema();
        let field_entry = schema.get_field_entry(self.field);
        let has_positions = field_entry
            .field_type()
            .get_index_record_option()
            .map(IndexRecordOption::has_positions)
            .unwrap_or(false);
        if !has_positions {
            let field_name = field_entry.name();
            return Err(TantivyError::SchemaError(format!(
                "proximity queries require fields indexed with positions.  `{field_name:?}` does not have positions."
            )));
        }

        let terms = self.terms(None)?.collect::<Vec<_>>();
        let weight_opt = match enable_scoring {
            EnableScoring::Enabled {
                statistics_provider,
                ..
            } => Some(Bm25Weight::for_terms(statistics_provider, &terms)?),
            EnableScoring::Disabled { .. } => None,
        };

        Ok(Box::new(ProximityWeight {
            query: self.clone(),
            weight_opt,
        }))
    }

    fn query_terms(
        &self,
        _field: Field,
        segment_reader: &SegmentReader,
        visitor: &mut dyn FnMut(&Term, bool),
    ) {
        // These terms live on the field this query was built for, the one `weight()` resolves
        // against. Taking the caller's field instead would stream a regex clause over an
        // unrelated dictionary and hand back terms that belong to nobody.
        let Ok(terms) = self.terms(Some(segment_reader)) else {
            return;
        };
        for term in terms {
            visitor(&term, true)
        }
    }
}

struct ProximityWeight {
    query: ProximityQuery,
    weight_opt: Option<Bm25Weight>,
}

impl ProximityWeight {
    fn prox_scorer(
        &self,
        reader: &SegmentReader,
        boost: Score,
    ) -> tantivy::Result<Option<ProximityScorer>> {
        let field = self.query.field;
        let weight_opt = self
            .weight_opt
            .as_ref()
            .map(|bm25_weight| bm25_weight.boost_by(boost));
        let fieldnorm_reader = match weight_opt {
            Some(_) => reader.scoring_fieldnorm_reader(field)?,
            None => FieldNormReader::constant(reader.max_doc(), 1),
        };

        // Without scoring, a document only needs one span.
        let first_only = weight_opt.is_none();
        let mut source = SpanSource::build(field, reader, &self.query.clause, first_only)?;
        if source.seek(0) == TERMINATED {
            return Ok(None);
        }
        Ok(Some(ProximityScorer {
            source,
            fieldnorm_reader,
            weight_opt,
        }))
    }
}

impl Weight for ProximityWeight {
    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        Ok(self
            .prox_scorer(reader, boost)?
            .map(|scorer| Box::new(scorer) as Box<dyn Scorer>)
            .unwrap_or_else(|| Box::new(EmptyScorer) as Box<dyn Scorer>))
    }

    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        let Some(mut scorer) = self.prox_scorer(reader, 1.0)? else {
            return Err(does_not_match(doc));
        };
        if scorer.doc() > doc || scorer.seek(doc) != doc {
            return Err(does_not_match(doc));
        }
        let fieldnorm_id = scorer.fieldnorm_id();
        let prox_count = scorer.source.spans().len();
        let mut explanation = Explanation::new("Proximity Scorer", scorer.score());
        if let Some(similarity_weight) = self.weight_opt.as_ref() {
            explanation.add_detail(similarity_weight.explain(fieldnorm_id, prox_count as u32));
        }
        Ok(explanation)
    }
}

struct ProximityScorer {
    source: SpanSource,
    fieldnorm_reader: FieldNormReader,
    weight_opt: Option<Bm25Weight>,
}

impl ProximityScorer {
    fn fieldnorm_id(&self) -> u8 {
        self.source
            .fieldnorm_id()
            .unwrap_or_else(|| self.fieldnorm_reader.fieldnorm_id(self.doc()))
    }
}

// TODO: Override `DocSet::cost()` (scaled drive cost + `ProbeCost::POSITIONAL`, matching
// `PhraseScorer`) and `DocSet::seek_danger()` (so a miss does not walk forward to the next
// proximity match).
impl DocSet for ProximityScorer {
    fn advance(&mut self) -> DocId {
        self.source.advance()
    }

    fn seek(&mut self, target: DocId) -> DocId {
        self.source.seek(target)
    }

    fn doc(&self) -> DocId {
        self.source.doc()
    }

    fn size_hint(&self) -> u32 {
        self.source.size_hint()
    }
}

impl Scorer for ProximityScorer {
    fn score(&mut self) -> Score {
        match self.weight_opt.as_ref() {
            Some(similarity_weight) => {
                let fieldnorm_id = self.fieldnorm_id();
                let nmatches = self.source.spans().len() as u32;
                similarity_weight.score(fieldnorm_id, nmatches)
            }
            None => 1.0,
        }
    }
}
