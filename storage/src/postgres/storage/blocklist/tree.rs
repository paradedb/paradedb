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

//! An immutable B+ tree implementation.
//!
//! Suppose records with keys 0 through 199 are stored in four leaf pages. We want
//! to find the page containing key 130 without reading all four pages. Index each
//! page by its first key. If each directory page holds only two entries, we get:
//!
//! ```text
//! root (level 1)
//! ├──   0 -> A (level 0)
//! │          ├──  0 -> leaf a: records with keys   0-39
//! │          └── 40 -> leaf b: records with keys  40-99
//! └── 100 -> B (level 0)
//!            ├── 100 -> leaf c: records with keys 100-159
//!            └── 160 -> leaf d: records with keys 160-199
//! ```
//!
//! To look up key 130:
//! 1. At the root, choose 100 -> B: 100 is the largest start not greater than 130.
//! 2. At B, choose 100 -> leaf c: the next page starts at 160, past our key.
//! 3. Return leaf c; the caller finds record 130 inside it.
//!
//! Only root, B, and leaf c are visited. A and the other leaf pages stay unloaded.
//! Level 0 points to leaf data; higher levels point to lower directory nodes.
//!
//! Add a layer whenever the root would need more pointers than it can hold.
//! With room for two pointers in every node:
//!
//! - 1–2 leaf pages: root -> leaves.
//! - 3–4 leaf pages: root -> nodes -> leaves (as above).
//! - 5–8 leaf pages: root -> nodes -> nodes -> leaves.
//!
//! The caller sets the actual capacities, which can differ for the root and other nodes.

use std::marker::PhantomData;
use std::sync::Arc;

/// An entry mapping a starting key to a child node or leaf page address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry<K, A> {
    /// Starting key covered by this child entry.
    pub start: K,
    /// Storage address of the child node or leaf page.
    pub address: A,
}

/// Half-open key interval `[start, end)` covered by a node or leaf.
#[derive(Debug, Clone, Copy)]
pub struct Bounds<K> {
    /// Inclusive lower bound of keys covered.
    pub start: K,
    /// Optional exclusive upper bound of keys covered.
    pub end: Option<K>,
}

impl<K: Ord + Copy> Bounds<K> {
    fn contains(&self, key: K) -> bool {
        key >= self.start && self.end.is_none_or(|end| key < end)
    }
}

/// Level zero points to caller-defined leaves; higher levels point to directory nodes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node<K, A> {
    pub level: u32,
    pub entries: Vec<Entry<K, A>>,
}

impl<K: Ord + Copy, A: Copy> Node<K, A> {
    /// Builds a tree bottom-up from sorted entries, spilling full nodes via `write`.
    pub fn build(
        entries: Vec<Entry<K, A>>,
        root_capacity: usize,
        page_capacity: usize,
        mut write: impl FnMut(&Self) -> A,
    ) -> Self {
        assert!(root_capacity > 0 && page_capacity > 1);
        assert!(!entries.is_empty());
        assert!(entries.windows(2).all(|pair| pair[0].start < pair[1].start));
        let mut node = Self { level: 0, entries };
        while node.entries.len() > root_capacity {
            let entries = node
                .entries
                .chunks(page_capacity)
                .map(|entries| {
                    let child = Self {
                        level: node.level,
                        entries: entries.to_vec(),
                    };
                    Entry {
                        start: entries[0].start,
                        address: write(&child),
                    }
                })
                .collect();
            node = Self {
                level: node.level + 1,
                entries,
            };
        }
        node
    }
}

/// Interface for reading node entries and levels, whether from memory or pinned pages.
pub trait ReadNode<K: Ord + Copy, A: Copy> {
    /// Returns the tree level of this node (0 points to leaves).
    fn level(&self) -> u32;
    /// Returns the number of entries in this node.
    fn len(&self) -> usize;
    /// Returns the entry at the given index.
    fn entry(&self, index: usize) -> Entry<K, A>;
    /// Returns the partition point for `key`, identifying the child covering `key`.
    fn partition_point(&self, key: K) -> usize;

