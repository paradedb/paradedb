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

//! Stores the tree beside a component's existing compressed page map.
//!
//! ```text
//! Header page
//!   original 16-byte metadata -> data chain + compressed map chain
//!   directory root: BDIR | version=2 | level | (logical start, block)...
//!
//! Small: header root -> compressed map -> data
//! Large: header root -> directory page -> ... -> compressed map -> data
//! ```
//!
//! For example, a level-1 entry (100, 72) leads to directory block 72. Its level-0
//! entry (120, 900) leads to map block 900. Looking up logical page 130 follows
//! those two blocks, then decodes page 130's data address from the map.
//!
//! Extra directory pages use the same format as the root. Numbers are 4-byte
//! little-endian integers. Used page bytes determine entry count; neighboring
//! entries, parent ranges, or component length determine range ends.
//!
//! The header's next-page link chains all extra directory pages for cleanup.
//! Existing data/map chains stay unchanged. Old formats remain readable, and a
//! missing or unsupported directory falls back to walking the original map.

use super::tree::{Bounds, Entry, Node, ReadNode};
use crate::postgres::storage::block::{
    BM25PageSpecialData, LinkedListData, block_number_is_valid, bm25_max_free_space,
};
use crate::postgres::storage::buffer::BufferManager;
use bytemuck::{Pod, Zeroable};
use pgrx::pg_sys;
use tantivy::directory::OwnedBytes;

const MAGIC: &[u8; 4] = b"BDIR";
const VERSION: u32 = 2;
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
struct DirectoryHeader {
    magic: [u8; 4],
    version: u32,
    level: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
struct DirectoryEntry {
    start: u32,
    block: pg_sys::BlockNumber,
}

const HEADER_SIZE: usize = size_of::<DirectoryHeader>();
const ENTRY_SIZE: usize = size_of::<DirectoryEntry>();
// The root shares the component header page, leaving less room for entries
// than a standalone directory page.
pub(super) const ROOT_CAPACITY: usize =
    (bm25_max_free_space() - size_of::<LinkedListData>() - HEADER_SIZE) / ENTRY_SIZE;
const PAGE_CAPACITY: usize = (bm25_max_free_space() - HEADER_SIZE) / ENTRY_SIZE;
/// Maximum root level for `u32` logical page numbers. With 8 KiB pages, level 2
/// covers about 1 billion map pages; level 3 exceeds the 4.3 billion addressable
/// pages. Level 0 already points to map pages, so level 3 means four directory levels.
pub(super) const MAX_LEVEL: u32 = 3;

/// A shared directory root for one component's compressed page map.
/// Level-0 entries point to map pages; higher levels point to directory pages.
/// The root is stored beside the component header on the same Postgres page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Directory {
    bytes: OwnedBytes,
}

impl From<Node<u32, pg_sys::BlockNumber>> for Directory {
    fn from(node: Node<u32, pg_sys::BlockNumber>) -> Self {
        Self::decode(OwnedBytes::new(Self::encode_node(&node)))
            .expect("invalid block map directory")
    }
}

impl Directory {
    pub(super) fn build(
        bman: &mut BufferManager,
        entries: Vec<Entry<u32, pg_sys::BlockNumber>>,
    ) -> (Self, pg_sys::BlockNumber) {
        let mut overflow = pg_sys::InvalidBlockNumber;
        let node = Node::build(entries, ROOT_CAPACITY, PAGE_CAPACITY, |node| {
            pgrx::check_for_interrupts();
            let mut buffer = bman.new_buffer();
            let block = buffer.number();
            let mut page = buffer.init_page();
            assert!(page.append_bytes(&Self::encode_node(node)));
            page.special_mut::<BM25PageSpecialData>().next_blockno = overflow;
            overflow = block;
            block
        });
        assert!(
            node.level <= MAX_LEVEL,
            "block map directory exceeds addressable depth"
        );
        (Self::from(node), overflow)
    }

