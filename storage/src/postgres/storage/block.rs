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
#![allow(clippy::missing_safety_doc, unsafe_op_in_unsafe_fn)]

use common::dst;
use std::fmt::{Debug, Formatter};
use std::hash::Hash;
use std::mem::{offset_of, size_of};
use std::path::{Path, PathBuf};
use std::slice::from_raw_parts;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use crate::api::HashSet;
use crate::postgres::PgSearchRelation;
use crate::postgres::storage::buffer::{Buffer, BufferManager, BufferMut, Item};
use crate::postgres::storage::fsm::FreeSpaceManager;
use crate::postgres::storage::{LinkedBytesList, LinkedItemList};

use pgrx::*;
use serde::{Deserialize, Serialize};
use tantivy::Opstamp;
use tantivy::index::{SegmentComponent, SegmentId};

/// Extensions of tantivy's per-segment vector files. These mirror tantivy's
/// (`pub(crate)`) `vector::storage::header::{VEC_EXT, CENTROIDS_EXT}`: `.vec`
/// is written for every segment with a vector field (both storage layouts),
/// `.centroids` only for IVF (clustered) segments.
pub const VECTOR_VEC_EXT: &str = "vec";
pub const VECTOR_CENTROIDS_EXT: &str = "centroids";
/// Extension of the per-segment statistics component, see `crate::index::stats`.
pub const STATS_EXT: &str = "stats";
pub const CTID_MAP_EXT: &str = "ctid_map";
pub const XMIN_EXT: &str = "xmin";

// ---------------------------------------------------------
// BM25 page special data
// ---------------------------------------------------------

// Struct for all page's LP_SPECIAL data
#[derive(Clone, Debug)]
pub struct BM25PageSpecialData {
    pub next_blockno: pg_sys::BlockNumber,
    pub xmax: pg_sys::TransactionId,
}

// ---------------------------------------------------------
// Linked lists
// ---------------------------------------------------------

/// Struct held in the first buffer of every linked list's content area
#[derive(Copy, Clone)]
#[repr(C, packed)]
pub struct LinkedListData {
    /// Indicates the first BlockNumber of the linked list.
    pub start_blockno: pg_sys::BlockNumber,

    /// Indicates the last BlockNumber of the linked list.
    pub last_blockno: pg_sys::BlockNumber,

    /// This once tracked the number of blocks in the linked list, but now it's just dead space
    #[doc(hidden)]
    _dead_space: u32,

    /// Indicates where the BlockList for this linked list starts;
    pub blocklist_start: pg_sys::BlockNumber,
}

impl Debug for LinkedListData {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinkedListData")
            .field("start_blockno", &{ self.start_blockno })
            .field("last_blockno", &{ self.last_blockno })
            .field("blocklist_start", &{ self.blocklist_start })
            .finish()
    }
}

/// Every linked list must implement this trait
pub trait LinkedList {
    fn get_header_blockno(&self) -> pg_sys::BlockNumber;

    fn bman(&self) -> &BufferManager;

    fn bman_mut(&mut self) -> &mut BufferManager;

    ///
    /// Get the start blockno of the LinkedList, and return a Buffer for the header block of
    /// the list, which must be held until the start blockno is actually dereferenced.
    ///
    fn get_start_blockno(&self) -> (pg_sys::BlockNumber, Buffer) {
        let buffer = self.bman().get_buffer(self.get_header_blockno());
        let metadata = buffer.page().contents::<LinkedListData>();
        let start_blockno = metadata.start_blockno;
        assert!(start_blockno != 0);
        assert!(start_blockno != pg_sys::InvalidBlockNumber);
        (start_blockno, buffer)
    }

    ///
    /// See `get_start_blockno`.
    ///
    fn get_start_blockno_mut(&mut self) -> (pg_sys::BlockNumber, BufferMut) {
        let header_blockno = self.get_header_blockno();
        let buffer = self.bman_mut().get_buffer_mut(header_blockno);
        let metadata = buffer.page().contents::<LinkedListData>();
        let start_blockno = metadata.start_blockno;
        assert!(start_blockno != 0);
        assert!(start_blockno != pg_sys::InvalidBlockNumber);
        (start_blockno, buffer)
    }

    fn get_last_blockno(&self) -> pg_sys::BlockNumber {
        // TODO: If concurrency is a concern for "append" cases, then we'd want to iterate from the
        // hand-over-hand from the head to the tail rather than jumping immediately to the tail.
        let buffer = self.bman().get_buffer(self.get_header_blockno());
        let metadata = buffer.page().contents::<LinkedListData>();
        let last_blockno = metadata.last_blockno;
        assert!(last_blockno != 0);
        assert!(last_blockno != pg_sys::InvalidBlockNumber);
        last_blockno
    }

    fn block_for_ord(&self, ord: usize) -> Option<pg_sys::BlockNumber>;

    ///
    /// Note: It is not safe to begin iteration of the list using this method, as the buffer for
    /// the metadata is released when it returns. Use `get_start_blockno` to begin iteration.
    fn get_linked_list_data(&self) -> LinkedListData {
        self.bman()
            .get_buffer(self.get_header_blockno())
            .page()
            .contents::<LinkedListData>()
    }
}

// ---------------------------------------------------------
// Linked list entry structs
// ---------------------------------------------------------

#[derive(Copy, Clone, Debug, Serialize, Deserialize)]
pub enum MutableSegmentEntry {
    Add(u64),
    // Read compatibility with mutable logs written before VACUUM flushed them.
    Remove(u64),
}

impl From<MutableSegmentEntry> for PgItem {
    fn from(val: MutableSegmentEntry) -> Self {
        let mut buf = pgrx::StringInfo::new();
        let len = bincode::serde::encode_into_std_write(val, &mut buf, bincode::config::legacy())
            .expect("expected to serialize valid MutableSegmentEntry");
        PgItem(buf.into_char_ptr() as Item, len as pg_sys::Size)
    }
}

impl From<PgItem> for MutableSegmentEntry {
    fn from(pg_item: PgItem) -> Self {
        let PgItem(item, size) = pg_item;
        let (decoded, _) = bincode::serde::decode_from_slice(
            unsafe { from_raw_parts(item as *const u8, size) },
            bincode::config::legacy(),
        )
        .expect("expected to deserialize valid MutableSegmentEntry");
        decoded
    }
}

/// Prior to <https://github.com/paradedb/paradedb/pull/2487>, the field storing this tag contained
/// either A. FrozenTransactionId, or B. GetCurrentTransactionId(). After #2487 and before #3203,
/// the field contained `InvalidTransactionId`. We treat all such tags as representing an
/// `Immutable` segment in `impl From<u32> for Self`.
///
/// New tags added here must therefore _not_ be valid transaction ids. At some point in the future,
/// if we decide to drop compatibility with indexes created before #2487, then we could begin to
/// use valid transaction ids as tags.
#[repr(u32)]
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(from = "u32", into = "u32")]
enum SegmentMetaEntryTag {
    /// Tag for a mutable segment (reserved due to `BootstrapTransactionId`).
    Mutable = 1,
    /// Tag for an immutable segment (reserved due to `FrozenTransactionId`).
    Immutable = 2,
}

