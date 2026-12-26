// Copyright (c) 2023-2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0-or-later

use std::ops::Bound;

use serde_json::json;
use tantivy::aggregation::agg_req::Aggregations;
use tantivy::aggregation::intermediate_agg_result::IntermediateAggregationResults;
use tantivy::collector::TopDocs;
use tantivy::directory::{ManagedDirectory, RamDirectory, TerminatingWrite};
use tantivy::index::SegmentId;
use tantivy::query::{BooleanQuery, Occur, PhraseQuery, TermQuery};
use tantivy::schema::IndexRecordOption;
use tantivy::{Directory, Term};

use super::fixtures::fixture;
use super::*;
use crate::{Committed, DeleteRun};
use tantivy_common::TinySet;

fn open() -> Result<(Request, Prepared, Visibility)> {
    let (request, segment, visibility) = fixture()?;
    let files = segment
        .files
        .iter()
        .map(|f| (f.name.clone(), OwnedBytes::new(f.inline.clone())))
        .collect();
    Ok((
        request.clone(),
        Prepared::open(&request, &segment, files)?,
        visibility,
    ))
}

fn hits(reader: &Prepared, request: &Request, view: &Visibility) -> Result<Vec<Hit>> {
    let request = postcard::from_bytes(&postcard::to_allocvec(request)?)?;
    let Reply::Hits(matches) = reader.execute(&request, view, || false)? else {
        panic!("expected hits");
    };
    Ok(matches)
}

#[test]
fn sparse_delete_mask_requires_visible_inserts_and_a_block_map() -> Result<()> {
    let (request, segment, mut view) = fixture()?;
    view.runs = vec![
        DeleteRun::from(
            &[Committed {
                ctid: 2,
                snapshot_xid: 8,
            }][..],
        )
        .into(),
    ];
    for mapped in [true, false] {
        let files = segment
            .files
            .iter()
            .filter(|file| mapped || !file.name.ends_with(".ctid_map"))
            .map(|file| (file.name.clone(), OwnedBytes::new(file.inline.clone())))
            .collect();
        let reader = Prepared::open(&request, &segment, files)?;
        let scan = reader.reader.lock().unwrap();
        for recent in [true, false] {
            let mut snapshot = view.clone();
            if !recent {
                snapshot.snapshot.active.clear();
                snapshot.snapshot.xmin = snapshot.snapshot.xmax;
            }
            let mut filter = SegmentFilter::new(
                scan.searcher.segment_reader(0),
                &snapshot,
                scan.xmin.clone(),
                || Ok(scan.ctids.clone()),
            )?;
            let ranges = filter.delete_ranges(&|| Ok(()))?;
            assert_eq!(ranges.is_some(), mapped && !recent);
            if let Some(ranges) = ranges {
                assert_eq!(ranges.blocks, 1);
                assert_eq!(ranges.docs.len(), 1);
                assert_eq!(ranges.docs[0], 0..6);
            }
            filter.prepare_batch(2, &|| Ok(()))?;
            let bitmap = filter.filter_bitmap(0, [TinySet::EMPTY; 16]);
            assert_eq!(bitmap.is_some(), mapped && !recent);
            assert!(!filter.visible(1));
            assert!(filter.visible(3));
            assert_eq!(filter.visible(5), !recent);
        }
    }
    Ok(())
}

#[test]
fn cached_reader_rechecks_snapshot_and_resumes_by_doc_id() -> Result<()> {
    let (mut request, reader, mut visibility) = open()?;
    assert!(reader.execute(&request, &visibility, || true).is_err());
    assert!(matches!(
        reader.execute(&request, &visibility, || false)?,
        Reply::Count(4)
    ));
    let mut ids = Vec::new();
    let mut after = None;
    loop {
        request.operation = Operation::Scan { after, limit: 2 };
        let page = hits(&reader, &request, &visibility)?;
        let Some(last) = page.last() else {
            break;
        };
        after = Some(last.doc);
        ids.extend(page.iter().map(|hit| hit.ctid));
    }
    assert_eq!(ids, [1, 3, 4, 5]);
    let _busy = reader.reader.lock().unwrap();
    visibility.snapshot.active.clear();
    request.operation = Operation::Scan {
        after: None,
        limit: 6,
    };
    let next = hits(&reader, &request, &visibility)?;
    assert_eq!(
        next.iter().map(|hit| hit.ctid).collect::<Vec<_>>(),
        [1, 3, 5, 6]
    );
    Ok(())
}