    /// Reads and validates a directory root from bytes stored on the component header page.
    pub fn read(bytes: OwnedBytes, first_block: pg_sys::BlockNumber) -> Option<Self> {
        if bytes.len() > bm25_max_free_space() {
            return None;
        }
        if bytes.len() < size_of::<LinkedListData>() {
            return None;
        }
        let directory = Self::decode(bytes.slice(size_of::<LinkedListData>()..bytes.len()))?;
        if directory.entry(0).start != 0
            || (directory.level() == 0 && directory.entry(0).address != first_block)
        {
            return None;
        }
        Some(directory)
    }

    pub(super) fn decode(bytes: OwnedBytes) -> Option<Self> {
        if bytes.len() > bm25_max_free_space() || bytes.len() < HEADER_SIZE + ENTRY_SIZE {
            return None;
        }
        let header: &DirectoryHeader = bytemuck::try_from_bytes(&bytes[..HEADER_SIZE]).ok()?;
        if &header.magic != MAGIC
            || u32::from_le(header.version) != VERSION
            || u32::from_le(header.level) > MAX_LEVEL
        {
            return None;
        }
        let entries: &[DirectoryEntry] = bytemuck::try_cast_slice(&bytes[HEADER_SIZE..]).ok()?;
        if entries
            .iter()
            .any(|entry| !block_number_is_valid(u32::from_le(entry.block)))
            || entries
                .windows(2)
                .any(|pair| u32::from_le(pair[0].start) >= u32::from_le(pair[1].start))
        {
            return None;
        }
        Some(Self { bytes })
    }

    fn header(&self) -> &DirectoryHeader {
        bytemuck::from_bytes(&self.bytes[..HEADER_SIZE])
    }

    fn entries(&self) -> &[DirectoryEntry] {
        bytemuck::cast_slice(&self.bytes[HEADER_SIZE..])
    }

    /// Returns the raw encoded directory bytes stored in the root.
    pub fn encode(&self) -> &[u8] {
        &self.bytes
    }

    fn encode_node(node: &Node<u32, pg_sys::BlockNumber>) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(HEADER_SIZE + node.entries.len() * ENTRY_SIZE);
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&VERSION.to_le_bytes());
        bytes.extend_from_slice(&node.level.to_le_bytes());
        for entry in &node.entries {
            bytes.extend_from_slice(&entry.start.to_le_bytes());
            bytes.extend_from_slice(&entry.address.to_le_bytes());
        }
        bytes
    }
}

impl ReadNode<u32, pg_sys::BlockNumber> for Directory {
    fn level(&self) -> u32 {
        u32::from_le(self.header().level)
    }

    fn len(&self) -> usize {
        self.entries().len()
    }

    fn entry(&self, index: usize) -> Entry<u32, pg_sys::BlockNumber> {
        let entry = &self.entries()[index];
        Entry {
            start: u32::from_le(entry.start),
            address: u32::from_le(entry.block),
        }
    }

    fn valid_for(&self, bounds: Bounds<u32>) -> bool {
        let entries = self.entries();
        let Some(first) = entries.first() else {
            return false;
        };
        let last = entries.last().unwrap();
        u32::from_le(first.start) == bounds.start
            && bounds.end.is_none_or(|end| u32::from_le(last.start) < end)
    }

    fn partition_point(&self, key: u32) -> usize {
        self.entries()
            .partition_point(|entry| u32::from_le(entry.start) <= key)
    }
}

/// Property tests comparing `Directory`, which reads a node in place from page bytes, with the
/// in-memory `Node` it was encoded from.
#[cfg(test)]
mod proptests {
    use super::*;
    use proptest::prelude::*;
    use std::sync::Arc;

    fn node(
        level: u32,
        entries: Vec<(u32, pg_sys::BlockNumber)>,
    ) -> Node<u32, pg_sys::BlockNumber> {
        Node {
            level,
            entries: entries
                .into_iter()
                .map(|(start, address)| Entry { start, address })
                .collect(),
        }
    }

