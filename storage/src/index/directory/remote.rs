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
use crate::postgres::catalog::paradedb_index_oids;
use crate::postgres::customscan::mpp::interrupt::{
    cancel_pending, handle_read_cancel, is_main_thread, read_cancel_pending,
};
use crate::postgres::customscan::mpp::run_on_main_thread;
use crate::postgres::rel::PgSearchRelation;
use crate::postgres::storage::LinkedBytesList;
use crate::postgres::storage::block::{
    FileEntry, SegmentFileDetails, SegmentMetaEntry, SegmentMetaEntryContent,
    SegmentMetaEntryImmutable,
};
use crate::postgres::storage::metadata::MetaPage;
use anyhow::{Context, Result, anyhow, bail, ensure};
use cache::Probe;
pub use cache::Scratch;
use paradedb_s3::{
    BLOCK_BYTES, DigestBytes, MalformedGet, Object, Profile, RequestCancelled, Store, digest,
    part_bytes,
};
use parking_lot::Mutex;
use pgrx::{GucContext, GucFlags, GucRegistry, GucSetting, pg_sys};
use pgrx::{
    PgSubXactCallbackEvent, PgXactCallbackEvent, register_subxact_callback, register_xact_callback,
};
use serde::{Deserialize, Serialize};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::collections::hash_map::Entry;
use std::ffi::{CString, c_char};
use std::io::{self, Write};
use std::ops::Range;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Instant;
use tantivy::directory::{FileHandle, FileSlice, OwnedBytes};
use tantivy::index::{SegmentComponent, SegmentId, SegmentMetaInventory};
use tantivy::{Directory, HasLen, IndexMeta, Result as TantivyResult, TantivyError};

const FORMAT: u8 = 1;
const RANGE_BLOCKS: usize = 32;
const WINDOW_BYTES: usize = 8 * 1024 * 1024;
const WINDOW_ENTRIES: usize = 64;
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
    entries: VecDeque<(K, V, usize)>,
    bytes: usize,
}

impl<K: Eq, V> Window<K, V> {
    const fn new() -> Self {
        Self {
            entries: VecDeque::new(),
            bytes: 0,
        }
    }

    fn get(&mut self, key: &K) -> Option<&V> {
        let slot = self.entries.iter().position(|(k, _, _)| k == key)?;
        if slot > 0 {
            let entry = self.entries.remove(slot).unwrap();
            self.entries.push_front(entry);
        }
        Some(&self.entries[0].1)
    }

    fn remove(&mut self, key: &K) -> Option<V> {
        let slot = self.entries.iter().position(|(k, _, _)| k == key)?;
        let (_, value, bytes) = self.entries.remove(slot)?;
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
        self.entries.push_front((key, value, bytes));
    }
}

#[derive(Debug, Default)]
struct Streams {
    recent: Window<(DigestBytes, usize), Vec<u8>>,
    merging: HashMap<pg_sys::BlockNumber, VecDeque<(usize, Vec<u8>)>>,
}

impl Streams {
    fn get(&mut self, reader: &Reader, range: Range<usize>) -> Option<&[u8]> {
        if let Some(buffers) = self.merging.get(&reader.block) {
            return buffers.iter().find_map(|(base, bytes)| {
                bytes.get(range.start.checked_sub(*base)?..range.end.checked_sub(*base)?)
            });
        }
        let block = range.start / BLOCK_BYTES;
        let base = block * BLOCK_BYTES;
        self.recent
            .get(&(reader.identity, block))?
            .get(range.start - base..range.end - base)
    }

    fn insert(&mut self, reader: &Reader, base: usize, start: usize, data: &[u8]) {
        let inputs = self.merging.len();
        if let Some(buffers) = self.merging.get_mut(&reader.block) {
            let len = data.len().min(WINDOW_BYTES / inputs / STREAMS_PER_INPUT);
            let offset = start.saturating_sub(base).min(data.len() - len);
            buffers.push_front((base + offset, data[offset..offset + len].to_vec()));
            buffers.truncate(STREAMS_PER_INPUT);
        } else if self.merging.is_empty() {
            self.recent.insert(
                (reader.identity, base / BLOCK_BYTES),
                data.to_vec(),
                data.len(),
            );
        }
    }
}

