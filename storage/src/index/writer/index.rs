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

use crate::api::{HashMap, HashSet};
use anyhow::Result;
use common::dst;
use pgrx::pg_sys;
use std::num::NonZeroUsize;
use std::sync::Arc;
use tantivy::index::SegmentId;
use tantivy::indexer::merger::IndexMerger;
use tantivy::indexer::{AddOperation, IndexWriterOptions, SegmentWriter};
use tantivy::schema::{Field, FieldEntry, FieldType, Schema, Value};
use tantivy::vector::{VectorBuildReport, VectorRowsWriter};
use tantivy::{
    Directory, DocId, Index, IndexMeta, IndexSortByField, IndexWriter, MergePhase, Opstamp, Order,
    Segment, SegmentMeta, TantivyDocument,
    directory::{ManagedDirectory, RamDirectory, TerminatingWrite},
};

use crate::api::CTID_FIELD_NAME;
use crate::index::ctid_map;
use crate::index::directory::build::BuildDirectory;
use crate::index::mvcc::{LoadedSegmentMetaEntry, MVCCDirectory, MvccSatisfies};
use crate::index::needs_rebuild;
use crate::index::setup_tokenizers;
use crate::index::stats::{self, LogicalBoundsByField, StatsWriter, VectorPartition};
use crate::postgres::options::DEFAULT_MUTABLE_SEGMENT_ROWS;
use crate::postgres::rel::PgSearchRelation;
use crate::postgres::storage::block::{CTID_MAP_EXT, STATS_EXT, SegmentMetaEntry};
use crate::postgres::storage::metadata::MetaPage;
use crate::postgres::utils::{format_bytes, format_u64_ctid};
use crate::schema::SearchIndexSchema;
use pgrx::pg_sys::panic::ErrorReport;
use pgrx::{PgLogLevel, PgSqlErrorCode, function_name};
use std::io::Write;

struct PendingSegment {
    segment: Segment,
    writer: SegmentWriter,
    opstamp: Opstamp,
}

impl PendingSegment {
    fn new(index: &Index, memory_budget: NonZeroUsize) -> Result<Self> {
        Self::with_id(index, memory_budget, SegmentId::generate_random())
    }

    fn with_id(index: &Index, memory_budget: NonZeroUsize, segment_id: SegmentId) -> Result<Self> {
        let segment = index.new_segment_with_id(segment_id);
        let writer = SegmentWriter::for_segment(memory_budget.into(), segment.clone(), true)?;
        Ok(Self {
            segment,
            writer,
            opstamp: Default::default(),
        })
    }

    fn set_partition_metadata(
        &mut self,
        bounds: Option<Arc<LogicalBoundsByField>>,
        partition: Option<Arc<VectorPartition<f32>>>,
    ) {
        if let Some(writer) = self
            .writer
            .custom_plugin_writer_mut(STATS_EXT)
            .and_then(|writer| writer.as_any_mut().downcast_mut::<StatsWriter>())
        {
            if let Some(bounds) = bounds {
                writer.set_logical_bounds(bounds);
            }
            if let Some(partition) = partition {
                writer.set_vector_partition(partition);
            }
        }
    }

    fn add_document(&mut self, document: TantivyDocument) -> Result<()> {
        self.opstamp += 1;
        self.writer.add_document(AddOperation {
            opstamp: self.opstamp,
            document,
        })?;

        if self.opstamp.is_multiple_of(100000) {
            pgrx::debug2!(
                "writer: added document {}, mem_usage: {}",
                self.opstamp,
                self.mem_usage()
            );
        }

        Ok(())
    }

    fn max_doc(&self) -> usize {
        self.writer.max_doc() as usize
    }

    fn mem_usage(&self) -> usize {
        self.writer.mem_usage()
    }

    fn finalize(self) -> Result<Segment> {
        let max_doc = self.writer.max_doc();
        self.writer.finalize()?;
        let segment = self.segment.with_max_doc(max_doc);
        Ok(segment)
    }
}

#[derive(Debug, Clone)]
pub struct IndexWriterConfig {
    pub memory_budget: NonZeroUsize,
    pub max_docs_per_segment: Option<u32>,
}

impl IndexWriterConfig {
    pub fn new(memory_budget: NonZeroUsize) -> Self {
        Self {
            memory_budget,
            max_docs_per_segment: None,
        }
    }
}

/// Estimates remaining disk usage during index builds from the first staged segment.
/// Temporary files are checked before and after staging and when the build-wide estimate
/// advances. Final outputs are checked against the index tablespace before promotion or merge.
#[derive(Clone)]
pub struct DiskSpaceGuard {
    indexrel: PgSearchRelation,
    /// Sampled temporary segment size, or its projected final-segment size for the index guard.
    /// Checks are inactive until the first staged segment supplies a sample.
    segment_bytes: Option<u64>,
    /// How many more segments index build still intends to write.
    remaining_segments: usize,
}

impl DiskSpaceGuard {
    /// Fraction of the tablespace's available space held in reserve, as headroom for estimation
    /// error and space consumed by concurrent writers.
    const RESERVE_FRACTION: f64 = 0.02;

    pub fn new(indexrel: &PgSearchRelation) -> Self {
        Self {
            indexrel: indexrel.clone(),
            segment_bytes: None,
            remaining_segments: 0,
        }
    }

    pub fn set_segment_bytes(&mut self, bytes: u64) {
        self.segment_bytes = Some(bytes);
    }

    pub fn set_remaining_segments(&mut self, remaining: usize) {
        self.remaining_segments = remaining;
    }

    /// Error out if the remaining segments are projected not to fit within the tablespace's
    /// available space.
    fn check(&self) -> Result<()> {
        self.check_written(0)
    }

    /// [`Self::check`] when `written_bytes` of the output being written are on the tablespace
    /// already and so are not required of its available space.
    fn check_written(&self, written_bytes: u64) -> Result<()> {
        self.check_required(
            self.indexrel.available_disk_bytes(),
            "index's tablespace",
            written_bytes,
        )
    }

    fn check_available(&self, available_bytes: Option<u64>, location: &str) -> Result<()> {
        self.check_required(available_bytes, location, 0)
    }

    fn check_required(
        &self,
        available_bytes: Option<u64>,
        location: &str,
        written_bytes: u64,
    ) -> Result<()> {
        let Some(segment_bytes) = self.segment_bytes else {
            // no sample yet: we can't estimate segment size until one has been written
            return Ok(());
        };

        // Leave headroom for the output currently being written.
        let projected_segments = (self.remaining_segments as u64).saturating_add(1);
        let required = segment_bytes
            .saturating_mul(projected_segments)
            .saturating_sub(written_bytes);

        let Some(available_bytes) = available_bytes else {
            return Ok(());
        };

        let usable = (available_bytes as f64 * (1.0 - Self::RESERVE_FRACTION)) as u64;

        if required > usable {
            ErrorReport::new(
                PgSqlErrorCode::ERRCODE_DISK_FULL,
                "insufficient disk space to complete the index build",
                function_name!(),
            )
            .set_detail(format!(
                "estimated ~{} of additional disk space is required, but only ~{} is available \
                 on the {location}",
                format_bytes(required),
                format_bytes(usable),
            ))
            .set_hint("free up or increase disk space")
            .report(PgLogLevel::ERROR);
        }

        Ok(())
    }
}

/// A final segment an index build wrote.
pub struct BuiltSegment {
    pub meta: SegmentMeta,
    /// The segment's size, from its metadata entry.
    pub bytes: u64,
    /// The report of the segment's IVF build; `None` for a flat or non-vector segment.
    pub vector: Option<VectorBuildReport>,
}