    fn decode(node: &Node<u32, pg_sys::BlockNumber>) -> Option<Directory> {
        Directory::decode(OwnedBytes::new(Directory::encode_node(node)))
    }

    fn valid_block() -> impl Strategy<Value = pg_sys::BlockNumber> {
        1..pg_sys::InvalidBlockNumber
    }

    /// Nodes `decode` should accept: a level it supports, and strictly increasing starts with
    /// valid blocks, as many as fit on a page.
    fn well_formed_node() -> impl Strategy<Value = Node<u32, pg_sys::BlockNumber>> {
        (
            0..=MAX_LEVEL,
            prop::collection::btree_set(any::<u32>(), 1..=PAGE_CAPACITY),
            prop::collection::vec(valid_block(), PAGE_CAPACITY),
        )
            .prop_map(|(level, starts, blocks)| {
                node(level, starts.into_iter().zip(blocks).collect())
            })
    }

    /// Nodes with valid blocks whose starts are drawn from a small range, so they are often out of
    /// order or repeated, and sometimes sorted.
    fn any_node() -> impl Strategy<Value = Node<u32, pg_sys::BlockNumber>> {
        (
            0..=MAX_LEVEL,
            prop::collection::vec((0u32..64, valid_block()), 0..12),
            any::<bool>(),
        )
            .prop_map(|(level, mut entries, sort)| {
                if sort {
                    entries.sort_unstable_by_key(|&(start, _)| start);
                }
                node(level, entries)
            })
    }

    /// Bounds that often start at the node's first start, so that both outcomes are common.
    fn bounds_for(first: Option<u32>) -> impl Strategy<Value = Bounds<u32>> {
        (
            prop_oneof![Just(first.unwrap_or(0)), 0u32..64],
            prop::option::of(0u32..70),
        )
            .prop_map(|(start, end)| Bounds { start, end })
    }

    proptest! {
        /// A well-formed node decodes, and the directory reads back its level and entries, and
        /// routes every key to the same entry.
        #[test]
        fn decoded_directory_matches_its_node(node in well_formed_node(), keys in prop::collection::vec(any::<u32>(), 1..50)) {
            let directory = decode(&node).expect("a well-formed node decodes");
            prop_assert_eq!(directory.level(), node.level);
            prop_assert_eq!(directory.len(), node.entries.len());
            for (i, entry) in node.entries.iter().enumerate() {
                prop_assert_eq!(directory.entry(i), *entry);
            }
            let node = Arc::new(node);
            let starts = node.entries.iter().map(|entry| entry.start);
            for key in keys.into_iter().chain(starts) {
                prop_assert_eq!(directory.partition_point(key), node.partition_point(key), "key {}", key);
            }
        }

        /// A node passes `decode` and `Directory::valid_for` exactly when it passes the generic
        /// `ReadNode::valid_for`, which checks every entry. `Directory::valid_for` checks only the
        /// first and last entries and relies on `decode` to have rejected starts out of order.
        #[test]
        fn directory_accepts_exactly_what_the_generic_check_accepts(
            (node, bounds) in any_node().prop_flat_map(|node| {
                let bounds = bounds_for(node.entries.first().map(|entry| entry.start));
                (Just(node), bounds)
            }),
        ) {
            let directory = decode(&node).is_some_and(|directory| directory.valid_for(bounds));
            let generic = Arc::new(node.clone()).valid_for(bounds);
            prop_assert_eq!(directory, generic, "bounds {:?}", bounds);
        }
    }

    /// Page bytes laid out like an encoded node, with each field possibly wrong.
    #[derive(Debug, Clone)]
    struct RawNode {
        magic: [u8; 4],
        version: u32,
        level: u32,
        entries: Vec<(u32, pg_sys::BlockNumber)>,
        /// Bytes after the last entry, too few to be another entry.
        trailing: usize,
    }