impl From<u32> for SegmentMetaEntryTag {
    fn from(value: u32) -> Self {
        // See the `SegmentMetaEntryTag` docs.
        let txnid_value: pg_sys::TransactionId = value.into();
        if value == SegmentMetaEntryTag::Immutable as u32
            || txnid_value == pg_sys::InvalidTransactionId
            || txnid_value >= pg_sys::FirstNormalTransactionId
        {
            SegmentMetaEntryTag::Immutable
        } else if value == SegmentMetaEntryTag::Mutable as u32 {
            SegmentMetaEntryTag::Mutable
        } else {
            panic!("Expected a SegmentMetaEntryTag, got: {value}");
        }
    }
}

impl From<SegmentMetaEntryTag> for u32 {
    fn from(value: SegmentMetaEntryTag) -> Self {
        value as u32
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Serialize, Deserialize)]
struct SegmentMetaEntryHeader {
    segment_id: SegmentId,
    max_doc: u32,

    /// Previously known as `xmin` and `_unused`: now used to store a tag which differentiates the
    /// type of SegmentMetaEntry this is. See the method doc.
    tag: SegmentMetaEntryTag,

    /// If set to [`pg_sys::FrozenTransactionId`] then this entry has been deleted via a Tantivy merge
    /// and a) is no longer visible to any transaction and b) is subject to being garbage collected
    xmax: pg_sys::TransactionId,
}

/// Metadata for tracking where to find a file
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct FileEntry {
    pub starting_block: pg_sys::BlockNumber,
    pub total_bytes: usize,
}

/// Metadata for tracking where to find a ".del" file
#[derive(Copy, Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DeleteEntry {
    pub file_entry: FileEntry,
    pub num_deleted_docs: u32,
}

/// The captured state of a mutable segment's add/remove log, identified by
/// `(max_doc, num_deleted_docs)`.
///
/// A mutable segment is materialized from the heap on open, from the prefix of its
/// add/remove log bounded by these two counts, so two opens agree on the segment's `DocId`
/// space only if they use the same pair. Distinct from [`SegmentMetaEntry::mutable_snapshot`],
/// which returns the ctid set a bound selects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct MutableSegmentVersion {
    pub max_doc: u32,
    pub num_deleted_docs: u32,
}

impl MutableSegmentVersion {
    /// Docs the materialized segment exposes: Adds minus Removes.
    pub fn live_docs(self) -> u32 {
        self.max_doc - self.num_deleted_docs
    }
}

/// The half-open `[start, end)` interval of an append-only mutable segment's log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MutableChunkBounds {
    pub start: u32,
    pub end: u32,
}

impl MutableChunkBounds {
    pub fn num_docs(self) -> u32 {
        self.end - self.start
    }

    /// Reversibly map a source UUID to a chunk UUID outside the UUIDv4 namespace.
    pub fn map_segment_id(self, id: SegmentId) -> SegmentId {
        if self.start == 0 {
            return id;
        }
        let mut bytes = *id.uuid_bytes();
        bytes[6] ^= 0x80;
        for (byte, offset) in bytes[..4].iter_mut().zip(self.start.to_be_bytes()) {
            *byte ^= offset;
        }
        SegmentId::from_bytes(bytes)
    }
}

#[derive(Copy, Clone, Default, Debug, PartialEq, Serialize, Deserialize)]
pub struct SegmentMetaEntryMutable {
    pub header_block: pg_sys::BlockNumber,
    pub num_deleted_docs: u32,
    // Frozen at the size threshold or by VACUUM; no longer accepts inserts and is mergeable.
    pub frozen: bool,
}

impl SegmentMetaEntryMutable {
    pub fn pintest_blockno(&self) -> pg_sys::BlockNumber {
        // NOTE: Using the header blockno here rather than the starting blockno. Should be
        // fine?
        self.header_block
    }

    pub fn create(indexrel: &PgSearchRelation) -> (Self, LinkedItemList<MutableSegmentEntry>) {
        Self::create_log(indexrel)
    }

    fn create_log<T: From<PgItem> + Into<PgItem> + Debug + Clone>(
        indexrel: &PgSearchRelation,
    ) -> (Self, LinkedItemList<T>) {
        let items = LinkedItemList::create_with_fsm(indexrel);
        let self_ = Self {
            header_block: items.get_header_blockno(),
            num_deleted_docs: 0,
            frozen: false,
        };
        (self_, items)
    }

    pub fn open(&self, indexrel: &PgSearchRelation) -> LinkedItemList<MutableSegmentEntry> {
        LinkedItemList::open(indexrel, self.header_block)
    }
}

/// Every trailing `Option` is written even as `None`. The decode in `From<PgItem>` tells the
/// on-disk generations apart by the bytes left after the known prefix, so a field skipped on
/// write would make a new entry read as an older one.
#[derive(Copy, Clone, Default, Debug, PartialEq, Serialize, Deserialize)]
pub struct SegmentMetaEntryImmutable {
    pub postings: Option<FileEntry>,
    pub positions: Option<FileEntry>,
    pub fast_fields: Option<FileEntry>,
    pub field_norms: Option<FileEntry>,
    pub terms: Option<FileEntry>,
    pub store: Option<FileEntry>,
    pub temp_store: Option<FileEntry>,
    pub delete: Option<DeleteEntry>,
    pub vec: Option<FileEntry>,
    pub centroids: Option<FileEntry>,
    pub stats: Option<FileEntry>,
    pub ctid_map: Option<FileEntry>,
    pub posting_norms: Option<FileEntry>,
    pub posting_bitmaps: Option<FileEntry>,
    pub xmin: Option<FileEntry>,
    pub provisional: bool,
    /// For remote segments the local CTID column also pins this generation.
    pub remote_ctids: Option<FileEntry>,
}

/// The pre-vector on-disk layout of [`SegmentMetaEntryImmutable`]. Indexes built before vector
/// support serialized exactly these fields. bincode has no field framing, so trailing fields
/// added later cannot be recovered via `#[serde(default)]`; the known prefix is decoded
/// explicitly and any absent trailing vector entries are treated as `None`.
///
/// These fields MUST stay the exact leading prefix of [`SegmentMetaEntryImmutable`], in the same
/// order. The decode that relies on this invariant lives in `From<PgItem> for SegmentMetaEntry`;
/// keep the two in sync.
#[derive(Deserialize)]
struct SegmentMetaEntryImmutableV1 {
    postings: Option<FileEntry>,
    positions: Option<FileEntry>,
    fast_fields: Option<FileEntry>,
    field_norms: Option<FileEntry>,
    terms: Option<FileEntry>,
    store: Option<FileEntry>,
    temp_store: Option<FileEntry>,
    delete: Option<DeleteEntry>,
}

