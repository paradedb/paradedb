// Copyright (c) 2023-2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0-or-later

use anyhow::Result;
use tantivy::columnar::column_index::SerializableColumnIndex;
use tantivy::columnar::{CodecType, Version, serialize_column_mappable_to_u64};
use tantivy::directory::{CompositeWrite, RamDirectory, TerminatingWrite};
use tantivy::index::SegmentComponent;
use tantivy::schema::{FAST, INDEXED, Schema, TEXT};
use tantivy::{Directory, Index, IndexSettings, TantivyDocument, doc};

use super::{CTID_FIELD_NAME, Operation, QueryPlan};
use crate::{Committed, DeleteRun, File, Request, Segment, Snapshot, Visibility};

/// Six documents. The snapshot hides an insertion at CTID 6 and a deletion of CTID 4.
/// CTID 2 is already deleted, leaving 1, 3, 4 and 5 visible.
pub fn fixture() -> Result<(Request, Segment, Visibility)> {
    const WRITER_BUDGET: usize = 20_000_000;
    let mut schema = Schema::builder();
    let ctid = schema.add_u64_field(CTID_FIELD_NAME, FAST);
    let category = schema.add_u64_field("category", INDEXED | FAST);
    let rank = schema.add_i64_field("rank", FAST);
    let body = schema.add_text_field("body", TEXT);
    let directory = RamDirectory::create();
    let index = Index::create(directory.clone(), schema.build(), IndexSettings::default())?;
    let mut writer = index.writer_with_num_threads::<TantivyDocument>(1, WRITER_BUDGET)?;
    for (id, text) in [
        (1u64, "alpha beta"),
        (2, "alpha"),
        (3, "alpha alpha beta"),
        (4, "beta gamma"),
        (5, "beta"),
        (6, "alpha beta"),
    ] {
        let mut document = doc!(ctid => id, category => id % 2, body => text);
        if id != 3 {
            document.add_i64(rank, id as i64 - 3);
        }
        writer.add_document(document)?;
    }
    writer.commit()?;
    writer.wait_merging_threads()?;
    let meta = index.searchable_segment_metas()?.remove(0);
    let xmin_path = meta.relative_path(SegmentComponent::Custom("xmin".to_string()));
    let mut xmin = index.directory().open_write(&xmin_path)?;
    serialize_column_mappable_to_u64(
        SerializableColumnIndex::Full,
        &[0_u64, 0, 3, 4, 9, 13].as_slice(),
        &[CodecType::Bitpacked],
        &mut xmin,
        Version::V2,
    )?;
    xmin.terminate()?;
    let map_path = meta.relative_path(SegmentComponent::Custom("ctid_map".to_string()));
    let mut map = CompositeWrite::wrap(index.directory().open_write(&map_path)?);
    serialize_column_mappable_to_u64(
        SerializableColumnIndex::Full,
        &[0_u64, u64::from(meta.max_doc())].as_slice(),
        &[CodecType::Bitpacked],
        map.for_field(ctid),
        Version::V2,
    )?;
    map.close()?;
    let mut files = Vec::new();
    for path in index.directory().list_managed_files()? {
        let name = path.to_str().unwrap().to_owned();
        if name.starts_with(&meta.id().uuid_string()) {
            let inline = directory.open_read(&path)?.read_bytes()?.to_vec();
            files.push(File {
                name,
                len: inline.len() as u64,
                key: None,
                inline,
            });
        }
    }
    let request = Request {
        schema: serde_json::to_vec(&index.schema())?,
        settings: serde_json::to_vec(index.settings())?,
        query: QueryPlan::All,
        operation: Operation::Count,
    };
    let segment = Segment {
        id: *meta.id().uuid_bytes(),
        max_doc: meta.max_doc(),
        num_deleted_docs: 0,
        files,
    };
    let visibility = Visibility {
        snapshot: Snapshot {
            xmin: 10,
            xmax: 20,
            active: [13].into_iter().collect(),
        },
        runs: vec![
            DeleteRun::from(
                &[
                    Committed {
                        ctid: 2,
                        snapshot_xid: 8,
                    },
                    Committed {
                        ctid: 4,
                        snapshot_xid: 13,
                    },
                ][..],
            )
            .into(),
        ],
    };
    Ok((request, segment, visibility))
}