    impl RawNode {
        fn bytes(&self) -> Vec<u8> {
            let mut bytes = Vec::new();
            bytes.extend_from_slice(&self.magic);
            bytes.extend_from_slice(&self.version.to_le_bytes());
            bytes.extend_from_slice(&self.level.to_le_bytes());
            for (start, block) in &self.entries {
                bytes.extend_from_slice(&start.to_le_bytes());
                bytes.extend_from_slice(&block.to_le_bytes());
            }
            bytes.resize(bytes.len() + self.trailing, 0xAB);
            bytes
        }

        /// Whether `decode` should accept these bytes, written from the format description
        /// rather than from `decode`.
        fn well_formed(&self) -> bool {
            let len = HEADER_SIZE + self.entries.len() * ENTRY_SIZE + self.trailing;
            &self.magic == MAGIC
                && self.version == VERSION
                && self.level <= MAX_LEVEL
                && !self.entries.is_empty()
                && self.trailing == 0
                && len <= bm25_max_free_space()
                && self
                    .entries
                    .iter()
                    .all(|&(_, block)| block != 0 && block != pg_sys::InvalidBlockNumber)
                && self.entries.windows(2).all(|pair| pair[0].0 < pair[1].0)
        }
    }

    /// Entries whose starts climb by small steps that are sometimes zero or negative, and whose
    /// blocks are sometimes 0 or `InvalidBlockNumber`.
    fn noisy_entries() -> impl Strategy<Value = Vec<(u32, pg_sys::BlockNumber)>> {
        let step = prop_oneof![20 => 1i64..4, 1 => Just(0i64), 1 => Just(-1i64)];
        let block = prop_oneof![
            20 => valid_block(),
            1 => Just(0),
            1 => Just(pg_sys::InvalidBlockNumber),
        ];
        (0u32..8, prop::collection::vec((step, block), 0..12)).prop_map(|(first, entries)| {
            let mut start = i64::from(first);
            entries
                .into_iter()
                .map(|(step, block)| {
                    start = (start + step).max(0);
                    (start as u32, block)
                })
                .collect()
        })
    }

    /// Sorted entries with valid blocks, numbering one fewer than fit on a page to one more.
    fn entries_near_page_capacity() -> impl Strategy<Value = Vec<(u32, pg_sys::BlockNumber)>> {
        (PAGE_CAPACITY - 1..=PAGE_CAPACITY + 1)
            .prop_map(|count| (1..=count as u32).map(|i| (i, i)).collect())
    }

    fn raw_node() -> impl Strategy<Value = RawNode> {
        (
            prop_oneof![10 => Just(*MAGIC), 1 => any::<[u8; 4]>()],
            prop_oneof![10 => Just(VERSION), 1 => any::<u32>()],
            0..=MAX_LEVEL + 2,
            prop_oneof![10 => noisy_entries(), 1 => entries_near_page_capacity()],
            prop_oneof![10 => Just(0usize), 1 => 1..ENTRY_SIZE],
        )
            .prop_map(|(magic, version, level, entries, trailing)| RawNode {
                magic,
                version,
                level,
                entries,
                trailing,
            })
    }

    proptest! {
        /// `decode` accepts page bytes exactly when they are well-formed: the right magic and
        /// version, a supported level, at least one entry, whole entries only, no more than fit on
        /// a page, valid blocks, and strictly increasing starts. What it accepts it keeps byte
        /// for byte.
        #[test]
        fn decode_accepts_exactly_well_formed_bytes(raw in raw_node()) {
            let bytes = raw.bytes();
            let decoded = Directory::decode(OwnedBytes::new(bytes.clone()));
            prop_assert_eq!(decoded.is_some(), raw.well_formed());
            if let Some(directory) = decoded {
                prop_assert_eq!(directory.encode(), &bytes[..]);
            }
        }
    }
}