#[test]
fn cursor_before_first_match() -> Result<()> {
    let (mut request, reader, view) = open()?;
    let body = reader.searcher.schema().get_field("body")?;
    request.query = QueryPlan::Term(Term::from_field_text(body, "gamma"));
    request.operation = Operation::Scan {
        after: Some(0),
        limit: 1,
    };
    assert_eq!(hits(&reader, &request, &view)?[0].ctid, 4);
    Ok(())
}

#[test]
fn vacuum_mask_overlapping_snapshot_is_applied_once() -> Result<()> {
    let (mut request, mut segment, mut view) = fixture()?;
    let id = SegmentId::from_bytes(segment.id).uuid_string();
    let mask = format!("{id}.0.del");
    let storage = RamDirectory::create();
    let directory = ManagedDirectory::wrap(Box::new(storage.clone()))?;
    let mut writer = directory.open_write(mask.as_ref())?;
    let mut alive = BitSet::with_max_value_and_full(segment.max_doc);
    for doc in [0, 1, 5] {
        alive.remove(doc);
    }
    write_alive_bitset(&alive, &mut writer)?;
    writer.terminate()?;
    segment.num_deleted_docs = segment.max_doc - u32::try_from(alive.len())?;
    let mut files = segment
        .files
        .iter()
        .map(|f| (f.name.clone(), OwnedBytes::new(f.inline.clone())))
        .collect::<Vec<_>>();
    let bytes = storage.open_read(mask.as_ref())?.read_bytes()?;
    files.push((mask, bytes));
    let reader = Prepared::open(&request, &segment, files)?;
    assert!(matches!(
        reader.execute(&request, &view, || false)?,
        Reply::Count(3)
    ));
    view.snapshot.active.clear();
    assert!(matches!(
        reader.execute(&request, &view, || false)?,
        Reply::Count(2)
    ));
    request.operation = Operation::Bitmap;
    let Reply::Bitmap(bytes) = reader.execute(&request, &view, || false)? else {
        panic!()
    };
    assert_eq!(
        open_bitmap(bytes, segment.max_doc)?
            .iter_alive()
            .collect::<Vec<_>>(),
        [2, 4]
    );
    Ok(())
}

#[test]
fn boolean_and_phrase_filter_before_grouping() -> Result<()> {
    let (mut request, reader, visibility) = open()?;
    let body = reader.searcher.schema().get_field("body")?;
    let term = |text| Term::from_field_text(body, text);
    let query = BooleanQuery::new(vec![
        (
            Occur::Should,
            Box::new(PhraseQuery::new(vec![term("alpha"), term("beta")])),
        ),
        (
            Occur::Should,
            Box::new(TermQuery::new(term("gamma"), IndexRecordOption::WithFreqs)),
        ),
    ]);
    request.query = QueryPlan::compile(&query).unwrap();
    let group: Aggregations =
        serde_json::from_value(json!({"categories":{"terms":{"field":"category"}}}))?;
    request.operation = Operation::Aggregate {
        aggregations: serde_json::to_vec(&group)?,
        memory_limit: 1 << 20,
        bucket_limit: 10,
    };
    let Reply::Aggregate(bytes) = reader.execute(&request, &visibility, || false)? else {
        panic!()
    };
    let partial: IntermediateAggregationResults = postcard::from_bytes(&bytes)?;
    let finalized = partial.into_final_result(group, AggregationLimitsGuard::new(None, None))?;
    let result = serde_json::to_value(finalized)?;
    assert_eq!(result["categories"]["buckets"][0]["doc_count"], 2);
    assert_eq!(result["categories"]["buckets"][1]["doc_count"], 1);
    Ok(())
}

