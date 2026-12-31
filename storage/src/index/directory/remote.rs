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

mod cache;
use super::build::BuildDirectory;
use super::mvcc::MvccSatisfies;
use crate::api::{HashMap, HashSet};
use crate::index::open_index;
use crate::index::reader::io_stats::{S3Stats, Trace};
use crate::postgres::access::check_planner_permissions;
use crate::postgres::catalog::paradedb_index_oids;
use crate::postgres::customscan::mpp::interrupt::{
    cancel_pending, handle_read_cancel, is_main_thread, read_cancel_pending,
};
use crate::postgres::customscan::mpp::run_on_main_thread;
use crate::postgres::rel::PgSearchRelation;
use crate::postgres::storage::LinkedBytesList;
use crate::postgres::storage::block::{
    FileEntry, SegmentFileDetails, SegmentMetaEntry, SegmentMetaEntryContent,
    SegmentMetaEntryImmutable, bm25_max_free_space,
};
use crate::postgres::storage::metadata::MetaPage;
use anyhow::{Context, Error as AnyError, Result, bail, ensure};
pub use cache::Scratch;
use cache::{Pin, Probe};
use paradedb_s3::{
    BLOCK_BYTES, DigestBytes, GetObserver, MalformedGet, Object, Profile, RequestCancelled, Store,
    digest, part_bytes,
};
use parking_lot::Mutex;
use pgrx::{GucContext, GucFlags, GucRegistry, GucSetting, pg_sys};
use pgrx::{
    PgSubXactCallbackEvent, PgXactCallbackEvent, register_subxact_callback, register_xact_callback,
};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::VecDeque;
use std::collections::hash_map::Entry;
use std::ffi::{CString, c_char};
use std::io::{self, Write};
use std::ops::Range;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tantivy::directory::{FileHandle, FileSlice, OwnedBytes};
use tantivy::index::{SegmentComponent, SegmentId, SegmentMetaInventory};
use tantivy::{Directory, HasLen, IndexMeta, Result as TantivyResult, TantivyError};

const FORMAT: u8 = 1;
const RANGE_BLOCKS: usize = 32;
const MAX_CONCURRENT_GETS: usize = 2;
const WINDOW_BYTES: usize = 8 * 1024 * 1024;
const WINDOW_ENTRIES: usize = 64;
const WINDOW_BLOCKS: usize = WINDOW_BYTES / BLOCK_BYTES;
// Merges interleave the dictionary, postings and positions for every active input.
const STREAMS_PER_INPUT: usize = 3;
const VERIFY_ATTEMPTS: usize = 2;
const TRAILER: usize = size_of::<u64>();
static PROFILES: GucSetting<Option<CString>> = GucSetting::<Option<CString>>::new(None);

pub fn init() {
    cache::init();
    GucRegistry::define_string_guc(
        c"paradedb.s3_profiles",
        c"Named S3 storage profiles",
        c"JSON specifying buckets, regions and prefixes.",
        &PROFILES,
        GucContext::Sighup,
        GucFlags::SUPERUSER_ONLY,
    );
}

pub fn configured() -> bool {
    PROFILES.get().is_some_and(|value| !value.is_empty())
}

pub fn profile(name: &str) -> Result<Profile> {
    let json = PROFILES.get().context("no S3 profiles configured")?;
    let mut profiles: HashMap<String, Profile> =
        serde_json::from_slice(json.as_bytes()).context("invalid paradedb.s3_profiles")?;
    let profile = profiles
        .remove(name)
        .with_context(|| format!("unknown or disabled S3 profile {name}"))?;
    ensure!(
        !profile.bucket.is_empty() && !profile.region.is_empty() && !name.is_empty(),
        "invalid S3 profile"
    );
    if let Some(endpoint) = &profile.endpoint {
        let host = endpoint
            .strip_prefix("https://")
            .or_else(|| {
                endpoint
                    .strip_prefix("http://")
                    .filter(|host| host.starts_with("127.0.0.1:"))
            })
            .context("S3 endpoints require HTTPS outside loopback")?;
        ensure!(
            !host.is_empty() && !host.contains(['@', '?', '#', '/']),
            "invalid S3 endpoint"
        );
    }
    Ok(profile)
}

fn stalled() {
    if is_main_thread() {
        pgrx::warning!("S3 request stalled, waiting for completion");
    }
}

fn interrupted() -> bool {
    is_main_thread() && cancel_pending()
}

thread_local! {
    static MERGE_READS: Cell<bool> = const { Cell::new(false) };
}

