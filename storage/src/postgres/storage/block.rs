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
use crate::postgres::storage::LinkedItemList;
use crate::postgres::storage::buffer::{Buffer, BufferManager, BufferMut, Item};
use crate::postgres::storage::linked_items::GarbageCollectionPartition;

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

    /// If set to [`pg_sys::FrozenTransactionId`] then this entry has been retired (by a Tantivy
    /// merge or by VACUUM) and a) is no longer visible to any transaction and b) is subject to
    /// being garbage collected once unpinned.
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

/// Identifies a persisted component slot on [`SegmentMetaEntryImmutable`] (excluding the
/// unpersisted `Store` / `TempStore` no-op slots).
///
/// Serialized inside [`ComponentOrigins`] with `bincode::config::legacy()`, so existing variant
/// order MUST NOT change and new variants may only be appended at the end.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
pub enum SegmentComponentKind {
    Postings,
    Positions,
    FastFields,
    FieldNorms,
    Terms,
    Delete,
    Vec,
    Centroids,
    Stats,
    CtidMap,
    PostingNorms,
    PostingBitmaps,
}

impl SegmentComponentKind {
    pub fn into_segment_component(self) -> SegmentComponent {
        match self {
            Self::Postings => SegmentComponent::Postings,
            Self::Positions => SegmentComponent::Positions,
            Self::FastFields => SegmentComponent::FastFields,
            Self::FieldNorms => SegmentComponent::FieldNorms,
            Self::Terms => SegmentComponent::Terms,
            Self::Delete => SegmentComponent::Delete,
            Self::Vec => SegmentComponent::Custom(VECTOR_VEC_EXT.to_string()),
            Self::Centroids => SegmentComponent::Custom(VECTOR_CENTROIDS_EXT.to_string()),
            Self::Stats => SegmentComponent::Custom(STATS_EXT.to_string()),
            Self::CtidMap => SegmentComponent::Custom(CTID_MAP_EXT.to_string()),
            Self::PostingNorms => SegmentComponent::PostingNorms,
            Self::PostingBitmaps => SegmentComponent::PostingBitmaps,
        }
    }
}

/// Globally unique, immutable identifier for a single persisted segment component file.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct ComponentFileId {
    pub origin_segment_id: SegmentId,
    pub kind: SegmentComponentKind,
}

/// Tracks which `SegmentId` originally wrote each component of a copy-on-write immutable segment.
///
/// Any present component not listed in `overrides` was written by `default_origin`. `overrides`
/// stays sorted by [`SegmentComponentKind`] with no duplicates and no entries whose origin equals
/// `default_origin`, so equality and serialization are canonical.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ComponentOrigins {
    pub default_origin: SegmentId,
    pub overrides: Vec<(SegmentComponentKind, SegmentId)>,
}

impl ComponentOrigins {
    /// Build a canonical `ComponentOrigins` for `segment_id` from the origin of each present
    /// component. Returns `None` when every present component originates from `segment_id`.
    pub fn canonical(
        segment_id: SegmentId,
        present: impl IntoIterator<Item = (SegmentComponentKind, SegmentId)>,
    ) -> Option<Self> {
        let mut entries: Vec<(SegmentComponentKind, SegmentId)> = present.into_iter().collect();
        entries.sort_unstable_by_key(|(kind, _)| *kind);
        debug_assert!(
            entries.windows(2).all(|w| w[0].0 != w[1].0),
            "duplicate component kind in ComponentOrigins"
        );
        if entries.iter().all(|(_, origin)| *origin == segment_id) {
            return None;
        }

        // Pick the most frequent origin as `default_origin` so `overrides` stays minimal.
        // Break ties deterministically so canonical form does not depend on input order.
        let mut counts: Vec<(SegmentId, usize)> = Vec::new();
        for &(_, origin) in &entries {
            if let Some((_, count)) = counts.iter_mut().find(|(id, _)| *id == origin) {
                *count += 1;
            } else {
                counts.push((origin, 1));
            }
        }
        let default_origin = counts
            .into_iter()
            .max_by(|(id_a, count_a), (id_b, count_b)| {
                count_a
                    .cmp(count_b)
                    .then_with(|| id_b.uuid_bytes().cmp(id_a.uuid_bytes()))
            })
            .map(|(id, _)| id)
            .unwrap_or(segment_id);

        let overrides = entries
            .into_iter()
            .filter(|(_, origin)| *origin != default_origin)
            .collect();
        Some(Self {
            default_origin,
            overrides,
        })
    }

    pub fn origin_of(&self, kind: SegmentComponentKind) -> SegmentId {
        self.overrides
            .binary_search_by_key(&kind, |(k, _)| *k)
            .map(|idx| self.overrides[idx].1)
            .unwrap_or(self.default_origin)
    }
}