type StreamWindow = Arc<Mutex<Streams>>;
static FOOTERS: Mutex<Window<DigestBytes, Arc<Footer>>> = Mutex::new(Window::new());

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
            let (identity, descriptor, store) = run_on_main_thread(|_| -> Result<_> {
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
                Ok((digest(&bytes), descriptor, store))
            })?;
            let admit = matches!(
                style,
                MvccSatisfies::Snapshot | MvccSatisfies::ParallelWorker(_)
            );
            slot.insert(Arc::new(Reader {
                block,
                identity,
                descriptor,
                store,
                footer: OnceLock::new(),
                admit,
                trace,
                window: self.window.clone(),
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

    fn download(
        &self,
        mut range: Range<usize>,
        mut expected: &[DigestBytes],
        required_end: usize,
    ) -> Result<Vec<u8>> {
        #[cfg(feature = "pg_test")]
        tests::cancel_at(c"pg_search.test_cancel_s3_offset", range.start);
        for attempt in 1..=VERIFY_ATTEMPTS {
            ensure!(!read_cancel_pending(), RequestCancelled);
            let start = Instant::now();
            let result = self.store.read(&self.descriptor.object, range.clone());
            let received = match &result {
                Ok(bytes) => bytes.len(),
                Err(error) => match error.downcast_ref::<MalformedGet>() {
                    Some(MalformedGet::Body { received }) => *received,
                    _ => 0,
                },
            };
            self.record(S3Stats {
                requests: 1,
                bytes: received as u64,
                download_us: start.elapsed().as_micros() as u64,
                ..Default::default()
            });
            let failure = match result {
                Ok(data)
                    if data
                        .chunks(BLOCK_BYTES)
                        .map(digest)
                        .eq(expected.iter().copied()) =>
                {
                    return Ok(data);
                }
                Ok(_) => anyhow!("S3 checksum mismatch"),
                Err(error) if error.is::<RequestCancelled>() => return Err(error),
                Err(error) if range.end > required_end || error.is::<MalformedGet>() => error,
                Err(error) => return Err(error),
            };
            if attempt == VERIFY_ATTEMPTS {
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

    fn blocks(
        &self,
        start: usize,
        limit: usize,
        hashes: &[DigestBytes],
        read_ahead: bool,
        mut emit: impl FnMut(usize, &[u8]),
    ) -> Result<bool> {
        ensure!(
            start <= limit
                && (limit - start).div_ceil(BLOCK_BYTES) + usize::from(read_ahead) == hashes.len(),
            "invalid S3 block span"
        );
        let required = hashes.len() - usize::from(read_ahead);
        let mut cacheable = self.admit;
        let mut i = 0;
        while i < required {
            ensure!(!read_cancel_pending(), RequestCancelled);
            let offset = start + i * BLOCK_BYTES;
            let mut pins = Vec::new();
            for (j, hash) in hashes.iter().enumerate().skip(i).take(RANGE_BLOCKS) {
                let pos = start + j * BLOCK_BYTES;
                let mut key = self.identity.to_vec();
                key.extend_from_slice(&pos.to_le_bytes());
                key.extend_from_slice(hash);
                match cache::probe(digest(&key), self.admit) {
                    Probe::Bypass => {
                        cacheable = false;
                        pins.push(None);
                    }
                    Probe::Fill(pin) => pins.push(Some(pin)),
                    Probe::Busy if pins.is_empty() => {
                        #[cfg(feature = "pg_test")]
                        tests::cancel_at(c"pg_search.test_cancel_s3_wait_offset", pos);
                        let begin = Instant::now();
                        cache::wait()?;
                        self.record(S3Stats {
                            wait_us: begin.elapsed().as_micros() as u64,
                            ..Default::default()
                        });
                        break;
                    }
                    Probe::Hit(pin) if pins.is_empty() => {
                        match pin.read((limit - pos).min(BLOCK_BYTES)) {
                            Ok(bytes) if digest(&bytes) == *hash => {
                                self.record(S3Stats {
                                    hits: 1,
                                    ..Default::default()
                                });
                                emit(pos, &bytes);
                                i += 1;
                            }
                            _ => pin.invalidate(),
                        }
                        break;
                    }
                    Probe::Busy | Probe::Hit(_) => break,
                }
            }
            if !pins.is_empty() {
                let stop = if i + pins.len() > required {
                    limit + BLOCK_BYTES
                } else {
                    offset.saturating_add(pins.len() * BLOCK_BYTES).min(limit)
                };
                let data = self.download(offset..stop, &hashes[i..i + pins.len()], limit)?;
                for (bytes, pin) in data.chunks(BLOCK_BYTES).zip(pins) {
                    if let Some(pin) = pin {
                        pin.publish(bytes);
                    }
                    emit(start + i * BLOCK_BYTES, bytes);
                    i += 1;
                }
            }
        }
        Ok(cacheable)
    }

    fn footer(&self) -> Result<&Footer> {
        if let Some(footer) = self.footer.get() {
            return Ok(footer);
        }
        let d = &self.descriptor;
        let mut tail = Vec::new();
        let cacheable = self.blocks(
            d.footer_start,
            d.object.length,
            &d.footer_blocks,
            false,
            |_, bytes| tail.extend_from_slice(bytes),
        )?;
        ensure!(digest(&tail) == d.footer_hash, "invalid S3 footer hash");
        // Reuse only the decode. Every open still checks the profile and verifies the cached bytes.
        if cacheable && let Some(footer) = FOOTERS.lock().get(&self.identity).cloned() {
            return Ok(self.footer.get_or_init(|| footer));
        }
        ensure!(tail.len() >= TRAILER, "truncated S3 footer");
        let (body, trailer) = tail.split_at(tail.len() - TRAILER);
        ensure!(
            u64::from_le_bytes(trailer.try_into()?) == body.len() as u64,
            "invalid S3 trailer"
        );
        let footer: Footer = serde_json::from_slice(body)?;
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
        let footer = Arc::new(footer);
        if cacheable {
            let bytes = footer.checksums.capacity() * size_of::<DigestBytes>()
                + footer.files.capacity() * size_of::<Component>()
                + footer
                    .files
                    .iter()
                    .map(|f| f.name.capacity())
                    .sum::<usize>();
            FOOTERS.lock().insert(self.identity, footer.clone(), bytes);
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
        let mut result = Vec::with_capacity(range.len());
        let mut first = start / BLOCK_BYTES;
        let last = end.div_ceil(BLOCK_BYTES);
        let sequential = self.reader.admit
            && self.file == "pos"
            && self.positions_end.swap(range.end, Ordering::Relaxed) == range.start
            && range.start != 0
            && range.len() == BLOCK_BYTES;
        ensure!(!read_cancel_pending(), RequestCancelled);
        // A logical file block can straddle two packed blocks. Reuse the preceding read's tail.
        let read_ahead = {
            let mut window = self.reader.window.lock();
            while first < last {
                let base = first * BLOCK_BYTES;
                let span = start.max(base)..end.min(base.saturating_add(BLOCK_BYTES));
                let Some(bytes) = window.get(&self.reader, span) else {
                    break;
                };
                result.extend_from_slice(bytes);
                first += 1;
            }
            sequential
                && first < last
                && last < (file.offset + file.length) / BLOCK_BYTES
                && window
                    .get(&self.reader, last * BLOCK_BYTES..(last + 1) * BLOCK_BYTES)
                    .is_none()
        };
        if first == last {
            return Ok(OwnedBytes::new(result));
        }
        let limit = last
            .saturating_mul(BLOCK_BYTES)
            .min(self.reader.descriptor.footer_start);
        self.reader.blocks(
            first * BLOCK_BYTES,
            limit,
            &footer.checksums[first..last + usize::from(read_ahead)],
            read_ahead,
            |base, data| {
                if base < end {
                    result.extend_from_slice(
                        &data[start.saturating_sub(base)..end.min(base + data.len()) - base],
                    );
                }
                if base + data.len() >= limit {
                    self.reader
                        .window
                        .lock()
                        .insert(&self.reader, base, start, data);
                }
            },
        )?;
        Ok(OwnedBytes::new(result))
    }
}
impl FileHandle for Handle {
    fn storage_block_len(&self) -> Option<usize> {
        Some(BLOCK_BYTES)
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