/// Unlike Tantivy's IndexWriter, the SerialIndexWriter does not spin up any threads.
/// Everything happens in the foreground, making it ideal for Postgres.
pub struct SerialIndexWriter {
    // for logging purposes
    id: i32,
    indexrel: PgSearchRelation,
    ctid_field: Field,
    config: IndexWriterConfig,
    pub index: Index,
    pending_segment: Option<PendingSegment>,
    new_metas: Vec<SegmentMeta>,
    schema: SearchIndexSchema,
    disk_guard: Option<DiskSpaceGuard>,
    logical_bounds: Option<Arc<LogicalBoundsByField>>,
    vector_partition: Option<Arc<VectorPartition<f32>>>,
    build: Option<BuildSegments>,
}

struct BuildSegments {
    directory: BuildDirectory,
    index: Index,
    disk_guard: Option<DiskSpaceGuard>,
    sampled_docs: Option<u32>,
    /// Bytes streamed into the index relation for the documents of the sampled staged segment.
    sampled_streamed_bytes: u64,
    /// Set while the partition being written streams its vector rows.
    streamed: Option<StreamedPartition>,
}

/// A partition whose full-precision vector rows go straight into its final segment: the staged
/// segments hold every other field, and the partition's merge finishes the segment the rows
/// opened.
struct StreamedPartition {
    field: Field,
    /// The partition's final segment and its rows, created at the first document.
    target: Option<(Segment, VectorRowsWriter)>,
    /// The next document's id in the final segment: documents are numbered as they are inserted.
    next_doc: DocId,
    /// The ctid of the last document inserted.
    last_ctid: Option<u64>,
}

impl StreamedPartition {
    /// Moves the vector of `document`, the row at `ctid`, into the final segment as the row of
    /// the next document, and returns the document for the staged segment, without the vector.
    ///
    /// Ctids ascend: the final segment orders its documents by ctid, and the rows are numbered
    /// in insertion order.
    fn take_row(
        &mut self,
        index: &Index,
        document: TantivyDocument,
        ctid: u64,
    ) -> Result<TantivyDocument> {
        if let Some(last) = self.last_ctid.filter(|&last| ctid <= last) {
            anyhow::bail!(
                "internal error: a partition that streams its vector rows received ctid {} \
                 after ctid {}",
                format_u64_ctid(ctid),
                format_u64_ctid(last)
            );
        }
        self.last_ctid = Some(ctid);
        let doc = self.next_doc;
        self.next_doc += 1;
        if self.target.is_none() {
            let target = index.new_segment();
            let rows = VectorRowsWriter::create(&target, self.field)?;
            self.target = Some((target, rows));
        }
        // A value that is not bytes stays in the document, for the staged writer to refuse.
        let Some(row) = document
            .get_first(self.field)
            .and_then(|value| value.as_bytes())
        else {
            return Ok(document);
        };
        let (_, rows) = self.target.as_mut().expect("the target was just created");
        rows.push(doc, row)?;
        let mut staged = TantivyDocument::new();
        for (field, value) in document.field_values() {
            if field != self.field {
                staged.add_field_value(field, value);
            }
        }
        Ok(staged)
    }

    /// Bytes streamed into the index relation so far.
    fn bytes_written(&self) -> u64 {
        self.target
            .as_ref()
            .map_or(0, |(_, rows)| rows.bytes_written())
    }
}

fn staging_schema(schema: &Schema) -> Schema {
    let mut builder = Schema::builder();
    for (field, entry) in schema.fields() {
        let field_type = match entry.field_type() {
            FieldType::Str(options) => {
                let mut options = options.clone();
                if let Some(indexing) = options.get_indexing_options().cloned() {
                    options = options.set_indexing_options(
                        indexing.set_pnorms(false).set_bitmap_postings(false),
                    );
                }
                FieldType::Str(options)
            }
            FieldType::JsonObject(options) => {
                let mut options = options.clone();
                if let Some(indexing) = options.get_text_indexing_options().cloned() {
                    options = options.set_indexing_options(
                        indexing.set_pnorms(false).set_bitmap_postings(false),
                    );
                }
                FieldType::JsonObject(options)
            }
            other => other.clone(),
        };
        let added = builder.add_field(FieldEntry::new(entry.name().to_string(), field_type));
        debug_assert_eq!(added, field);
    }
    builder.build()
}

impl SerialIndexWriter {
    pub fn for_build(
        index_relation: &PgSearchRelation,
        config: IndexWriterConfig,
        worker_number: i32,
    ) -> Result<Self> {
        let mut writer = Self::open(index_relation, config, worker_number)?;
        crate::index::set_ivf_clusterer(
            &mut writer.index,
            index_relation.options(),
            writer.config.memory_budget.get(),
        );
        let directory = BuildDirectory::new();
        let mut staging_settings = writer.index.settings().clone();
        staging_settings.vector_clustering_threshold = usize::MAX;
        staging_settings.bitmap_postings.min_docs = u32::MAX;
        let mut index = Index::builder()
            .schema(staging_schema(&writer.index.schema()))
            .settings(staging_settings)
            .tokenizers(writer.index.tokenizers().clone())
            .fast_field_tokenizers(writer.index.fast_field_tokenizer().clone())
            .create_in_ram()?;
        *index.directory_mut() = ManagedDirectory::wrap(Box::new(directory.clone()))?;
        writer.build = Some(BuildSegments {
            directory,
            index,
            disk_guard: None,
            sampled_docs: None,
            sampled_streamed_bytes: 0,
            streamed: None,
        });
        Ok(writer)
    }