impl SegmentMetaEntryImmutable {
    pub fn path(uuid: &str, component: SegmentComponent) -> PathBuf {
        match component {
            SegmentComponent::Delete => PathBuf::from(format!(
                "{}.0.{}", // we can hardcode zero as the opstamp component of the path as it's not used by anyone
                uuid,
                SegmentComponent::Delete
            )),
            SegmentComponent::Custom(ref ext) => PathBuf::from(format!("{uuid}.{ext}")),
            _ => PathBuf::from(format!("{uuid}.{component}")),
        }
    }

    pub fn pintest_blockno(&self) -> pg_sys::BlockNumber {
        if let Some(projection) = self.remote_ctids {
            return projection.starting_block;
        }
        match self.file_entries().next() {
            None => panic!("SegmentMetaEntry has no files"),
            Some((file_entry, _)) => file_entry.starting_block,
        }
    }

    pub fn file_entry(&self, uuid: &str, path: &Path) -> Option<FileEntry> {
        let requested = SegmentComponent::try_from(path.extension()?.to_str()?).ok()?;
        for (file_entry, component) in self.file_entries() {
            if component == requested && path == Self::path(uuid, component) {
                return Some(*file_entry);
            }
        }
        None
    }

    pub fn file_entries(&self) -> impl Iterator<Item = (&FileEntry, SegmentComponent)> {
        self.postings
            .iter()
            .map(|fe| (fe, SegmentComponent::Postings))
            .chain(
                self.positions
                    .iter()
                    .map(|fe| (fe, SegmentComponent::Positions)),
            )
            .chain(
                self.fast_fields
                    .iter()
                    .map(|fe| (fe, SegmentComponent::FastFields)),
            )
            .chain(
                self.field_norms
                    .iter()
                    .map(|fe| (fe, SegmentComponent::FieldNorms)),
            )
            .chain(self.terms.iter().map(|fe| (fe, SegmentComponent::Terms)))
            .chain(
                self.delete
                    .as_ref()
                    .map(|d| (&d.file_entry, SegmentComponent::Delete)),
            )
            .chain(
                self.vec
                    .iter()
                    .map(|fe| (fe, SegmentComponent::Custom(VECTOR_VEC_EXT.to_string()))),
            )
            .chain(self.centroids.iter().map(|fe| {
                (
                    fe,
                    SegmentComponent::Custom(VECTOR_CENTROIDS_EXT.to_string()),
                )
            }))
            .chain(
                self.stats
                    .iter()
                    .map(|fe| (fe, SegmentComponent::Custom(STATS_EXT.to_string()))),
            )
            .chain(
                self.ctid_map
                    .iter()
                    .map(|fe| (fe, SegmentComponent::Custom(CTID_MAP_EXT.to_string()))),
            )
            .chain(
                self.posting_norms
                    .iter()
                    .map(|fe| (fe, SegmentComponent::PostingNorms)),
            )
            .chain(
                self.posting_bitmaps
                    .iter()
                    .map(|fe| (fe, SegmentComponent::PostingBitmaps)),
            )
            .chain(
                self.xmin
                    .iter()
                    .map(|fe| (fe, SegmentComponent::Custom(XMIN_EXT.to_string()))),
            )
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Serialize)]
#[allow(clippy::large_enum_variant)]
pub enum SegmentMetaEntryContent {
    Immutable(SegmentMetaEntryImmutable),
    Mutable(SegmentMetaEntryMutable),
}

/// Metadata for tracking alive segments
///
/// NOTE: Implements Serialize for output-only use in the admin APIs: for internal storage, is
/// serialized/deserialized via `Into/From<PgItem>`.
#[derive(Copy, Clone, Debug, PartialEq, Serialize)]
pub struct SegmentMetaEntry {
    header: SegmentMetaEntryHeader,
    pub content: SegmentMetaEntryContent,
}

pub struct MutableAppend {
    pub created: bool,
    pub frozen: bool,
}

impl LinkedItemList<SegmentMetaEntry> {
    pub unsafe fn append_mutable<T: From<PgItem> + Into<PgItem> + Debug + Clone>(
        &mut self,
        index: &PgSearchRelation,
        items: &[T],
        limit: usize,
    ) -> MutableAppend {
        let mut frozen = false;
        let updated = self.update_item(
            |entry| matches!(entry.content, SegmentMetaEntryContent::Mutable(m) if !m.frozen && !entry.is_deleted()),
            |entry| {
                entry.mutable_add_items(index, items, limit).expect("mutable segment locked for append");
                frozen = entry.max_doc() as usize >= limit;
            },
        );
        if updated.is_ok() {
            return MutableAppend {
                created: false,
                frozen,
            };
        }
        let entry = SegmentMetaEntry::from_items(index, items, false);
        self.add_items(&[entry], None);
        MutableAppend {
            created: true,
            frozen: false,
        }
    }

    pub(crate) unsafe fn freeze_mutable_segments_matching(
        &mut self,
        eligible: impl Fn(&SegmentMetaEntry) -> bool,
    ) -> Vec<SegmentMetaEntry> {
        let eligible = |entry: &SegmentMetaEntry| {
            entry.is_mutable() && entry.xmax() == pg_sys::InvalidTransactionId && eligible(entry)
        };
        let entries: Vec<_> = self.list(None).into_iter().filter(&eligible).collect();
        if entries
            .iter()
            .all(|e| matches!(e.content, SegmentMetaEntryContent::Mutable(m) if m.frozen))
        {
            return entries;
        }

        let mut frozen = self.atomically();
        let mut entries = frozen
            .list(None)
            .into_iter()
            .filter(&eligible)
            .collect::<Vec<_>>();
        for entry in &mut entries {
            frozen
                .update_item(
                    |candidate| candidate.segment_id() == entry.segment_id(),
                    |candidate| {
                        let SegmentMetaEntryContent::Mutable(content) = &mut candidate.content
                        else {
                            unreachable!();
                        };
                        content.frozen = true;
                    },
                )
                .expect("mutable segment should exist while freezing");
            let SegmentMetaEntryContent::Mutable(content) = &mut entry.content else {
                unreachable!();
            };
            content.frozen = true;
        }
        frozen.commit();
        entries
    }
}

/// Chase down all the files in a segment and return them to the FSM.
pub fn free_entries(
    indexrel: &PgSearchRelation,
    freeable_entries: Vec<SegmentMetaEntry>,
    current_xid: pg_sys::FullTransactionId,
) {
    let mut bman = BufferManager::new(indexrel);
    bman.fsm().extend_with_when_recyclable(
        &mut bman,
        current_xid,
        freeable_entries
            .iter()
            .flat_map(move |entry| entry.freeable_blocks(indexrel)),
    );
}