    /// Verifies that this node's entries are monotonic and satisfy the expected `bounds`.
    fn valid_for(&self, bounds: Bounds<K>) -> bool {
        if self.len() == 0 || self.entry(0).start != bounds.start {
            return false;
        }
        let mut previous = None;
        (0..self.len()).all(|i| {
            let start = self.entry(i).start;
            let valid = bounds.contains(start) && previous.is_none_or(|prev| prev < start);
            previous = Some(start);
            valid
        })
    }
}

impl<K: Ord + Copy, A: Copy> ReadNode<K, A> for Arc<Node<K, A>> {
    fn level(&self) -> u32 {
        self.level
    }
    fn len(&self) -> usize {
        self.entries.len()
    }
    fn entry(&self, index: usize) -> Entry<K, A> {
        self.entries[index]
    }
    fn partition_point(&self, key: K) -> usize {
        self.entries.partition_point(|entry| entry.start <= key)
    }
}

/// Error returned when a tree node fails structural or boundary validation.
#[derive(Debug)]
pub struct InvalidNode;

/// Supplies immutable pages. `read_leaf` validates any known bounds before caching the leaf.
pub trait PageReader<K: Ord + Copy, A: Copy> {
    type Node: ReadNode<K, A>;
    type Leaf;

    /// Reads and validates a directory node at `address`.
    fn read_node(&self, address: A, bounds: Bounds<K>) -> Result<Self::Node, InvalidNode>;
    /// Reads and validates a leaf page at `address`.
    fn read_leaf(&self, address: A, bounds: Bounds<K>) -> Result<Self::Leaf, InvalidNode>;
}

type CachedChild<K, A, L, N> = Option<Box<Child<K, A, L, N>>>;

/// Lazily traverses an immutable B+ tree, caching loaded child nodes and leaves.
#[derive(Debug)]
pub struct TreeReader<K, A, L, N = Arc<Node<K, A>>> {
    node: N,
    address: PhantomData<A>,
    bounds: Bounds<K>,
    children: Vec<CachedChild<K, A, L, N>>,
    current: Option<(usize, Bounds<K>)>,
}

#[derive(Debug)]
enum Child<K, A, L, N> {
    Node(TreeReader<K, A, L, N>),
    Leaf(L),
}

impl<K: Ord + Copy, A: Copy, L, N: ReadNode<K, A>> TreeReader<K, A, L, N> {
    /// Creates a reader rooted at `node` covering keys up to `end`.
    pub fn new(node: N, end: Option<K>) -> Result<Self, InvalidNode> {
        let bounds = Bounds {
            start: if node.len() == 0 {
                return Err(InvalidNode);
            } else {
                node.entry(0).start
            },
            end,
        };
        if !node.valid_for(bounds) {
            return Err(InvalidNode);
        }
        let children = (0..node.len()).map(|_| None).collect();
        Ok(Self {
            node,
            address: PhantomData,
            bounds,
            children,
            current: None,
        })
    }