    /// Compacts contiguous staged segments inside the worker-local `BuildDirectory` without
    /// building query-only structures (`.stats`, `.ctid_map`, `.pnorm`, `.bmap`) or IVF clusters.
    pub fn compact_staged_segments(
        &mut self,
        metas: &[SegmentMeta],
        progress: &mut dyn FnMut(MergePhase<'_>),
    ) -> Result<SegmentMeta> {
        pgrx::check_for_interrupts();
        if let [meta] = metas {
            return Ok(meta.clone());
        }
        anyhow::ensure!(
            metas.len() >= 2,
            "compact_staged_segments requires at least 2 segments, got {}",
            metas.len()
        );
        let build = self.build.as_ref().expect("writer must be an index build");
        let segments: Vec<_> = metas
            .iter()
            .map(|meta| build.index.segment(meta.clone()))
            .collect();
        let directory = self.index.directory().clone();
        let merger = IndexMerger::open(
            build.index.schema(),
            build.index.settings().clone(),
            &segments,
            Box::new(move || directory.wants_cancel()),
            true,
        )?;
        let target = build.index.new_segment();
        let num_docs = merger.write_with_progress(&target, None, progress)?;
        for path in build
            .directory
            .segment_files(metas.iter().map(SegmentMeta::id))
        {
            build.directory.delete(&path)?;
        }
        Ok(target.with_max_doc(num_docs).meta().clone())
    }

    fn segment_needs_query_structures_merge(&self, meta: &SegmentMeta) -> bool {
        let min_docs = self.index.settings().bitmap_postings.min_docs as usize;
        let num_docs = meta.num_docs() as usize;
        self.index.schema().fields().any(|(_, entry)| {
            entry.has_pnorms() || (entry.has_bitmap_postings() && num_docs >= min_docs)
        })
    }

    fn write_query_plugins(
        &self,
        segment: &Segment,
        mut progress: Option<&mut dyn FnMut(MergePhase<'_>)>,
    ) -> Result<()> {
        if let Some(progress) = progress.as_deref_mut() {
            progress(MergePhase::Custom(&[STATS_EXT]));
        }
        stats::write_segment_stats(
            segment,
            &self.index.schema(),
            self.logical_bounds.as_deref(),
            self.vector_partition.as_deref(),
        )?;
        if let Some(progress) = progress {
            progress(MergePhase::Custom(&[CTID_MAP_EXT]));
        }
        ctid_map::write_segment(segment)?;
        Ok(())
    }

    /// Starts a partition of `ctids` rows on a build writer that drains partitions, before its
    /// first document.
    ///
    /// The partition streams its vector rows when the index sorts by `ctid` ascending, so that
    /// the staged segments stack in insertion order; has one vector field, f32 and quantized;
    /// and the partition's rows reach the clustering threshold. Any other partition stages its
    /// rows with the rest of each document.
    pub fn begin_partition(&mut self, ctids: usize) {
        assert!(
            self.pending_segment.is_none(),
            "a partition starts before its first document"
        );
        let settings = self.index.settings();
        let ctid_ascending = IndexSortByField {
            field: CTID_FIELD_NAME.to_string(),
            order: Order::Asc,
        };
        let field = VectorRowsWriter::field_for(&self.index).filter(|_| {
            settings.sort_by_field.as_ref() == Some(&ctid_ascending)
                && ctids >= settings.vector_clustering_threshold()
        });
        let build = self.build.as_mut().expect("writer must be an index build");
        build.streamed = field.map(|field| StreamedPartition {
            field,
            target: None,
            next_doc: 0,
            last_ctid: None,
        });
    }

    /// Makes `metas`, staged by this build, into one final segment of the index: copied when it is a
    /// single segment that needs no clustering, merged otherwise. `None` when `metas` is empty.
    ///
    /// A merge reports each of its phases to `progress` before it begins, on this thread; a copy
    /// reports none.
    pub fn persist_build_segments(
        &mut self,
        metas: &[SegmentMeta],
        progress: &mut dyn FnMut(MergePhase<'_>),
    ) -> Result<Option<BuiltSegment>> {
        if metas.is_empty() {
            return Ok(None);
        }
        pgrx::check_for_interrupts();
        let streamed = self
            .build
            .as_mut()
            .expect("writer must be an index build")
            .streamed
            .take();
        let build = self.build.as_ref().expect("writer must be an index build");
        if let Some(disk_guard) = &self.disk_guard {
            // A streamed partition's rows are in the index relation already.
            disk_guard.check_written(streamed.as_ref().map_or(0, |s| s.bytes_written()))?;
        }
        let (segment, vector) = if let Some(StreamedPartition {
            target: Some((target, rows)),
            next_doc,
            ..
        }) = streamed
        {
            // The rows are in the target in insertion order, one document id per insert: the
            // staged segments must hold exactly those documents. The merge checks that they stack.
            let staged_docs: u64 = metas.iter().map(|meta| u64::from(meta.max_doc())).sum();
            anyhow::ensure!(
                staged_docs == u64::from(next_doc),
                "internal error: {staged_docs} staged documents for {next_doc} documents with \
                 streamed vector rows"
            );
            let segments: Vec<_> = metas
                .iter()
                .map(|meta| build.index.segment(meta.clone()))
                .collect();
            let directory = self.index.directory().clone();
            let merger = IndexMerger::open(
                self.index.schema(),
                self.index.settings().clone(),
                &segments,
                Box::new(move || directory.wants_cancel()),
                true,
            )?;
            let num_docs = merger.write_with_progress(&target, Some(rows), progress)?;
            let segment = target.with_max_doc(num_docs);
            self.write_query_plugins(&segment, Some(progress))?;
            (segment, merger.take_vector_build_report())
        } else if let [meta] = metas
            && (!self.schema.has_vector_field()
                || (meta.num_docs() as usize) < self.index.settings().vector_clustering_threshold())
            && !self.segment_needs_query_structures_merge(meta)
        {
            let paths = build.directory.segment_files([meta.id()]);
            anyhow::ensure!(
                !paths.is_empty(),
                "build segment {} has no files",
                meta.id()
            );
            for path in paths {
                let source = build.index.directory().open_read(&path)?;
                let mut target = self.index.directory().open_write(&path)?;
                for chunk in source.stream_file_chunks() {
                    pgrx::check_for_interrupts();
                    target.write_all(&chunk?)?;
                }
                target.terminate()?;
            }
            let segment = self.index.segment(meta.clone());
            self.write_query_plugins(&segment, None)?;
            (segment, None)
        } else {
            let segments: Vec<_> = metas
                .iter()
                .map(|meta| build.index.segment(meta.clone()))
                .collect();
            let directory = self.index.directory().clone();
            let merger = IndexMerger::open(
                self.index.schema(),
                self.index.settings().clone(),
                &segments,
                Box::new(move || directory.wants_cancel()),
                true,
            )?;
            let target = self.index.new_segment();
            let num_docs = merger.write_with_progress(&target, None, progress)?;
            let segment = target.with_max_doc(num_docs);
            self.write_query_plugins(&segment, Some(progress))?;
            (segment, merger.take_vector_build_report())
        };
        let meta = self.commit_segment(segment)?;
        let build = self.build.as_ref().unwrap();
        for path in build
            .directory
            .segment_files(metas.iter().map(SegmentMeta::id))
        {
            build.directory.delete(&path)?;
        }
        // SAFETY: the lookup only reads the entry just committed; its size goes to the build's
        // report and no write to the list depends on it.
        let bytes = unsafe {
            MetaPage::open(&self.indexrel)
                .segment_metas()
                .lookup(|entry| entry.segment_id() == meta.id())?
                .byte_size()
        };
        Ok(Some(BuiltSegment {
            meta,
            bytes,
            vector,
        }))
    }

    /// The final segment a streamed partition is filling, from its first row on.
    pub fn build_target(&self) -> Option<SegmentId> {
        let (target, _) = self.build.as_ref()?.streamed.as_ref()?.target.as_ref()?;
        Some(target.id())
    }

    /// Attach separate guards for temporary staging and final writes to the index tablespace.
    pub fn with_disk_guard(mut self, disk_guard: Option<DiskSpaceGuard>) -> Self {
        if let Some(build) = self.build.as_mut() {
            build.disk_guard = disk_guard.clone();
        }
        self.disk_guard = disk_guard;
        self
    }

    pub fn update_build_estimate(
        &mut self,
        remaining_docs: usize,
        docs_per_final_segment: usize,
    ) -> Result<Option<u64>> {
        let build = self.build.as_mut().expect("writer must be an index build");
        let Some(guard) = &mut build.disk_guard else {
            return Ok(None);
        };
        let (Some(bytes), Some(docs)) = (guard.segment_bytes, build.sampled_docs) else {
            return Ok(None);
        };
        let docs = docs.max(1) as usize;
        guard.set_remaining_segments(remaining_docs.div_ceil(docs));
        guard.check_available(
            build.directory.available_disk_bytes(),
            "temporary tablespace",
        )?;
        // The final segment holds what the sampled documents staged and what they streamed.
        let final_bytes = ((bytes as u128 + build.sampled_streamed_bytes as u128)
            * docs_per_final_segment as u128)
            .div_ceil(docs as u128)
            .min(u64::MAX as u128) as u64;
        let streamed_bytes = build
            .streamed
            .as_ref()
            .map_or(0, StreamedPartition::bytes_written);
        if let Some(guard) = &mut self.disk_guard {
            guard.set_segment_bytes(final_bytes);
            guard.check_written(streamed_bytes)?;
        }
        Ok(Some(final_bytes))
    }

    pub fn set_segment_byte_size(&mut self, bytes: u64) {
        if let Some(disk_guard) = self.disk_guard.as_mut() {
            disk_guard.set_segment_bytes(bytes);
        }
    }

    pub fn set_remaining_segments(&mut self, remaining: usize) {
        if let Some(disk_guard) = self.disk_guard.as_mut() {
            disk_guard.set_remaining_segments(remaining);
        }
    }

    /// The logical box a partitioned build assigned to the rows this writer receives from here
    /// on. Each segment it creates from now on records the box in its `.stats` component; a
    /// segment already open keeps the box it started with, so callers set it between segments.
    pub fn set_logical_bounds(&mut self, bounds: Option<Arc<LogicalBoundsByField>>) {
        debug_assert!(
            self.pending_segment.is_none(),
            "logical bounds must be set before a segment receives documents"
        );
        self.logical_bounds = bounds;
    }

    pub fn set_vector_partition(&mut self, partition: Option<Arc<VectorPartition<f32>>>) {
        assert!(
            self.pending_segment.is_none(),
            "partition must be set before writing rows"
        );
        self.vector_partition = partition;
    }

    pub fn open(
        index_relation: &PgSearchRelation,
        config: IndexWriterConfig,
        worker_number: i32,
    ) -> Result<Self> {
        Self::with_mvcc(
            index_relation,
            MvccSatisfies::Snapshot,
            config,
            worker_number,
        )
    }

    pub fn with_mvcc(
        index_relation: &PgSearchRelation,
        mvcc_satisfies: MvccSatisfies,
        config: IndexWriterConfig,
        worker_number: i32,
    ) -> Result<Self> {
        let schema = index_relation.schema()?;

        if unsafe { pg_sys::message_level_is_interesting(pg_sys::DEBUG1 as _) } {
            pgrx::debug1!(
                "writer {}: opening index writer with config: {:?}, satisfies: {:?}",
                worker_number,
                config,
                mvcc_satisfies
            );
        }

        let directory = mvcc_satisfies.directory(index_relation);
        let mut index = crate::index::open_index(directory)?;
        stats::register(&mut index);
        ctid_map::register(&mut index);
        setup_tokenizers(index_relation, &mut index)?;
        let ctid_field = schema.ctid_field();

        Ok(Self {
            id: worker_number,
            indexrel: Clone::clone(index_relation),
            ctid_field,
            config,
            index,
            pending_segment: Default::default(),
            new_metas: Default::default(),
            schema,
            disk_guard: None,
            logical_bounds: None,
            vector_partition: None,
            build: None,
        })
    }

    /// Create a SerialIndexWriter for a single in-memory segment.
    ///
    /// NOTE: To guarantee a single segment, no memory limit is applied. The number of documents
    /// written to this instance must therefore be independently bounded by the caller.
    pub fn in_memory(
        index_relation: &PgSearchRelation,
        segment_id: SegmentId,
        directory: RamDirectory,
        worker_number: i32,
    ) -> Result<Self> {
        let schema = index_relation.schema()?;
        let index = index_relation.create_in_memory_index(directory)?;
        let ctid_field = schema.ctid_field();
        // We bound the input size instead: see the method doc.
        let memory_budget = NonZeroUsize::new(usize::MAX).unwrap();
        let config = IndexWriterConfig {
            memory_budget,
            max_docs_per_segment: None,
        };

        // Size the initial term table independently of the unlimited flush threshold.
        let initial_memory_budget = NonZeroUsize::new(1024 * 1024).unwrap();
        let pending_segment = Some(PendingSegment::with_id(
            &index,
            initial_memory_budget,
            segment_id,
        )?);

        Ok(Self {
            id: worker_number,
            indexrel: Clone::clone(index_relation),
            ctid_field,
            config,
            index,
            pending_segment,
            new_metas: Default::default(),
            schema,
            disk_guard: None,
            logical_bounds: None,
            vector_partition: None,
            build: None,
        })
    }

    pub fn schema(&self) -> &SearchIndexSchema {
        &self.schema
    }

    pub fn insert<OnFinalize: FnOnce()>(
        &mut self,
        mut document: TantivyDocument,
        ctid: u64,
        on_finalize: OnFinalize,
    ) -> Result<Option<SegmentMeta>> {
        if let Some(build) = self.build.as_mut()
            && let Some(streamed) = build.streamed.as_mut()
        {
            if streamed.target.is_none()
                && let Some(disk_guard) = &self.disk_guard
            {
                // The rows start to fill the index relation here, ahead of the partition's merge.
                disk_guard.check()?;
            }
            document = streamed.take_row(&self.index, document, ctid)?;
        }
        document.add_u64(self.ctid_field, ctid);

        if self.pending_segment.is_none() {
            self.pending_segment = Some(self.new_segment()?);
        }

        self.pending_segment
            .as_mut()
            .unwrap()
            .add_document(document)?;

        let pending_segment = self.pending_segment.as_ref().unwrap();
        let mem_usage = pending_segment.mem_usage();
        let max_doc = pending_segment.max_doc();

        if mem_usage >= self.config.memory_budget.into() {
            if unsafe { pg_sys::message_level_is_interesting(pg_sys::DEBUG1 as _) } {
                pgrx::debug1!(
                    "writer {}: finalizing segment {} with {} docs, mem_usage: {} (out of {}), has created {} segments so far",
                    self.id,
                    pending_segment.segment.id(),
                    max_doc,
                    mem_usage,
                    self.config.memory_budget.get(),
                    self.new_metas.len()
                );
            }
            return self.finalize_segment(on_finalize);
        }

        if let Some(max_docs_per_segment) = self.config.max_docs_per_segment
            && max_doc >= max_docs_per_segment as usize
        {
            if unsafe { pg_sys::message_level_is_interesting(pg_sys::DEBUG1 as _) } {
                pgrx::debug1!(
                    "writer {}: finalizing segment {} with {} docs, has created {} segments so far",
                    self.id,
                    pending_segment.segment.id(),
                    max_doc,
                    self.new_metas.len()
                );
            }
            return self.finalize_segment(on_finalize);
        }

        Ok(None)
    }

    pub fn commit(mut self) -> Result<Option<(SegmentMeta, PgSearchRelation)>> {
        assert!(
            self.build.is_none(),
            "build segments must be persisted explicitly"
        );
        self.finalize_segment(|| {})
            .map(|segment_meta| segment_meta.map(|segment_meta| (segment_meta, self.indexrel)))
    }

    fn new_segment(&mut self) -> Result<PendingSegment> {
        let index = self
            .build
            .as_ref()
            .map_or(&self.index, |build| &build.index);
        let mut pending = PendingSegment::new(index, self.config.memory_budget)?;
        pending.set_partition_metadata(self.logical_bounds.clone(), self.vector_partition.clone());
        Ok(pending)
    }

    pub fn finalize_nocommit(&mut self) -> Result<Option<SegmentMeta>> {
        if self.build.is_some() {
            return self.finalize_segment(|| {});
        }
        let Some(pending_segment) = self.pending_segment.take() else {
            // no docs were ever added
            return Ok(None);
        };

        Ok(Some(pending_segment.finalize()?.meta().clone()))
    }

    /// The `on_finalize` closure is called immediately before segment finalization (commit), and
    /// then, only if a segment was created.
    fn finalize_segment<OnFinalize: FnOnce()>(
        &mut self,
        on_finalize: OnFinalize,
    ) -> Result<Option<SegmentMeta>> {
        if unsafe { pg_sys::message_level_is_interesting(pg_sys::DEBUG1 as _) } {
            pgrx::debug1!("writer {}: finalizing segment", self.id);
        }
        if self.pending_segment.is_none() {
            // no docs were ever added
            return Ok(None);
        }

        if let Some(build) = &self.build {
            if let Some(guard) = &build.disk_guard {
                guard.check_available(
                    build.directory.available_disk_bytes(),
                    "temporary tablespace",
                )?;
            }
        } else if let Some(disk_guard) = &self.disk_guard {
            disk_guard.check()?;
        }

        let pending_segment = self.pending_segment.take().unwrap();

        on_finalize();
        let finalized_segment = pending_segment.finalize()?;
        if let Some(build) = self.build.as_mut() {
            if let Some(guard) = &mut build.disk_guard {
                if guard.segment_bytes.is_none() {
                    guard.set_segment_bytes(
                        build.directory.segment_byte_size(finalized_segment.id()),
                    );
                    build.sampled_docs = Some(finalized_segment.meta().max_doc());
                    build.sampled_streamed_bytes = build
                        .streamed
                        .as_ref()
                        .map_or(0, StreamedPartition::bytes_written);
                }
                guard.check_available(
                    build.directory.available_disk_bytes(),
                    "temporary tablespace",
                )?;
            }
            Ok(Some(finalized_segment.meta().clone()))
        } else {
            Ok(Some(self.commit_segment(finalized_segment)?))
        }
    }

    fn commit_segment(&mut self, finalized_segment: Segment) -> Result<SegmentMeta> {
        if unsafe { pg_sys::message_level_is_interesting(pg_sys::DEBUG1 as _) } {
            pgrx::debug1!(
                "writer {}: committing segment {}",
                self.id,
                finalized_segment.id()
            );
        }
        let previous_metas = self.new_metas.clone();
        let new_meta = finalized_segment.meta().clone();
        self.new_metas.push(new_meta.clone());
        self.save_metas(self.new_metas.clone(), previous_metas)?;
        Ok(new_meta)
    }

    fn save_metas(
        &mut self,
        new_metas: Vec<SegmentMeta>,
        previous_metas: Vec<SegmentMeta>,
    ) -> Result<()> {
        let current_metas = self.index.load_metas()?;
        let previous_index_meta = IndexMeta {
            segments: previous_metas,
            ..current_metas.clone()
        };
        let new_index_meta = IndexMeta {
            segments: new_metas,
            ..current_metas.clone()
        };
        self.index
            .directory()
            .save_metas(&new_index_meta, &previous_index_meta, &mut ())?;
        Ok(())
    }
}

pub struct SearchIndexMerger {
    merged_segment_ids: HashSet<SegmentId>,
    index: Index,
    directory: MVCCDirectory,
}

impl SearchIndexMerger {
    pub fn open(
        indexrel: &PgSearchRelation,
        mvcc_satisfies: MvccSatisfies,
    ) -> Result<SearchIndexMerger> {
        let directory = mvcc_satisfies.directory(indexrel);
        let mut index = crate::index::open_index(directory.clone())?;
        stats::register(&mut index);
        ctid_map::register(&mut index);
        Ok(Self {
            index,
            merged_segment_ids: Default::default(),
            directory,
        })
    }

    /// Identifies candidate segments that require rebuilding before their vectors can be merged.
    pub fn unsupported_vector_segments(
        &self,
        candidates: &HashMap<SegmentId, SegmentMetaEntry>,
    ) -> tantivy::Result<HashSet<SegmentId>> {
        let mut unsupported = HashSet::default();
        if !self
            .index
            .schema()
            .fields()
            .any(|(_, entry)| matches!(entry.field_type(), tantivy::schema::FieldType::Vector(_)))
        {
            return Ok(unsupported);
        }
        for segment in self.index.searchable_segments()? {
            if !candidates.contains_key(&segment.id()) || self.directory.is_mutable(&segment.id()) {
                continue;
            }
            match segment.validate_vector_format() {
                Ok(()) => {}
                Err(error) if needs_rebuild(&error) => {
                    unsupported.insert(segment.id());
                }
                Err(error) => return Err(error),
            }
        }
        Ok(unsupported)
    }

    pub fn all_entries(&self) -> HashMap<SegmentId, SegmentMetaEntry> {
        self.directory.all_entries()
    }

    pub fn searchable_segment_ids(&self) -> tantivy::Result<HashSet<SegmentId>> {
        Ok(self.index.searchable_segment_ids()?.into_iter().collect())
    }

    /// Only keep pins on the specified segments, releasing pins on all other segments.
    pub fn adjust_pins<'a>(
        mut self,
        segment_ids: impl Iterator<Item = &'a SegmentId>,
    ) -> tantivy::Result<impl Mergeable> {
        let keep = segment_ids.cloned().collect::<HashSet<_>>();
        let current = self.searchable_segment_ids()?;
        let remove = current.difference(&keep);

        for segment_id in remove {
            unsafe {
                // SAFETY:  we (SegmentIndexMerger) promise not to reference or otherwise
                // use the segments that we're no longer pinning
                self.directory.drop_pin(segment_id);
            }
        }
        Ok(self)
    }
}

pub trait Mergeable {
    /// Merge the specified [`SegmentId`]s together into a new segment.  This is a blocking,
    /// foreground operation.
    ///
    /// Once the segments are merged, we drop the pin held on each one which allows for subsequent
    /// merges to potentially use their previously-occupied space.
    ///
    /// Returns whether the input segments were replaced, even if no indexed rows remain.
    /// An ordinary merge returns false when entirely deferred inputs cannot be consolidated.
    ///
    /// It is your responsibility to ensure any necessary locking is handled externally
    ///
    /// # Panics
    ///
    /// Will panic if a segment_id has already been merged or if our internal tantivy communications
    /// channels fail for some reason.
    fn merge_segments(&mut self, segment_ids: &[SegmentId]) -> Result<bool> {
        self.merge_segments_with_progress(segment_ids, &mut |_| {})
    }

    /// Merge while reporting typed phases synchronously on the calling thread.
    fn merge_segments_with_progress(
        &mut self,
        segment_ids: &[SegmentId],
        progress: &mut dyn FnMut(MergePhase<'_>),
    ) -> Result<bool>;
}

impl Mergeable for SearchIndexMerger {
    fn merge_segments_with_progress(
        &mut self,
        segment_ids: &[SegmentId],
        progress: &mut dyn FnMut(MergePhase<'_>),
    ) -> Result<bool> {
        assert!(
            segment_ids
                .iter()
                .all(|segment_id| !self.merged_segment_ids.contains(segment_id)),
            "segment was already merged by this merger instance"
        );

        // Materialize mutable inputs to discover deferred CTIDs; immutable inputs are unchanged.
        for segment_id in segment_ids {
            self.directory.memory_directory(segment_id)?;
        }
        // Skip unchanged deferred inputs unless VACUUM can remove CTIDs or consolidation helps.
        if matches!(&*self.directory.mvcc_style, MvccSatisfies::Mergeable) {
            let mutable_segment_rows = self
                .directory
                .indexrel()
                .mutable_segment_rows()
                .map_or(DEFAULT_MUTABLE_SEGMENT_ROWS, |rows| rows.get());
            let entries = self.directory.all_entries.lock();
            let mut deferred_count = 0;
            let entirely_deferred = segment_ids.iter().all(|segment_id| {
                let Some(LoadedSegmentMetaEntry::Memory {
                    tantivy_meta,
                    directory,
                    ..
                }) = entries.get(segment_id)
                else {
                    return false;
                };
                let count = directory
                    .get()
                    .expect("mutable input was materialized")
                    .deferred_ctids
                    .len();
                deferred_count += count;
                count > 0
                    && count <= mutable_segment_rows
                    && count == tantivy_meta.num_docs() as usize
            });
            if entirely_deferred
                && deferred_count.div_ceil(mutable_segment_rows) >= segment_ids.len()
            {
                drop(entries);
                self.directory.drop_materialized(segment_ids);
                return Ok(false);
            }
        }

        let mut writer: IndexWriter = self.index.writer_with_options(
            IndexWriterOptions::builder()
                .memory_budget_per_thread(15 * 1024 * 1024)
                .num_merge_threads(0)
                .num_worker_threads(0)
                .build(),
        )?;
        // `writer.merge_foreground` polls `MVCCDirectory::wants_cancel()` and returns
        // `Err(TantivyError::Cancelled)` on interrupt rather than calling `check_for_interrupts()`.
        // We cannot call `check_for_interrupts()` here because `merge_index` in
        // `postgres/merge.rs` relies on `merge_segments` returning `Err` so it can remove its
        // `MergeEntry` before unwinding (see https://github.com/paradedb/paradedb/issues/6962).
        // The block writers underneath do check for interrupts; an entry orphaned by such an
        // ERROR is retired by `MergeEntry::is_live` once its xmin is no longer in progress.
        let new_segment = writer.merge_foreground_with_progress(segment_ids, true, progress)?;

        if let Some(new_segment) = new_segment.as_ref() {
            // Use the same cached Tantivy metas as the merger, including VACUUM's filtered counts.
            dst::observe!(|| {
                let mut sum_input_live: u64 = 0;
                let mut all_found = true;
                for segment_id in segment_ids {
                    match self.directory.segment_num_docs(segment_id) {
                        Some(num_docs) => sum_input_live += num_docs as u64,
                        None => {
                            all_found = false;
                            break;
                        }
                    }
                }
                let output_live = new_segment.max_doc() as u64;
                // [dst correctness] merge conserves live docs: output live == sum of input live docs
                dst::assert_always!(
                    !all_found || output_live == sum_input_live,
                    "pg_search: merge live-doc conservation (output == sum of inputs)",
                    &::serde_json::json!({
                        "all_inputs_found": all_found,
                        "input_segment_count": segment_ids.len(),
                        "sum_input_live_docs": sum_input_live,
                        "output_live_docs": output_live,
                    })
                );
            });
        }

        unsafe {
            // SAFETY:  The important thing here is that these segments are not used in any way
            // after their pins are dropped, and [`SearchIndexMerger`] ensures that
            self.directory.drop_pins(segment_ids)?;
            self.merged_segment_ids.extend(segment_ids.iter().cloned());
        }

        Ok(true)
    }
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use super::*;
    use crate::api::HashSet;
    use crate::postgres::rel::PgSearchRelation;
    use pgrx::prelude::*;
    use std::num::NonZeroUsize;

    fn get_relation_oid(with_vector: bool) -> pg_sys::Oid {
        Spi::run("SET client_min_messages = 'debug1';").unwrap();
        // Tests that create the same table wait for each other's transaction, so the table
        // name includes the backend pid.
        let table = format!("t_{}", unsafe { pg_sys::MyProcPid });
        if with_vector {
            Spi::run(&format!(
                "CREATE TABLE {table} (id SERIAL, data TEXT, embedding pdb.vector(3));"
            ))
            .unwrap();
            Spi::run(&format!(
                "INSERT INTO {table} (data, embedding) VALUES ('test', '[1,0,0]');"
            ))
            .unwrap();
            Spi::run(&format!(
                "CREATE INDEX {table}_idx ON {table} USING paradedb (id, data, embedding pdb.vector_l2_ops)"
            ))
            .unwrap();
        } else {
            Spi::run(&format!("CREATE TABLE {table} (id SERIAL, data TEXT);")).unwrap();
            Spi::run(&format!("INSERT INTO {table} (data) VALUES ('test');")).unwrap();
            Spi::run(&format!(
                "CREATE INDEX {table}_idx ON {table} USING paradedb (id, (data::pdb.simple))"
            ))
            .unwrap();
        }
        Spi::get_one::<pg_sys::Oid>(&format!(
            "SELECT oid FROM pg_class WHERE relname = '{table}_idx' AND relkind = 'i';"
        ))
        .expect("spi should succeed")
        .unwrap()
    }

    fn simulate_index_writer(
        config: IndexWriterConfig,
        relation_oid: pg_sys::Oid,
        num_docs: usize,
    ) -> HashSet<SegmentId> {
        let index_relation = PgSearchRelation::open(relation_oid);
        let mut writer =
            SerialIndexWriter::open(&index_relation, config, Default::default()).unwrap();
        let schema = writer.schema();
        let ctid_field = schema.ctid_field();
        let text_field = schema.search_field("data").unwrap().field();
        let vector_field = schema.search_field("embedding").map(|field| field.field());
        let mut segment_ids = HashSet::default();

        for i in 0..num_docs {
            let mut document = TantivyDocument::new();
            document.add_text(text_field, "Lorem ipsum dolor sit amet, consectetur adipiscing elit. Sed do eiusmod tempor incididunt ut labore et dolore magna aliqua. Ut enim ad minim veniam, quis nostrud exercitation ullamco laboris nisi ut aliquip ex ea commodo consequat. Duis aute irure dolor in reprehenderit in voluptate velit esse cillum dolore eu fugiat nulla pariatur. Excepteur sint occaecat cupidatat non proident, sunt in culpa qui officia deserunt mollit anim id est laborum. Curabitur pretium tincidunt lacus. Nulla gravida orci a odio. Nullam, turpis et commodo pharetra, est eros bibendum elit, nec luctus magna felis sollicitudin mauris. Integer in mauris eu nibh euismod gravida. Duis ac tellus et risus vulputate vehicula. Donec lobortis risus a elit. Etiam tempor.");
            document.add_u64(ctid_field, i as u64);
            if let Some(field) = vector_field {
                document.add_vector(field, &[1.0, 0.0, 0.0]);
            }
            if let Some(meta) = writer.insert(document, i as u64, || {}).unwrap() {
                segment_ids.insert(meta.id());
            }
        }

        segment_ids.extend(writer.commit().unwrap().iter().map(|(meta, _)| meta.id()));
        segment_ids
    }

    #[pg_test]
    #[should_panic(expected = "insufficient disk space to complete the index build")]
    fn test_build_disk_guard_fires_during_staging() {
        let indexrel = PgSearchRelation::open(get_relation_oid(false));
        let config = IndexWriterConfig {
            memory_budget: NonZeroUsize::new(15 * 1024 * 1024).unwrap(),
            max_docs_per_segment: None,
        };
        let mut writer = SerialIndexWriter::for_build(&indexrel, config, 0)
            .unwrap()
            .with_disk_guard(Some(DiskSpaceGuard::new(&indexrel)));
        writer
            .build
            .as_mut()
            .unwrap()
            .disk_guard
            .as_mut()
            .unwrap()
            .set_remaining_segments(usize::MAX);
        let field = writer.schema().search_field("data").unwrap().field();
        let mut doc = TantivyDocument::new();
        doc.add_text(field, "staged");
        assert!(writer.insert(doc, 1, || {}).unwrap().is_none());
        writer.finalize_nocommit().unwrap();
        panic!("staging guard did not fire before final promotion");
    }

    #[pg_test]
    fn test_build_segments_stay_temporary_until_persisted() {
        let indexrel = PgSearchRelation::open(get_relation_oid(false));
        let blocks_before = unsafe {
            pg_sys::RelationGetNumberOfBlocksInFork(indexrel.as_ptr(), indexrel.fork_number())
        };
        let config = IndexWriterConfig {
            memory_budget: NonZeroUsize::new(15 * 1024 * 1024).unwrap(),
            max_docs_per_segment: Some(2),
        };
        let mut writer = SerialIndexWriter::for_build(&indexrel, config.clone(), 0)
            .unwrap()
            .with_disk_guard(Some(DiskSpaceGuard::new(&indexrel)));
        let field = writer.schema().search_field("data").unwrap().field();
        let mut metas = Vec::new();
        for ctid in 1..=5 {
            let mut doc = TantivyDocument::new();
            doc.add_text(field, "staged");
            if let Some(meta) = writer.insert(doc, ctid, || {}).unwrap() {
                metas.push(meta);
            }
        }
        metas.extend(writer.finalize_nocommit().unwrap());
        assert_eq!(metas.len(), 3);
        writer.set_remaining_segments(1);
        let final_bytes = writer.update_build_estimate(0, 5).unwrap().unwrap();
        let build = writer.build.as_ref().unwrap();
        let staged_bytes = build.disk_guard.as_ref().unwrap().segment_bytes.unwrap();
        assert_eq!(build.sampled_docs, Some(2));
        assert_eq!(final_bytes, (staged_bytes * 5).div_ceil(2));
        assert_eq!(
            writer.disk_guard.as_ref().unwrap().segment_bytes,
            Some(final_bytes)
        );
        assert_eq!(
            unsafe {
                pg_sys::RelationGetNumberOfBlocksInFork(indexrel.as_ptr(), indexrel.fork_number())
            },
            blocks_before,
            "scratch segments must not allocate relation blocks"
        );
        let before = SerialIndexWriter::open(&indexrel, config.clone(), 0).unwrap();
        assert_eq!(before.index.searchable_segment_metas().unwrap().len(), 1);
        drop(before);

        let mut phases = Vec::new();
        let merged = writer
            .persist_build_segments(&metas[..2], &mut |phase| phases.push(format!("{phase:?}")))
            .unwrap()
            .unwrap();
        assert_eq!(merged.meta.num_docs(), 4);
        assert_eq!(phases.first().map(String::as_str), Some("DocIdMapping"));
        assert!(phases.iter().any(|phase| phase == "Vectors"), "{phases:?}");
        phases.clear();
        let promoted = writer
            .persist_build_segments(&metas[2..], &mut |phase| phases.push(format!("{phase:?}")))
            .unwrap()
            .unwrap();
        assert_eq!(promoted.meta.id(), metas[2].id());
        assert!(
            phases.is_empty(),
            "a copied segment runs no merge: {phases:?}"
        );
        assert!(
            writer
                .build
                .as_ref()
                .unwrap()
                .directory
                .list_managed_files()
                .unwrap()
                .is_empty()
        );
        drop(writer);

        let persisted = SerialIndexWriter::open(&indexrel, config, 0).unwrap();
        assert_eq!(persisted.index.searchable_segment_metas().unwrap().len(), 3);
        let reader: tantivy::IndexReader = persisted
            .index
            .reader_builder()
            .reload_policy(tantivy::ReloadPolicy::Manual)
            .try_into()
            .unwrap();
        let query = tantivy::query::TermQuery::new(
            tantivy::Term::from_field_text(field, "staged"),
            tantivy::schema::IndexRecordOption::Basic,
        );
        assert_eq!(
            reader
                .searcher()
                .search(&query, &tantivy::collector::Count)
                .unwrap(),
            5
        );
    }

    /// A partition that streams its vector rows refuses a document whose ctid does not ascend,
    /// and takes the next ascending one.
    #[pg_test]
    fn test_streamed_partition_refuses_unordered_ctid() {
        Spi::run(
            r#"
            CREATE EXTENSION IF NOT EXISTS vector;
            SET paradedb.vector_clustering_threshold = 50;
            CREATE TABLE streamed_order (id BIGINT, emb vector(64));
            CREATE INDEX streamed_order_idx ON streamed_order USING paradedb
                (id, emb vector_cosine_ops);
            "#,
        )
        .unwrap();
        let oid = Spi::get_one::<pg_sys::Oid>("SELECT 'streamed_order_idx'::regclass::oid")
            .unwrap()
            .unwrap();
        let indexrel = PgSearchRelation::open(oid);
        let config = IndexWriterConfig::new(NonZeroUsize::new(64 << 20).unwrap());
        let mut writer = SerialIndexWriter::for_build(&indexrel, config, 0).unwrap();
        let emb = writer.schema().search_field("emb").unwrap().field();
        let document = || {
            let mut document = TantivyDocument::new();
            document.add_vector(emb, &[0.25f32; 64]);
            document
        };
        let ctid = |block: u64, offset: u64| (block << 16) | offset;

        writer.begin_partition(50);
        assert!(writer.build.as_ref().unwrap().streamed.is_some());
        assert!(
            writer
                .insert(document(), ctid(1, 2), || {})
                .unwrap()
                .is_none()
        );
        for (refused, name) in [(ctid(1, 2), "(1,2)"), (ctid(0, 7), "(0,7)")] {
            let error = writer
                .insert(document(), refused, || {})
                .unwrap_err()
                .to_string();
            assert!(
                error.contains(&format!("received ctid {name} after ctid (1,2)")),
                "{error}"
            );
        }
        assert!(
            writer
                .insert(document(), ctid(1, 3), || {})
                .unwrap()
                .is_none()
        );
        let streamed = writer.build.as_ref().unwrap().streamed.as_ref().unwrap();
        assert_eq!(streamed.next_doc, 2);
    }

    #[pg_test]
    fn test_staged_and_compacted_segments_defer_query_structures() {
        use crate::index::stats::SegmentStats;
        use crate::postgres::storage::block::VECTOR_CENTROIDS_EXT;
        use std::collections::BTreeMap;
        use tantivy::index::SegmentComponent;
        use tantivy::postings::Postings;
        use tantivy::schema::OwnedValue;

        Spi::run(
            r#"
            SET paradedb.vector_clustering_threshold = 4;
            CREATE TABLE defer_query_structs (
                id BIGINT,
                data TEXT,
                meta JSONB,
                emb pdb.vector(3)
            );
            CREATE INDEX defer_query_structs_idx ON defer_query_structs USING paradedb
                (id, (data::pdb.simple('pnorms=true', 'bitmap_postings=true')), meta, emb pdb.vector_l2_ops);
            "#,
        )
        .unwrap();
        let oid = Spi::get_one::<pg_sys::Oid>("SELECT 'defer_query_structs_idx'::regclass::oid")
            .unwrap()
            .unwrap();
        let indexrel = PgSearchRelation::open(oid);
        let config = IndexWriterConfig {
            memory_budget: NonZeroUsize::new(15 * 1024 * 1024).unwrap(),
            max_docs_per_segment: Some(150),
        };
        let mut writer = SerialIndexWriter::for_build(&indexrel, config.clone(), 0).unwrap();
        let id_field = writer.schema().search_field("id").unwrap().field();
        let data_field = writer.schema().search_field("data").unwrap().field();
        let meta_field = writer.schema().search_field("meta").unwrap().field();
        let emb_field = writer.schema().search_field("emb").unwrap().field();

        let forbidden_staging_exts = [
            STATS_EXT,
            CTID_MAP_EXT,
            "pnorm",
            "bmap",
            VECTOR_CENTROIDS_EXT,
        ];
        let assert_no_query_components = |paths: &[std::path::PathBuf], label: &str| {
            assert!(!paths.is_empty(), "{label}: expected staged files");
            for path in paths {
                let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
                assert!(
                    !forbidden_staging_exts.contains(&ext),
                    "{label}: unexpected deferred component {path:?}"
                );
            }
        };

        let mut metas = Vec::new();
        for i in 1..=450u64 {
            let mut doc = TantivyDocument::new();
            doc.add_i64(id_field, i as i64);
            let text = if i % 2 == 0 {
                "alpha common"
            } else {
                "beta common"
            };
            doc.add_text(data_field, text);
            let mut obj = BTreeMap::new();
            obj.insert(
                "tag".to_string(),
                OwnedValue::Str(if i % 2 == 0 { "alpha" } else { "beta" }.to_string()),
            );
            doc.add_object(meta_field, obj);
            doc.add_vector(emb_field, &[i as f32, (i % 13) as f32, 1.0]);
            if let Some(meta) = writer.insert(doc, i, || {}).unwrap() {
                metas.push(meta);
            }
        }
        metas.extend(writer.finalize_nocommit().unwrap());
        assert_eq!(metas.len(), 3);

        let staged_paths = writer
            .build
            .as_ref()
            .unwrap()
            .directory
            .segment_files(metas.iter().map(SegmentMeta::id));
        assert_no_query_components(&staged_paths, "staged");

        let compacted = writer
            .compact_staged_segments(&metas[..2], &mut |_| {})
            .unwrap();
        assert_eq!(compacted.num_docs(), 300);
        let build_dir = &writer.build.as_ref().unwrap().directory;
        assert!(
            build_dir
                .segment_files([metas[0].id(), metas[1].id()])
                .is_empty(),
            "compaction must delete input temp files"
        );
        let compacted_paths = build_dir.segment_files([compacted.id()]);
        assert_no_query_components(&compacted_paths, "compacted");

        let mut phases = Vec::new();
        let built = writer
            .persist_build_segments(&[compacted, metas[2].clone()], &mut |phase| {
                phases.push(format!("{phase:?}"))
            })
            .unwrap()
            .unwrap();
        assert_eq!(built.meta.num_docs(), 450);
        assert!(
            built.vector.is_some(),
            "final persist above threshold must run IVF clustering"
        );
        assert!(
            phases.iter().any(|p| p == "Custom([\"stats\"])"),
            "expected stats phase in {phases:?}"
        );
        assert!(
            phases.iter().any(|p| p == "Custom([\"ctid_map\"])"),
            "expected ctid_map phase in {phases:?}"
        );
        assert!(
            writer
                .build
                .as_ref()
                .unwrap()
                .directory
                .list_managed_files()
                .unwrap()
                .is_empty()
        );
        drop(writer);

        let persisted = SerialIndexWriter::open(&indexrel, config, 0).unwrap();
        let segment = persisted
            .index
            .searchable_segments()
            .unwrap()
            .into_iter()
            .find(|seg| seg.id() == built.meta.id())
            .expect("persisted segment must be searchable");
        assert!(
            SegmentStats::of_segment(&segment).unwrap().is_some(),
            "final segment must have .stats"
        );
        assert!(
            segment.open_read(ctid_map::component()).is_ok(),
            "final segment must have .ctid_map"
        );
        assert!(
            segment.open_read(SegmentComponent::PostingNorms).is_ok(),
            "final segment must have .pnorm"
        );
        assert!(
            segment.open_read(SegmentComponent::PostingBitmaps).is_ok(),
            "final segment must have .bmap"
        );
        assert!(
            segment
                .open_read(SegmentComponent::Custom(VECTOR_CENTROIDS_EXT.to_string()))
                .is_ok(),
            "final segment must have .centroids"
        );
        let reader = tantivy::SegmentReader::open(&segment).unwrap();
        let inverted = reader.inverted_index(data_field).unwrap();
        let term = tantivy::Term::from_field_text(data_field, "alpha");
        let term_info = inverted.get_term_info(&term).unwrap().unwrap();
        assert!(
            term_info.bitmap_offset.is_some(),
            "eligible term must have bitmap postings after persist"
        );
        let postings = inverted
            .read_postings(&term, tantivy::schema::IndexRecordOption::WithFreqs)
            .unwrap()
            .unwrap();
        assert!(
            postings.fieldnorm_id().is_some(),
            "pnorms field must carry posting norms after persist"
        );
    }

    #[pg_test]
    fn test_index_writer_mem_budget() {
        let relation_oid = get_relation_oid(false);
        let config = IndexWriterConfig {
            memory_budget: NonZeroUsize::new(15 * 1024 * 1024).unwrap(),
            max_docs_per_segment: None,
        };
        let segment_ids = simulate_index_writer(config, relation_oid, 8);
        assert_eq!(segment_ids.len(), 1);

        let config = IndexWriterConfig {
            memory_budget: NonZeroUsize::new(15 * 1024 * 1024).unwrap(),
            max_docs_per_segment: None,
        };
        let segment_ids = simulate_index_writer(config, relation_oid, 75000);
        assert_eq!(segment_ids.len(), 5);
    }

    #[pg_test]
    fn test_index_writer_max_docs_per_segment() {
        let relation_oid = get_relation_oid(true);
        let config = IndexWriterConfig {
            memory_budget: NonZeroUsize::new(15 * 1024 * 1024).unwrap(),
            max_docs_per_segment: Some(5000),
        };
        let segment_ids = simulate_index_writer(config, relation_oid, 25000);
        assert_eq!(segment_ids.len(), 5);
    }

    #[pg_test]
    fn test_index_writer_vectors_use_memory_budget() {
        let relation_oid = get_relation_oid(true);
        let config = IndexWriterConfig::new(NonZeroUsize::new(15 * 1024 * 1024).unwrap());
        let segment_ids = simulate_index_writer(config, relation_oid, 25000);
        assert_eq!(segment_ids.len(), 2);
    }

    #[pg_test]
    fn test_merge_drops_mutable_ramdirs_between_batches() {
        Spi::run(
            r#"
            CREATE TABLE drop_ramdir (id BIGINT, body TEXT);
            CREATE INDEX drop_ramdir_idx ON drop_ramdir USING paradedb (id, body)
                WITH (mutable_segment_rows = 5, layer_sizes = '0', background_layer_sizes = '0');
            "#,
        )
        .unwrap();
        for batch in 0..4 {
            Spi::run(&format!(
                "INSERT INTO drop_ramdir SELECT g, 'doc ' || g FROM generate_series({}, {}) g;",
                batch * 5 + 1,
                (batch + 1) * 5
            ))
            .unwrap();
        }
        let oid = Spi::get_one::<pg_sys::Oid>("SELECT 'drop_ramdir_idx'::regclass::oid")
            .unwrap()
            .unwrap();
        let indexrel = PgSearchRelation::open(oid);
        let mutable_ids: Vec<_> = unsafe { MetaPage::open(&indexrel).segment_metas().list(None) }
            .into_iter()
            .filter(|entry| entry.is_mutable() && !entry.is_deleted())
            .map(|entry| entry.segment_id())
            .collect();
        assert_eq!(mutable_ids.len(), 2);

        let mut merger = SearchIndexMerger::open(&indexrel, MvccSatisfies::Mergeable).unwrap();
        assert!(merger.merge_segments(&mutable_ids[..1]).unwrap());

        assert_ne!(
            merger
                .directory
                .mutable_segment_materialized(&mutable_ids[0]),
            Some(true),
            "merged mutable segment {} must not retain its RamDirectory after batch 1",
            mutable_ids[0]
        );
        assert_eq!(
            merger
                .directory
                .cached_reader_count_for_segment(&mutable_ids[0]),
            0,
            "merged mutable segment {} must evict cached readers after batch 1",
            mutable_ids[0]
        );
        assert_eq!(
            merger
                .directory
                .mutable_segment_materialized(&mutable_ids[1]),
            Some(false),
            "pending mutable segment {} must not be materialized before batch 2",
            mutable_ids[1]
        );

        assert!(merger.merge_segments(&mutable_ids[1..]).unwrap());
        drop(merger);
        drop(indexrel);

        assert_eq!(
            Spi::get_one::<i64>("SELECT count(*) FROM drop_ramdir WHERE id @@@ pdb.all();")
                .unwrap(),
            Some(20)
        );
        assert_eq!(
            Spi::get_one::<bool>(
                "SELECT bool_and(passed) FROM pdb.verify_index('drop_ramdir_idx', heapallindexed => true);"
            )
            .unwrap(),
            Some(true)
        );
    }
}