/// Every trailing `Option` is written even as `None`. The decode in `From<PgItem>` tells the
/// on-disk generations apart by the bytes left after the known prefix, so a field skipped on
/// write would make a new entry read as an older one.
#[derive(Clone, Default, Debug, PartialEq, Serialize, Deserialize)]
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
    pub component_origins: Option<ComponentOrigins>,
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

    /// Which block to pin to keep this segment alive against `garbage_collect_index`.
    ///
    /// Prefer a component newly written by `segment_id` so readers of a copy-on-write successor
    /// do not pin an ancestor's shared block and delay GC of retired ancestors. Fall back to the
    /// first present component if all components were inherited (e.g. a CoW mutation that only
    /// dropped a component). Mark-and-sweep GC in `garbage_collect_index` protects every shared
    /// component as long as any entry referencing it stays pinned in `segment_metas`.
    pub fn pintest_blockno(&self, segment_id: SegmentId) -> pg_sys::BlockNumber {
        self.component_entries()
            .find(|(_, kind)| self.component_origin(segment_id, *kind) == segment_id)
            .or_else(|| self.component_entries().next())
            .map(|(file_entry, _)| file_entry.starting_block)
            .expect("SegmentMetaEntry has no files")
    }

    /// Return the `SegmentId` that originally wrote `kind`. When `component_origins` is `None`,
    /// every present component originated from `segment_id`.
    pub fn component_origin(&self, segment_id: SegmentId, kind: SegmentComponentKind) -> SegmentId {
        match &self.component_origins {
            None => segment_id,
            Some(origins) => origins.origin_of(kind),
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

    pub fn component_entries(&self) -> impl Iterator<Item = (&FileEntry, SegmentComponentKind)> {
        self.postings
            .iter()
            .map(|fe| (fe, SegmentComponentKind::Postings))
            .chain(
                self.positions
                    .iter()
                    .map(|fe| (fe, SegmentComponentKind::Positions)),
            )
            .chain(
                self.fast_fields
                    .iter()
                    .map(|fe| (fe, SegmentComponentKind::FastFields)),
            )
            .chain(
                self.field_norms
                    .iter()
                    .map(|fe| (fe, SegmentComponentKind::FieldNorms)),
            )
            .chain(
                self.terms
                    .iter()
                    .map(|fe| (fe, SegmentComponentKind::Terms)),
            )
            .chain(
                self.delete
                    .as_ref()
                    .map(|d| (&d.file_entry, SegmentComponentKind::Delete)),
            )
            .chain(self.vec.iter().map(|fe| (fe, SegmentComponentKind::Vec)))
            .chain(
                self.centroids
                    .iter()
                    .map(|fe| (fe, SegmentComponentKind::Centroids)),
            )
            .chain(
                self.stats
                    .iter()
                    .map(|fe| (fe, SegmentComponentKind::Stats)),
            )
            .chain(
                self.ctid_map
                    .iter()
                    .map(|fe| (fe, SegmentComponentKind::CtidMap)),
            )
            .chain(
                self.posting_norms
                    .iter()
                    .map(|fe| (fe, SegmentComponentKind::PostingNorms)),
            )
            .chain(
                self.posting_bitmaps
                    .iter()
                    .map(|fe| (fe, SegmentComponentKind::PostingBitmaps)),
            )
    }

    pub fn component_entry(&self, kind: SegmentComponentKind) -> Option<&FileEntry> {
        match kind {
            SegmentComponentKind::Postings => self.postings.as_ref(),
            SegmentComponentKind::Positions => self.positions.as_ref(),
            SegmentComponentKind::FastFields => self.fast_fields.as_ref(),
            SegmentComponentKind::FieldNorms => self.field_norms.as_ref(),
            SegmentComponentKind::Terms => self.terms.as_ref(),
            SegmentComponentKind::Delete => self.delete.as_ref().map(|d| &d.file_entry),
            SegmentComponentKind::Vec => self.vec.as_ref(),
            SegmentComponentKind::Centroids => self.centroids.as_ref(),
            SegmentComponentKind::Stats => self.stats.as_ref(),
            SegmentComponentKind::CtidMap => self.ctid_map.as_ref(),
            SegmentComponentKind::PostingNorms => self.posting_norms.as_ref(),
            SegmentComponentKind::PostingBitmaps => self.posting_bitmaps.as_ref(),
        }
    }

    pub fn file_entries(&self) -> impl Iterator<Item = (&FileEntry, SegmentComponent)> {
        self.component_entries()
            .map(|(fe, kind)| (fe, kind.into_segment_component()))
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[allow(clippy::large_enum_variant)]
pub enum SegmentMetaEntryContent {
    Immutable(SegmentMetaEntryImmutable),
    Mutable(SegmentMetaEntryMutable),
}

/// Metadata for tracking alive segments
///
/// NOTE: Implements Serialize for output-only use in the admin APIs: for internal storage, is
/// serialized/deserialized via `Into/From<PgItem>`.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SegmentMetaEntry {
    header: SegmentMetaEntryHeader,
    pub content: SegmentMetaEntryContent,
}

impl SegmentMetaEntry {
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
    pub fn mutable_add_items(
        &mut self,
        indexrel: &PgSearchRelation,
        items: &[MutableSegmentEntry],
    ) -> Result<(), &str> {
        let items_len: u32 = items.len().try_into().unwrap();
        let new_max_doc = self.header.max_doc + items_len;
        match &mut self.content {
            SegmentMetaEntryContent::Mutable(content) if !content.frozen => {
                // The log append and the `max_doc` update below reach WAL as separate records, so a
                // crash between them leaves entries past the prefix that readers consume. Any new
                // entry appended after those would fall outside that prefix and be lost, so drop
                // them first. We hold the metadata page's exclusive lock, so no other writer can
                // be mid-append, and readers never look beyond their own prefix.
                let mut log = content.open(indexrel);
                let valid_entries =
                    self.header.max_doc as usize + content.num_deleted_docs as usize;
                unsafe {
                    log.truncate_and_add_items(valid_entries, items);
                }
                let row_limit = indexrel
                    .mutable_segment_rows()
                    .map(|v| v.get())
                    .unwrap_or(0);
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

    /// Prior to immutable copy-on-write VACUUM segments, replacing an existing `DeleteEntry`
    /// created a synthetic `SegmentMetaEntry` with an all-zero `SegmentId` so the old `.del` file
    /// could be garbage collected later.
    ///
    /// Kept for backwards-compatible GC of pre-upgrade entries already on disk; no new orphaned
    /// delete entries are created.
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
        match &self.content {
            SegmentMetaEntryContent::Immutable(content) => content
                .delete
                .map(|entry| entry.num_deleted_docs as usize)
                .unwrap_or(0),
            SegmentMetaEntryContent::Mutable(content) => content.num_deleted_docs as usize,
        }
    }

    /// The segment's statistics component, when it was written with one.
    pub fn stats(&self) -> Option<FileEntry> {
        match &self.content {
            SegmentMetaEntryContent::Immutable(content) => content.stats,
            SegmentMetaEntryContent::Mutable(_) => None,
        }
    }

    pub unsafe fn is_mergeable(&self, indexrel: &PgSearchRelation) -> bool {
        // mergeable if we haven't deleted it, and if it isn't a mutable segment which is still
        // receiving writes.
        let immutable_or_mergable = match &self.content {
            SegmentMetaEntryContent::Mutable(content) => {
                content.frozen || indexrel.mutable_segment_rows().is_none()
            }
            SegmentMetaEntryContent::Immutable(_) => true,
        };

        !self.is_deleted() && immutable_or_mergable
    }

    pub fn as_tantivy(&self) -> tantivy::index::InnerSegmentMeta {
        let (max_doc, deletes) = match &self.content {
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

    /// Return the globally unique, immutable identifier for `kind` in this immutable segment.
    pub fn component_file_id(&self, kind: SegmentComponentKind) -> Option<ComponentFileId> {
        let SegmentMetaEntryContent::Immutable(content) = &self.content else {
            return None;
        };
        content.component_entry(kind).map(|_| ComponentFileId {
            origin_segment_id: content.component_origin(self.segment_id(), kind),
            kind,
        })
    }

    /// Build a new immutable segment by copy-on-write from `self` under a fresh `new_segment_id`.
    ///
    /// `mutate` replaces, adds, or removes component entries on the cloned content. Any component
    /// whose `FileEntry` is unchanged inherits its origin from `self`; any newly added or replaced
    /// component gets `new_segment_id` as its origin.
    pub fn copy_on_write_immutable(
        &self,
        new_segment_id: SegmentId,
        mutate: impl FnOnce(&mut SegmentMetaEntryImmutable),
    ) -> Self {
        assert_ne!(
            new_segment_id,
            self.segment_id(),
            "copy-on-write immutable segment must mint a new SegmentId"
        );
        let SegmentMetaEntryContent::Immutable(old_content) = &self.content else {
            panic!("copy_on_write_immutable called on a mutable segment");
        };
        let old_segment_id = self.segment_id();
        let mut new_content = old_content.clone();
        mutate(&mut new_content);

        let present_origins = new_content
            .component_entries()
            .map(|(new_entry, kind)| {
                let origin = if old_content.component_entry(kind) == Some(new_entry) {
                    old_content.component_origin(old_segment_id, kind)
                } else {
                    new_segment_id
                };
                (kind, origin)
            })
            .collect::<Vec<_>>();
        new_content.component_origins =
            ComponentOrigins::canonical(new_segment_id, present_origins);

        SegmentMetaEntry::new_immutable(
            new_segment_id,
            self.header.max_doc,
            pg_sys::InvalidTransactionId,
            new_content,
        )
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
}

/// Component header blocks from retired entries that are no longer referenced by any live or
/// pinned `SegmentMetaEntry` in `segment_metas`.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct UnreferencedSegmentComponents {
    /// Header blocks of immutable component `LinkedBytesList`s safe to return to the FSM.
    pub immutable_component_blocks: Vec<pg_sys::BlockNumber>,
    /// Header blocks of mutable `LinkedItemList<MutableSegmentEntry>`s safe to return to the FSM.
    pub mutable_header_blocks: Vec<pg_sys::BlockNumber>,
}

/// Mark-and-sweep component reclamation over retired (`partition.removed`) vs live/pinned
/// (`partition.retained`) entries.
///
/// Immutable copy-on-write segments can share component `LinkedBytesList`s across arbitrary chains
/// of generations. Computing `candidate_free \ still_referenced` (deduplicated by component header
/// `starting_block`) guarantees every shared component is freed once and only once, when the last
/// live or pinned entry referencing it leaves `segment_metas`.
pub fn unreferenced_segment_components(
    partition: &GarbageCollectionPartition<SegmentMetaEntry>,
) -> UnreferencedSegmentComponents {
    let mut still_referenced_immutable = HashSet::default();
    let mut still_referenced_mutable = HashSet::default();

    for entry in &partition.retained {
        match &entry.content {
            SegmentMetaEntryContent::Immutable(content) if entry.is_orphaned_delete() => {
                if let Some(delete) = &content.delete
                    && block_number_is_valid(delete.file_entry.starting_block)
                {
                    still_referenced_immutable.insert(delete.file_entry.starting_block);
                }
            }
            SegmentMetaEntryContent::Immutable(content) => {
                for (file_entry, _) in content.file_entries() {
                    if block_number_is_valid(file_entry.starting_block) {
                        still_referenced_immutable.insert(file_entry.starting_block);
                    }
                }
            }
            SegmentMetaEntryContent::Mutable(content) => {
                if block_number_is_valid(content.header_block) {
                    still_referenced_mutable.insert(content.header_block);
                }
            }
        }
    }

    let mut seen_immutable = HashSet::default();
    let mut seen_mutable = HashSet::default();
    let mut unreferenced = UnreferencedSegmentComponents::default();

    for entry in &partition.removed {
        match &entry.content {
            SegmentMetaEntryContent::Immutable(content) if entry.is_orphaned_delete() => {
                if let Some(delete) = &content.delete {
                    let block = delete.file_entry.starting_block;
                    if block_number_is_valid(block)
                        && !still_referenced_immutable.contains(&block)
                        && seen_immutable.insert(block)
                    {
                        unreferenced.immutable_component_blocks.push(block);
                    }
                }
            }
            SegmentMetaEntryContent::Immutable(content) => {
                for (file_entry, _) in content.file_entries() {
                    let block = file_entry.starting_block;
                    if block_number_is_valid(block)
                        && !still_referenced_immutable.contains(&block)
                        && seen_immutable.insert(block)
                    {
                        unreferenced.immutable_component_blocks.push(block);
                    }
                }
            }
            SegmentMetaEntryContent::Mutable(content) => {
                let block = content.header_block;
                if block_number_is_valid(block)
                    && !still_referenced_mutable.contains(&block)
                    && seen_mutable.insert(block)
                {
                    unreferenced.mutable_header_blocks.push(block);
                }
            }
        }
    }

    unreferenced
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
                // and older segments can lack stats, CTID map, posting norm, posting bitmap, or
                // component origin entries. bincode has no field framing, so decode each trailing
                // group only when bytes remain.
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
                let component_origins: Option<ComponentOrigins> = if content_bytes.len() > offset {
                    let (entry, len) = bincode::serde::decode_from_slice(
                        &content_bytes[offset..],
                        bincode::config::legacy(),
                    )
                    .expect("invalid SegmentMetaEntry component origins");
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
                    component_origins,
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
            SegmentMetaEntryContent::Immutable(ref content) => {
                content.pintest_blockno(self.segment_id())
            }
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
            .mutable_add_items(&indexrel, &[MutableSegmentEntry::Add(2)])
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
        assert_eq!(decoded(encoded(full.clone())), full);
        assert_eq!(full.byte_size(), 6400);
        let norm_path = SegmentMetaEntryImmutable::path(
            &full.segment_id().uuid_string(),
            SegmentComponent::PostingNorms,
        );
        let SegmentMetaEntryContent::Immutable(ref content) = full.content else {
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

        // Copy-on-write entries with populated `component_origins` round-trip identically.
        let cow_id = SegmentId::generate_random();
        let cow = full.copy_on_write_immutable(cow_id, |c| {
            c.delete = Some(DeleteEntry {
                file_entry: FileEntry {
                    starting_block: 50,
                    total_bytes: 64,
                },
                num_deleted_docs: 3,
            });
        });
        assert_eq!(decoded(encoded(cow.clone())), cow);
        assert_eq!(
            cow.component_file_id(SegmentComponentKind::Postings),
            Some(ComponentFileId {
                origin_segment_id: full.segment_id(),
                kind: SegmentComponentKind::Postings,
            })
        );
        assert_eq!(
            cow.component_file_id(SegmentComponentKind::Delete),
            Some(ComponentFileId {
                origin_segment_id: cow_id,
                kind: SegmentComponentKind::Delete,
            })
        );

        // The posting-bitmap generation stopped before `component_origins`.
        let bitmap_era = entry_with(file(8), file(10), file(9), file(11), file(12), file(13));
        let bytes = encoded(bitmap_era.clone());
        assert_eq!(decoded(&bytes[..bytes.len() - 1]), bitmap_era);

        let norm_era = entry_with(file(8), file(10), file(9), file(11), file(12), None);
        let bytes = encoded(norm_era.clone());
        assert_eq!(decoded(&bytes[..bytes.len() - 2]), norm_era);

        let ctid_map_era = entry_with(file(8), file(10), file(9), file(11), None, None);
        let bytes = encoded(ctid_map_era.clone());
        assert_eq!(decoded(&bytes[..bytes.len() - 3]), ctid_map_era);

        let stats_era = entry_with(file(8), file(10), file(9), None, None, None);
        let bytes = encoded(stats_era.clone());
        assert_eq!(decoded(&bytes[..bytes.len() - 4]), stats_era);

        // The vector generation stopped before the stats, CTID map, posting norm, bitmap, and
        // component_origins markers.
        let vector_era = entry_with(file(8), file(10), None, None, None, None);
        let bytes = encoded(vector_era.clone());
        assert_eq!(decoded(bytes), vector_era);
        assert_eq!(decoded(&bytes[..bytes.len() - 5]), vector_era);

        // The first generation stopped before the vector markers too: one `None` byte each for
        // `vec`, `centroids`, `stats`, `ctid_map`, `posting_norms`, `posting_bitmaps`, and
        // `component_origins`.
        let first = entry_with(None, None, None, None, None, None);
        let bytes = encoded(first.clone());
        assert_eq!(decoded(&bytes[..bytes.len() - 7]), first);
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

#[cfg(test)]
mod cow_gc_proptests {
    use std::collections::{BTreeMap, HashMap};

    use proptest::prelude::*;

    use super::*;

    const PERSISTED_KINDS: [SegmentComponentKind; 12] = [
        SegmentComponentKind::Postings,
        SegmentComponentKind::Positions,
        SegmentComponentKind::FastFields,
        SegmentComponentKind::FieldNorms,
        SegmentComponentKind::Terms,
        SegmentComponentKind::Delete,
        SegmentComponentKind::Vec,
        SegmentComponentKind::Centroids,
        SegmentComponentKind::Stats,
        SegmentComponentKind::CtidMap,
        SegmentComponentKind::PostingNorms,
        SegmentComponentKind::PostingBitmaps,
    ];

    fn set_component(
        content: &mut SegmentMetaEntryImmutable,
        kind: SegmentComponentKind,
        file_entry: Option<FileEntry>,
    ) {
        match kind {
            SegmentComponentKind::Postings => content.postings = file_entry,
            SegmentComponentKind::Positions => content.positions = file_entry,
            SegmentComponentKind::FastFields => content.fast_fields = file_entry,
            SegmentComponentKind::FieldNorms => content.field_norms = file_entry,
            SegmentComponentKind::Terms => content.terms = file_entry,
            SegmentComponentKind::Delete => {
                content.delete = file_entry.map(|fe| DeleteEntry {
                    file_entry: fe,
                    num_deleted_docs: 1,
                });
            }
            SegmentComponentKind::Vec => content.vec = file_entry,
            SegmentComponentKind::Centroids => content.centroids = file_entry,
            SegmentComponentKind::Stats => content.stats = file_entry,
            SegmentComponentKind::CtidMap => content.ctid_map = file_entry,
            SegmentComponentKind::PostingNorms => content.posting_norms = file_entry,
            SegmentComponentKind::PostingBitmaps => content.posting_bitmaps = file_entry,
        }
    }

    #[derive(Clone, Debug)]
    enum Op {
        CreateImmutable {
            component_mask: u16,
        },
        CreateMutable,
        CopyOnWrite {
            target_idx: usize,
            replace_mask: u16,
            add_mask: u16,
            drop_mask: u16,
            retire_parent: bool,
        },
        LegacyOrphanDelete {
            target_idx: usize,
        },
        Retire {
            target_idx: usize,
        },
        PinReader {
            target_idx: usize,
        },
        UnpinReader {
            reader_idx: usize,
        },
        GarbageCollect,
    }

    fn op_strategy() -> impl Strategy<Value = Op> {
        prop_oneof![
            3 => (1u16..(1u16 << 12)).prop_map(|component_mask| Op::CreateImmutable { component_mask }),
            1 => Just(Op::CreateMutable),
            5 => (
                any::<usize>(),
                0u16..(1u16 << 12),
                0u16..(1u16 << 12),
                0u16..(1u16 << 12),
                any::<bool>(),
            )
                .prop_map(
                    |(target_idx, replace_mask, add_mask, drop_mask, retire_parent)| {
                        Op::CopyOnWrite {
                            target_idx,
                            replace_mask,
                            add_mask,
                            drop_mask,
                            retire_parent,
                        }
                    },
                ),
            1 => any::<usize>().prop_map(|target_idx| Op::LegacyOrphanDelete { target_idx }),
            3 => any::<usize>().prop_map(|target_idx| Op::Retire { target_idx }),
            3 => any::<usize>().prop_map(|target_idx| Op::PinReader { target_idx }),
            3 => any::<usize>().prop_map(|reader_idx| Op::UnpinReader { reader_idx }),
            4 => Just(Op::GarbageCollect),
        ]
    }

    struct ActiveReader {
        pintest_blockno: pg_sys::BlockNumber,
        entry: SegmentMetaEntry,
        expected_files: Vec<(pg_sys::BlockNumber, ComponentFileId)>,
    }

    struct Model {
        next_block: pg_sys::BlockNumber,
        free_blocks: Vec<pg_sys::BlockNumber>,
        next_segment_seq: u128,
        entries: Vec<SegmentMetaEntry>,
        pinned_blocks: HashMap<pg_sys::BlockNumber, usize>,
        readers: Vec<ActiveReader>,
        allocated_immutable: HashMap<pg_sys::BlockNumber, ComponentFileId>,
        allocated_mutable: HashSet<pg_sys::BlockNumber>,
    }

    impl Model {
        fn new() -> Self {
            Self {
                next_block: 10,
                free_blocks: Vec::new(),
                next_segment_seq: 1,
                entries: Vec::new(),
                pinned_blocks: HashMap::new(),
                readers: Vec::new(),
                allocated_immutable: HashMap::new(),
                allocated_mutable: HashSet::default(),
            }
        }

        fn alloc_block(&mut self) -> pg_sys::BlockNumber {
            if let Some(reused) = self.free_blocks.pop() {
                reused
            } else {
                let block = self.next_block;
                self.next_block += 1;
                block
            }
        }

        fn mint_segment_id(&mut self) -> SegmentId {
            let seq = self.next_segment_seq;
            self.next_segment_seq += 1;
            SegmentId::from_bytes(seq.to_be_bytes())
        }

        fn alloc_file(&mut self, id: SegmentId, kind: SegmentComponentKind) -> FileEntry {
            let block = self.alloc_block();
            let file_id = ComponentFileId {
                origin_segment_id: id,
                kind,
            };
            let prev = self.allocated_immutable.insert(block, file_id);
            assert!(prev.is_none(), "block {block} allocated twice");
            FileEntry {
                starting_block: block,
                total_bytes: 64 + (kind as usize),
            }
        }

        fn assert_component_origins_canonical(entry: &SegmentMetaEntry) {
            let SegmentMetaEntryContent::Immutable(content) = &entry.content else {
                return;
            };
            let seg_id = entry.segment_id();
            let present: Vec<(SegmentComponentKind, SegmentId)> = content
                .component_entries()
                .map(|(_, kind)| (kind, content.component_origin(seg_id, kind)))
                .collect();

            // `canonical` must be idempotent and order-independent.
            let mut reversed = present.clone();
            reversed.reverse();
            assert_eq!(
                content.component_origins,
                ComponentOrigins::canonical(seg_id, present.iter().copied())
            );
            assert_eq!(
                content.component_origins,
                ComponentOrigins::canonical(seg_id, reversed)
            );

            if let Some(origins) = &content.component_origins {
                assert!(origins.overrides.windows(2).all(|w| w[0].0 < w[1].0));
                assert!(
                    origins
                        .overrides
                        .iter()
                        .all(|(_, origin)| *origin != origins.default_origin)
                );
                let mut counts: BTreeMap<[u8; 16], usize> = BTreeMap::new();
                for &(_, origin) in &present {
                    *counts.entry(*origin.uuid_bytes()).or_default() += 1;
                }
                let default_count = counts[origins.default_origin.uuid_bytes()];
                assert!(counts.values().all(|&c| default_count >= c));
            } else {
                assert!(present.iter().all(|(_, origin)| *origin == seg_id));
            }
        }

        fn assert_pintest_invariants(entry: &SegmentMetaEntry) {
            let SegmentMetaEntryContent::Immutable(content) = &entry.content else {
                return;
            };
            let seg_id = entry.segment_id();
            let pintest = entry.pintest_blockno();
            assert!(block_number_is_valid(pintest));
            let pintest_kind = content
                .component_entries()
                .find(|(fe, _)| fe.starting_block == pintest)
                .map(|(_, kind)| kind)
                .expect("pintest_blockno must belong to a present component");
            let has_own_component = content
                .component_entries()
                .any(|(_, kind)| content.component_origin(seg_id, kind) == seg_id);
            if has_own_component {
                assert_eq!(content.component_origin(seg_id, pintest_kind), seg_id);
            }
        }

        fn apply(&mut self, op: Op) {
            match op {
                Op::CreateImmutable { component_mask } => {
                    let id = self.mint_segment_id();
                    let mut content = SegmentMetaEntryImmutable::default();
                    for (bit, &kind) in PERSISTED_KINDS.iter().enumerate() {
                        if (component_mask & (1 << bit)) != 0 {
                            let fe = self.alloc_file(id, kind);
                            set_component(&mut content, kind, Some(fe));
                        }
                    }
                    let entry = SegmentMetaEntry::new_immutable(
                        id,
                        100,
                        pg_sys::InvalidTransactionId,
                        content,
                    );
                    Self::assert_component_origins_canonical(&entry);
                    Self::assert_pintest_invariants(&entry);
                    for kind in PERSISTED_KINDS {
                        let expected = match &entry.content {
                            SegmentMetaEntryContent::Immutable(c) => {
                                c.component_entry(kind).map(|_| ComponentFileId {
                                    origin_segment_id: id,
                                    kind,
                                })
                            }
                            _ => None,
                        };
                        assert_eq!(entry.component_file_id(kind), expected);
                    }
                    self.entries.push(entry);
                }
                Op::CreateMutable => {
                    let id = self.mint_segment_id();
                    let header_block = self.alloc_block();
                    assert!(self.allocated_mutable.insert(header_block));
                    let entry = SegmentMetaEntry::new_mutable(
                        id,
                        10,
                        pg_sys::InvalidTransactionId,
                        SegmentMetaEntryMutable {
                            header_block,
                            num_deleted_docs: 0,
                            frozen: false,
                        },
                    );
                    self.entries.push(entry);
                }
                Op::CopyOnWrite {
                    target_idx,
                    replace_mask,
                    add_mask,
                    drop_mask,
                    retire_parent,
                } => {
                    let candidates: Vec<usize> = self
                        .entries
                        .iter()
                        .enumerate()
                        .filter(|(_, e)| !e.is_deleted() && !e.is_mutable())
                        .map(|(i, _)| i)
                        .collect();
                    if candidates.is_empty() {
                        return;
                    }
                    let parent_idx = candidates[target_idx % candidates.len()];
                    let parent = self.entries[parent_idx].clone();
                    let new_id = self.mint_segment_id();

                    let child = parent.copy_on_write_immutable(new_id, |content| {
                        let mut newly_written = 0u16;
                        // First apply replacements and additions.
                        for (bit, &kind) in PERSISTED_KINDS.iter().enumerate() {
                            let is_present = content.component_entry(kind).is_some();
                            let should_replace = is_present && (replace_mask & (1 << bit)) != 0;
                            let should_add = !is_present && (add_mask & (1 << bit)) != 0;
                            if should_replace || should_add {
                                let fe = self.alloc_file(new_id, kind);
                                set_component(content, kind, Some(fe));
                                newly_written |= 1 << bit;
                            }
                        }
                        // Apply drops to inherited components while keeping at least one component.
                        let mut present_count = content.component_entries().count();
                        for (bit, &kind) in PERSISTED_KINDS.iter().enumerate() {
                            if present_count <= 1 {
                                break;
                            }
                            if (newly_written & (1 << bit)) == 0
                                && content.component_entry(kind).is_some()
                                && (drop_mask & (1 << bit)) != 0
                            {
                                set_component(content, kind, None);
                                present_count -= 1;
                            }
                        }
                    });

                    // Verify every component's origin and backing block matches ground truth.
                    let SegmentMetaEntryContent::Immutable(child_content) = &child.content else {
                        unreachable!();
                    };
                    let SegmentMetaEntryContent::Immutable(parent_content) = &parent.content else {
                        unreachable!();
                    };
                    for &kind in &PERSISTED_KINDS {
                        match child_content.component_entry(kind) {
                            Some(child_fe) => {
                                let expected =
                                    if parent_content.component_entry(kind) == Some(child_fe) {
                                        parent.component_file_id(kind).unwrap()
                                    } else {
                                        ComponentFileId {
                                            origin_segment_id: new_id,
                                            kind,
                                        }
                                    };
                                assert_eq!(child.component_file_id(kind), Some(expected));
                                assert_eq!(
                                    self.allocated_immutable.get(&child_fe.starting_block),
                                    Some(&expected)
                                );
                            }
                            None => {
                                assert_eq!(child.component_file_id(kind), None);
                            }
                        }
                    }

                    Self::assert_component_origins_canonical(&child);
                    Self::assert_pintest_invariants(&child);

                    if retire_parent {
                        self.entries[parent_idx].set_xmax(pg_sys::FrozenTransactionId);
                    }
                    self.entries.push(child);
                }
                Op::LegacyOrphanDelete { target_idx } => {
                    let candidates: Vec<usize> = self
                        .entries
                        .iter()
                        .enumerate()
                        .filter(|(_, e)| !e.is_deleted() && !e.is_mutable())
                        .map(|(i, _)| i)
                        .collect();
                    if candidates.is_empty() {
                        return;
                    }
                    let idx = candidates[target_idx % candidates.len()];
                    let SegmentMetaEntryContent::Immutable(base) = &self.entries[idx].content
                    else {
                        return;
                    };
                    let mut orphan_content = base.clone();
                    orphan_content.component_origins = None;
                    let orphan_id = SegmentId::from_bytes([0; 16]);
                    let old_del = self.alloc_file(orphan_id, SegmentComponentKind::Delete);
                    orphan_content.delete = Some(DeleteEntry {
                        file_entry: old_del,
                        num_deleted_docs: 1,
                    });
                    let orphan = SegmentMetaEntry::new_immutable(
                        orphan_id,
                        self.entries[idx].max_doc(),
                        pg_sys::FrozenTransactionId,
                        orphan_content,
                    );
                    assert!(orphan.is_orphaned_delete());
                    self.entries.push(orphan);
                }
                Op::Retire { target_idx } => {
                    let live: Vec<usize> = self
                        .entries
                        .iter()
                        .enumerate()
                        .filter(|(_, e)| !e.is_deleted())
                        .map(|(i, _)| i)
                        .collect();
                    if live.is_empty() {
                        return;
                    }
                    let idx = live[target_idx % live.len()];
                    self.entries[idx].set_xmax(pg_sys::FrozenTransactionId);
                }
                Op::PinReader { target_idx } => {
                    let live: Vec<usize> = self
                        .entries
                        .iter()
                        .enumerate()
                        .filter(|(_, e)| !e.is_deleted())
                        .map(|(i, _)| i)
                        .collect();
                    if live.is_empty() {
                        return;
                    }
                    let entry = self.entries[live[target_idx % live.len()]].clone();
                    let pintest = entry.pintest_blockno();
                    *self.pinned_blocks.entry(pintest).or_default() += 1;
                    let expected_files = match &entry.content {
                        SegmentMetaEntryContent::Immutable(content) => content
                            .component_entries()
                            .map(|(fe, kind)| {
                                (fe.starting_block, entry.component_file_id(kind).unwrap())
                            })
                            .collect(),
                        SegmentMetaEntryContent::Mutable(_) => Vec::new(),
                    };
                    self.readers.push(ActiveReader {
                        pintest_blockno: pintest,
                        entry,
                        expected_files,
                    });
                }
                Op::UnpinReader { reader_idx } => {
                    if self.readers.is_empty() {
                        return;
                    }
                    let reader = self.readers.swap_remove(reader_idx % self.readers.len());
                    let count = self.pinned_blocks.get_mut(&reader.pintest_blockno).unwrap();
                    *count -= 1;
                    if *count == 0 {
                        self.pinned_blocks.remove(&reader.pintest_blockno);
                    }
                }
                Op::GarbageCollect => self.gc(),
            }
        }

        fn gc(&mut self) {
            let mut removed = Vec::new();
            let mut retained = Vec::new();
            for entry in self.entries.drain(..) {
                let pinned = self.pinned_blocks.contains_key(&entry.pintest_blockno());
                if entry.is_deleted() && !pinned {
                    removed.push(entry);
                } else {
                    retained.push(entry);
                }
            }
            let partition = GarbageCollectionPartition { removed, retained };
            let unreferenced = unreferenced_segment_components(&partition);

            // Every freed block must be currently allocated (catches double-free and bogus blocks).
            for block in unreferenced.immutable_component_blocks {
                assert!(
                    self.allocated_immutable.remove(&block).is_some(),
                    "double-free or unknown immutable block {block}"
                );
                self.free_blocks.push(block);
            }
            for block in unreferenced.mutable_header_blocks {
                assert!(
                    self.allocated_mutable.remove(&block),
                    "double-free or unknown mutable block {block}"
                );
                self.free_blocks.push(block);
            }

            self.entries = partition.retained;

            // Every retained entry's components must still be allocated (catches use-after-free),
            // and no unreferenced block may remain allocated after GC (catches incremental leaks).
            let mut referenced_immutable = HashSet::default();
            let mut referenced_mutable = HashSet::default();
            for entry in &self.entries {
                match &entry.content {
                    SegmentMetaEntryContent::Immutable(content) if entry.is_orphaned_delete() => {
                        if let Some(del) = &content.delete {
                            let block = del.file_entry.starting_block;
                            assert!(self.allocated_immutable.contains_key(&block));
                            referenced_immutable.insert(block);
                        }
                    }
                    SegmentMetaEntryContent::Immutable(content) => {
                        for (fe, kind) in content.component_entries() {
                            assert_eq!(
                                self.allocated_immutable.get(&fe.starting_block),
                                entry.component_file_id(kind).as_ref(),
                                "use-after-free or clobbered component block {}",
                                fe.starting_block
                            );
                            referenced_immutable.insert(fe.starting_block);
                        }
                    }
                    SegmentMetaEntryContent::Mutable(content) => {
                        assert!(self.allocated_mutable.contains(&content.header_block));
                        referenced_mutable.insert(content.header_block);
                    }
                }
            }
            assert_eq!(
                referenced_immutable.len(),
                self.allocated_immutable.len(),
                "unreferenced immutable block leaked after GC"
            );
            assert_eq!(
                referenced_mutable, self.allocated_mutable,
                "unreferenced mutable block leaked after GC"
            );

            // Every active pinned reader's snapshot must still be intact and unmodified.
            for reader in &self.readers {
                match &reader.entry.content {
                    SegmentMetaEntryContent::Immutable(_) => {
                        for &(block, expected_id) in &reader.expected_files {
                            assert_eq!(
                                self.allocated_immutable.get(&block),
                                Some(&expected_id),
                                "pinned reader lost component block {block}"
                            );
                        }
                    }
                    SegmentMetaEntryContent::Mutable(content) => {
                        assert!(self.allocated_mutable.contains(&content.header_block));
                    }
                }
            }
        }
    }

    proptest! {
        #[test]
        fn cow_component_origins_and_mark_and_sweep_gc_invariants(
            ops in prop::collection::vec(op_strategy(), 1..80)
        ) {
            let mut model = Model::new();
            for op in ops {
                model.apply(op);
            }

            // Drain all readers, retire everything, and run final GC: zero leaks must remain.
            model.readers.clear();
            model.pinned_blocks.clear();
            for entry in &mut model.entries {
                entry.set_xmax(pg_sys::FrozenTransactionId);
            }
            model.gc();

            prop_assert!(model.entries.is_empty());
            prop_assert!(model.allocated_immutable.is_empty());
            prop_assert!(model.allocated_mutable.is_empty());
        }
    }
}