/// The merger releases its input reservations before processing interrupts.
pub(crate) fn with_merge_reads<T>(f: impl FnOnce() -> TantivyResult<T>) -> TantivyResult<T> {
    let previous = MERGE_READS.replace(true);
    let result = catch_unwind(AssertUnwindSafe(f));
    MERGE_READS.set(previous);
    match result {
        Ok(value) => value,
        Err(payload) if payload.is::<RequestCancelled>() => Err(TantivyError::Cancelled),
        Err(payload) => resume_unwind(payload),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    index: pg_sys::Oid,
    file: pg_sys::Oid,
    profile: Option<String>,
    min_segment_size: u64,
}

impl Target {
    pub fn enabled(&self) -> bool {
        self.profile.is_some()
    }

    fn should_upload(&self, bytes: u64) -> bool {
        self.enabled() && bytes >= self.min_segment_size
    }

    pub fn migration_size(&self, entry: &SegmentMetaEntry) -> Option<u64> {
        let SegmentMetaEntryContent::Immutable(content) = &entry.content else {
            return None;
        };
        if content.remote.base || entry.is_deleted() {
            return None;
        }
        let bytes = entry.byte_size()
            - content
                .delete
                .map_or(0, |mask| mask.file_entry.total_bytes as u64);
        self.should_upload(bytes).then_some(bytes)
    }
}

type OriginalTargets = HashMap<(pg_sys::Oid, pg_sys::Oid), (pg_sys::SubTransactionId, Target)>;

thread_local! {
    static ORIGINAL_TARGETS: RefCell<Option<OriginalTargets>> = const { RefCell::new(None) };
}

pub fn defer_profile_change(index: &PgSearchRelation) {
    let target = Target::from(index);
    let subid = unsafe { pg_sys::GetCurrentSubTransactionId() };
    ORIGINAL_TARGETS.with_borrow_mut(|saved| {
        let targets = saved.get_or_insert_with(|| {
            for event in [
                PgXactCallbackEvent::Commit,
                PgXactCallbackEvent::Abort,
                PgXactCallbackEvent::Prepare,
            ] {
                register_xact_callback(event, || ORIGINAL_TARGETS.set(None));
            }
            // Subtransaction IDs increase, including across released nested savepoints.
            register_subxact_callback(PgSubXactCallbackEvent::AbortSub, |aborted, _| {
                ORIGINAL_TARGETS.with_borrow_mut(|saved| {
                    if let Some(targets) = saved {
                        targets.retain(|_, (subid, _)| *subid < aborted);
                    }
                });
            });
            HashMap::default()
        });
        targets
            .entry((target.index, target.file))
            .or_insert((subid, target));
    });
}

pub fn upload_profile(index: &PgSearchRelation) -> Option<String> {
    Target::from(index).profile
}

impl From<&PgSearchRelation> for Target {
    fn from(index: &PgSearchRelation) -> Self {
        #[cfg(feature = "pg15")]
        let file = index.rd_node.relNode;
        #[cfg(not(feature = "pg15"))]
        let file = index.rd_locator.relNumber;
        ORIGINAL_TARGETS.with_borrow(|saved| {
            saved
                .as_ref()
                .and_then(|targets| targets.get(&(index.oid(), file)))
                .map(|(_, target)| target.clone())
                .unwrap_or_else(|| Self {
                    index: index.oid(),
                    file,
                    profile: index.options().s3_profile(),
                    min_segment_size: index.options().s3_min_segment_size(),
                })
        })
    }
}

pub fn validate_index(index: &PgSearchRelation) -> Result<()> {
    let Some(name) = index.options().s3_profile() else {
        return Ok(());
    };
    ensure!(
        unsafe { (*index.rd_rel).relpersistence } == pg_sys::RELPERSISTENCE_PERMANENT as c_char,
        "S3 requires a permanent logged index"
    );
    Store::new(profile(&name)?, interrupted, stalled).validate()
}

#[derive(Debug, Serialize, Deserialize)]
struct Descriptor {
    format: u8,
    profile: String,
    location: Profile,
    object: Object,
    footer_start: usize,
    footer_hash: DigestBytes,
    footer_blocks: Vec<DigestBytes>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Component {
    name: String,
    offset: usize,
    length: usize,
}

#[derive(Debug, Serialize, Deserialize)]
struct Footer {
    files: Vec<Component>,
    checksums: Vec<DigestBytes>,
}

type Files = Vec<(PathBuf, Arc<dyn FileHandle>)>;

fn read_parts(files: &Files, range: Range<usize>) -> Result<Vec<u8>> {
    let mut bytes = Vec::with_capacity(range.len());
    let mut offset = 0usize;
    for (_, file) in files {
        let end = offset
            .checked_add(file.len())
            .context("S3 segment too large")?;
        let start = range.start.max(offset);
        let stop = range.end.min(end);
        if start < stop {
            bytes.extend_from_slice(&file.read_bytes(start - offset..stop - offset)?);
        }
        offset = end;
        if offset >= range.end {
            break;
        }
    }
    ensure!(bytes.len() == range.len(), "short staged S3 component");
    Ok(bytes)
}

#[derive(Default)]
pub(super) struct Prepared {
    pub migration: bool,
    pub files: HashMap<PathBuf, FileEntry>,
    pub references: Vec<Vec<u8>>,
}

fn upload(index: &PgSearchRelation, files: Files, prepared: &mut Prepared) -> Result<()> {
    if files.is_empty() {
        return Ok(());
    }
    let name = upload_profile(index).context("S3 profile unset")?;
    let location = profile(&name)?;
    let store = Store::new(location.clone(), interrupted, stalled);
    let mut footer = Footer {
        files: Vec::new(),
        checksums: Vec::new(),
    };
    let mut offset = 0usize;
    for (path, file) in &files {
        footer.files.push(Component {
            name: path
                .extension()
                .context("missing component name")?
                .to_string_lossy()
                .into_owned(),
            offset,
            length: file.len(),
        });
        offset = offset
            .checked_add(file.len())
            .context("S3 segment too large")?;
    }
    part_bytes(
        offset
            .checked_add(TRAILER)
            .context("S3 segment too large")?,
    )?;
    for first in (0..offset).step_by(BLOCK_BYTES) {
        pgrx::check_for_interrupts();
        footer.checksums.push(digest(&read_parts(
            &files,
            first..(first + BLOCK_BYTES).min(offset),
        )?));
    }
    let mut tail = serde_json::to_vec(&footer)?;
    tail.extend_from_slice(&(tail.len() as u64).to_le_bytes());
    let uuid = SegmentId::generate_random().uuid_string();
    let key = format!("{}{uuid}", location.key_prefix());
    let object = store.upload(key, offset + tail.len(), |range| {
        let mut bytes = read_parts(&files, range.start.min(offset)..range.end.min(offset))?;
        ensure!(
            range.start.is_multiple_of(BLOCK_BYTES)
                && bytes.chunks(BLOCK_BYTES).map(digest).eq(footer
                    .checksums
                    .iter()
                    .skip(range.start / BLOCK_BYTES)
                    .take(bytes.len().div_ceil(BLOCK_BYTES))
                    .copied()),
            "S3 source changed during upload"
        );
        if range.end > offset {
            bytes.extend_from_slice(&tail[range.start.saturating_sub(offset)..range.end - offset]);
        }
        Ok(bytes)
    })?;
    let descriptor = Descriptor {
        format: FORMAT,
        profile: name,
        location,
        object,
        footer_start: offset,
        footer_hash: digest(&tail),
        footer_blocks: tail.chunks(BLOCK_BYTES).map(digest).collect(),
    };
    let block = u32::try_from(prepared.references.len())?;
    prepared.references.push(serde_json::to_vec(&descriptor)?);
    for (path, file) in files {
        prepared.files.insert(
            path,
            FileEntry {
                starting_block: block,
                total_bytes: file.len(),
            },
        );
    }
    Ok(())
}

pub(super) fn save_reference(
    index: &PgSearchRelation,
    bytes: &[u8],
) -> Result<pg_sys::BlockNumber> {
    let mut writer = LinkedBytesList::create_with_fsm(index).writer();
    let block = writer.header_blockno();
    writer.write_all(bytes)?;
    writer.finalize_and_write()?;
    Ok(block)
}

pub(super) fn prepare(
    index: &PgSearchRelation,
    target: &Target,
    stage: &BuildDirectory,
    meta: &IndexMeta,
    inputs: &HashMap<SegmentId, SegmentMetaEntry>,
    local: &mut HashMap<PathBuf, FileEntry>,
    prepared: &mut Prepared,
) -> Result<()> {
    let mut local_files = Files::new();
    let mut staged: HashMap<SegmentId, Vec<PathBuf>> = HashMap::default();
    for path in stage.segment_files(meta.segments.iter().map(|s| s.id())) {
        staged
            .entry(path.segment_id().unwrap())
            .or_default()
            .push(path);
    }
    for segment in &meta.segments {
        let id = segment.id();
        let Some(paths) = staged.remove(&id) else {
            continue;
        };
        let mut base = Files::new();
        let mut masks = Files::new();
        for path in paths {
            let group = match path.component_type() {
                Some(SegmentComponent::Delete) => &mut masks,
                Some(SegmentComponent::Store | SegmentComponent::TempStore) => {
                    stage.delete(&path)?;
                    continue;
                }
                _ => &mut base,
            };
            let file = stage.get_file_handle(&path)?;
            stage.delete(&path)?;
            group.push((path, file));
        }
        let remote = if !base.is_empty() {
            target.should_upload(base.iter().map(|(_, file)| file.len() as u64).sum())
        } else if !masks.is_empty() {
            let entry = inputs.get(&id).context("missing base for delete mask")?;
            let SegmentMetaEntryContent::Immutable(content) = &entry.content else {
                bail!("delete mask requires an immutable base");
            };
            content.remote.base
        } else {
            continue;
        };
        for group in [base, masks] {
            if remote {
                upload(index, group, prepared)?;
            } else {
                local_files.extend(group);
            }
        }
    }
    // Verify every upload before allocating permanent pages for a mixed VACUUM.
    for (path, file) in local_files {
        let source = FileSlice::new(file);
        let mut writer = LinkedBytesList::create_with_fsm(index).writer();
        let entry = FileEntry {
            starting_block: writer.header_blockno(),
            total_bytes: source.len(),
        };
        for chunk in source.stream_file_chunks() {
            pgrx::check_for_interrupts();
            writer.write_all(&chunk?)?;
        }
        writer.finalize_and_write()?;
        local.insert(path, entry);
    }
    Ok(())
}

#[derive(Debug, Default)]
struct Window<K, V> {
    entries: VecDeque<(K, V, usize, u64)>,
    bytes: usize,
    clock: u64,
}

impl<K: Eq, V> Window<K, V> {
    const fn new() -> Self {
        Self {
            entries: VecDeque::new(),
            bytes: 0,
            clock: 0,
        }
    }

    fn get(&mut self, key: &K) -> Option<&V> {
        self.find(|k, _| k == key).map(|(_, v)| v)
    }

    fn find(&mut self, matches: impl Fn(&K, &V) -> bool) -> Option<(&K, &V)> {
        let slot = self.entries.iter().position(|(k, v, _, _)| matches(k, v))?;
        if slot > 0 {
            let entry = self.entries.remove(slot).unwrap();
            self.entries.push_front(entry);
        }
        self.clock += 1;
        let (key, value, _, touched) = &mut self.entries[0];
        *touched = self.clock;
        Some((key, value))
    }

    fn remove(&mut self, key: &K) -> Option<V> {
        let slot = self.entries.iter().position(|(k, _, _, _)| k == key)?;
        let (_, value, bytes, _) = self.entries.remove(slot)?;
        self.bytes -= bytes;
        Some(value)
    }

    fn insert(&mut self, key: K, value: V, bytes: usize) {
        if bytes > WINDOW_BYTES {
            return;
        }
        self.remove(&key);
        while self.entries.len() >= WINDOW_ENTRIES || self.bytes + bytes > WINDOW_BYTES {
            self.bytes -= self.entries.pop_back().unwrap().2;
        }
        self.bytes += bytes;
        self.clock += 1;
        self.entries.push_front((key, value, bytes, self.clock));
    }
}

#[derive(Debug, Default)]
struct Streams {
    recent: Window<(DigestBytes, usize), Vec<u8>>,
    rejected: VecDeque<(DigestBytes, usize, u64)>,
    merging: HashMap<pg_sys::BlockNumber, VecDeque<(usize, Vec<u8>)>>,
}

impl Streams {
    fn get(&mut self, reader: &Reader, range: Range<usize>) -> Option<&[u8]> {
        if let Some(buffers) = self.merging.get(&reader.block) {
            return buffers.iter().find_map(|(base, bytes)| {
                bytes.get(range.start.checked_sub(*base)?..range.end.checked_sub(*base)?)
            });
        }
        let ((_, base), bytes) = self.recent.find(|(id, base), bytes| {
            *base <= range.start && range.end <= *base + bytes.len() && *id == reader.identity
        })?;
        bytes.get(range.start - *base..range.end - *base)
    }

    fn admit_prefix(&mut self, reader: &Reader, base: usize, len: usize, tail: usize) -> bool {
        let mut bytes = len + tail;
        let mut entries = 1 + usize::from(tail > 0);
        if self.recent.bytes + bytes <= WINDOW_BYTES
            && self.recent.entries.len() + entries <= WINDOW_ENTRIES
        {
            return true;
        }
        let previous = self
            .rejected
            .iter()
            .position(|(id, pos, _)| *pos == base && *id == reader.identity)
            .and_then(|slot| self.rejected.remove(slot))
            .map(|(_, _, when)| when);
        // Only protect entries used since this prefix was last rejected, newest first.
        for ((id, pos), _, size, touched) in &self.recent.entries {
            if previous.is_some_and(|when| *touched <= when) {
                break;
            }
            if len == BLOCK_BYTES
                && *id == reader.identity
                && *pos / BLOCK_BYTES == base / BLOCK_BYTES
            {
                continue;
            }
            bytes += size;
            entries += 1;
            if bytes > WINDOW_BYTES || entries > WINDOW_ENTRIES {
                self.rejected.truncate(WINDOW_BLOCKS - 1);
                self.rejected
                    .push_front((reader.identity, base, self.recent.clock));
                return false;
            }
        }
        true
    }

    fn insert(&mut self, reader: &Reader, base: usize, start: usize, data: Cow<'_, [u8]>) {
        let inputs = self.merging.len();
        if let Some(buffers) = self.merging.get_mut(&reader.block) {
            let len = data.len().min(WINDOW_BYTES / inputs / STREAMS_PER_INPUT);
            let offset = start.saturating_sub(base).min(data.len() - len);
            buffers.push_front((base + offset, data[offset..offset + len].to_vec()));
            buffers.truncate(STREAMS_PER_INPUT);
        } else if self.merging.is_empty() {
            if data.len() == BLOCK_BYTES
                && self.recent.bytes < self.recent.entries.len() * BLOCK_BYTES
            {
                self.recent.entries.retain(|((id, pos), _, bytes, _)| {
                    if *id == reader.identity && *pos / BLOCK_BYTES == base / BLOCK_BYTES {
                        self.recent.bytes -= *bytes;
                        return false;
                    }
                    true
                });
            } else if data.len() == SECTOR_BYTES
                && self.get(reader, base..base + data.len()).is_some()
            {
                return;
            }
            let data = data.into_owned();
            let bytes = data.capacity();
            self.recent.insert((reader.identity, base), data, bytes);
        }
    }
}

type StreamWindow = Arc<Mutex<Streams>>;

thread_local! {
    static PLAN_WINDOW: RefCell<Option<OnceCell<StreamWindow>>> = const { RefCell::new(None) };
}

pub struct PlanningReads(Option<OnceCell<StreamWindow>>);

impl PlanningReads {
    pub fn enter() -> Self {
        Self(PLAN_WINDOW.replace(Some(OnceCell::new())))
    }
}

// We intentionally do NOT use `impl_safe_drop!` here because the Rust window must be restored on unwind without PostgreSQL calls.
impl Drop for PlanningReads {
    fn drop(&mut self) {
        PLAN_WINDOW.set(self.0.take());
    }
}

const SECTOR_BYTES: usize = pg_sys::BLCKSZ as usize;
const SECTOR_BUDGET: usize = WINDOW_BYTES / 8;
const SECTOR_SLOTS: usize = SECTOR_BUDGET / size_of::<Option<Sector>>();
// Prefer one block read once the slices cover a quarter of a block, even if scattered.
const DENSE_SECTORS: usize = BLOCK_BYTES / SECTOR_BYTES / 4;

enum CachedRead {
    Block,
    Observe,
    Learn,
    Sector(DigestBytes),
}

#[derive(Clone, Copy)]
struct Sector {
    block: DigestBytes,
    offset: usize,
    hash: Option<DigestBytes>,
}

impl Sector {
    fn requires_block(start: usize, end: usize, base: usize) -> bool {
        let lo = start.max(base);
        let hi = end.min(base.saturating_add(BLOCK_BYTES));
        hi.saturating_sub(lo) > SECTOR_BYTES
    }

    fn slots(key: &DigestBytes) -> impl Iterator<Item = [usize; 2]> {
        (0..BLOCK_BYTES)
            .step_by(SECTOR_BYTES)
            .map(|offset| Self::pair(key, offset))
    }

    fn pair(key: &DigestBytes, offset: usize) -> [usize; 2] {
        // Aligned and crossing slices can start in the same sector.
        let hash = u32::from_le_bytes(key[..size_of::<u32>()].try_into().unwrap()) as usize;
        let index = hash ^ (2 * (offset / SECTOR_BYTES));
        [index % SECTOR_SLOTS, (index ^ 1) % SECTOR_SLOTS]
    }

    fn slot(key: &DigestBytes, offset: usize) -> usize {
        Self::pair(key, offset)[usize::from(!offset.is_multiple_of(SECTOR_BYTES))]
    }
}

struct Metadata {
    footers: Window<DigestBytes, Arc<Footer>>,
    sectors: Vec<Option<Sector>>,
}

static METADATA: Mutex<Metadata> = Mutex::new(Metadata {
    footers: Window::new(),
    sectors: Vec::new(),
});

impl Metadata {
    fn insert(&mut self, key: DigestBytes, footer: Arc<Footer>, bytes: usize) {
        self.footers.insert(key, footer, bytes);
        if self.footers.bytes > WINDOW_BYTES - SECTOR_BUDGET {
            self.sectors = Vec::new();
        }
    }

    fn prefer_block(&mut self, key: &DigestBytes) {
        if !self.sectors.is_empty() {
            for index in Sector::slots(key).flatten() {
                let slot = &mut self.sectors[index];
                if slot.is_some_and(|sector| sector.block == *key) {
                    *slot = None;
                }
            }
        }
    }

    fn lookup(&self, key: &DigestBytes, offset: usize) -> CachedRead {
        if self.sectors.is_empty() {
            return CachedRead::Observe;
        }
        let mut samples = 0;
        for index in Sector::slots(key).flatten() {
            if self.sectors[index].is_some_and(|sector| sector.block == *key) {
                samples += 1;
                if samples >= DENSE_SECTORS {
                    return CachedRead::Block;
                }
            }
        }
        if samples == 0 {
            return CachedRead::Observe;
        }
        self.sectors[Sector::slot(key, offset)]
            .filter(|s| s.block == *key && s.offset == offset)
            .and_then(|s| s.hash)
            .map_or(CachedRead::Learn, CachedRead::Sector)
    }

    fn remember(&mut self, slot: usize, sector: Sector) {
        if self.footers.bytes <= WINDOW_BYTES - SECTOR_BUDGET {
            self.sectors.resize(SECTOR_SLOTS, None);
            self.sectors[slot] = Some(sector);
        }
    }
}

#[derive(Debug)]
struct Reader {
    block: pg_sys::BlockNumber,
    identity: DigestBytes,
    descriptor: Descriptor,
    store: Store,
    footer: OnceLock<Arc<Footer>>,
    admit: bool,
    trace: Option<Trace>,
    window: StreamWindow,
}

#[derive(Debug, Default)]
pub(super) struct Readers {
    readers: Mutex<HashMap<pg_sys::BlockNumber, Arc<Reader>>>,
    window: StreamWindow,
}

impl Readers {
    pub fn prepare_merge(&self, inputs: impl Iterator<Item = pg_sys::BlockNumber>) {
        let mut active: HashMap<_, _> = inputs.map(|block| (block, VecDeque::new())).collect();
        if active.len() > WINDOW_BYTES / BLOCK_BYTES / STREAMS_PER_INPUT {
            // A shared LRU would evict every stream before the next common term.
            let readers = self.readers.lock();
            let mut window = self.window.lock();
            let share = (WINDOW_BYTES / active.len()).min(BLOCK_BYTES);
            for (block, buffers) in &mut active {
                if window.recent.entries.is_empty() {
                    break;
                }
                // Vector validation may already have read this entire input.
                if let Some(reader) = readers.get(block)
                    && reader.descriptor.footer_start <= share
                    && let Some(bytes) = window.recent.remove(&(reader.identity, 0))
                {
                    buffers.push_back((0, bytes));
                }
            }
            window.recent = Window::new();
            window.merging = active;
        }
    }

    pub fn remove(&self, block: pg_sys::BlockNumber) {
        self.readers.lock().remove(&block);
        self.window.lock().merging.remove(&block);
    }

    pub fn open(
        &self,
        index: &PgSearchRelation,
        entry: FileEntry,
        path: &Path,
        style: &MvccSatisfies,
        trace: Option<Trace>,
    ) -> Result<Arc<dyn FileHandle>> {
        let mut map = self.readers.lock();
        let block = entry.starting_block;
        if let Entry::Vacant(slot) = map.entry(block) {
            let (identity, descriptor, store, trace, window) =
                run_on_main_thread(|_| -> Result<_> {
                    check_planner_permissions();
                    let bytes = unsafe { LinkedBytesList::open(index, block).read_all() };
                    let descriptor: Descriptor = serde_json::from_slice(&bytes)?;
                    ensure!(descriptor.format == FORMAT, "unsupported S3 descriptor");
                    let current = profile(&descriptor.profile)?;
                    ensure!(
                        current.bucket == descriptor.location.bucket
                            && current.region == descriptor.location.region
                            && current.endpoint == descriptor.location.endpoint,
                        "S3 profile no longer matches stored location"
                    );
                    let store = Store::new(current, read_cancel_pending, stalled);
                    Ok((
                        digest(&bytes),
                        descriptor,
                        store,
                        trace.or_else(Trace::current_explain),
                        PLAN_WINDOW.with_borrow(|window| {
                            window
                                .as_ref()
                                .map(|w| w.get_or_init(StreamWindow::default).clone())
                        }),
                    ))
                })?;
            let admit = matches!(
                style,
                MvccSatisfies::Snapshot
                    | MvccSatisfies::LargestSegment
                    | MvccSatisfies::ParallelWorker(_)
            );
            slot.insert(Arc::new(Reader {
                block,
                identity,
                descriptor,
                store,
                footer: OnceLock::new(),
                admit,
                trace,
                window: if admit {
                    window.unwrap_or_else(|| self.window.clone())
                } else {
                    self.window.clone()
                },
            }));
        }
        Ok(Arc::new(Handle {
            reader: map[&block].clone(),
            file: path
                .extension()
                .context("missing S3 extension")?
                .to_string_lossy()
                .into_owned(),
            len: entry.total_bytes,
            positions_end: AtomicUsize::new(0),
        }))
    }
}

impl Reader {
    fn record(&self, stats: S3Stats) {
        if let Some(trace) = &self.trace {
            trace.record_s3(stats);
        }
    }

    fn block_key(&self, pos: usize, hash: &DigestBytes) -> DigestBytes {
        const POS: usize = size_of::<DigestBytes>();
        const HASH: usize = POS + size_of::<usize>();
        let mut key = [0; HASH + size_of::<DigestBytes>()];
        key[..POS].copy_from_slice(&self.identity);
        key[POS..HASH].copy_from_slice(&pos.to_le_bytes());
        key[HASH..].copy_from_slice(hash);
        digest(&key)
    }

    fn transfer<T>(
        &self,
        read: impl FnOnce(Option<GetObserver>, &mut Duration) -> Result<T>,
    ) -> Result<T> {
        let observer = self.trace.as_ref().map(|_| GetObserver::default());
        let start = Instant::now();
        let mut local = Duration::ZERO;
        let result = read(observer.clone(), &mut local);
        let (requests, bytes) = observer.map(GetObserver::finish).unwrap_or_default();
        self.record(S3Stats {
            requests,
            bytes,
            download_us: start.elapsed().saturating_sub(local).as_micros() as u64,
            ..Default::default()
        });
        result
    }

    fn verify(&self, result: Result<Vec<u8>>, expected: &[DigestBytes]) -> Result<Vec<u8>> {
        let mut verified_bytes = 0;
        let verified = result.as_ref().is_ok_and(|data| {
            data.chunks(BLOCK_BYTES)
                .map(|bytes| {
                    verified_bytes += bytes.len() as u64;
                    digest(bytes)
                })
                .eq(expected.iter().copied())
        });
        self.record(S3Stats {
            verified_bytes,
            ..Default::default()
        });

        let data = result?;
        ensure!(verified, MalformedGet::Checksum);
        Ok(data)
    }

    fn download(
        &self,
        mut range: Range<usize>,
        mut expected: &[DigestBytes],
        required_end: usize,
        mut initial_failure: Option<AnyError>,
    ) -> Result<Vec<u8>> {
        for attempt in 1..=VERIFY_ATTEMPTS {
            ensure!(!read_cancel_pending(), RequestCancelled);
            let failure = if let Some(error) = initial_failure.take() {
                error
            } else {
                let result = self.transfer(|observer, _| {
                    self.store
                        .read_with_progress(&self.descriptor.object, range.clone(), observer)
                });
                match self.verify(result, expected) {
                    Ok(data) => return Ok(data),
                    Err(error) => error,
                }
            };
            if attempt == VERIFY_ATTEMPTS
                || failure.is::<RequestCancelled>()
                || range.end <= required_end && !failure.is::<MalformedGet>()
            {
                return Err(failure);
            }
            // Retry only the required range if the optional block failed.
            if range.end > required_end {
                range.end = required_end;
                expected = &expected[..expected.len() - 1];
            }
        }
        unreachable!()
    }

    fn read_cached(
        &self,
        pin: &Pin,
        pos: usize,
        key: DigestBytes,
        hash: DigestBytes,
        len: usize,
        wanted: Range<usize>,
    ) -> Option<(usize, Vec<u8>)> {
        let aligned = wanted.start / SECTOR_BYTES * SECTOR_BYTES;
        let offset = if wanted.end > aligned + SECTOR_BYTES {
            wanted.start
        } else {
            aligned
        };
        let narrow =
            self.admit && len == BLOCK_BYTES && !wanted.is_empty() && wanted.len() <= SECTOR_BYTES;
        let read = if narrow {
            let pressure = {
                let window = self.window.lock();
                let recent = &window.recent;
                recent.entries.len() == WINDOW_ENTRIES
                    && recent.bytes + BLOCK_BYTES <= WINDOW_BYTES
                    && recent.entries.iter().any(|((id, base), _, _, _)| {
                        *id == self.identity && *base / BLOCK_BYTES == pos / BLOCK_BYTES
                    })
            };
            if pressure {
                CachedRead::Block
            } else {
                METADATA.lock().lookup(&key, offset)
            }
        } else {
            CachedRead::Block
        };
        let (range, expected) = match read {
            CachedRead::Sector(hash) => (offset..offset + SECTOR_BYTES, hash),
            _ => (0..len, hash),
        };
        let bytes = pin.read(range.clone()).ok()?;
        let valid = digest(&bytes) == expected;
        self.record(S3Stats {
            hits: u64::from(valid),
            verified_bytes: bytes.len() as u64,
            ..Default::default()
        });
        if !valid {
            return None;
        }
        if matches!(read, CachedRead::Observe | CachedRead::Learn) {
            // Wider reads already verify the whole block, so they retire the sample.
            let hash = matches!(read, CachedRead::Learn)
                .then(|| digest(&bytes[offset..offset + SECTOR_BYTES]));
            METADATA.lock().remember(
                Sector::slot(&key, offset),
                Sector {
                    block: key,
                    offset,
                    hash,
                },
            );
        }
        Some((range.start, bytes))
    }

    fn blocks(
        &self,
        span: Range<usize>,
        wanted: Range<usize>,
        hashes: &[DigestBytes],
        read_ahead: bool,
        mut cached: &[usize],
        mut emit: impl FnMut(usize, Cow<'_, [u8]>),
    ) -> Result<bool> {
        let Range { start, end: limit } = span;
        ensure!(
            start <= limit
                && (limit - start).div_ceil(BLOCK_BYTES) + usize::from(read_ahead) == hashes.len(),
            "invalid S3 block span"
        );
        let required = hashes.len() - usize::from(read_ahead);
        let mut cacheable = self.admit;
        let byte_range = |span: &Range<usize>| {
            let end = if span.end > required {
                limit + BLOCK_BYTES
            } else {
                start.saturating_add(span.end * BLOCK_BYTES).min(limit)
            };
            start + span.start * BLOCK_BYTES..end
        };
        let mut i = 0;
        while i < required {
            ensure!(!read_cancel_pending(), RequestCancelled);
            let mut spans = Vec::<Range<usize>>::new();
            let mut pins = Vec::new();
            for (j, hash) in hashes.iter().enumerate().skip(i) {
                if pins.len() == RANGE_BLOCKS {
                    break;
                }
                if j > 0 && j.is_multiple_of(RANGE_BLOCKS) {
                    ensure!(!read_cancel_pending(), RequestCancelled);
                }
                let adjacent = spans.last().is_some_and(|span| span.end == j);
                // Don't hold a reservation to search a long tail or split a later run.
                if !adjacent
                    && (spans.len() == MAX_CONCURRENT_GETS
                        || j == required
                        || !pins.is_empty() && required - j > RANGE_BLOCKS - pins.len())
                {
                    break;
                }
                let pos = start + j * BLOCK_BYTES;
                if cached.first() == Some(&(pos / BLOCK_BYTES)) {
                    cached = &cached[1..];
                    i += 1;
                    continue;
                }
                let key = self.block_key(pos, hash);
                if self.admit && Sector::requires_block(wanted.start, wanted.end, pos) {
                    METADATA.lock().prefer_block(&key);
                }
                let pin = match cache::probe(key, self.admit) {
                    Probe::Bypass => {
                        cacheable = false;
                        None
                    }
                    Probe::Fill(pin) => Some(pin),
                    Probe::Busy => {
                        if pins.is_empty() {
                            #[cfg(feature = "pg_test")]
                            tests::cancel_at(c"pg_search.test_cancel_s3_wait_offset", pos);
                            let begin = Instant::now();
                            cache::wait()?;
                            self.record(S3Stats {
                                wait_us: begin.elapsed().as_micros() as u64,
                                ..Default::default()
                            });
                        }
                        break;
                    }
                    Probe::Hit(_) if j == required || !pins.is_empty() && wanted.is_empty() => {
                        break;
                    }
                    Probe::Hit(pin) => {
                        let len = (limit - pos).min(BLOCK_BYTES);
                        let requested = wanted.start.saturating_sub(pos)
                            ..wanted.end.saturating_sub(pos).min(len);
                        let Some((offset, bytes)) =
                            self.read_cached(&pin, pos, key, *hash, len, requested)
                        else {
                            pin.invalidate();
                            break;
                        };
                        emit(pos + offset, Cow::Owned(bytes));
                        i += 1;
                        continue;
                    }
                };
                if adjacent {
                    spans.last_mut().unwrap().end += 1;
                } else {
                    #[cfg(feature = "pg_test")]
                    tests::cancel_at(c"pg_search.test_cancel_s3_offset", pos);
                    spans.push(j..j + 1);
                }
                pins.push(pin);
                i += 1;
            }
            let mut publish = |index: usize, data: Vec<u8>| {
                let offset = start + spans[index].start * BLOCK_BYTES;
                let first_pin = if index == 0 { 0 } else { spans[0].len() };
                for (block, (bytes, pin)) in data
                    .chunks(BLOCK_BYTES)
                    .zip(&mut pins[first_pin..])
                    .enumerate()
                {
                    if let Some(pin) = pin.take() {
                        pin.publish(bytes);
                    }
                    emit(offset + block * BLOCK_BYTES, Cow::Borrowed(bytes));
                }
            };
            let mut failures = [None, None];
            if let [left, right] = spans.as_slice() {
                ensure!(!read_cancel_pending(), RequestCancelled);
                self.transfer(|observer, local| {
                    self.store.read_pair(
                        &self.descriptor.object,
                        byte_range(left),
                        byte_range(right),
                        observer,
                        |index, result| {
                            let begin = Instant::now();
                            match self.verify(result, &hashes[spans[index].clone()]) {
                                Ok(data) => publish(index, data),
                                Err(error) => failures[index] = Some(error),
                            }
                            *local += begin.elapsed();
                        },
                    )
                })?;
            }
            for (index, span) in spans.iter().enumerate() {
                if spans.len() == MAX_CONCURRENT_GETS && failures[index].is_none() {
                    continue;
                }
                let data = self.download(
                    byte_range(span),
                    &hashes[span.clone()],
                    limit,
                    failures[index].take(),
                )?;
                publish(index, data);
            }
        }
        Ok(cacheable)
    }

    fn footer(&self) -> Result<&Footer> {
        if let Some(footer) = self.footer.get() {
            return Ok(footer);
        }
        let d = &self.descriptor;
        let cached = if self.admit {
            METADATA.lock().footers.get(&self.identity).cloned()
        } else {
            None
        };
        let mut tail = Vec::new();
        let cacheable = self.blocks(
            d.footer_start..d.object.length,
            0..0,
            &d.footer_blocks,
            false,
            &[],
            |_, bytes| {
                if cached.is_none() {
                    tail.extend_from_slice(&bytes)
                }
            },
        )?;
        // The descriptor pins both the verified blocks and the already checked whole-footer hash.
        if let Some(footer) = cached {
            return Ok(self.footer.get_or_init(|| footer));
        }
        ensure!(digest(&tail) == d.footer_hash, "invalid S3 footer hash");
        ensure!(tail.len() >= TRAILER, "truncated S3 footer");
        let (body, trailer) = tail.split_at(tail.len() - TRAILER);
        ensure!(
            u64::from_le_bytes(trailer.try_into()?) == body.len() as u64,
            "invalid S3 trailer"
        );
        self.record(S3Stats {
            footer_decodes: 1,
            ..Default::default()
        });
        let mut footer: Footer = serde_json::from_slice(body)?;
        let mut offset = 0usize;
        for file in &footer.files {
            ensure!(file.offset == offset, "invalid S3 component offset");
            offset = offset
                .checked_add(file.length)
                .context("S3 component overflow")?;
        }
        ensure!(
            offset == d.footer_start && footer.checksums.len() == offset.div_ceil(BLOCK_BYTES),
            "invalid S3 footer"
        );
        footer.checksums.shrink_to_fit();
        let footer = Arc::new(footer);
        if cacheable {
            let bytes = footer.checksums.capacity() * size_of::<DigestBytes>()
                + footer.files.capacity() * size_of::<Component>()
                + footer
                    .files
                    .iter()
                    .map(|f| f.name.capacity())
                    .sum::<usize>();
            METADATA.lock().insert(self.identity, footer.clone(), bytes);
        }
        Ok(self.footer.get_or_init(|| footer))
    }
}

#[derive(Debug)]
struct Handle {
    reader: Arc<Reader>,
    file: String,
    len: usize,
    positions_end: AtomicUsize,
}

impl HasLen for Handle {
    fn len(&self) -> usize {
        self.len
    }
}

impl Handle {
    fn bytes(&self, range: Range<usize>) -> Result<OwnedBytes> {
        ensure!(
            range.start <= range.end && range.end <= self.len,
            "invalid S3 file range"
        );
        if range.is_empty() {
            return Ok(OwnedBytes::empty());
        }
        let footer = self.reader.footer()?;
        let file = footer
            .files
            .iter()
            .find(|f| f.name == self.file)
            .context("missing S3 component")?;
        ensure!(file.length == self.len, "S3 component length mismatch");
        let start = file.offset + range.start;
        let end = file.offset + range.end;
        let mut result = vec![0; range.len()];
        let mut first = start / BLOCK_BYTES;
        let last = end.div_ceil(BLOCK_BYTES);
        let sequential = self.reader.admit
            && self.file == "pos"
            && self.positions_end.swap(range.end, Ordering::Relaxed) == range.start
            && range.start != 0
            && range.len() == BLOCK_BYTES;
        let initial = first;
        let mut cached = Vec::new();
        for batch in (initial..last).step_by(RANGE_BLOCKS) {
            ensure!(!read_cancel_pending(), RequestCancelled);
            let mut window = self.reader.window.lock();
            for block in batch..last.min(batch + RANGE_BLOCKS) {
                let base = block * BLOCK_BYTES;
                let span = start.max(base)..end.min(base.saturating_add(BLOCK_BYTES));
                if let Some(bytes) = window.get(&self.reader, span.clone()) {
                    result[span.start - start..span.end - start].copy_from_slice(bytes);
                    if block == first {
                        first += 1;
                    } else {
                        cached.push(block);
                    }
                }
            }
        }
        let read_ahead = sequential
            && first < last
            && cached.last() != Some(&(last - 1))
            && last < (file.offset + file.length) / BLOCK_BYTES
            && self
                .reader
                .window
                .lock()
                .get(&self.reader, last * BLOCK_BYTES..(last + 1) * BLOCK_BYTES)
                .is_none();
        if self.reader.admit && range.len() > SECTOR_BYTES && !METADATA.lock().sectors.is_empty() {
            for block in (initial..first).chain(cached.iter().copied()) {
                let pos = block * BLOCK_BYTES;
                if Sector::requires_block(start, end, pos) {
                    let key = self.reader.block_key(pos, &footer.checksums[block]);
                    METADATA.lock().prefer_block(&key);
                }
            }
        }
        if first < last {
            let limit = last
                .saturating_mul(BLOCK_BYTES)
                .min(self.reader.descriptor.footer_start);
            let keep_prefix = self.reader.admit && range.len() < WINDOW_BYTES;
            let mut tail_bytes = if cached.last() == Some(&(last - 1)) {
                0
            } else {
                limit - (last - 1) * BLOCK_BYTES
            };
            self.reader.blocks(
                first * BLOCK_BYTES..limit,
                start..end,
                &footer.checksums[first..last + usize::from(read_ahead)],
                read_ahead,
                &cached,
                |base, data| {
                    if base < end {
                        let lo = start.max(base);
                        let hi = end.min(base + data.len());
                        result[lo - start..hi - start].copy_from_slice(&data[lo - base..hi - base]);
                    }
                    let tail = base + data.len() >= end;
                    if tail || keep_prefix {
                        if tail {
                            tail_bytes = 0;
                        }
                        let mut window = self.reader.window.lock();
                        if tail || window.admit_prefix(&self.reader, base, data.len(), tail_bytes) {
                            window.insert(&self.reader, base, start, data);
                        }
                    }
                },
            )?;
        }
        Ok(OwnedBytes::new(result))
    }
}
impl FileHandle for Handle {
    fn storage_block_len(&self) -> Option<usize> {
        // Price vector reads in the same logical pages as local indexes.
        Some(if self.file == "vec" {
            bm25_max_free_space()
        } else {
            BLOCK_BYTES
        })
    }

    fn read_bytes(&self, range: Range<usize>) -> io::Result<OwnedBytes> {
        self.bytes(range).map_err(|e| {
            if e.is::<RequestCancelled>() {
                if MERGE_READS.get() {
                    resume_unwind(Box::new(RequestCancelled));
                }
                handle_read_cancel();
            }
            io::Error::other(format!("S3 component {}: {e:#}", self.file))
        })
    }
}

pub fn usage(name: &str) -> Result<(i64, i64, i64)> {
    ensure!(
        unsafe { pg_sys::superuser() },
        "S3 usage requires a superuser"
    );
    let location = profile(name)?;
    let prefix = location.key_prefix();
    let mut active = HashSet::default();
    let mut local_bytes = 0i64;
    for oid in paradedb_index_oids() {
        let Some(index) = PgSearchRelation::try_open(oid, pg_sys::AccessShareLock as _) else {
            continue;
        };
        let meta = MetaPage::open(&index);
        if !meta.has_s3_objects() && index.options().s3_profile().as_deref() != Some(name) {
            continue;
        }
        let mut included = index.options().s3_profile().as_deref() == Some(name);
        let mut seen = HashSet::default();
        let directory = MvccSatisfies::Snapshot.directory(&index);
        open_index(directory.clone())?.load_metas()?;
        for segment in directory.all_entries().into_values() {
            let SegmentMetaEntryContent::Immutable(entry) = segment.content else {
                continue;
            };
            for (file, component) in entry.file_entries() {
                let remote = if component == SegmentComponent::Delete {
                    entry.remote.mask
                } else {
                    entry.remote.base
                };
                if !remote || !seen.insert(file.starting_block) {
                    continue;
                }
                let bytes =
                    unsafe { LinkedBytesList::open(&index, file.starting_block).read_all() };
                let reference: Descriptor = serde_json::from_slice(&bytes)?;
                if reference.location.bucket == location.bucket
                    && reference.location.endpoint == location.endpoint
                    && reference.object.key.starts_with(&prefix)
                {
                    active.insert((reference.object.key, reference.object.version));
                    included = true;
                }
            }
        }
        if included {
            let pages = unsafe {
                pg_sys::RelationGetNumberOfBlocksInFork(
                    index.as_ptr(),
                    pg_sys::ForkNumber::MAIN_FORKNUM,
                )
            };
            local_bytes += i64::from(pages) * i64::from(pg_sys::BLCKSZ);
        }
    }
    let mut referenced = 0;
    let mut unused = 0;
    Store::new(location, interrupted, stalled).visit_versions(|key, version, size| {
        if active.contains(&(key, version)) {
            referenced += size
        } else {
            unused += size
        }
    })?;
    Ok((referenced, unused, local_bytes))
}

pub fn migrate(index: &PgSearchRelation, source: SegmentMetaEntry) -> Result<()> {
    let id = SegmentId::generate_random();
    let directory = MvccSatisfies::Mergeable.directory(index);
    let reader = open_index(directory.clone())?;
    let mut previous = reader.load_metas()?;
    previous
        .segments
        .retain(|segment| segment.id() == source.segment_id());
    ensure!(previous.segments.len() == 1, "migration input retired");
    ensure!(
        directory.all_entries().get(&source.segment_id()) == Some(&source),
        "S3 migration input changed"
    );
    let mut updated = source.as_tantivy();
    updated.segment_id = id;
    let meta = IndexMeta {
        segments: vec![updated.track(&SegmentMetaInventory::default())],
        ..previous.clone()
    };
    let mut entries = Prepared::default();
    let mut base = Vec::new();
    let mut masks = Vec::new();
    for path in source.get_component_paths() {
        let component = path.component_type().context("missing S3 component type")?;
        let out = SegmentMetaEntryImmutable::path(&id.uuid_string(), component.clone());
        let target = if component == SegmentComponent::Delete {
            if let SegmentMetaEntryContent::Immutable(content) = source.content
                && content.remote.mask
            {
                let mut file = content.delete.context("missing S3 mask")?.file_entry;
                let bytes = unsafe { LinkedBytesList::open(index, file.starting_block).read_all() };
                file.starting_block = u32::try_from(entries.references.len())?;
                entries.references.push(bytes);
                entries.files.insert(out, file);
                continue;
            }
            &mut masks
        } else {
            &mut base
        };
        target.push((out, directory.get_file_handle(&path)?));
    }
    upload(index, base, &mut entries)?;
    upload(index, masks, &mut entries)?;
    entries.migration = true;
    directory.save_metas(&meta, &previous, &mut entries)?;
    Ok(())
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use super::*;
    use pgrx::prelude::*;

    use std::ffi::CStr;
    use std::ptr;

    pub(super) fn cancel_at(setting: &CStr, offset: usize) {
        if is_main_thread() {
            unsafe {
                let value = pg_sys::GetConfigOptionByName(setting.as_ptr(), ptr::null_mut(), true);
                if !value.is_null() && CStr::from_ptr(value).to_str().unwrap().parse() == Ok(offset)
                {
                    pg_sys::QueryCancelPending = 1;
                    pg_sys::InterruptPending = 1;
                }
            }
        }
    }

    fn fixture_reader(key: &str, length: usize, tail: &[u8]) -> Reader {
        assert!(unsafe { pg_sys::superuser() });
        let location = profile("test").unwrap();
        assert!(
            location
                .endpoint
                .as_ref()
                .is_some_and(|s| s.starts_with("http://127.0.0.1:"))
        );
        let descriptor = Descriptor {
            format: FORMAT,
            profile: "test".into(),
            object: Object {
                key: key.into(),
                version: "v0".into(),
                length: length + tail.len(),
            },
            footer_start: length,
            footer_hash: digest(tail),
            footer_blocks: tail.chunks(BLOCK_BYTES).map(digest).collect(),
            location: location.clone(),
        };
        Reader {
            block: 0,
            identity: digest(&serde_json::to_vec(&descriptor).unwrap()),
            descriptor,
            store: Store::new(location, read_cancel_pending, stalled),
            footer: OnceLock::new(),
            admit: true,
            trace: Some(Trace::s3_only()),
            window: StreamWindow::default(),
        }
    }

    #[pg_extern]
    fn test_s3_footer_working_set() {
        const CHECKSUM_COUNTS: [usize; 8] = [5272, 16434, 20720, 23505, 22070, 23429, 32504, 34590];
        let mut readers = Vec::new();
        for count in CHECKSUM_COUNTS {
            let length = count * BLOCK_BYTES;
            let footer = Footer {
                files: vec![Component {
                    name: "vec".into(),
                    offset: 0,
                    length,
                }],
                checksums: vec![[0; size_of::<DigestBytes>()]; count],
            };
            let mut tail = serde_json::to_vec(&footer).unwrap();
            tail.extend_from_slice(&(tail.len() as u64).to_le_bytes());
            let reader = fixture_reader("footers", length, &tail);
            for (i, bytes) in tail.chunks(BLOCK_BYTES).enumerate() {
                let key = reader.block_key(length + i * BLOCK_BYTES, &digest(bytes));
                let Probe::Fill(pin) = cache::probe(key, true) else {
                    panic!("test fixture needs a cold shared cache");
                };
                pin.publish(bytes);
            }
            assert_eq!(reader.footer().unwrap().checksums.len(), count);
            readers.push(reader);
        }
        let mut hits = 0;
        for mut reader in readers {
            let before = reader.footer.take().unwrap();
            reader.footer().unwrap();
            hits += usize::from(Arc::ptr_eq(&before, reader.footer.get().unwrap()));
        }
        assert_eq!(hits, CHECKSUM_COUNTS.len());
        let mut meta = METADATA.lock();
        meta.remember(
            0,
            Sector {
                block: [0; size_of::<DigestBytes>()],
                offset: 0,
                hash: Some([0; size_of::<DigestBytes>()]),
            },
        );
        assert!(!meta.sectors.is_empty());
        let retained = |meta: &Metadata| {
            meta.footers
                .entries
                .iter()
                .map(|(_, f, _, _)| {
                    f.checksums.capacity() * size_of::<DigestBytes>()
                        + f.files.capacity() * size_of::<Component>()
                        + f.files.iter().map(|c| c.name.capacity()).sum::<usize>()
                })
                .sum::<usize>()
                + meta.sectors.capacity() * size_of::<Option<Sector>>()
        };
        assert_eq!(
            retained(&meta),
            meta.footers.bytes + meta.sectors.capacity() * size_of::<Option<Sector>>()
        );
        assert!(retained(&meta) <= WINDOW_BYTES);
        let key = digest(b"boundary");
        for extra in [0, size_of::<DigestBytes>()] {
            let count = (WINDOW_BYTES + extra) / size_of::<DigestBytes>();
            let footer = Arc::new(Footer {
                files: Vec::new(),
                checksums: Vec::with_capacity(count),
            });
            let bytes = footer.checksums.capacity() * size_of::<DigestBytes>();
            assert_eq!(bytes, WINDOW_BYTES + extra);
            meta.insert(key, footer.clone(), bytes);
            assert_eq!(retained(&meta), WINDOW_BYTES);
            assert!(meta.sectors.is_empty());
            assert_eq!(
                Arc::ptr_eq(&footer, meta.footers.get(&key).unwrap()),
                extra == 0
            );
        }
    }

    const HEADER: usize = 13;
    const PARTIAL: usize = 29;

    fn packed_handle(key: &str, payload: &[u8]) -> Handle {
        let data = &payload[HEADER..];
        let reader = fixture_reader(key, payload.len(), &[]);
        reader
            .footer
            .set(Arc::new(Footer {
                files: vec![Component {
                    name: "vec".into(),
                    offset: HEADER,
                    length: data.len(),
                }],
                checksums: payload.chunks(BLOCK_BYTES).map(digest).collect(),
            }))
            .unwrap();
        Handle {
            reader: Arc::new(reader),
            file: "vec".into(),
            len: data.len(),
            positions_end: AtomicUsize::new(0),
        }
    }

    fn packed_pattern(len: usize) -> Vec<u8> {
        (0..len)
            .map(|i| (i ^ (i >> u8::BITS) ^ (i / BLOCK_BYTES)) as u8)
            .collect()
    }

    fn packed_data() -> Vec<u8> {
        packed_pattern(3 * BLOCK_BYTES + PARTIAL)
    }

    #[pg_extern]
    fn test_s3_prime_verified_sector() {
        let payload = packed_data();
        let start = BLOCK_BYTES - HEADER;
        for expected in [BLOCK_BYTES, BLOCK_BYTES, SECTOR_BYTES] {
            let handle = packed_handle("ranges", &payload);
            assert_eq!(
                handle.read_bytes(start..start + 1).unwrap().as_slice(),
                &[1]
            );
            let stats = handle.reader.trace.as_ref().unwrap().s3();
            assert_eq!(stats.requests, 0);
            assert_eq!(stats.verified_bytes, expected as u64);
            let other = packed_handle("ranges", &payload);
            let pos = 2 * BLOCK_BYTES + SECTOR_BYTES + HEADER;
            let start = pos - HEADER;
            assert_eq!(
                other.read_bytes(start..start + PARTIAL).unwrap().as_slice(),
                &payload[pos..pos + PARTIAL]
            );
            let stats = other.reader.trace.as_ref().unwrap().s3();
            assert_eq!(stats.hits, 1);
            assert_eq!(stats.requests, 0);
            assert_eq!(stats.verified_bytes, expected as u64);
        }
    }

    #[pg_extern]
    fn test_s3_dense_sectors() {
        const SECTORS: usize = BLOCK_BYTES / SECTOR_BYTES;
        let payload = packed_data();
        let mut work = Vec::new();
        for _ in 0..SECTORS + 2 {
            let handle = packed_handle("ranges", &payload);
            for sector in 0..SECTORS {
                let start = BLOCK_BYTES + sector * SECTOR_BYTES;
                let actual = handle.read_bytes(start..start + 1).unwrap();
                assert_eq!(
                    actual.as_slice(),
                    &payload[HEADER + start..HEADER + start + 1]
                );
            }
            let stats = handle.reader.trace.as_ref().unwrap().s3();
            assert_eq!(stats.requests, 0);
            work.push((stats.hits, stats.verified_bytes));
        }
        let peak = SECTORS / 4;
        assert!(
            work.iter().all(|&(hits, bytes)| hits <= (peak + 1) as u64
                && bytes <= (BLOCK_BYTES + peak * SECTOR_BYTES) as u64),
            "{work:?}"
        );
        assert_eq!(work.last(), Some(&(1, BLOCK_BYTES as u64)));
    }

    fn check_slice(handle: &Handle, payload: &[u8], pos: usize, width: usize) {
        let start = pos - HEADER;
        assert_eq!(
            handle.read_bytes(start..start + width).unwrap().as_slice(),
            &payload[pos..pos + width]
        );
    }

    fn packed_cycle(
        blocks: usize,
        opens: usize,
        mut exercise: impl FnMut(&Handle, &[u8], usize),
    ) -> Vec<(u64, u64)> {
        let payload = packed_pattern(blocks * BLOCK_BYTES);
        // Keep the slot layout independent of the fixture's random port.
        let identity = digest(&payload);
        let open = || {
            let mut handle = packed_handle("batches", &payload);
            Arc::get_mut(&mut handle.reader).unwrap().identity = identity;
            handle
        };
        let prime = open();
        prime.read_bytes(0..prime.len).unwrap();
        drop(prime);
        let mut work = Vec::new();
        for round in 0..opens {
            let handle = open();
            exercise(&handle, &payload, round);
            let stats = handle.reader.trace.as_ref().unwrap().s3();
            assert_eq!(stats.requests, 0);
            work.push((stats.hits, stats.verified_bytes));
        }
        work
    }

    fn sector_cycle(
        blocks: usize,
        reads: usize,
        width: usize,
        offset: usize,
        stride: usize,
    ) -> Vec<(u64, u64)> {
        const PASSES: usize = 10;
        packed_cycle(blocks, reads + 2, |handle, payload, _| {
            for _ in 0..PASSES {
                for base in (0..payload.len()).step_by(BLOCK_BYTES) {
                    for index in 0..reads {
                        let pos = base + offset + index * stride;
                        check_slice(handle, payload, pos, width);
                    }
                }
            }
        })
    }

    #[pg_extern]
    fn test_s3_pressure_is_local() {
        const READS: usize = 4;
        const BLOCKS: usize = WINDOW_ENTRIES / READS;
        const TRAIN: usize = READS + 2;
        let width = SECTOR_BYTES.min((DENSE_SECTORS - 1) * SECTOR_BYTES / (READS + 2));
        let last = (BLOCKS - 1) * BLOCK_BYTES;
        let work = packed_cycle(BLOCKS, TRAIN + 2, |handle, payload, round| {
            if round >= TRAIN {
                check_slice(handle, payload, last + width, width);
                return;
            }
            for base in (0..payload.len()).step_by(BLOCK_BYTES) {
                for i in 1..=READS {
                    check_slice(handle, payload, base + i * width, width);
                }
            }
            if round == TRAIN - 1 {
                check_slice(handle, payload, last + (READS + 1) * width, width);
            }
        });
        assert!(
            work[TRAIN..]
                .iter()
                .all(|&sample| sample == (1, SECTOR_BYTES as u64)),
            "{work:?}"
        );
    }

    #[pg_extern]
    fn test_s3_full_blocks_replace_slices() {
        const BLOCKS: usize = WINDOW_BYTES / BLOCK_BYTES;
        const KIB: usize = 1024;
        const WIDTH: usize = 8 * KIB;
        const OFFSETS: [usize; 3] = [8 * KIB, 18 * KIB, 20 * KIB];
        const MIXED: usize = 2;
        const PASSES: usize = 10;
        let work = packed_cycle(BLOCKS, OFFSETS.len() + 2, |handle, payload, _| {
            for _ in 0..PASSES {
                for block in 0..BLOCKS {
                    let base = block * BLOCK_BYTES;
                    if block < MIXED {
                        for offset in OFFSETS {
                            check_slice(handle, payload, base + offset, WIDTH);
                        }
                    } else {
                        check_slice(handle, payload, base + WIDTH, 2 * WIDTH);
                    }
                }
            }
        });
        let limit = BLOCKS + MIXED * (OFFSETS.len() - 1);
        assert!(
            work.iter().all(|&(hits, _)| hits <= limit as u64),
            "{work:?}"
        );
    }

    #[pg_extern]
    fn test_s3_sector_pressure(sparse: bool) {
        const SLICE: usize = 8 * 1024;
        let reads = if sparse { 4 } else { 8 };
        let blocks = if sparse { 18 } else { 9 };
        let work = sector_cycle(blocks, reads, SLICE, SLICE, SLICE);
        assert!(
            work.iter()
                .all(|&(hits, _)| hits <= (WINDOW_ENTRIES + 2 * blocks) as u64),
            "{work:?}"
        );
        if !sparse {
            assert_eq!(
                work.last(),
                Some(&(blocks as u64, (blocks * BLOCK_BYTES) as u64)),
                "{work:?}"
            );
        }
    }

    #[pg_extern]
    fn test_s3_strided_sectors() {
        const STRIDE: usize = 2 * SECTOR_BYTES;
        const READS: usize = BLOCK_BYTES / STRIDE;
        const BLOCKS: usize = WINDOW_ENTRIES / READS + 1;
        let payload_len = BLOCKS * BLOCK_BYTES;
        let work = sector_cycle(BLOCKS, READS, SECTOR_BYTES, SECTOR_BYTES / 2, STRIDE);
        let peak = BLOCKS * (BLOCK_BYTES / SECTOR_BYTES / 4);
        assert!(
            work.iter()
                .all(|&(hits, bytes)| hits <= (BLOCKS + peak) as u64
                    && bytes <= (payload_len + peak * SECTOR_BYTES) as u64),
            "{work:?}"
        );
        assert_eq!(
            work.last(),
            Some(&(BLOCKS as u64, payload_len as u64)),
            "{work:?}"
        );
    }

    #[pg_extern]
    fn test_s3_mixed_width() {
        const NARROW_READS: usize = 8;
        let payload = packed_data();
        let crossing = SECTOR_BYTES - HEADER - 1;
        for expected in [BLOCK_BYTES, BLOCK_BYTES, SECTOR_BYTES] {
            let handle = packed_handle("ranges", &payload);
            assert_eq!(
                handle
                    .read_bytes(crossing..crossing + PARTIAL)
                    .unwrap()
                    .as_slice(),
                &payload[SECTOR_BYTES - 1..SECTOR_BYTES - 1 + PARTIAL]
            );
            assert_eq!(
                handle.reader.trace.as_ref().unwrap().s3().verified_bytes,
                expected as u64
            );
            let aligned = packed_handle("ranges", &payload);
            assert_eq!(
                aligned.read_bytes(0..1).unwrap().as_slice(),
                &payload[HEADER..HEADER + 1]
            );
        }
        let mut work = Vec::new();
        let middle = BLOCK_BYTES - HEADER;
        for _ in 0..NARROW_READS + 3 {
            let handle = packed_handle("ranges", &payload);
            for i in 0..NARROW_READS {
                let pos = middle + i * 2 * SECTOR_BYTES;
                assert_eq!(
                    handle.read_bytes(pos..pos + 1).unwrap().as_slice(),
                    &payload[HEADER + pos..HEADER + pos + 1]
                );
            }
            let end = middle + 2 * SECTOR_BYTES;
            assert_eq!(
                handle.read_bytes(middle..end).unwrap().as_slice(),
                &payload[BLOCK_BYTES..HEADER + end]
            );
            let stats = handle.reader.trace.as_ref().unwrap().s3();
            assert_eq!(stats.requests, 0);
            work.push((stats.hits, stats.verified_bytes));
        }
        assert!(
            work.iter().all(|&sample| sample == (1, BLOCK_BYTES as u64)),
            "{work:?}"
        );
    }

    #[pg_extern]
    fn test_s3_packed_tail() -> i64 {
        let payload = packed_data();
        let handle = packed_handle("ranges", &payload);
        let start = 2 * BLOCK_BYTES;
        assert_eq!(
            handle
                .read_bytes(start - HEADER..handle.len)
                .unwrap()
                .as_slice(),
            &payload[start..]
        );
        i64::try_from(handle.reader.trace.as_ref().unwrap().s3().hits).unwrap()
    }

    #[cfg(feature = "pg_test")]
    #[pg_extern]
    fn test_s3_packed_timeout(paired: bool) -> String {
        const DEADLINE: Duration = Duration::from_secs(3);
        let mut handle = packed_handle("ranges", &packed_data());
        Arc::get_mut(&mut handle.reader)
            .unwrap()
            .store
            .test_request_timeout = Some(DEADLINE);
        let end = if paired {
            let middle = BLOCK_BYTES - HEADER;
            handle.read_bytes(middle..middle + 1).unwrap();
            handle.len
        } else {
            1
        };
        let failure = handle.bytes(0..end).unwrap_err();
        assert!(failure.to_string().contains("timed out"), "{failure:#}");
        let stats = handle.reader.trace.as_ref().unwrap().s3();
        format!("{}|{}", stats.requests, stats.bytes)
    }

    #[pg_extern]
    fn test_s3_packed_fault() -> String {
        let handle = packed_handle("ranges", &packed_data());
        assert!(
            handle
                .bytes(BLOCK_BYTES - HEADER..BLOCK_BYTES - HEADER + 1)
                .is_ok()
        );
        assert!(
            handle
                .bytes(0..handle.len())
                .unwrap_err()
                .to_string()
                .contains("checksum")
        );
        let stats = handle.reader.trace.as_ref().unwrap().s3();
        format!("{}|{}", stats.requests, stats.bytes)
    }

    #[pg_extern]
    fn test_s3_rotating_boundaries() {
        const PASSES: usize = 4;
        const HOT: usize = WINDOW_BYTES / BLOCK_BYTES - 1;
        let payload = packed_pattern((HOT + 2 * PASSES) * BLOCK_BYTES);
        let handle = packed_handle("batches", &payload);
        for round in 0..PASSES {
            for block in 0..HOT {
                check_slice(&handle, &payload, block * BLOCK_BYTES + HEADER, 1);
            }
            let boundary = (HOT + 2 * round + 1) * BLOCK_BYTES;
            check_slice(&handle, &payload, boundary - 1, 2);
            let requests = handle.reader.trace.as_ref().unwrap().s3().requests;
            assert_eq!(requests, (HOT + round + 1) as u64);
        }
    }

    #[pg_extern]
    fn test_s3_resident_tail() {
        const BLOCKS: usize = WINDOW_BYTES / BLOCK_BYTES;
        let payload = packed_pattern(BLOCKS * BLOCK_BYTES);
        let handle = packed_handle("batches", &payload);
        let boundary = (BLOCKS - 1) * BLOCK_BYTES;
        for block in 0..BLOCKS - 2 {
            check_slice(&handle, &payload, block * BLOCK_BYTES + HEADER, 1);
        }
        check_slice(&handle, &payload, boundary, 1);
        for _ in 0..2 {
            check_slice(&handle, &payload, boundary - 1, 2);
        }
        let requests = handle.reader.trace.as_ref().unwrap().s3().requests;
        assert_eq!(requests, BLOCKS as u64);
    }

    #[pg_extern]
    fn test_s3_repeated_boundary() {
        const BLOCKS: usize = WINDOW_BYTES / BLOCK_BYTES;
        const PASSES: usize = 6;
        let payload = packed_pattern((BLOCKS + 2) * BLOCK_BYTES);
        let handle = packed_handle("batches", &payload);
        for block in 0..BLOCKS {
            check_slice(&handle, &payload, block * BLOCK_BYTES + HEADER, 1);
        }
        let boundary = (BLOCKS + 1) * BLOCK_BYTES;
        for _ in 0..PASSES {
            check_slice(&handle, &payload, boundary - 1, 2);
        }
        let requests = handle.reader.trace.as_ref().unwrap().s3().requests;
        assert!(requests <= (BLOCKS + 2) as u64, "{requests} GETs");
    }

    #[pg_extern]
    fn test_s3_boundary_replaces_sector() {
        const BLOCKS: usize = WINDOW_BYTES / BLOCK_BYTES;
        const TRAIN: usize = 2;
        const WIDTH: usize = 2 * SECTOR_BYTES;
        let work = packed_cycle(BLOCKS, TRAIN + 1, |handle, payload, round| {
            check_slice(handle, payload, BLOCK_BYTES - SECTOR_BYTES, SECTOR_BYTES);
            if round < TRAIN {
                return;
            }
            for _ in 0..2 {
                for block in 1..BLOCKS {
                    check_slice(handle, payload, block * BLOCK_BYTES, WIDTH);
                }
                check_slice(handle, payload, BLOCK_BYTES - WIDTH, WIDTH + 1);
            }
        });
        assert_eq!(
            work[TRAIN],
            ((BLOCKS + 1) as u64, (WINDOW_BYTES + SECTOR_BYTES) as u64)
        );
    }

    #[pg_extern]
    fn test_s3_boundary_turnover() {
        const BLOCKS: usize = WINDOW_BYTES / BLOCK_BYTES;
        const PASSES: usize = 4;
        let payload = packed_pattern(2 * WINDOW_BYTES);
        let mut requests = Vec::new();
        for (hot, crossing) in [
            (1..BLOCKS + 1, BLOCK_BYTES - 1..BLOCK_BYTES + 1),
            (0..BLOCKS - 1, WINDOW_BYTES - 1..WINDOW_BYTES + 1),
            (BLOCKS..2 * BLOCKS, BLOCK_BYTES - 1..WINDOW_BYTES + 1),
        ] {
            let handle = packed_handle("batches", &payload);
            for _ in 0..PASSES {
                for block in hot.clone() {
                    check_slice(&handle, &payload, block * BLOCK_BYTES + HEADER, 1);
                }
                check_slice(&handle, &payload, crossing.start, crossing.len());
            }
            requests.push(handle.reader.trace.as_ref().unwrap().s3().requests);
        }
        let full = (BLOCKS + PASSES) as u64;
        assert_eq!(requests, [full, full - 1, full]);
    }

    #[pg_extern]
    fn test_s3_repeated_tail_hits() {
        const PASSES: usize = 4;
        let payload = packed_pattern(2 * WINDOW_BYTES);
        let mut requests = Vec::new();
        for (first, crossing, repeats) in [
            (WINDOW_BLOCKS, HEADER..WINDOW_BYTES, 1),
            (1, BLOCK_BYTES - 1..BLOCK_BYTES + 1, WINDOW_BLOCKS - 1),
        ] {
            let handle = packed_handle("batches", &payload);
            for block in first..first + WINDOW_BLOCKS {
                check_slice(&handle, &payload, block * BLOCK_BYTES + HEADER, 1);
            }
            for _ in 0..PASSES {
                check_slice(&handle, &payload, crossing.start, crossing.len());
                for _ in 0..repeats {
                    check_slice(&handle, &payload, crossing.end - 1, 1);
                }
            }
            requests.push(handle.reader.trace.as_ref().unwrap().s3().requests);
        }
        assert!(
            requests.iter().all(|&n| n <= (WINDOW_BLOCKS + 2) as u64),
            "{requests:?}"
        );
    }

    #[pg_extern]
    fn test_s3_packed_window_edges() {
        const PASSES: usize = 4;
        let payload = packed_pattern(WINDOW_BYTES + 1);
        let open = || packed_handle("batches", &payload);
        check_slice(&open(), &payload, HEADER, payload.len() - HEADER);
        let start = BLOCK_BYTES - 1;
        for _ in 0..2 {
            check_slice(&open(), &payload, start, 1);
        }
        let handle = open();
        for _ in 0..PASSES {
            check_slice(&handle, &payload, start, payload.len() - start);
        }
        let stats = handle.reader.trace.as_ref().unwrap().s3();
        assert_eq!(stats.requests, 0);
        assert_eq!(stats.hits, (WINDOW_BLOCKS + 1) as u64);
        assert_eq!(
            stats.verified_bytes,
            (payload.len() - BLOCK_BYTES + SECTOR_BYTES) as u64
        );
    }

    #[pg_extern]
    fn test_s3_fragmented_batches() {
        let payload = packed_pattern((RANGE_BLOCKS + 2) * BLOCK_BYTES);
        let middle = BLOCK_BYTES - HEADER;
        packed_handle("batches", &payload)
            .read_bytes(middle..middle + 1)
            .unwrap();
        let handle = packed_handle("batches", &payload);
        assert_eq!(
            handle.read_bytes(0..handle.len).unwrap().as_slice(),
            &payload[HEADER..]
        );
        assert_eq!(handle.reader.trace.as_ref().unwrap().s3().hits, 1);
    }

    #[pg_extern]
    fn test_s3_packed_batches() -> i64 {
        read_batches(false)
    }

    #[pg_extern]
    fn test_s3_reopened_batches() -> i64 {
        read_batches(true)
    }

    fn read_batches(reopen: bool) -> i64 {
        let batch = RANGE_BLOCKS * BLOCK_BYTES;
        let payload = packed_pattern(HEADER + 2 * batch);
        let mut handle = packed_handle("batches", &payload);
        handle.read_bytes(0..1).unwrap();
        for start in [0, batch] {
            if reopen {
                handle = packed_handle("batches", &payload);
            }
            let data = handle.read_bytes(start..start + batch).unwrap();
            assert_eq!(
                data.as_slice(),
                &payload[HEADER + start..HEADER + start + batch]
            );
        }
        i64::try_from(handle.reader.window.lock().recent.bytes).unwrap()
    }

    #[pg_extern]
    fn test_s3_packed_ranges() -> i64 {
        let payload = packed_data();
        let data = &payload[HEADER..];
        let handle = packed_handle("ranges", &payload);
        let middle = BLOCK_BYTES - HEADER;
        for range in [
            0..0,
            middle..middle + 1,
            0..data.len(),
            middle - 1..middle + 1,
            middle..2 * BLOCK_BYTES - HEADER,
            1..data.len() - 1,
            data.len()..data.len(),
        ] {
            assert_eq!(
                handle.read_bytes(range.clone()).unwrap().as_slice(),
                &data[range]
            );
            assert!(handle.reader.window.lock().recent.bytes <= WINDOW_BYTES);
        }
        let stats = handle.reader.trace.as_ref().unwrap().s3();
        i64::try_from(stats.hits).unwrap()
    }

    #[pg_test]
    fn test_s3_read_window_limits() {
        let readers = Readers::default();
        let mut streams = readers.window.lock();
        let window = &mut streams.recent;
        let capacity = WINDOW_BYTES / BLOCK_BYTES;
        let key = |i: usize| (digest(&i.to_le_bytes()), 0);
        for i in 0..capacity {
            window.insert(key(i), i.to_le_bytes().to_vec(), BLOCK_BYTES);
        }
        assert_eq!(window.get(&key(0)).unwrap(), &0usize.to_le_bytes());
        window.insert(key(capacity), vec![1], BLOCK_BYTES);
        assert!(window.get(&key(1)).is_none());
        assert!(window.get(&key(0)).is_some());
        assert_eq!(window.bytes, WINDOW_BYTES);

        let mut footers = Window::new();
        for i in 0..=WINDOW_ENTRIES {
            footers.insert(i, (), 1);
        }
        assert!(footers.get(&0).is_none());
        footers.insert(1, (), WINDOW_BYTES);
        assert_eq!(footers.entries.len(), 1);
        footers.insert(2, (), WINDOW_BYTES + 1);
        assert!(footers.get(&2).is_none());
        assert_eq!(footers.bytes, WINDOW_BYTES);
    }
}