impl SegmentMetaEntry {
    pub(crate) unsafe fn from_items<T: From<PgItem> + Into<PgItem> + Debug + Clone>(
        index: &PgSearchRelation,
        items: &[T],
        frozen: bool,
    ) -> Self {
        let (mut content, mut log) = SegmentMetaEntryMutable::create_log(index);
        content.frozen = frozen;
        log.add_items(items, None);
        Self::new_mutable(
            SegmentId::generate_random(),
            items.len().try_into().unwrap(),
            pg_sys::InvalidTransactionId,
            content,
        )
    }

    pub fn new_mutable(
        segment_id: SegmentId,
        max_doc: u32,
        xmax: pg_sys::TransactionId,
        content: SegmentMetaEntryMutable,
    ) -> Self {
        Self {
            header: SegmentMetaEntryHeader {
                segment_id,
                max_doc,
                tag: SegmentMetaEntryTag::Mutable,
                xmax,
            },
            content: SegmentMetaEntryContent::Mutable(content),
        }
    }

    pub fn new_immutable(
        segment_id: SegmentId,
        max_doc: u32,
        xmax: pg_sys::TransactionId,
        content: SegmentMetaEntryImmutable,
    ) -> Self {
        Self {
            header: SegmentMetaEntryHeader {
                segment_id,
                max_doc,
                tag: SegmentMetaEntryTag::Immutable,
                xmax,
            },
            content: SegmentMetaEntryContent::Immutable(content),
        }
    }

    pub fn segment_id(&self) -> SegmentId {
        self.header.segment_id
    }

    pub fn max_doc(&self) -> u32 {
        self.header.max_doc
    }

    pub fn is_mutable(&self) -> bool {
        matches!(&self.content, SegmentMetaEntryContent::Mutable(_))
    }