#[test]
fn field_order_and_range() -> Result<()> {
    let (mut request, reader, visibility) = open()?;
    let schema = reader.searcher.schema();
    assert!(Order::field(schema, "body", true, true).is_none());
    for (descending, nulls_first, expected) in [
        (true, true, [3, 5, 4]),
        (true, false, [5, 4, 1]),
        (false, true, [3, 1, 4]),
        (false, false, [1, 4, 5]),
    ] {
        request.operation = Operation::TopK {
            limit: 3,
            order: Order::field(schema, "rank", descending, nulls_first).unwrap(),
        };
        let page = hits(&reader, &request, &visibility)?;
        assert_eq!(
            page.iter().map(|hit| hit.ctid).collect::<Vec<_>>(),
            expected
        );
    }
    request.query = QueryPlan::Range(
        Bound::Included(Term::from_field_i64(schema.get_field("rank")?, 1)),
        Bound::Unbounded,
    );
    request.operation = Operation::Count;
    assert!(matches!(
        reader.execute(&request, &visibility, || false)?,
        Reply::Count(2)
    ));
    Ok(())
}

#[test]
fn ranking_uses_global_statistics() -> Result<()> {
    let (mut request, reader, visibility) = open()?;
    let body = reader.searcher.schema().get_field("body")?;
    let term = Term::from_field_text(body, "alpha");
    let query = TermQuery::new(term, IndexRecordOption::WithFreqs);
    let mut stats = Statistics::capture(&reader.searcher, &query)?;
    stats.merge(stats.clone())?;
    let expected = reader.searcher.search_with_statistics_provider(
        &query,
        &TopDocs::with_limit(6).order_by_score(),
        &stats,
    )?;
    request.operation = Operation::TopK {
        limit: 2,
        order: Order::Score(stats),
    };
    request.query = QueryPlan::compile(&query).unwrap();
    let results = hits(&reader, &request, &visibility)?;
    let mut expected = expected
        .into_iter()
        .filter(|(_, addr)| matches!(addr.doc_id, 0 | 2));
    assert_eq!(results.len(), 2);
    for hit in results {
        let (score, addr) = expected.next().unwrap();
        assert_eq!((hit.doc, hit.score), (addr.doc_id, score));
    }
    Ok(())
}

#[test]
fn bitmap_filters_and_checks_padding() -> Result<()> {
    let (mut request, reader, visibility) = open()?;
    let body = reader.searcher.schema().get_field("body")?;
    request.operation = Operation::Bitmap;
    for (query, expected) in [
        (QueryPlan::All, vec![0, 2, 3, 4]),
        (
            QueryPlan::Term(Term::from_field_text(body, "alpha")),
            vec![0, 2],
        ),
    ] {
        request.query = query;
        let Reply::Bitmap(mut bytes) = reader.execute(&request, &visibility, || false)? else {
            panic!()
        };
        assert_eq!(
            open_bitmap(bytes.clone(), 6)?
                .iter_alive()
                .collect::<Vec<_>>(),
            expected
        );
        assert!(open_bitmap(bytes.clone(), 5).is_err());
        *bytes.last_mut().unwrap() = u8::MAX;
        assert!(open_bitmap(bytes, 6).is_err());
    }
    Ok(())
}

#[test]
fn never_guess_missing_or_corrupt_visibility() -> Result<()> {
    let (request, mut segment, _) = fixture()?;
    let files = || {
        segment
            .files
            .iter()
            .map(|f| (f.name.clone(), OwnedBytes::new(f.inline.clone())))
            .collect::<Vec<_>>()
    };
    let mut without_xmin = files();
    without_xmin.retain(|(name, _)| !name.ends_with(".xmin"));
    assert!(Prepared::open(&request, &segment, without_xmin).is_err());
    let mut corrupt = files();
    let (_, xmin) = corrupt
        .iter_mut()
        .find(|(name, _)| name.ends_with(".xmin"))
        .unwrap();
    let mut bytes = xmin.to_vec();
    bytes[0] ^= 1;
    *xmin = OwnedBytes::new(bytes);
    assert!(Prepared::open(&request, &segment, corrupt).is_err());
    segment.num_deleted_docs = 1;
    assert!(Prepared::open(&request, &segment, files()).is_err());
    Ok(())
}