    /// Traverses the tree to find and return the leaf containing `key`, loading nodes on demand.
    pub fn get<R: PageReader<K, A, Node = N, Leaf = L>>(
        &mut self,
        reader: &R,
        key: K,
    ) -> Result<Option<&mut L>, InvalidNode> {
        if !self.bounds.contains(key) {
            return Ok(None);
        }
        let (pos, bounds) = match self.current {
            Some(current) if current.1.contains(key) => current,
            _ => {
                let pos = self.node.partition_point(key) - 1;
                let bounds = Bounds {
                    start: self.node.entry(pos).start,
                    end: if pos + 1 < self.node.len() {
                        Some(self.node.entry(pos + 1).start)
                    } else {
                        self.bounds.end
                    },
                };
                (pos, bounds)
            }
        };
        if self.children[pos].is_none() {
            let address = self.node.entry(pos).address;
            let child = if self.node.level() == 0 {
                Child::Leaf(reader.read_leaf(address, bounds)?)
            } else {
                let node = reader.read_node(address, bounds)?;
                if node.level() != self.node.level() - 1
                    || node.len() == 0
                    || node.entry(0).start != bounds.start
                {
                    return Err(InvalidNode);
                }
                Child::Node(Self::new(node, bounds.end)?)
            };
            self.children[pos] = Some(Box::new(child));
        }
        self.current = Some((pos, bounds));
        match self.children[pos].as_deref_mut().unwrap() {
            Child::Leaf(leaf) => Ok(Some(leaf)),
            Child::Node(node) => node.get(reader, key),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::ops::Range;

    struct MemoryPages {
        nodes: Vec<Node<u32, usize>>,
        leaves: Vec<Range<u32>>,
        reads: Cell<usize>,
    }

    impl PageReader<u32, usize> for MemoryPages {
        type Node = Arc<Node<u32, usize>>;
        type Leaf = Range<u32>;

        fn read_node(
            &self,
            address: usize,
            _: Bounds<u32>,
        ) -> Result<Arc<Node<u32, usize>>, InvalidNode> {
            self.reads.set(self.reads.get() + 1);
            self.nodes
                .get(address)
                .cloned()
                .map(Arc::new)
                .ok_or(InvalidNode)
        }

        fn read_leaf(
            &self,
            address: usize,
            bounds: Bounds<u32>,
        ) -> Result<Self::Leaf, InvalidNode> {
            self.reads.set(self.reads.get() + 1);
            let leaf = self.leaves.get(address).ok_or(InvalidNode)?;
            assert_eq!(bounds.start, leaf.start);
            assert!(bounds.end.is_none_or(|end| end == leaf.end));
            Ok(leaf.clone())
        }
    }

    #[test]
    fn immutable_tree_rejects_invalid_children() {
        let entries = vec![
            Entry {
                start: 10,
                address: 0,
            },
            Entry {
                start: 20,
                address: 1,
            },
        ];
        let child = Node { level: 0, entries };
        for invalid in [
            Node {
                level: 1,
                ..child.clone()
            },
            Node {
                level: 0,
                entries: vec![Entry {
                    start: 11,
                    address: 0,
                }],
            },
            Node {
                level: 0,
                entries: vec![
                    Entry {
                        start: 10,
                        address: 0,
                    },
                    Entry {
                        start: 30,
                        address: 1,
                    },
                ],
            },
            Node {
                level: 0,
                entries: vec![
                    Entry {
                        start: 10,
                        address: 0,
                    },
                    Entry {
                        start: 10,
                        address: 1,
                    },
                ],
            },
            Node {
                level: 0,
                entries: Vec::new(),
            },
        ] {
            let pages = MemoryPages {
                nodes: vec![invalid],
                leaves: vec![10..20, 20..30],
                reads: Cell::new(0),
            };
            let root = Node {
                level: 1,
                entries: vec![Entry {
                    start: 10,
                    address: 0,
                }],
            };
            let mut tree = TreeReader::new(Arc::new(root), Some(30)).unwrap();
            assert!(tree.get(&pages, 10).is_err());
            assert_eq!(pages.reads.get(), 1);
        }
    }
}

/// Property tests comparing the tree with a linear search over the same leaves.
#[cfg(test)]
mod proptests {
    use super::*;
    use proptest::prelude::*;
    use proptest::sample::Index;
    use std::cell::Cell;
    use std::collections::BTreeMap;
    use std::ops::Range;

    /// A leaf as `read_leaf` returns it: the page that was read, and the keys it was read as
    /// covering. Like a real mapping page, a leaf knows how many keys it holds but not where they
    /// start, so a leaf read with the wrong bounds reports the wrong keys.
    #[derive(Debug, Clone, PartialEq, Eq)]
    struct Leaf {
        address: usize,
        keys: Range<u32>,
    }

    /// Written directory nodes and leaves in memory, counting reads of each.
    struct Pages {
        nodes: Vec<Node<u32, usize>>,
        leaf_lens: Vec<u32>,
        node_reads: Vec<Cell<usize>>,
        leaf_reads: Vec<Cell<usize>>,
    }

    impl Pages {
        fn reads(&self) -> impl Iterator<Item = usize> + '_ {
            self.node_reads
                .iter()
                .chain(&self.leaf_reads)
                .map(Cell::get)
        }
    }

    impl PageReader<u32, usize> for Pages {
        type Node = Arc<Node<u32, usize>>;
        type Leaf = Leaf;

        fn read_node(
            &self,
            address: usize,
            _: Bounds<u32>,
        ) -> Result<Arc<Node<u32, usize>>, InvalidNode> {
            let node = self.nodes.get(address).ok_or(InvalidNode)?;
            self.node_reads[address].set(self.node_reads[address].get() + 1);
            Ok(Arc::new(node.clone()))
        }

        /// Checks the same thing `blocklist::reader::MappingReader::read_leaf` checks: that the
        /// leaf's length reaches a known end.
        fn read_leaf(&self, address: usize, bounds: Bounds<u32>) -> Result<Leaf, InvalidNode> {
            let len = *self.leaf_lens.get(address).ok_or(InvalidNode)?;
            self.leaf_reads[address].set(self.leaf_reads[address].get() + 1);
            let keys = bounds.start..bounds.start + len;
            if bounds.end.is_some_and(|end| end != keys.end) {
                return Err(InvalidNode);
            }
            Ok(Leaf { address, keys })
        }
    }

    /// Leaves of consecutive key ranges, capacities to build the tree with, and whether the
    /// reader is told where the last leaf ends.
    #[derive(Debug, Clone)]
    struct Fixture {
        first: u32,
        leaf_lens: Vec<u32>,
        root_capacity: usize,
        page_capacity: usize,
        known_end: bool,
    }

    impl Fixture {
        fn starts(&self) -> Vec<u32> {
            self.leaf_lens
                .iter()
                .scan(self.first, |next, len| {
                    let start = *next;
                    *next += len;
                    Some(start)
                })
                .collect()
        }

        fn end(&self) -> u32 {
            self.first + self.leaf_lens.iter().sum::<u32>()
        }

        fn build(&self) -> (Pages, Node<u32, usize>) {
            let entries = self
                .starts()
                .into_iter()
                .enumerate()
                .map(|(address, start)| Entry { start, address })
                .collect();
            let mut nodes = Vec::new();
            let root = Node::build(entries, self.root_capacity, self.page_capacity, |node| {
                nodes.push(node.clone());
                nodes.len() - 1
            });
            let pages = Pages {
                node_reads: nodes.iter().map(|_| Cell::new(0)).collect(),
                leaf_reads: self.leaf_lens.iter().map(|_| Cell::new(0)).collect(),
                nodes,
                leaf_lens: self.leaf_lens.clone(),
            };
            (pages, root)
        }

        fn reader(&self, root: &Node<u32, usize>) -> TreeReader<u32, usize, Leaf> {
            TreeReader::new(Arc::new(root.clone()), self.known_end.then(|| self.end()))
                .expect("a built root is valid")
        }

        /// The linear-search answer: the last leaf starting at or before `key`.
        fn expected(&self, key: u32) -> Option<Leaf> {
            if key < self.first || (self.known_end && key >= self.end()) {
                return None;
            }
            let starts = self.starts();
            let address = starts.partition_point(|&start| start <= key) - 1;
            Some(Leaf {
                address,
                keys: starts[address]..starts[address] + self.leaf_lens[address],
            })
        }

        /// Every key the leaves cover, and a few on either side.
        fn keys(&self) -> Range<u32> {
            self.first.saturating_sub(3)..self.end() + 3
        }

        fn key(&self, pick: Index) -> u32 {
            let keys = self.keys();
            keys.start + pick.index(keys.len()) as u32
        }
    }

    fn fixture(max_leaves: usize) -> impl Strategy<Value = Fixture> {
        (
            0u32..1000,
            prop::collection::vec(1u32..20, 1..=max_leaves),
            1usize..8,
            2usize..8,
            any::<bool>(),
        )
            .prop_map(
                |(first, leaf_lens, root_capacity, page_capacity, known_end)| Fixture {
                    first,
                    leaf_lens,
                    root_capacity,
                    page_capacity,
                    known_end,
                },
            )
    }

    fn lookup(tree: &mut TreeReader<u32, usize, Leaf>, pages: &Pages, key: u32) -> Option<Leaf> {
        tree.get(pages, key)
            .expect("an uncorrupted tree is valid")
            .cloned()
    }

    /// What a walk of the built tree found, in key order.
    struct Walked {
        seen_nodes: Vec<bool>,
        /// The (address, start) of each leaf.
        leaves: Vec<(usize, u32)>,
        /// How far below the root each leaf is.
        leaf_depths: Vec<u32>,
        /// The entry counts of the written nodes at each level, left to right.
        node_lens: BTreeMap<u32, Vec<usize>>,
    }

    /// Walks the whole built tree, checking every node's bounds and its level against its parent's.
    fn walk_tree(
        f: &Fixture,
        pages: &Pages,
        root: &Node<u32, usize>,
    ) -> Result<Walked, TestCaseError> {
        let mut walked = Walked {
            seen_nodes: vec![false; pages.nodes.len()],
            leaves: Vec::new(),
            leaf_depths: Vec::new(),
            node_lens: BTreeMap::new(),
        };
        let bounds = Bounds {
            start: f.first,
            end: Some(f.end()),
        };
        walk(pages, root, bounds, 0, &mut walked)?;
        Ok(walked)
    }

    fn walk(
        pages: &Pages,
        node: &Node<u32, usize>,
        bounds: Bounds<u32>,
        depth: u32,
        walked: &mut Walked,
    ) -> Result<(), TestCaseError> {
        prop_assert!(Arc::new(node.clone()).valid_for(bounds));
        for (i, entry) in node.entries.iter().enumerate() {
            if node.level == 0 {
                walked.leaves.push((entry.address, entry.start));
                walked.leaf_depths.push(depth + 1);
                continue;
            }
            let child = &pages.nodes[entry.address];
            prop_assert!(
                !walked.seen_nodes[entry.address],
                "node {} has two parents",
                entry.address
            );
            walked.seen_nodes[entry.address] = true;
            prop_assert_eq!(child.level, node.level - 1);
            walked
                .node_lens
                .entry(child.level)
                .or_default()
                .push(child.entries.len());
            let child_bounds = Bounds {
                start: entry.start,
                end: node
                    .entries
                    .get(i + 1)
                    .map(|next| next.start)
                    .or(bounds.end),
            };
            walk(pages, child, child_bounds, depth + 1, walked)?;
        }
        Ok(())
    }

    /// A change to one written directory node.
    #[derive(Debug, Clone)]
    enum Corruption {
        Level(u32),
        ShiftStart {
            entry: Index,
            delta: i32,
        },
        DropEntry(Index),
        Clear,
        /// Points an entry of a node above level 0 at another directory node.
        Redirect {
            entry: Index,
            to: Index,
        },
    }

    impl Corruption {
        /// Applies the change, returning whether it changed anything.
        fn apply(&self, node: &mut Node<u32, usize>, node_count: usize) -> bool {
            let before = node.clone();
            match *self {
                Corruption::Level(level) => node.level = level,
                Corruption::ShiftStart { entry, delta } => {
                    let entry = &mut node.entries[entry.index(before.entries.len())];
                    entry.start = entry.start.saturating_add_signed(delta);
                }
                Corruption::DropEntry(entry) => {
                    node.entries.remove(entry.index(before.entries.len()));
                }
                Corruption::Clear => node.entries.clear(),
                Corruption::Redirect { entry, to } if node.level > 0 => {
                    node.entries[entry.index(before.entries.len())].address = to.index(node_count);
                }
                Corruption::Redirect { .. } => {}
            }
            *node != before
        }
    }

    fn corruption() -> impl Strategy<Value = Corruption> {
        prop_oneof![
            (0u32..12).prop_map(Corruption::Level),
            (
                any::<Index>(),
                (-5i32..=5).prop_filter("nonzero", |d| *d != 0)
            )
                .prop_map(|(entry, delta)| Corruption::ShiftStart { entry, delta }),
            any::<Index>().prop_map(Corruption::DropEntry),
            Just(Corruption::Clear),
            (any::<Index>(), any::<Index>())
                .prop_map(|(entry, to)| Corruption::Redirect { entry, to }),
        ]
    }

    proptest! {
        /// Property 1: a lookup returns the last leaf starting at or before the key, and nothing
        /// for a key before the first leaf or at or past a known end.
        #[test]
        fn lookup_matches_linear_search(f in fixture(300)) {
            let (pages, root) = f.build();
            for key in f.keys() {
                let mut tree = f.reader(&root);
                prop_assert_eq!(lookup(&mut tree, &pages, key), f.expected(key), "key {}", key);
            }
        }

        /// Property 2: one reader gives the same answers whatever lookups it served before, despite
        /// caching children and remembering its last position.
        #[test]
        fn answers_do_not_depend_on_earlier_lookups(
            f in fixture(300),
            picks in prop::collection::vec(any::<Index>(), 1..300),
        ) {
            let (pages, root) = f.build();
            let mut tree = f.reader(&root);
            for pick in picks {
                let key = f.key(pick);
                prop_assert_eq!(lookup(&mut tree, &pages, key), f.expected(key), "key {}", key);
            }
        }

        /// Property 3: one reader reads each page at most once, and at most `level + 1` pages per
        /// lookup.
        #[test]
        fn each_page_is_read_at_most_once(
            f in fixture(300),
            picks in prop::collection::vec(any::<Index>(), 1..300),
        ) {
            let (pages, root) = f.build();
            let mut tree = f.reader(&root);
            for pick in picks {
                let before: usize = pages.reads().sum();
                lookup(&mut tree, &pages, f.key(pick));
                let read = pages.reads().sum::<usize>() - before;
                prop_assert!(read <= root.level as usize + 1, "one lookup read {} pages", read);
            }
            prop_assert!(pages.reads().all(|reads| reads <= 1));
        }

        /// Property 4: the built tree respects both capacities, steps down one level per node, has
        /// valid bounds everywhere, uses every written node once, reaches every leaf once in key
        /// order with all leaves at the same depth, and is no taller than the root capacity requires.
        #[test]
        fn build_produces_a_valid_minimal_tree(f in fixture(2000)) {
            let (pages, root) = f.build();
            prop_assert!(root.entries.len() <= f.root_capacity);

            let mut entries = f.leaf_lens.len();
            let mut height = 0;
            while entries > f.root_capacity {
                entries = entries.div_ceil(f.page_capacity);
                height += 1;
            }
            prop_assert_eq!(root.level, height);

            let walked = walk_tree(&f, &pages, &root)?;
            prop_assert!(
                walked.seen_nodes.iter().all(|seen| *seen),
                "a written node is unreachable"
            );
            prop_assert!(walked.node_lens.values().flatten().all(|&len| len <= f.page_capacity));
            let expected: Vec<_> = f.starts().into_iter().enumerate().collect();
            prop_assert_eq!(walked.leaves, expected);
            prop_assert!(
                walked.leaf_depths.iter().all(|&depth| depth == root.level + 1),
                "leaves at different depths"
            );
        }

        /// Property 6: at every level below the root, every node but the last is full, so the tree
        /// uses as few directory pages as it can. This replaces a B-tree's half-full minimum: with
        /// no deletes, packing bounds the page count and the last node at a level may be nearly
        /// empty.
        #[test]
        fn build_packs_every_node_but_the_last_in_each_level(f in fixture(2000)) {
            let (pages, root) = f.build();
            let walked = walk_tree(&f, &pages, &root)?;
            for (level, lens) in &walked.node_lens {
                let (_, full) = lens.split_last().expect("a level has a node");
                prop_assert!(
                    full.iter().all(|&len| len == f.page_capacity),
                    "level {} has a non-final node that is not full: {:?}",
                    level,
                    lens
                );
            }
        }

        /// Property 5: after one written directory node is corrupted, every lookup either fails or
        /// returns the right leaf with the right keys.
        ///
        /// The reader knows the end here. Without it nothing checks the last leaf's length, so a
        /// corrupted start on the path to it goes undetected. Entries of level-0 nodes are not
        /// redirected: a leaf does not record its start, so a leaf address pointing at another leaf
        /// of the same length cannot be detected.
        #[test]
        fn corruption_never_routes_to_a_wrong_leaf(
            f in fixture(40).prop_map(|f| Fixture { known_end: true, ..f }),
            target in any::<Index>(),
            corruption in corruption(),
        ) {
            let (mut pages, root) = f.build();
            prop_assume!(!pages.nodes.is_empty());
            let node_count = pages.nodes.len();
            let node = &mut pages.nodes[target.index(node_count)];
            prop_assume!(corruption.apply(node, node_count));
            for key in f.keys() {
                let mut tree = f.reader(&root);
                if let Ok(leaf) = tree.get(&pages, key) {
                    prop_assert_eq!(leaf.cloned(), f.expected(key), "key {}", key);
                }
            }
        }
    }
}