    /// If this is a mutable segment which is not frozen, add the given items; otherwise, return an
    /// error.
    fn mutable_add_items<T: From<PgItem> + Into<PgItem> + Debug + Clone>(
        &mut self,
        indexrel: &PgSearchRelation,
        items: &[T],
        row_limit: usize,
    ) -> Result<(), &'static str> {
        let items_len: u32 = items.len().try_into().unwrap();
        let new_max_doc = self.header.max_doc + items_len;
        match &mut self.content {
            SegmentMetaEntryContent::Mutable(content) if !content.frozen => {
                // The log append and the `max_doc` update below reach WAL as separate records, so a
                // crash between them leaves entries past the prefix that readers consume. Any new
                // entry appended after those would fall outside that prefix and be lost, so drop
                // them first. We hold the metadata page's exclusive lock, so no other writer can
                // be mid-append, and readers never look beyond their own prefix.
                let mut log = LinkedItemList::open(indexrel, content.header_block);
                let valid_entries =
                    self.header.max_doc as usize + content.num_deleted_docs as usize;
                unsafe {
                    log.truncate_and_add_items(valid_entries, items);
                }
                if new_max_doc as usize >= row_limit {
                    content.frozen = true;
                }
            }
            _ => return Err("Cannot add items to a non-mutable segment"),
        }
        self.header.max_doc = new_max_doc;
        Ok(())
    }

    /// Return the [`MutableSegmentVersion`] if this is a mutable segment, or `None` if immutable.
    pub fn mutable_bound(&self) -> Option<MutableSegmentVersion> {
        let SegmentMetaEntryContent::Mutable(SegmentMetaEntryMutable {
            header_block: _,
            num_deleted_docs,
            frozen: _,
        }) = &self.content
        else {
            return None;
        };
        Some(MutableSegmentVersion {
            max_doc: self.header.max_doc,
            num_deleted_docs: *num_deleted_docs,
        })
    }

    /// Rewind a mutable entry to the given [`MutableSegmentVersion`], so [`Self::mutable_snapshot`]
    /// replays that reader's prefix of the add/remove log.
    /// The log is append-only, so an older pair always names a prefix of what is there now.
    pub fn rewind_mutable(&mut self, bound: MutableSegmentVersion) -> Result<(), &str> {
        let SegmentMetaEntryContent::Mutable(content) = &mut self.content else {
            return Err("Cannot rewind a non-mutable segment");
        };
        if bound.max_doc > self.header.max_doc || bound.num_deleted_docs > content.num_deleted_docs
        {
            return Err("Cannot rewind a mutable segment forward");
        }
        self.header.max_doc = bound.max_doc;
        content.num_deleted_docs = bound.num_deleted_docs;
        Ok(())
    }

    /// Return a snapshot of the ctids which were valid when this SegmentMetaEntry was opened.
    pub fn mutable_snapshot(&self, indexrel: &PgSearchRelation) -> Result<Vec<u64>, &str> {
        let SegmentMetaEntryContent::Mutable(content) = &self.content else {
            return Err("Cannot snapshot a non-mutable segment");
        };

        let entries = unsafe {
            content
                .open(indexrel)
                .list(Some(self.max_doc() as usize + self.num_deleted_docs()))
        };

        // The mutable segment is composed of Adds and Removes in some order: in order to align with
        // the snapshot of the SegmentMeta entry as it existed when we opened it, we should only
        // consume a prefix of all entries which might now exist (since we have not been holding a lock
        // on it).
        let snapshot_entries = self.header.max_doc as usize + content.num_deleted_docs as usize;
        let expected_ctids = self.header.max_doc - content.num_deleted_docs;

        let mut ctid_set =
            HashSet::with_capacity_and_hasher(expected_ctids as usize, rustc_hash::FxBuildHasher);
        for entry in entries.into_iter().take(snapshot_entries) {
            match entry {
                MutableSegmentEntry::Add(ctid) => ctid_set.insert(ctid),
                MutableSegmentEntry::Remove(ctid) => ctid_set.remove(&ctid),
            };
        }
        assert_eq!(ctid_set.len(), expected_ctids as usize);

        let mut ctids: Vec<_> = ctid_set.into_iter().collect();
        ctids.sort_unstable();
        Ok(ctids)
    }

    pub fn mutable_range(
        &self,
        indexrel: &PgSearchRelation,
        range: MutableChunkBounds,
    ) -> Result<Vec<u64>, &str> {
        let SegmentMetaEntryContent::Mutable(content) = &self.content else {
            return Err("Cannot read a range of a non-mutable segment");
        };
        if content.num_deleted_docs != 0 || range.start > range.end || range.end > self.max_doc() {
            return Err("Invalid append-only mutable range");
        }
        let entries = unsafe {
            content
                .open(indexrel)
                .list_range(range.start as usize..range.end as usize)
        };
        let mut ctids = entries
            .into_iter()
            .map(|entry| match entry {
                MutableSegmentEntry::Add(ctid) => Ok(ctid),
                MutableSegmentEntry::Remove(_) => Err("Remove in an append-only mutable range"),
            })
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(ctids.len(), range.num_docs() as usize);
        ctids.sort_unstable();
        Ok(ctids)
    }

    pub fn xmax(&self) -> pg_sys::TransactionId {
        self.header.xmax
    }

    pub fn set_xmax(&mut self, xmax: pg_sys::TransactionId) {
        self.header.xmax = xmax;
    }

    pub fn is_deleted(&self) -> bool {
        self.xmax() == pg_sys::FrozenTransactionId
    }

    /// In `save_new_metas`, if a new `DeleteEntry` is created and there was already a `DeleteEntry`,
    /// we create a "fake" `SegmentMetaEntry` that stores the old `DeleteEntry` so it can be garbage collected
    /// later.
    ///
    /// This function returns true if the `SegmentMetaEntry` is a "fake" `DeleteEntry`
    pub fn is_orphaned_delete(&self) -> bool {
        self.segment_id() == SegmentId::from_bytes([0; 16])
    }

    /// Fake an `Opstamp` that's always zero
    pub fn opstamp(&self) -> Opstamp {
        0
    }

    pub fn num_docs(&self) -> usize {
        let max_doc = self.max_doc() as usize;
        let num_deleted = self.num_deleted_docs();
        // [dst correctness] a segment can never have more deleted docs than it has docs; a
        // violation means count corruption (this subtraction would underflow, yielding a bogus
        // live-doc count and wrong query results / OOM allocations downstream)
        dst::observe!(|| {
            dst::assert_always!(
                num_deleted <= max_doc,
                "pg_search: SegmentMetaEntry num_deleted_docs <= max_doc",
                &::serde_json::json!({
                    "segment_id": self.segment_id().to_string(),
                    "num_deleted_docs": num_deleted,
                    "max_doc": max_doc,
                })
            );
        });
        max_doc - num_deleted
    }

    pub fn num_deleted_docs(&self) -> usize {
        match self.content {
            SegmentMetaEntryContent::Immutable(content) => content
                .delete
                .map(|entry| entry.num_deleted_docs as usize)
                .unwrap_or(0),
            SegmentMetaEntryContent::Mutable(content) => content.num_deleted_docs as usize,
        }
    }

    /// The segment's statistics component, when it was written with one.
    pub fn stats(&self) -> Option<FileEntry> {
        match self.content {
            SegmentMetaEntryContent::Immutable(content) => content.stats,
            SegmentMetaEntryContent::Mutable(_) => None,
        }
    }

    pub fn xmin(&self) -> Option<FileEntry> {
        match self.content {
            SegmentMetaEntryContent::Immutable(content) => content.xmin,
            SegmentMetaEntryContent::Mutable(_) => None,
        }
    }

    /// Initial concurrent-build output. Keep these documents separate until validation.
    pub fn is_provisional(&self) -> bool {
        matches!(self.content, SegmentMetaEntryContent::Immutable(content) if content.provisional)
    }

    pub unsafe fn is_mergeable(&self, indexrel: &PgSearchRelation) -> bool {
        // mergeable if we haven't deleted it, and if it isn't a mutable segment which is still
        // receiving writes.
        let immutable_or_mergable = |content| match content {
            SegmentMetaEntryContent::Mutable(content) => {
                content.frozen || indexrel.mutable_segment_rows().is_none()
            }
            SegmentMetaEntryContent::Immutable(content) => {
                !content.provisional || (*indexrel.rd_index).indisvalid
            }
        };

        !self.is_deleted() && immutable_or_mergable(self.content)
    }

    pub fn as_tantivy(&self) -> tantivy::index::InnerSegmentMeta {
        let (max_doc, deletes) = match self.content {
            SegmentMetaEntryContent::Immutable(content) => {
                let deletes = content
                    .delete
                    .map(|delete_entry| tantivy::index::DeleteMeta {
                        num_deleted_docs: delete_entry.num_deleted_docs,
                        opstamp: 0, // hardcode zero as the entry's opstamp as it's not used
                    });
                (self.header.max_doc, deletes)
            }
            SegmentMetaEntryContent::Mutable(content) => {
                // NOTE: Rather than ever claiming to contain deletes, we reduce the max doc count.
                // At indexing time, we skip deleted entries.
                (self.header.max_doc - content.num_deleted_docs, None)
            }
        };

        tantivy::index::InnerSegmentMeta {
            segment_id: self.segment_id(),
            max_doc,
            deletes,
            include_temp_doc_store: Arc::new(AtomicBool::new(false)),
        }
    }

    /// If this entry already has DeleteEntry, return an "orphaned deletes" clone. Finally,
    /// replace the deletes with the given DeleteEntry.
    pub fn replace_deletes(&mut self, delete: DeleteEntry) -> Option<Self> {
        let max_doc = self.max_doc();
        match &mut self.content {
            SegmentMetaEntryContent::Immutable(content) => {
                let result = if content.delete.is_some() {
                    // Create an "orphaned deletes" clone of the segment.
                    Some(SegmentMetaEntry::new_immutable(
                        SegmentId::from_bytes([0; 16]), // all zeros
                        max_doc,
                        pg_sys::FrozenTransactionId, // immediately recyclable
                        *content,
                    ))
                } else {
                    None
                };
                content.delete = Some(delete);
                result
            }
            SegmentMetaEntryContent::Mutable(_) => {
                // FIXME: See `delete.rs`: this codepath is not reachable, but we should adjust the
                // interface of `save_new_metas` to do the delete replacement more directly
                // to improve type safety.
                unreachable!("replace_deletes for a mutable segment");
            }
        }
    }

    pub fn byte_size(&self) -> u64 {
        let content = match &self.content {
            SegmentMetaEntryContent::Immutable(content) => content,
            SegmentMetaEntryContent::Mutable(content) => {
                // TODO: Guesstimate. Most likely the byte_size should be made optional so that
                // merging is forced to consider mutable segments separately.
                return (self.header.max_doc as u64 * 1000)
                    + (content.num_deleted_docs as u64 * 10);
            }
        };

        let mut size = 0;

        size += content
            .postings
            .as_ref()
            .map(|entry| entry.total_bytes as u64)
            .unwrap_or(0);
        size += content
            .positions
            .as_ref()
            .map(|entry| entry.total_bytes as u64)
            .unwrap_or(0);
        size += content
            .fast_fields
            .as_ref()
            .map(|entry| entry.total_bytes as u64)
            .unwrap_or(0);
        size += content
            .field_norms
            .as_ref()
            .map(|entry| entry.total_bytes as u64)
            .unwrap_or(0);
        size += content
            .terms
            .as_ref()
            .map(|entry| entry.total_bytes as u64)
            .unwrap_or(0);
        size += content
            .store
            .as_ref()
            .map(|entry| entry.total_bytes as u64)
            .unwrap_or(0);
        size += content
            .temp_store
            .as_ref()
            .map(|entry| entry.total_bytes as u64)
            .unwrap_or(0);
        size += content
            .delete
            .as_ref()
            .map(|entry| entry.file_entry.total_bytes as u64)
            .unwrap_or(0);
        size += content
            .vec
            .as_ref()
            .map(|entry| entry.total_bytes as u64)
            .unwrap_or(0);
        size += content
            .centroids
            .as_ref()
            .map(|entry| entry.total_bytes as u64)
            .unwrap_or(0);
        size += content
            .stats
            .as_ref()
            .map(|entry| entry.total_bytes as u64)
            .unwrap_or(0);
        size += content
            .ctid_map
            .as_ref()
            .map(|entry| entry.total_bytes as u64)
            .unwrap_or(0);
        size += content
            .posting_norms
            .as_ref()
            .map(|entry| entry.total_bytes as u64)
            .unwrap_or(0);
        size += content
            .posting_bitmaps
            .as_ref()
            .map(|entry| entry.total_bytes as u64)
            .unwrap_or(0);
        size += content.xmin.map_or(0, |entry| entry.total_bytes as u64);
        size
    }

    pub fn get_component_paths(&self) -> impl Iterator<Item = PathBuf> + '_ {
        let iter: Box<dyn Iterator<Item = PathBuf>> =
            match self.content {
                SegmentMetaEntryContent::Immutable(ref content) => {
                    let uuid = self.segment_id().uuid_string();
                    Box::new(content.file_entries().map(move |(_, component)| {
                        SegmentMetaEntryImmutable::path(&uuid, component)
                    }))
                }
                SegmentMetaEntryContent::Mutable(_) => Box::new(std::iter::empty()),
            };
        iter
    }

    pub fn freeable_blocks<'a>(
        &'a self,
        indexrel: &'a PgSearchRelation,
    ) -> impl Iterator<Item = pg_sys::BlockNumber> + 'a {
        let iter: Box<dyn Iterator<Item = pg_sys::BlockNumber>> = match self.content {
            SegmentMetaEntryContent::Immutable(ref content) if self.is_orphaned_delete() => {
                // This is a "fake" `DeleteEntry`: free the blocks for the old `DeleteEntry` only
                let block = content.delete.as_ref().unwrap().file_entry.starting_block;
                Box::new(LinkedBytesList::open(indexrel, block).freeable_blocks())
            }
            SegmentMetaEntryContent::Immutable(ref content) if content.remote_ctids.is_some() => {
                // Object lifetime extends past local reclamation, including for physical backups.
                let local = content
                    .remote_ctids
                    .into_iter()
                    .chain(content.ctid_map)
                    .chain(content.delete.map(|delete| delete.file_entry));
                Box::new(local.flat_map(move |file| {
                    LinkedBytesList::open(indexrel, file.starting_block).freeable_blocks()
                }))
            }
            SegmentMetaEntryContent::Immutable(ref content) => {
                // Free all files.
                Box::new(content.file_entries().flat_map(move |(file_entry, _)| {
                    LinkedBytesList::open(indexrel, file_entry.starting_block).freeable_blocks()
                }))
            }
            SegmentMetaEntryContent::Mutable(ref content) => {
                // Free the content list.
                Box::new(content.open(indexrel).freeable_blocks())
            }
        };
        iter
    }
}

