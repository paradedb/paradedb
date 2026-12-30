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

use std::sync::Arc;

use tantivy::aggregation::CountProgress;
use tantivy::collector::{Collector, SegmentCollector};
use tantivy::query::Weight;
use tantivy::schema::Schema;
use tantivy::{
    BLOCK_NUM_TINYBITSETS, BLOCK_WINDOW, COLLECT_BLOCK_BUFFER_LEN, DocSet, SegmentOrdinal,
    SegmentReader, TERMINATED,
};

/// Stops feeding `inner` once every capped count is above its limit.
/// `inner` adds to `progress` as it counts. This is the outermost
/// wrapper because it replaces the loop that walks a segment's matches,
/// Tantivy's `default_collect_segment_impl`, which has no way to stop.
///
/// The fruit then covers only some of the matching rows, so this is for
/// requests made of capped counts alone.
pub struct StopWhenReached<C: Collector> {
    inner: C,
    progress: Arc<CountProgress>,
}

impl<C: Collector> StopWhenReached<C> {
    /// Wraps `inner`, which adds to `progress` as it counts and needs no scores.
    pub(crate) fn new(inner: C, progress: Arc<CountProgress>) -> Self {
        assert!(
            !inner.requires_scoring(),
            "stopping early does not compute scores"
        );
        Self { inner, progress }
    }
}

impl<C: Collector> Collector for StopWhenReached<C> {
    type Fruit = C::Fruit;
    type Child = C::Child;

    fn check_schema(&self, schema: &Schema) -> tantivy::Result<()> {
        self.inner.check_schema(schema)
    }

    fn for_segment(
        &self,
        segment_local_id: SegmentOrdinal,
        segment: &SegmentReader,
    ) -> tantivy::Result<Self::Child> {
        self.inner.for_segment(segment_local_id, segment)
    }

    fn requires_scoring(&self) -> bool {
        false
    }

    fn supports_bitmap_collection(&self) -> bool {
        self.inner.supports_bitmap_collection()
    }

    fn merge_fruits(
        &self,
        segment_fruits: Vec<<Self::Child as SegmentCollector>::Fruit>,
    ) -> tantivy::Result<Self::Fruit> {
        self.inner.merge_fruits(segment_fruits)
    }

    fn collect_segment(
        &self,
        weight: &dyn Weight,
        segment_ord: SegmentOrdinal,
        reader: &SegmentReader,
    ) -> tantivy::Result<<Self::Child as SegmentCollector>::Fruit> {
        let mut segment_collector = self.inner.for_segment(segment_ord, reader)?;
        let mut scorer = weight.scorer(reader, 1.0)?;
        let alive = reader.alive_bitset();
        if segment_collector.supports_bitmap_collection() && scorer.has_fast_bitset() {
            while scorer.doc() < TERMINATED {
                let base = scorer.doc() / BLOCK_WINDOW * BLOCK_WINDOW;
                let mut mask = [tantivy_common::TinySet::EMPTY; BLOCK_NUM_TINYBITSETS];
                scorer.fill_bitset_block(base, &mut mask);
                if let Some(alive) = alive {
                    alive.intersect_bitmap(base, &mut mask);
                }
                segment_collector.collect_bitmap(base, &mask);
                if self.progress.all_reached() {
                    break;
                }
            }
            return Ok(segment_collector.harvest());
        }
        let mut buffer = [0; COLLECT_BLOCK_BUFFER_LEN];
        loop {
            let filled = scorer.fill_buffer(&mut buffer);
            let mut len = filled;
            if let Some(alive) = alive {
                len = 0;
                let block = buffer;
                for &doc in &block[..filled] {
                    if alive.is_alive(doc) {
                        buffer[len] = doc;
                        len += 1;
                    }
                }
            }
            segment_collector.collect_block(&buffer[..len]);
            if filled < buffer.len() || self.progress.all_reached() {
                break;
            }
        }
        Ok(segment_collector.harvest())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tantivy::aggregation::agg_req::Aggregations;
    use tantivy::aggregation::{AggContextParams, DistributedAggregationCollector};
    use tantivy::query::{AllQuery, Query, TermQuery};
    use tantivy::schema::{IndexRecordOption, Schema, TEXT};
    use tantivy::{Index, Term, doc};

    use super::StopWhenReached;

    /// How many documents the aggregation `"0"` of `request` collects from a
    /// single segment of 20,000.
    fn collected(query: &dyn Query, request: serde_json::Value, index: &Index) -> u64 {
        let aggregations: Aggregations = serde_json::from_value(request).unwrap();
        let context = AggContextParams::new(Default::default(), index.tokenizers().clone());
        let inner = DistributedAggregationCollector::from_aggs(aggregations, context);
        let progress = Arc::clone(inner.count_progress().unwrap());
        let collector = StopWhenReached::new(inner, progress);
        let searcher = index.reader().unwrap().searcher();
        assert_eq!(searcher.segment_readers().len(), 1);
        let result = searcher.search(query, &collector).unwrap();
        // Read before the count is compared with its limit, which hides how far it went.
        serde_json::to_value(&result).unwrap()["aggs_res"]["0"]["Bucket"]["Filter"]["doc_count"]
            .as_u64()
            .unwrap()
    }

    #[test]
    fn stops_inside_a_segment_once_the_totals_are_reached() {
        let mut schema = Schema::builder();
        let body = schema.add_text_field("body", TEXT);
        let index = Index::create_in_ram(schema.build());
        let mut writer = index.writer_with_num_threads(1, 50_000_000).unwrap();
        for _ in 0..20_000 {
            writer.add_document(doc!(body => "shoes")).unwrap();
        }
        writer.commit().unwrap();

        let shoes = TermQuery::new(
            Term::from_field_text(body, "shoes"),
            IndexRecordOption::Basic,
        );
        let queries: [&dyn Query; 2] = [&AllQuery, &shoes];
        for query in queries {
            // A count alone is collected from bitmaps where the query has them,
            // and one under a filter from blocks of documents.
            let count = serde_json::json!({ "count": { "up_to": 10 } });
            for request in [
                serde_json::json!({ "0": count }),
                serde_json::json!({ "0": { "filter": "body:shoes", "aggs": { "0": count } } }),
            ] {
                let docs = collected(query, request.clone(), &index);
                assert!((11..20_000).contains(&docs), "{request}: {docs}");
            }
        }
    }
}