// ---------------------------------------------------------
// Linked list entry <-> PgItem
// ---------------------------------------------------------

/// Wrapper for pg_sys::Item that also stores its size
#[derive(Clone)]
pub struct PgItem(pub Item, pub pg_sys::Size);

impl From<SegmentMetaEntry> for PgItem {
    fn from(val: SegmentMetaEntry) -> Self {
        let mut buf = pgrx::StringInfo::new();

        let mut len =
            bincode::serde::encode_into_std_write(val.header, &mut buf, bincode::config::legacy())
                .expect("expected to serialize valid SegmentMetaEntryHeader");

        len += match &val.content {
            SegmentMetaEntryContent::Immutable(content) => {
                debug_assert!(val.header.tag == SegmentMetaEntryTag::Immutable);
                bincode::serde::encode_into_std_write(content, &mut buf, bincode::config::legacy())
                    .expect("expected to serialize valid SegmentMetaEntryContent::Immutable")
            }
            SegmentMetaEntryContent::Mutable(content) => {
                debug_assert!(val.header.tag == SegmentMetaEntryTag::Mutable);
                bincode::serde::encode_into_std_write(content, &mut buf, bincode::config::legacy())
                    .expect("expected to serialize valid SegmentMetaEntryContent::Mutable")
            }
        };

        PgItem(buf.into_char_ptr() as Item, len as pg_sys::Size)
    }
}

impl From<PgItem> for SegmentMetaEntry {
    fn from(pg_item: PgItem) -> Self {
        let PgItem(item, size) = pg_item;
        let bytes = unsafe { from_raw_parts(item as *const u8, size) };

        let (header, bytes_read): (SegmentMetaEntryHeader, _) =
            bincode::serde::decode_from_slice(bytes, bincode::config::legacy())
                .expect("expected to deserialize valid SegmentMetaEntryHeader");

        let content = match header.tag {
            SegmentMetaEntryTag::Immutable => {
                let content_bytes = &bytes[bytes_read..];
                // `SegmentMetaEntryImmutableV1` is the pre-vector field prefix; its doc comment
                // documents the invariant this decode depends on. Keep the two in sync.
                let (v1, v1_len): (SegmentMetaEntryImmutableV1, usize) =
                    bincode::serde::decode_from_slice(content_bytes, bincode::config::legacy())
                        .expect("expected to deserialize valid SegmentMetaEntryContent");

                // Segments written before vector support lack the trailing vector file entries,
                // and older segments can lack stats, CTID map, or posting norm entries. bincode has no
                // field framing, so decode each trailing group only when bytes remain.
                let mut offset = v1_len;
                let (vec, centroids): (Option<FileEntry>, Option<FileEntry>) = if content_bytes
                    .len()
                    > offset
                {
                    let (entries, len) = bincode::serde::decode_from_slice(
                        &content_bytes[offset..],
                        bincode::config::legacy(),
                    )
                    .expect("expected to deserialize valid SegmentMetaEntry vector file entries");
                    offset += len;
                    entries
                } else {
                    (None, None)
                };
                let stats: Option<FileEntry> = if content_bytes.len() > offset {
                    let (entry, len) = bincode::serde::decode_from_slice(
                        &content_bytes[offset..],
                        bincode::config::legacy(),
                    )
                    .expect("expected to deserialize valid SegmentMetaEntry stats file entry");
                    offset += len;
                    entry
                } else {
                    None
                };
                let ctid_map: Option<FileEntry> = if content_bytes.len() > offset {
                    let (entry, len) = bincode::serde::decode_from_slice(
                        &content_bytes[offset..],
                        bincode::config::legacy(),
                    )
                    .expect("invalid SegmentMetaEntry CTID map file entry");
                    offset += len;
                    entry
                } else {
                    None
                };
                let posting_norms: Option<FileEntry> = if content_bytes.len() > offset {
                    let (entry, len) = bincode::serde::decode_from_slice(
                        &content_bytes[offset..],
                        bincode::config::legacy(),
                    )
                    .expect("invalid SegmentMetaEntry posting norm file entry");
                    offset += len;
                    entry
                } else {
                    None
                };
                let posting_bitmaps: Option<FileEntry> = if content_bytes.len() > offset {
                    let (entry, len) = bincode::serde::decode_from_slice(
                        &content_bytes[offset..],
                        bincode::config::legacy(),
                    )
                    .expect("invalid SegmentMetaEntry posting bitmap file entry");
                    offset += len;
                    entry
                } else {
                    None
                };
                let (xmin, provisional) = if content_bytes.len() > offset {
                    let (entry, len) = bincode::serde::decode_from_slice(
                        &content_bytes[offset..],
                        bincode::config::legacy(),
                    )
                    .expect("invalid SegmentMetaEntry insertion visibility");
                    offset += len;
                    entry
                } else {
                    (None, false)
                };
                let remote_ctids = if content_bytes.len() > offset {
                    let (entry, len) = bincode::serde::decode_from_slice(
                        &content_bytes[offset..],
                        bincode::config::legacy(),
                    )
                    .expect("invalid SegmentMetaEntry remote CTID column");
                    offset += len;
                    entry
                } else {
                    None
                };
                debug_assert_eq!(offset, content_bytes.len());

                SegmentMetaEntryContent::Immutable(SegmentMetaEntryImmutable {
                    postings: v1.postings,
                    positions: v1.positions,
                    fast_fields: v1.fast_fields,
                    field_norms: v1.field_norms,
                    terms: v1.terms,
                    store: v1.store,
                    temp_store: v1.temp_store,
                    delete: v1.delete,
                    vec,
                    centroids,
                    stats,
                    ctid_map,
                    posting_norms,
                    posting_bitmaps,
                    xmin,
                    provisional,
                    remote_ctids,
                })
            }
            SegmentMetaEntryTag::Mutable => {
                let (content, _): (SegmentMetaEntryMutable, _) = bincode::serde::decode_from_slice(
                    &bytes[bytes_read..],
                    bincode::config::legacy(),
                )
                .expect("expected to deserialize valid SegmentMetaEntryContent");
                SegmentMetaEntryContent::Mutable(content)
            }
        };

        SegmentMetaEntry { header, content }
    }
}

pub trait SegmentFileDetails {
    fn segment_id(&self) -> Option<SegmentId>;
    fn component_type(&self) -> Option<SegmentComponent>;
}

impl<T: AsRef<Path>> SegmentFileDetails for T {
    fn segment_id(&self) -> Option<SegmentId> {
        let mut parts = self.as_ref().file_name()?.to_str()?.split('.');
        SegmentId::from_uuid_string(parts.next()?).ok()
    }

    fn component_type(&self) -> Option<SegmentComponent> {
        let mut parts = self.as_ref().file_name()?.to_str()?.split('.');
        let _ = parts.next()?; // skip segment id
        let mut extension = parts.next()?;
        if let Some(last) = parts.next() {
            // it has three parts, so the extension is instead the last part
            extension = last;
        }
        SegmentComponent::try_from(extension).ok()
    }
}

// ---------------------------------------------------------
// Linked list entry MVCC methods
// ---------------------------------------------------------

pub trait MVCCEntry {
    fn pintest_blockno(&self) -> pg_sys::BlockNumber;

    // Provided methods
    unsafe fn visible(&self) -> bool;

    unsafe fn recyclable(&self, bman: &mut BufferManager) -> bool;
}

impl MVCCEntry for SegmentMetaEntry {
    fn pintest_blockno(&self) -> pg_sys::BlockNumber {
        match self.content {
            SegmentMetaEntryContent::Immutable(ref content) => content.pintest_blockno(),
            SegmentMetaEntryContent::Mutable(ref content) => content.pintest_blockno(),
        }
    }

    unsafe fn visible(&self) -> bool {
        // visible if we haven't deleted it
        !self.is_deleted()
    }

    unsafe fn recyclable(&self, bman: &mut BufferManager) -> bool {
        // recyclable if we've deleted it
        let is_recyclable = self.is_deleted()

        // and there's no pin on our pintest buffer, assuming we have a valid buffer.
        //
        // The test has to stay conditional. A backend that is replacing its own reader holds a
        // pin on the outgoing reader's segments while the replacement runs `load_metas`, so a
        // blocking cleanup lock here would make it wait on itself.
        && (self.pintest_blockno() == pg_sys::InvalidBlockNumber || bman.get_buffer_for_cleanup_conditional(self.pintest_blockno()).is_some());

        // [dst correctness] a recyclable segment must never be visible: recycling implies
        // deleted (xmax == FrozenTransactionId), and visibility is exactly !deleted. Reclaiming the
        // blocks of a still-visible segment would be a use-after-free / MVCC violation (a live
        // snapshot could read freed/overwritten pages, returning wrong or corrupt results).
        dst::observe!(|| {
            let is_visible = self.visible();
            dst::assert_always!(
                !is_recyclable || !is_visible,
                "pg_search: recyclable SegmentMetaEntry is not visible",
                &::serde_json::json!({
                    "segment_id": self.segment_id().to_string(),
                    "is_recyclable": is_recyclable,
                    "is_visible": is_visible,
                    "xmax": self.xmax(),
                    "pintest_blockno": self.pintest_blockno(),
                })
            );
        });
        is_recyclable
    }
}

pub const fn bm25_max_free_space() -> usize {
    (pg_sys::BLCKSZ as usize)
        - pg_sys::maxalign(size_of::<BM25PageSpecialData>())
        - pg_sys::maxalign(offset_of!(pg_sys::PageHeaderData, pd_linp))
}

#[inline(always)]
pub fn block_number_is_valid(block_number: pg_sys::BlockNumber) -> bool {
    block_number != 0 && block_number != pg_sys::InvalidBlockNumber
}

impl From<SegmentMetaEntry> for tantivy::index::SegmentMeta {
    fn from(value: SegmentMetaEntry) -> Self {
        Self {
            tracked: tantivy::Inventory::new().track(value.as_tantivy()),
        }
    }
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use std::slice::from_raw_parts;

    use pgrx::prelude::*;

    use super::*;

    fn entry_with(
        vec: Option<FileEntry>,
        centroids: Option<FileEntry>,
        stats: Option<FileEntry>,
        ctid_map: Option<FileEntry>,
        posting_norms: Option<FileEntry>,
        posting_bitmaps: Option<FileEntry>,
    ) -> SegmentMetaEntry {
        SegmentMetaEntry::new_immutable(
            SegmentId::generate_random(),
            42,
            pg_sys::InvalidTransactionId,
            SegmentMetaEntryImmutable {
                postings: Some(FileEntry {
                    starting_block: 7,
                    total_bytes: 100,
                }),
                vec,
                centroids,
                stats,
                ctid_map,
                posting_norms,
                posting_bitmaps,
                ..Default::default()
            },
        )
    }

    fn encoded(entry: SegmentMetaEntry) -> &'static [u8] {
        let PgItem(item, size) = entry.into();
        unsafe { from_raw_parts(item as *const u8, size) }
    }

    fn decoded(bytes: &[u8]) -> SegmentMetaEntry {
        PgItem(bytes.as_ptr() as Item, bytes.len()).into()
    }

    /// A crash between the log append and the `max_doc` update leaves an entry past the prefix
    /// that readers consume. Rows inserted afterwards must still land inside that prefix.
    #[pg_test]
    unsafe fn mutable_add_items_discards_entries_past_max_doc() {
        Spi::run("CREATE TABLE orphan_log (id SERIAL PRIMARY KEY, body TEXT);").unwrap();
        Spi::run("CREATE INDEX orphan_log_idx ON orphan_log USING paradedb (id, body);").unwrap();
        let oid = Spi::get_one::<pg_sys::Oid>("SELECT 'orphan_log_idx'::regclass::oid")
            .unwrap()
            .unwrap();
        let indexrel = PgSearchRelation::open(oid);

        let (content, mut log) = SegmentMetaEntryMutable::create(&indexrel);
        log.add_items(&[MutableSegmentEntry::Add(1)], None);
        let mut entry = SegmentMetaEntry::new_mutable(
            SegmentId::generate_random(),
            1,
            pg_sys::InvalidTransactionId,
            content,
        );

        // What a crash leaves behind: the append survived, the metadata update didn't.
        log.add_items(&[MutableSegmentEntry::Add(99)], None);
        assert_eq!(entry.mutable_snapshot(&indexrel).unwrap(), vec![1]);

        entry
            .mutable_add_items(&indexrel, &[MutableSegmentEntry::Add(2)], usize::MAX)
            .unwrap();
        assert_eq!(entry.mutable_snapshot(&indexrel).unwrap(), vec![1, 2]);
    }

    /// Entries written before a trailing component existed are shorter by that component's
    /// `None` marker. Each generation must decode to `None` for what it never wrote.
    #[pg_test]
    fn immutable_entry_decodes_every_generation() {
        let file = |block: u32| {
            Some(FileEntry {
                starting_block: block,
                total_bytes: 100 * block as usize,
            })
        };
        let full = entry_with(file(8), file(10), file(9), file(11), file(12), file(13));
        assert_eq!(decoded(encoded(full)), full);
        assert_eq!(full.byte_size(), 6400);
        let norm_path = SegmentMetaEntryImmutable::path(
            &full.segment_id().uuid_string(),
            SegmentComponent::PostingNorms,
        );
        let SegmentMetaEntryContent::Immutable(content) = full.content else {
            panic!("expected immutable segment");
        };
        assert_eq!(
            content.file_entry(&full.segment_id().uuid_string(), &norm_path),
            file(12)
        );
        assert!(full.get_component_paths().any(|path| path == norm_path));

        let bitmap_path = SegmentMetaEntryImmutable::path(
            &full.segment_id().uuid_string(),
            SegmentComponent::PostingBitmaps,
        );
        assert_eq!(
            content.file_entry(&full.segment_id().uuid_string(), &bitmap_path),
            file(13)
        );
        assert!(full.get_component_paths().any(|path| path == bitmap_path));
        let bytes = encoded(full);
        assert_eq!(decoded(&bytes[..bytes.len() - 3]), full);
        let mut green = full;
        if let SegmentMetaEntryContent::Immutable(content) = &mut green.content {
            content.xmin = file(14);
            content.provisional = true;
        }
        assert_eq!(decoded(encoded(green)), green);
        assert_eq!(green.byte_size(), 7800);
        assert_eq!(green.xmin(), file(14));
        assert!(green.is_provisional());
        let bytes = encoded(green);
        assert_eq!(decoded(&bytes[..bytes.len() - 1]), green);
        let mut remote = green;
        if let SegmentMetaEntryContent::Immutable(content) = &mut remote.content {
            content.remote_ctids = file(15);
        }
        assert_eq!(decoded(encoded(remote)), remote);
        assert_eq!(remote.pintest_blockno(), 15);
        let norm_era = entry_with(file(8), file(10), file(9), file(11), file(12), None);
        let bytes = encoded(norm_era);
        assert_eq!(decoded(&bytes[..bytes.len() - 4]), norm_era);

        let ctid_map_era = entry_with(file(8), file(10), file(9), file(11), None, None);
        let bytes = encoded(ctid_map_era);
        assert_eq!(decoded(&bytes[..bytes.len() - 5]), ctid_map_era);

        let stats_era = entry_with(file(8), file(10), file(9), None, None, None);
        let bytes = encoded(stats_era);
        assert_eq!(decoded(&bytes[..bytes.len() - 6]), stats_era);

        // The vector generation stopped before the stats and later markers.
        let vector_era = entry_with(file(8), file(10), None, None, None, None);
        let bytes = encoded(vector_era);
        assert_eq!(decoded(bytes), vector_era);
        assert_eq!(decoded(&bytes[..bytes.len() - 7]), vector_era);

        // The first generation stopped before the vector markers too.
        let first = entry_with(None, None, None, None, None, None);
        let bytes = encoded(first);
        assert_eq!(decoded(&bytes[..bytes.len() - 9]), first);
    }
}

#[cfg(test)]
mod vector_alignment_tests {
    use super::*;

    // Every storage page preserves the alignment required by vector element decoders.
    #[test]
    fn page_data_and_capacity_preserve_vector_element_alignment() {
        let data_start = pg_sys::maxalign(offset_of!(pg_sys::PageHeaderData, pd_linp));
        let alignment = tantivy::vector::ENTRY_ALIGN;
        assert_eq!(data_start % alignment, 0);
        assert_eq!(bm25_max_free_space() % alignment, 0);
    }

    #[test]
    fn mutable_entry_bound_parity_and_rewind() {
        let segment_id = SegmentId::generate_random();
        let mut entry = SegmentMetaEntry::new_mutable(
            segment_id,
            100,
            pg_sys::InvalidTransactionId,
            SegmentMetaEntryMutable {
                header_block: 42,
                num_deleted_docs: 10,
                frozen: false,
            },
        );

        let bound = entry.mutable_bound().expect("must have mutable bound");
        assert_eq!(
            bound,
            MutableSegmentVersion {
                max_doc: 100,
                num_deleted_docs: 10,
            }
        );
        assert_eq!(bound.live_docs(), 90);

        // Rewind to an earlier bound
        let earlier = MutableSegmentVersion {
            max_doc: 80,
            num_deleted_docs: 5,
        };
        entry.rewind_mutable(earlier).expect("rewind must succeed");
        assert_eq!(entry.mutable_bound(), Some(earlier));
        assert_eq!(entry.max_doc(), 80);
        assert_eq!(entry.num_deleted_docs(), 5);

        // Rewinding forward must fail
        let forward = MutableSegmentVersion {
            max_doc: 85,
            num_deleted_docs: 5,
        };
        assert!(entry.rewind_mutable(forward).is_err());
    }
}
