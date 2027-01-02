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

const CACHE_CAPACITY_TEST_LOCK_KEY: i64 = 721300;

#[pgrx::pg_schema]
mod tests {
    use std::iter::repeat_n;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    use pgrx::pg_sys;
    use pgrx::prelude::*;
    use tantivy::Directory;
    use tantivy::directory::RamDirectory;
    use tantivy::index::SegmentId;

    use super::super::directory::SharedMemoryDirectory;
    use super::super::pack::{PACKED_MAGIC, pack_segment, unpack_toc};
    use super::super::*;
    use super::CACHE_CAPACITY_TEST_LOCK_KEY;
    use crate::postgres::storage::block::{
        MutableSegmentVersion, SegmentMetaEntry, SegmentMetaEntryImmutable, SegmentMetaEntryMutable,
    };

    fn share_cache_for_test() {
        Spi::run(&format!(
            "SELECT pg_advisory_xact_lock_shared({CACHE_CAPACITY_TEST_LOCK_KEY})"
        ))
        .unwrap();
    }

    fn lifecycle_key(id: i32) -> MutableCacheKey {
        let mut segment_id = [0; 16];
        segment_id[..4].copy_from_slice(&id.to_le_bytes());
        MutableCacheKey {
            database_oid: unsafe { pg_sys::MyDatabaseId },
            index_oid: pg_sys::InvalidOid,
            segment_id,
            start_doc: 0,
            bound: MutableSegmentVersion {
                max_doc: 1,
                num_deleted_docs: 0,
            },
        }
    }

    #[pg_extern]
    fn test_mutable_cache_access(id: i32, pause_build: bool, pause_reader: bool) -> bool {
        let key = lifecycle_key(id);
        let path = PathBuf::from(format!(
            "{}.fast",
            SegmentId::from_bytes(key.segment_id).uuid_string()
        ));
        let directory = get_or_build(&key, || {
            if pause_build {
                Spi::run(&format!("SELECT pg_advisory_xact_lock({id}::bigint)")).unwrap();
            }
            let directory = RamDirectory::default();
            directory.atomic_write(&path, &[1, 2, 3])?;
            Ok(directory)
        })
        .unwrap();
        if pause_reader {
            Spi::run("SELECT pg_sleep(60)").unwrap();
        }
        directory.0.atomic_read(&path).unwrap() == [1, 2, 3]
    }

    // Register before the first cache access so this runs after any later
    // before_shmem_exit callbacks, like PostgreSQL's parallel teardown.
    #[pg_extern]
    fn test_watch_exit_pin(id: i32) {
        unsafe { pg_sys::before_shmem_exit(Some(check_exit_pin), pg_sys::Datum::from(id)) };
    }

    #[pgrx::pg_guard]
    unsafe extern "C-unwind" fn check_exit_pin(_code: i32, arg: pg_sys::Datum) {
        let id = arg.value() as i32;
        // Make early release observable to the control connection. A correctly
        // pinned entry will remain cached with zero readers after backend exit.
        if test_mutable_cache_readers(id, false) == 0 {
            let key = lifecycle_key(id);
            invalidate_segment(key.database_oid, key.index_oid, &key.segment_id);
        }
    }

    #[pg_test]
    fn test_oversized_allocation_preserves_cached_segments() {
        share_cache_for_test();
        let cache = load_cache().unwrap();
        let key = lifecycle_key(65255);
        assert!(test_mutable_cache_access(65255, false, false));
        let guard = cache.lock.acquire_exclusive();
        let slot = unsafe { cache.slots() }
            .iter()
            .find(|slot| slot.key == key)
            .unwrap();
        let clock_hand = cache.clock_hand.load(Ordering::Relaxed);
        let usage = slot.usage_count.load(Ordering::Relaxed);
        assert!(
            cache
                .allocate(cache.arena_capacity as usize + 1, &guard)
                .is_none()
        );
        assert_eq!(slot.state(), SlotState::Ready);
        assert_eq!(slot.usage_count.load(Ordering::Relaxed), usage);
        assert_eq!(cache.clock_hand.load(Ordering::Relaxed), clock_hand);
        drop(guard);
        drop(
            get_or_build(&key, || {
                panic!("oversized allocation evicted cached segment")
            })
            .unwrap(),
        );
        cache.invalidate_segment(key.database_oid, key.index_oid, &key.segment_id);
    }

    #[pg_extern]
    fn test_mutable_cache_readers(id: i32, invalidate: bool) -> i64 {
        let key = lifecycle_key(id);
        let cache = load_cache().expect("cache must be preloaded");
        if invalidate {
            cache.invalidate_segment(key.database_oid, key.index_oid, &key.segment_id);
        }
        let _guard = cache.lock.acquire_exclusive();
        unsafe { cache.slots() }
            .iter()
            .find(|slot| slot.state() != SlotState::Empty && slot.key == key)
            .map(|slot| i64::from(slot.active_readers.load(Ordering::Acquire)))
            .unwrap_or(-1)
    }

    #[pg_test]
    fn test_pack_unpack_and_shmem_directory() {
        let ram_dir = RamDirectory::default();
        let segment_id = SegmentId::generate_random();

        let fast_name = PathBuf::from(format!("{}.fast", segment_id.uuid_string()));
        let term_name = PathBuf::from(format!("{}.term", segment_id.uuid_string()));
        let idx_name = PathBuf::from(format!("{}.idx", segment_id.uuid_string()));

        let fast_data: Vec<u8> = (0..128).map(|x| (x * 3) as u8).collect();
        let term_data: Vec<u8> = (0..256).map(|x| (x * 7) as u8).collect();
        let idx_data: Vec<u8> = (0..64).map(|x| (x * 11) as u8).collect();

        ram_dir.atomic_write(&fast_name, &fast_data).unwrap();
        ram_dir.atomic_write(&term_name, &term_data).unwrap();
        ram_dir.atomic_write(&idx_name, &idx_data).unwrap();

        let packed = pack_segment(&ram_dir, &segment_id, usize::MAX)
            .expect("packing must succeed")
            .unwrap();
        assert!(
            pack_segment(&ram_dir, &segment_id, packed.len() - 1)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            pack_segment(&ram_dir, &segment_id, packed.len())
                .unwrap()
                .unwrap(),
            packed
        );
        assert!(packed.len() >= fast_data.len() + term_data.len() + idx_data.len());

        let toc = unpack_toc(&packed).expect("TOC unpacking must succeed");
        assert_eq!(toc.len(), 3);
        assert!(toc.contains_key(&fast_name));
        assert!(toc.contains_key(&term_name));
        assert!(toc.contains_key(&idx_name));

        // Verify byte ranges in packed slice
        let fast_range = &toc[&fast_name];
        assert_eq!(&packed[fast_range.clone()], fast_data.as_slice());
        let term_range = &toc[&term_name];
        assert_eq!(&packed[term_range.clone()], term_data.as_slice());
        let idx_range = &toc[&idx_name];
        assert_eq!(&packed[idx_range.clone()], idx_data.as_slice());

        // Test SharedMemoryDirectory
        let reader_guard = Arc::new(ActiveReaderGuard {
            slot_index: MAX_SLOTS,
        });
        let shmem_dir =
            SharedMemoryDirectory::new(packed.as_ptr(), packed.len(), reader_guard, toc);

        assert!(shmem_dir.exists(&fast_name).unwrap());
        assert!(shmem_dir.exists(&term_name).unwrap());
        assert!(shmem_dir.exists(&idx_name).unwrap());
        assert!(!shmem_dir.exists(Path::new("non_existent")).unwrap());

        // Atomic read
        assert_eq!(shmem_dir.atomic_read(&fast_name).unwrap(), fast_data);
        assert_eq!(shmem_dir.atomic_read(&term_name).unwrap(), term_data);
        assert_eq!(shmem_dir.atomic_read(&idx_name).unwrap(), idx_data);

        // Open read & sub-slice
        let file_slice = shmem_dir.open_read(&term_name).unwrap();
        assert_eq!(
            file_slice.read_bytes().unwrap().as_slice(),
            term_data.as_slice()
        );
        let sub_slice = file_slice.slice(10..50);
        assert_eq!(
            sub_slice.read_bytes().unwrap().as_slice(),
            &term_data[10..50]
        );

        // Read only: write operations must fail
        assert!(shmem_dir.open_write(Path::new("dummy")).is_err());
        assert!(
            shmem_dir
                .atomic_write(Path::new("dummy"), &[1, 2, 3])
                .is_err()
        );
        assert!(shmem_dir.delete(Path::new("dummy")).is_ok());
    }

    #[pg_test]
    fn test_shared_cache_hit_and_invalidation() {
        share_cache_for_test();
        assert!(load_cache().is_some(), "cache must be preloaded");
        let segment_id = SegmentId::generate_random();
        let key = MutableCacheKey {
            database_oid: unsafe { pg_sys::MyDatabaseId },
            index_oid: pg_sys::InvalidOid,
            segment_id: *segment_id.uuid_bytes(),
            start_doc: 0,
            bound: MutableSegmentVersion {
                max_doc: 1,
                num_deleted_docs: 0,
            },
        };
        let path = PathBuf::from(format!("{}.fast", segment_id.uuid_string()));
        let first = get_or_build(&key, || {
            let directory = RamDirectory::default();
            directory.atomic_write(&path, &[1, 2, 3])?;
            Ok(directory)
        })
        .unwrap();
        let cached = get_or_build(&key, || panic!("cache hit must not rebuild")).unwrap();
        invalidate_segment(key.database_oid, key.index_oid, &key.segment_id);
        assert_eq!(cached.0.atomic_read(&path).unwrap(), [1, 2, 3]);
        let replacement = get_or_build(&key, || {
            let directory = RamDirectory::default();
            directory.atomic_write(&path, &[4, 5, 6])?;
            Ok(directory)
        })
        .unwrap();
        assert_eq!(replacement.0.atomic_read(&path).unwrap(), [4, 5, 6]);
        assert_ne!(first.1, replacement.1);
        assert_eq!(
            get(&key, first.1).unwrap().0.atomic_read(&path).unwrap(),
            [1, 2, 3]
        );
        let generation = first.1;
        drop(first);
        drop(cached);
        assert!(get(&key, generation).is_none());
        invalidate_segment(key.database_oid, key.index_oid, &key.segment_id);
    }

    #[pg_test]
    fn test_pinned_cache_falls_back_and_retries_after_release() {
        Spi::run(&format!(
            "SELECT pg_advisory_xact_lock({CACHE_CAPACITY_TEST_LOCK_KEY})"
        ))
        .unwrap();
        let cache = load_cache().unwrap();
        let key = lifecycle_key(72130);
        let path = PathBuf::from(format!(
            "{}.fast",
            SegmentId::from_bytes(key.segment_id).uuid_string()
        ));
        let pinned = get_or_build(&key, || {
            let directory = RamDirectory::default();
            // The packed header takes a half-arena payload into the full-arena slab.
            directory.atomic_write(&path, &vec![1; cache.arena_capacity as usize / 2])?;
            Ok(directory)
        })
        .unwrap();
        assert_eq!(test_mutable_cache_readers(72130, false), 1);
        assert!(test_mutable_cache_access(72131, false, false));
        assert_eq!(test_mutable_cache_readers(72131, false), -1);
        {
            let _guard = cache.lock.acquire_exclusive();
            assert!(
                unsafe { cache.inflight_builds() }
                    .iter()
                    .all(|b| b.key != lifecycle_key(72131))
            );
        }
        drop(pinned);
        assert!(test_mutable_cache_access(72131, false, false));
        assert_eq!(test_mutable_cache_readers(72131, false), 0);
        assert_eq!(test_mutable_cache_readers(72131, true), -1);
        invalidate_segment(key.database_oid, key.index_oid, &key.segment_id);
    }

    #[pg_test]
    fn test_replaced_build_claim_is_preserved() {
        share_cache_for_test();
        let cache = load_cache().unwrap();
        let guard = cache.lock.acquire_exclusive();
        let builds = unsafe { cache.inflight_builds_mut(&guard) };
        let index = builds.iter().position(InflightBuild::is_empty).unwrap();
        let build = InflightBuild {
            key: lifecycle_key(72132),
            builder_pid: unsafe { pg_sys::MyProcPid },
            attempt: cache.next_build_attempt.fetch_add(1, Ordering::Relaxed),
        };
        let old_guard = InflightBuildGuard {
            inflight_index: index,
            build,
            completed: false,
        };
        let replacement = InflightBuild {
            attempt: cache.next_build_attempt.fetch_add(1, Ordering::Relaxed),
            ..build
        };
        builds[index] = replacement;
        drop(guard);
        drop(old_guard);
        let guard = cache.lock.acquire_exclusive();
        let builds = unsafe { cache.inflight_builds_mut(&guard) };
        assert_eq!(builds[index], replacement);
        builds[index] = InflightBuild::empty();
    }

    #[pg_test]
    fn test_incremental_cached_prefix() {
        share_cache_for_test();
        let segment_id = SegmentId::generate_random();
        let mut key = MutableCacheKey {
            database_oid: unsafe { pg_sys::MyDatabaseId },
            index_oid: pg_sys::InvalidOid,
            segment_id: *segment_id.uuid_bytes(),
            start_doc: 0,
            bound: MutableSegmentVersion {
                max_doc: 4,
                num_deleted_docs: 0,
            },
        };
        let first_path = PathBuf::from(format!("{}.fast", segment_id.uuid_string()));
        drop(
            get_or_build(&key, || {
                let directory = RamDirectory::default();
                directory.atomic_write(&first_path, &[1, 2, 3, 4])?;
                Ok(directory)
            })
            .unwrap(),
        );
        key.bound.max_doc = 5;
        let prefix = cached_chunks(&key);
        assert_eq!(prefix.len(), 1);
        assert_eq!(prefix[0], MutableChunkBounds { start: 0, end: 4 });
        let first_key = MutableCacheKey {
            bound: MutableSegmentVersion {
                max_doc: 4,
                num_deleted_docs: 0,
            },
            ..key
        };
        let first = get_or_build(&first_key, || panic!("reuse prefix")).unwrap();
        assert_eq!(first.0.atomic_read(&first_path).unwrap(), [1, 2, 3, 4]);
        key.start_doc = 4;
        key.bound.max_doc = 6;
        let tail_path = PathBuf::from(format!(
            "{}.fast",
            MutableChunkBounds { start: 4, end: 6 }
                .map_segment_id(segment_id)
                .uuid_string()
        ));
        drop(
            get_or_build(&key, || {
                let directory = RamDirectory::default();
                directory.atomic_write(&tail_path, &[5, 6])?;
                Ok(directory)
            })
            .unwrap(),
        );
        key.start_doc = 0;
        let chunks = cached_chunks(&key);
        assert_eq!(
            chunks,
            [
                MutableChunkBounds { start: 0, end: 4 },
                MutableChunkBounds { start: 4, end: 6 }
            ]
        );
        let tail_key = MutableCacheKey {
            start_doc: 4,
            ..key
        };
        let tail = get_or_build(&tail_key, || panic!("reuse tail")).unwrap();
        assert_eq!(tail.0.atomic_read(&tail_path).unwrap(), [5, 6]);

        key.bound.max_doc = 7;
        assert_eq!(cached_chunks(&key).len(), 2);
        key.bound.max_doc = 8;
        assert_eq!(
            plan_chunks(&key),
            [
                MutableChunkBounds { start: 0, end: 4 },
                MutableChunkBounds { start: 4, end: 6 },
                MutableChunkBounds { start: 6, end: 8 },
            ]
        );
        drop(
            get_or_build(&key, || {
                let directory = RamDirectory::default();
                directory.atomic_write(&first_path, &[1, 2, 3, 4, 5, 6, 7, 8])?;
                Ok(directory)
            })
            .unwrap(),
        );
        let combined = cached_chunks(&key);
        assert_eq!(combined.len(), 1);
        assert_eq!(combined[0], MutableChunkBounds { start: 0, end: 8 });
        let combined = get_or_build(&key, || panic!("reuse combined")).unwrap();
        assert_eq!(
            combined.0.atomic_read(&first_path).unwrap(),
            [1, 2, 3, 4, 5, 6, 7, 8]
        );
        assert_eq!(first.0.atomic_read(&first_path).unwrap(), [1, 2, 3, 4]);
        assert_eq!(tail.0.atomic_read(&tail_path).unwrap(), [5, 6]);
        key.bound.max_doc = 6;
        assert!(cached_chunks(&key).is_empty());
        key.bound.max_doc = 8;
        key.bound.num_deleted_docs = 1;
        assert!(cached_chunks(&key).is_empty());
        invalidate_segment(key.database_oid, key.index_oid, &key.segment_id);
        assert_eq!(first.0.atomic_read(&first_path).unwrap(), [1, 2, 3, 4]);
        drop(first);
        drop(tail);
        drop(combined);
        key.bound.num_deleted_docs = 0;
        assert!(cached_chunks(&key).is_empty());

        let base_key = key;
        let materialize = |range: MutableChunkBounds, cached: Option<Arc<dyn Directory>>| {
            let path = PathBuf::from(format!(
                "{}.fast",
                range.map_segment_id(segment_id).uuid_string()
            ));
            let contents: Vec<u8> = (range.start..range.end).map(|doc| doc as u8).collect();
            let directory = cached.unwrap_or_else(|| {
                let key = MutableCacheKey {
                    start_doc: range.start,
                    bound: MutableSegmentVersion {
                        max_doc: range.end,
                        num_deleted_docs: 0,
                    },
                    ..base_key
                };
                get_or_build(&key, || {
                    let directory = RamDirectory::default();
                    directory.atomic_write(&path, &contents)?;
                    Ok(directory)
                })
                .unwrap()
                .0
            });
            assert_eq!(directory.atomic_read(&path).unwrap(), contents);
            directory
        };

        let cache = load_cache().unwrap();
        let slot_state = || {
            let _guard = cache.lock.acquire_exclusive();
            unsafe { cache.slots() }
                .iter()
                .enumerate()
                .filter(|(_, slot)| slot.key.matches_segment(&base_key))
                .map(|(index, slot)| {
                    (
                        slot.key,
                        slot.active_readers.load(Ordering::Acquire),
                        BACKEND_READERS[index].load(Ordering::Relaxed),
                        slot.usage_count.load(Ordering::Relaxed),
                    )
                })
                .collect::<Vec<_>>()
        };
        const APPEND_COUNT: u32 = 128;
        key.bound.max_doc = 0;
        for (iteration, batch) in repeat_n(1, APPEND_COUNT as usize)
            .chain((1..=APPEND_COUNT).rev())
            .enumerate()
        {
            key.bound.max_doc += batch;
            for range in plan_chunks(&key) {
                drop(materialize(range, None));
            }
            let before = slot_state();
            let chunks = plan_chunks(&key);
            assert_eq!(slot_state(), before, "planning must not pin or heat slots");
            assert_eq!(chunks.len(), MAX_CHUNKS_PER_SEGMENT.min(iteration + 1));
            assert!(chunks.windows(2).all(|pair| pair[0].end == pair[1].start));
            assert_eq!(
                chunks.iter().map(|range| range.num_docs()).sum::<u32>(),
                key.bound.max_doc
            );
            assert_eq!(cached_chunks(&key), chunks);
            for range in chunks {
                drop(materialize(range, None));
            }
        }
        invalidate_segment(key.database_oid, key.index_oid, &key.segment_id);

        let ranges = [
            MutableChunkBounds { start: 0, end: 4 },
            MutableChunkBounds { start: 4, end: 8 },
            MutableChunkBounds { start: 8, end: 12 },
        ];
        key.bound.max_doc = ranges.last().unwrap().end;
        for range in ranges {
            drop(materialize(range, None));
        }
        let planned = plan_chunks(&key);
        assert_eq!(planned, ranges);
        {
            let guard = cache.lock.acquire_exclusive();
            let slot = unsafe { cache.slots_mut(&guard) }
                .iter_mut()
                .find(|slot| slot.key.matches_segment(&key) && slot.key.start_doc == 0)
                .unwrap();
            assert_eq!(slot.active_readers.load(Ordering::Acquire), 0);
            unsafe { cache.slab_pool_mut(&guard) }.free(slot.span.offset, slot.span.order);
            *slot = CacheSlot::empty();
        }
        assert_eq!(plan_chunks(&key), ranges, "bridge an evicted prefix");
        for range in &ranges[1..] {
            let key = MutableCacheKey {
                start_doc: range.start,
                bound: MutableSegmentVersion {
                    max_doc: range.end,
                    num_deleted_docs: 0,
                },
                ..key
            };
            drop(get_or_build(&key, || panic!("later ranges must remain reusable")).unwrap());
        }
        invalidate_segment(key.database_oid, key.index_oid, &key.segment_id);
        for range in planned {
            drop(materialize(range, None));
        }
        assert_eq!(
            cached_chunks(&key),
            ranges,
            "rebuild after planning-time eviction"
        );
        invalidate_segment(key.database_oid, key.index_oid, &key.segment_id);

        const LARGE_BATCH: u32 = 100;
        let batches = [1, LARGE_BATCH, 2, 3];
        key.bound.max_doc = 0;
        for batch in batches.into_iter().chain(repeat_n(
            LARGE_BATCH,
            MAX_CHUNKS_PER_SEGMENT - batches.len(),
        )) {
            let start = key.bound.max_doc;
            key.bound.max_doc += batch;
            drop(materialize(
                MutableChunkBounds {
                    start,
                    end: key.bound.max_doc,
                },
                None,
            ));
        }
        let pinned: Vec<_> = cached_chunks(&key)
            .into_iter()
            .map(|range| (range, materialize(range, None)))
            .collect();
        let previous_end = key.bound.max_doc;
        key.bound.max_doc += LARGE_BATCH;
        let cached = cached_chunks(&key);
        let chunks = plan_chunks(&key);
        assert_eq!(chunks.len(), MAX_CHUNKS_PER_SEGMENT);
        assert_eq!(
            chunks
                .iter()
                .copied()
                .filter(|range| !cached.contains(range))
                .collect::<Vec<_>>(),
            [
                MutableChunkBounds {
                    start: pinned[2].0.start,
                    end: pinned[3].0.end
                },
                MutableChunkBounds {
                    start: previous_end,
                    end: key.bound.max_doc
                },
            ]
        );
        for range in chunks {
            drop(materialize(range, None));
        }
        for (range, directory) in &pinned {
            drop(materialize(*range, Some(Arc::clone(directory))));
        }
        assert_eq!(plan_chunks(&key), cached_chunks(&key));
        invalidate_segment(key.database_oid, key.index_oid, &key.segment_id);
        drop(pinned);

        const LEGACY_CHUNK_COUNT: usize = MAX_CHUNKS_PER_SEGMENT * 2 + 1;
        for start in 0..LEGACY_CHUNK_COUNT as u32 {
            drop(materialize(
                MutableChunkBounds {
                    start,
                    end: start + 1,
                },
                None,
            ));
        }
        key.bound.max_doc = LEGACY_CHUNK_COUNT as u32;
        let chunks = plan_chunks(&key);
        assert_eq!(chunks.len(), MAX_CHUNKS_PER_SEGMENT);
        assert!(chunks.windows(2).all(|pair| pair[0].end == pair[1].start));
        assert_eq!(chunks.first().unwrap().start, 0);
        assert_eq!(chunks.last().unwrap().end, key.bound.max_doc);
        for range in chunks {
            drop(materialize(range, None));
        }
        assert_eq!(cached_chunks(&key).len(), MAX_CHUNKS_PER_SEGMENT);
        invalidate_segment(key.database_oid, key.index_oid, &key.segment_id);
    }

    #[pg_test]
    fn test_unpack_toc_invalid_headers() {
        share_cache_for_test();
        let mut bad_magic = vec![0u8; 128];
        bad_magic[0..4].copy_from_slice(&0xDEADBEEFu32.to_le_bytes());
        assert!(unpack_toc(&bad_magic).is_none());

        let mut bad_version = vec![0u8; 128];
        bad_version[0..4].copy_from_slice(&PACKED_MAGIC.to_le_bytes());
        bad_version[4..8].copy_from_slice(&999u32.to_le_bytes());
        assert!(unpack_toc(&bad_version).is_none());

        let truncated = vec![0u8; 8];
        assert!(unpack_toc(&truncated).is_none());

        let key = lifecycle_key(7213);
        assert!(test_mutable_cache_access(7213, false, false));
        let cache = load_cache().unwrap();
        let slot_index = {
            let guard = cache.lock.acquire_exclusive();
            let (index, slot) = unsafe { cache.slots() }
                .iter()
                .enumerate()
                .find(|(_, slot)| slot.state() == SlotState::Ready && slot.key == key)
                .unwrap();
            assert_eq!(slot.active_readers.load(Ordering::Acquire), 0);
            (unsafe { cache.arena_slice_mut(&guard) })[slot.span.offset as usize] = 0;
            index
        };
        let fallback = get_or_build(&key, || {
            let _guard = cache.lock.acquire_exclusive();
            assert_eq!(
                unsafe { cache.slots() }[slot_index]
                    .active_readers
                    .load(Ordering::Acquire),
                0,
                "failed TOC parsing must release the pin outside the cache lock"
            );
            assert_eq!(BACKEND_READERS[slot_index].load(Ordering::Relaxed), 0);
            Ok(RamDirectory::default())
        })
        .unwrap();
        drop(fallback);
        invalidate_segment(key.database_oid, key.index_oid, &key.segment_id);
    }

    #[pg_test]
    fn test_mutable_cache_key_from_meta() {
        let segment_id = SegmentId::generate_random();
        let mutable_meta = SegmentMetaEntry::new_mutable(
            segment_id,
            50,
            pg_sys::InvalidTransactionId,
            SegmentMetaEntryMutable {
                header_block: 1,
                num_deleted_docs: 3,
                frozen: false,
            },
        );

        let db_oid = pg_sys::Oid::from(100);
        let index_oid = pg_sys::Oid::from(200);

        let key =
            MutableCacheKey::from_meta(db_oid, index_oid, &mutable_meta).expect("must create key");
        assert_eq!(key.database_oid, db_oid);
        assert_eq!(key.index_oid, index_oid);
        assert_eq!(key.segment_id, *segment_id.uuid_bytes());
        assert_eq!(
            key.bound,
            MutableSegmentVersion {
                max_doc: 50,
                num_deleted_docs: 3,
            }
        );

        let immutable_meta = SegmentMetaEntry::new_immutable(
            segment_id,
            50,
            pg_sys::InvalidTransactionId,
            SegmentMetaEntryImmutable::default(),
        );
        assert!(MutableCacheKey::from_meta(db_oid, index_oid, &immutable_meta).is_none());
    }

    unsafe fn test_header(arena_capacity: u32) -> MutableCacheHeader {
        let mut header: MutableCacheHeader = std::mem::zeroed();
        header.arena_capacity = arena_capacity;
        (*header.slab_pool.get()).init(arena_capacity as usize);
        header
    }

    #[pg_test]
    unsafe fn test_clock_sweep_eviction_and_usage_count() {
        let header = unsafe { test_header(1024 * 1024) }; // 1MB arena
        let slots = unsafe { &mut *header.slots.get() };
        let slab_pool = unsafe { &mut *header.slab_pool.get() };

        // Allocate two 512KB slabs (full capacity)
        let s0 = slab_pool.allocate(500 * 1024).unwrap();
        let s1 = slab_pool.allocate(500 * 1024).unwrap();

        // Slot 0: hot (usage_count = 3)
        slots[0] = CacheSlot {
            generation: 0,
            key: MutableCacheKey::default(),
            span: s0,
            active_readers: AtomicU32::new(0),
            usage_count: AtomicU32::new(3),
            state: AtomicU32::new(SlotState::Ready as u32),
        };

        // Slot 1: cold (usage_count = 0)
        slots[1] = CacheSlot {
            generation: 0,
            key: MutableCacheKey::default(),
            span: s1,
            active_readers: AtomicU32::new(0),
            usage_count: AtomicU32::new(0),
            state: AtomicU32::new(SlotState::Ready as u32),
        };

        // Allocate another 512KB slab. Slab pool is full, so evict_with_clock_sweep is triggered!
        let s2 = header
            .evict_with_clock_sweep(500 * 1024, slots, slab_pool)
            .expect("must evict cold slot and allocate");

        // Slot 1 (cold, usage_count = 0) must be evicted!
        assert_eq!(slots[1].state(), SlotState::Empty);
        // Slot 0 (hot) should still be Ready, but its usage_count decremented!
        assert_eq!(slots[0].state(), SlotState::Ready);
        assert_eq!(slots[0].usage_count.load(Ordering::Relaxed), 2);
        // New allocation took Slot 1's freed slab
        assert_eq!(s2.offset, s1.offset);
    }

    #[pg_test]
    unsafe fn test_active_readers_block_clock_sweep() {
        let header = unsafe { test_header(1024 * 1024) }; // 1MB arena
        let slots = unsafe { &mut *header.slots.get() };
        let slab_pool = unsafe { &mut *header.slab_pool.get() };

        let s0 = slab_pool.allocate(1000 * 1024).unwrap();
        slots[0] = CacheSlot {
            generation: 0,
            key: MutableCacheKey::default(),
            span: s0,
            active_readers: AtomicU32::new(2), // 2 readers reading!
            usage_count: AtomicU32::new(0),
            state: AtomicU32::new(SlotState::Ready as u32),
        };

        // Arena is full, and slot 0 has active readers > 0 -> eviction must fail!
        let blocked = header.evict_with_clock_sweep(500 * 1024, slots, slab_pool);
        assert!(blocked.is_none(), "Must not evict slot with active readers");
        assert_eq!(slots[0].state(), SlotState::Ready);

        // After readers finish:
        slots[0].active_readers.store(0, Ordering::Release);
        let allowed = header.evict_with_clock_sweep(500 * 1024, slots, slab_pool);
        assert!(allowed.is_some(), "Must evict after readers finish");
        assert_eq!(slots[0].state(), SlotState::Empty);
    }

    #[pg_test]
    unsafe fn test_eager_reclamation_of_superseded_slots() {
        let header = unsafe { test_header(1024 * 1024) }; // 1MB arena
        let slots = unsafe { &mut *header.slots.get() };
        let slab_pool = unsafe { &mut *header.slab_pool.get() };

        let s0 = slab_pool.allocate(500 * 1024).unwrap();
        slots[0] = CacheSlot {
            generation: 0,
            key: MutableCacheKey::default(),
            span: s0,
            active_readers: AtomicU32::new(0),
            usage_count: AtomicU32::new(0),
            state: AtomicU32::new(SlotState::Superseded as u32),
        };

        // Superseded slot with 0 readers is reclaimed on the clock sweep immediately
        let s1 = header
            .evict_with_clock_sweep(500 * 1024, slots, slab_pool)
            .expect("must reclaim superseded slot");
        assert_eq!(slots[0].state(), SlotState::Empty);
        assert_eq!(s1.offset, s0.offset);
    }

    #[pg_test]
    fn test_slot_invalidation() {
        let mut slots = [const { CacheSlot::empty() }; MAX_SLOTS];
        let seg_a = [1u8; 16];
        let seg_b = [2u8; 16];

        let key_a1 = MutableCacheKey {
            database_oid: pg_sys::Oid::from_u32(10),
            index_oid: pg_sys::Oid::from_u32(100),
            segment_id: seg_a,
            start_doc: 0,
            bound: MutableSegmentVersion {
                max_doc: 10,
                num_deleted_docs: 0,
            },
        };
        let key_a2 = MutableCacheKey {
            database_oid: pg_sys::Oid::from_u32(10),
            index_oid: pg_sys::Oid::from_u32(100),
            segment_id: seg_a,
            start_doc: 0,
            bound: MutableSegmentVersion {
                max_doc: 20,
                num_deleted_docs: 0,
            },
        };
        let key_b = MutableCacheKey {
            database_oid: pg_sys::Oid::from_u32(10),
            index_oid: pg_sys::Oid::from_u32(100),
            segment_id: seg_b,
            start_doc: 0,
            bound: MutableSegmentVersion {
                max_doc: 5,
                num_deleted_docs: 0,
            },
        };
        let key_other_index = MutableCacheKey {
            database_oid: pg_sys::Oid::from_u32(10),
            index_oid: pg_sys::Oid::from_u32(200),
            segment_id: seg_a,
            start_doc: 0,
            bound: MutableSegmentVersion {
                max_doc: 10,
                num_deleted_docs: 0,
            },
        };

        slots[0] = CacheSlot {
            generation: 0,
            key: key_a1,
            span: ArenaSpan {
                offset: 0,
                len: 100,
                order: 0,
            },
            state: AtomicU32::new(SlotState::Ready as u32),
            active_readers: AtomicU32::new(0),
            usage_count: AtomicU32::new(0),
        };
        slots[1] = CacheSlot {
            generation: 0,
            key: key_a2,
            span: ArenaSpan {
                offset: 100,
                len: 100,
                order: 0,
            },
            state: AtomicU32::new(SlotState::Ready as u32),
            active_readers: AtomicU32::new(0),
            usage_count: AtomicU32::new(0),
        };
        slots[2] = CacheSlot {
            generation: 0,
            key: key_b,
            span: ArenaSpan {
                offset: 200,
                len: 100,
                order: 0,
            },
            state: AtomicU32::new(SlotState::Ready as u32),
            active_readers: AtomicU32::new(0),
            usage_count: AtomicU32::new(0),
        };
        slots[3] = CacheSlot {
            generation: 0,
            key: key_other_index,
            span: ArenaSpan {
                offset: 300,
                len: 100,
                order: 0,
            },
            state: AtomicU32::new(SlotState::Ready as u32),
            active_readers: AtomicU32::new(0),
            usage_count: AtomicU32::new(0),
        };

        // Invalidate segment A in index 100
        for slot in &mut slots {
            if slot.state() != SlotState::Empty
                && slot.key.database_oid == pg_sys::Oid::from_u32(10)
                && slot.key.index_oid == pg_sys::Oid::from_u32(100)
                && slot.key.segment_id == seg_a
            {
                *slot = CacheSlot::empty();
            }
        }

        assert_eq!(slots[0].state(), SlotState::Empty);
        assert_eq!(slots[1].state(), SlotState::Empty);
        assert_eq!(slots[2].state(), SlotState::Ready);
        assert_eq!(slots[3].state(), SlotState::Ready);

        // Invalidate all of index 100
        for slot in &mut slots {
            if slot.state() != SlotState::Empty
                && slot.key.database_oid == pg_sys::Oid::from_u32(10)
                && slot.key.index_oid == pg_sys::Oid::from_u32(100)
            {
                *slot = CacheSlot::empty();
            }
        }

        assert_eq!(slots[2].state(), SlotState::Empty);
        assert_eq!(slots[3].state(), SlotState::Ready);
    }

    #[pg_test]
    fn test_inflight_build_table() {
        let mut inflights = [const { InflightBuild::empty() }; MAX_INFLIGHT_BUILDS];
        assert!(inflights[0].is_empty());

        let key = MutableCacheKey {
            database_oid: pg_sys::Oid::from_u32(1),
            index_oid: pg_sys::Oid::from_u32(2),
            segment_id: [42u8; 16],
            start_doc: 0,
            bound: MutableSegmentVersion {
                max_doc: 100,
                num_deleted_docs: 0,
            },
        };

        // Claim entry
        inflights[0].key = key;
        inflights[0].builder_pid = 12345;
        assert!(!inflights[0].is_empty());

        // Match entry
        let found = inflights
            .iter()
            .any(|b| !b.is_empty() && b.key == key && b.builder_pid == 12345);
        assert!(found);

        // Clear entry
        inflights[0] = InflightBuild::empty();
        assert!(inflights[0].is_empty());
    }
}

#[cfg(test)]
mod backend {
    use super::super::MAX_INFLIGHT_BUILDS;
    use super::CACHE_CAPACITY_TEST_LOCK_KEY;
    use postgres::error::SqlState;
    use postgres::{Client, NoTls};
    use rstest::rstest;
    use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
    use std::sync::{Mutex, Once};
    use std::thread::{sleep, spawn};
    use std::time::{Duration, Instant};

    static SCHEDULE: Mutex<()> = Mutex::new(());

    fn connect() -> Client {
        let mut client = if let Ok(url) = std::env::var("PG_SEARCH_TEST_DATABASE_URL") {
            Client::connect(&url, NoTls).unwrap()
        } else {
            static INITIALIZE: Once = Once::new();
            INITIALIZE.call_once(|| {
                crate::pg_test::setup(vec![]);
                pgrx_tests::run_test(
                    "bootstrap_test_server",
                    None,
                    crate::pg_test::postgresql_conf_options(),
                )
                .unwrap();
            });
            pgrx_tests::client().unwrap().0
        };
        client.batch_execute("SET statement_timeout='10s'").unwrap();
        client
    }

    fn connect_control() -> Client {
        let mut client = connect();
        client
            .query_one(
                "SELECT pg_advisory_lock_shared($1)",
                &[&CACHE_CAPACITY_TEST_LOCK_KEY],
            )
            .unwrap();
        client
    }

    fn wait_until(description: &str, mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !condition() {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {description}"
            );
            sleep(Duration::from_millis(10));
        }
    }

    fn wait_for_event(control: &mut Client, pid: i32, event: &str) {
        wait_until(event, || {
            control
                .query_one(
                    "SELECT EXISTS(SELECT FROM pg_stat_activity WHERE pid=$1 AND wait_event=$2)",
                    &[&pid, &event],
                )
                .unwrap()
                .get(0)
        });
    }

    #[test]
    fn leader_pin_survives_parallel_teardown() {
        let _schedule = SCHEDULE.lock().unwrap_or_else(|error| error.into_inner());
        let mut control = connect_control();
        let mut leader = connect();
        let id = 72137_i32;
        let pid: i32 = leader
            .query_one(
                "SELECT pg_backend_pid(), tests.test_watch_exit_pin($1)",
                &[&id],
            )
            .unwrap()
            .get(0);
        let handle = spawn(move || {
            leader.query_one(
                "SELECT tests.test_mutable_cache_access($1, false, true)",
                &[&id],
            )
        });
        wait_for_event(&mut control, pid, "PgSleep");
        assert!(
            control
                .query_one("SELECT pg_terminate_backend($1, 5000)", &[&pid])
                .unwrap()
                .get::<_, bool>(0)
        );
        assert!(handle.join().unwrap().is_err());
        let readers: i64 = control
            .query_one("SELECT tests.test_mutable_cache_readers($1, false)", &[&id])
            .unwrap()
            .get(0);
        assert_eq!(
            readers, 0,
            "leader released its pin before parallel teardown"
        );
    }

    #[test]
    fn concurrent_readers_share_published_build() {
        const WAITERS: usize = 3;
        const KEY: i32 = 72133;
        let _schedule = SCHEDULE.lock().unwrap_or_else(|error| error.into_inner());
        let mut control = connect_control();
        control
            .query_one("SELECT pg_advisory_lock($1::int::bigint)", &[&KEY])
            .unwrap();
        let mut builder = connect();
        let builder_pid: i32 = builder
            .query_one("SELECT pg_backend_pid()", &[])
            .unwrap()
            .get(0);
        let builder = spawn(move || {
            builder.query_one(
                "SELECT tests.test_mutable_cache_access($1, true, false)",
                &[&KEY],
            )
        });
        wait_for_event(&mut control, builder_pid, "advisory");
        let mut waiters = Vec::new();
        for _ in 0..WAITERS {
            let mut waiter = connect();
            let pid: i32 = waiter
                .query_one("SELECT pg_backend_pid()", &[])
                .unwrap()
                .get(0);
            let handle = spawn(move || {
                waiter.query_one(
                    "SELECT tests.test_mutable_cache_access($1, true, false)",
                    &[&KEY],
                )
            });
            wait_for_event(&mut control, pid, "Extension");
            waiters.push((pid, handle));
        }
        assert!(
            control
                .query_one(
                    "SELECT tests.test_mutable_cache_access($1, false, false)",
                    &[&(KEY + 1)]
                )
                .unwrap()
                .get::<_, bool>(0)
        );
        for (pid, handle) in &waiters {
            wait_for_event(&mut control, *pid, "Extension");
            assert!(!handle.is_finished());
        }
        control
            .query_one("SELECT pg_advisory_unlock($1::int::bigint)", &[&KEY])
            .unwrap();
        assert!(builder.join().unwrap().unwrap().get::<_, bool>(0));
        for (_, waiter) in waiters {
            assert!(waiter.join().unwrap().unwrap().get::<_, bool>(0));
        }
        assert_eq!(
            control
                .query_one("SELECT tests.test_mutable_cache_readers($1, true)", &[&KEY])
                .unwrap()
                .get::<_, i64>(0),
            -1
        );
    }

    #[test]
    fn exhausted_inflight_builds_wait_for_a_slot() {
        const BUILDERS: usize = MAX_INFLIGHT_BUILDS;
        const FIRST_KEY: i32 = 72140;
        const WAITER_KEY: i32 = FIRST_KEY + BUILDERS as i32;

        let _schedule = SCHEDULE.lock().unwrap_or_else(|error| error.into_inner());
        let mut control = connect_control();
        let builder_keys: Vec<i32> = (0..BUILDERS)
            .map(|offset| FIRST_KEY + offset as i32)
            .collect();
        for id in &builder_keys {
            control
                .query_one("SELECT pg_advisory_lock($1::int::bigint)", &[id])
                .unwrap();
        }

        let mut builders = Vec::new();
        for id in builder_keys.iter().copied() {
            let mut builder = connect();
            let pid: i32 = builder
                .query_one("SELECT pg_backend_pid()", &[])
                .unwrap()
                .get(0);
            let handle = spawn(move || {
                builder.query_one(
                    "SELECT tests.test_mutable_cache_access($1, true, false)",
                    &[&id],
                )
            });
            wait_for_event(&mut control, pid, "advisory");
            builders.push(handle);
        }

        let mut waiter = connect();
        let waiter_pid: i32 = waiter
            .query_one("SELECT pg_backend_pid()", &[])
            .unwrap()
            .get(0);
        let waiter = spawn(move || {
            waiter.query_one(
                "SELECT tests.test_mutable_cache_access($1, false, false)",
                &[&WAITER_KEY],
            )
        });
        wait_for_event(&mut control, waiter_pid, "Extension");
        assert!(!waiter.is_finished());

        // Free one slot: the waiter should claim it and publish itself to the cache.
        control
            .query_one(
                "SELECT pg_advisory_unlock($1::int::bigint)",
                &[&builder_keys[0]],
            )
            .unwrap();
        assert!(
            builders
                .remove(0)
                .join()
                .unwrap()
                .unwrap()
                .get::<_, bool>(0)
        );
        assert!(waiter.join().unwrap().unwrap().get::<_, bool>(0));
        assert_eq!(
            control
                .query_one(
                    "SELECT tests.test_mutable_cache_readers($1, false)",
                    &[&WAITER_KEY],
                )
                .unwrap()
                .get::<_, i64>(0),
            0
        );

        for id in builder_keys.iter().skip(1) {
            control
                .query_one("SELECT pg_advisory_unlock($1::int::bigint)", &[id])
                .unwrap();
        }
        for builder in builders {
            assert!(builder.join().unwrap().unwrap().get::<_, bool>(0));
        }

        for id in builder_keys
            .iter()
            .copied()
            .chain(std::iter::once(WAITER_KEY))
        {
            assert_eq!(
                control
                    .query_one("SELECT tests.test_mutable_cache_readers($1, true)", &[&id],)
                    .unwrap()
                    .get::<_, i64>(0),
                -1
            );
        }
    }

    #[rstest]
    #[case::cancel(false, 72135)]
    #[case::terminate(true, 72136)]
    fn interrupted_waiter_does_not_cancel_builder(#[case] terminate: bool, #[case] id: i32) {
        let _schedule = SCHEDULE.lock().unwrap_or_else(|error| error.into_inner());
        let mut control = connect_control();
        control
            .query_one("SELECT pg_advisory_lock($1::int::bigint)", &[&id])
            .unwrap();
        let mut builder = connect();
        let builder_pid: i32 = builder
            .query_one("SELECT pg_backend_pid()", &[])
            .unwrap()
            .get(0);
        let builder = spawn(move || {
            builder.query_one(
                "SELECT tests.test_mutable_cache_access($1, true, false)",
                &[&id],
            )
        });
        wait_for_event(&mut control, builder_pid, "advisory");
        let mut waiter = connect();
        let pid: i32 = waiter
            .query_one("SELECT pg_backend_pid()", &[])
            .unwrap()
            .get(0);
        let waiter = spawn(move || {
            let result = waiter.query_one(
                "SELECT tests.test_mutable_cache_access($1, false, false)",
                &[&id],
            );
            (waiter, result)
        });
        wait_for_event(&mut control, pid, "Extension");
        let signal = if terminate {
            "pg_terminate_backend"
        } else {
            "pg_cancel_backend"
        };
        assert!(
            control
                .query_one(&format!("SELECT {signal}($1)"), &[&pid])
                .unwrap()
                .get::<_, bool>(0)
        );
        let (mut waiter, result) = waiter.join().unwrap();
        let error = result.unwrap_err();
        if !terminate {
            assert_eq!(error.code(), Some(&SqlState::QUERY_CANCELED));
        }
        wait_for_event(&mut control, builder_pid, "advisory");
        control
            .query_one("SELECT pg_advisory_unlock($1::int::bigint)", &[&id])
            .unwrap();
        assert!(builder.join().unwrap().unwrap().get::<_, bool>(0));
        if !terminate {
            assert!(
                waiter
                    .query_one(
                        "SELECT tests.test_mutable_cache_access($1, false, false)",
                        &[&id]
                    )
                    .unwrap()
                    .get::<_, bool>(0)
            );
        }
        assert_eq!(
            control
                .query_one("SELECT tests.test_mutable_cache_readers($1, true)", &[&id])
                .unwrap()
                .get::<_, i64>(0),
            -1
        );
    }

    #[rstest]
    #[case::cancel_reader(false, false, 65251)]
    #[case::terminate_reader(true, false, 65252)]
    #[case::cancel_builder(false, true, 65253)]
    #[case::terminate_builder(true, true, 65254)]
    fn backend_exit_releases_cache_resources(
        #[case] terminate: bool,
        #[case] building: bool,
        #[case] id: i32,
    ) {
        let _schedule = SCHEDULE.lock().unwrap_or_else(|error| error.into_inner());
        let mut control = connect_control();
        if building {
            control
                .query_one("SELECT pg_advisory_lock($1::int::bigint)", &[&id])
                .unwrap();
        }
        let mut victim = connect();
        let pid: i32 = victim
            .query_one("SELECT pg_backend_pid()", &[])
            .unwrap()
            .get(0);
        let victim = spawn(move || {
            victim.query_one(
                "SELECT tests.test_mutable_cache_access($1, $2, $3)",
                &[&id, &building, &!building],
            )
        });
        wait_for_event(
            &mut control,
            pid,
            if building { "advisory" } else { "PgSleep" },
        );
        let mut build_waiter = None;
        let keeper = if building {
            let mut waiter = connect();
            let waiter_pid: i32 = waiter
                .query_one("SELECT pg_backend_pid()", &[])
                .unwrap()
                .get(0);
            let handle = spawn(move || {
                waiter.query_one(
                    "SELECT tests.test_mutable_cache_access($1, false, false)",
                    &[&id],
                )
            });
            wait_for_event(&mut control, waiter_pid, "Extension");
            assert!(!handle.is_finished());
            build_waiter = Some(handle);
            None
        } else {
            let mut keeper = connect();
            let keeper_pid: i32 = keeper
                .query_one("SELECT pg_backend_pid()", &[])
                .unwrap()
                .get(0);
            let handle = spawn(move || {
                keeper.query_one(
                    "SELECT tests.test_mutable_cache_access($1, false, true)",
                    &[&id],
                )
            });
            wait_until("second cache reader parking", || {
                control.query_one(
                    "SELECT EXISTS(SELECT FROM pg_stat_activity WHERE pid=$1 AND wait_event='PgSleep')",
                    &[&keeper_pid],
                ).unwrap().get(0)
            });
            let readers: i64 = control
                .query_one("SELECT tests.test_mutable_cache_readers($1, true)", &[&id])
                .unwrap()
                .get(0);
            assert_eq!(readers, 2);
            Some((keeper_pid, handle))
        };
        let signal = if terminate {
            "pg_terminate_backend"
        } else {
            "pg_cancel_backend"
        };
        assert!(
            control
                .query_one(&format!("SELECT {signal}($1)"), &[&pid])
                .unwrap()
                .get::<_, bool>(0)
        );
        assert!(victim.join().unwrap().is_err());
        if let Some(waiter) = build_waiter {
            assert!(waiter.join().unwrap().unwrap().get::<_, bool>(0));
            assert_eq!(
                control
                    .query_one("SELECT tests.test_mutable_cache_readers($1, false)", &[&id])
                    .unwrap()
                    .get::<_, i64>(0),
                0
            );
            control
                .query_one("SELECT pg_advisory_unlock($1::int::bigint)", &[&id])
                .unwrap();
        }
        if let Some((pid, keeper)) = keeper {
            wait_until("only the surviving reader's pin remaining", || {
                control
                    .query_one("SELECT tests.test_mutable_cache_readers($1, false)", &[&id])
                    .unwrap()
                    .get::<_, i64>(0)
                    == 1
            });
            assert!(
                control
                    .query_one("SELECT pg_cancel_backend($1)", &[&pid])
                    .unwrap()
                    .get::<_, bool>(0)
            );
            assert!(keeper.join().unwrap().is_err());
        }
        wait_until("reader pins reclaimed", || {
            control
                .query_one("SELECT tests.test_mutable_cache_readers($1, true)", &[&id])
                .unwrap()
                .get::<_, i64>(0)
                == -1
        });
        assert_eq!(
            control.query_one("SELECT 1", &[]).unwrap().get::<_, i32>(0),
            1
        );
    }

    #[test]
    fn live_toast_corruption_is_not_cached() {
        let _schedule = SCHEDULE.lock().unwrap_or_else(|error| error.into_inner());
        let mut client = connect_control();
        client
            .batch_execute(
                "CREATE EXTENSION IF NOT EXISTS pg_surgery;
                 SET max_parallel_workers_per_gather=0;
                 DROP TABLE IF EXISTS cache_corrupt_toast;
                 CREATE TABLE cache_corrupt_toast(id bigint PRIMARY KEY, body text)
                     WITH(autovacuum_enabled=false);
                 ALTER TABLE cache_corrupt_toast ALTER COLUMN body SET STORAGE EXTERNAL;
                 CREATE INDEX cache_corrupt_toast_idx ON cache_corrupt_toast USING paradedb(id, body)
                     WITH(mutable_segment_rows=1000, layer_sizes='0', background_layer_sizes='0');
                 INSERT INTO cache_corrupt_toast VALUES
                     (1, 'marker'), (2, 'marker ' || repeat(md5('2') || ' ', 200)), (3, 'marker');
                 DO $$
                 DECLARE toast_relation regclass;
                 BEGIN
                     SELECT reltoastrelid INTO toast_relation FROM pg_class
                     WHERE oid='cache_corrupt_toast'::regclass;
                     EXECUTE format('SELECT heap_force_kill(%L::regclass, array_agg(ctid)) FROM %s',
                                    toast_relation, toast_relation);
                 END $$;",
            )
            .unwrap();
        let error = client
            .query(
                "SELECT length(body) FROM cache_corrupt_toast WHERE id=2",
                &[],
            )
            .unwrap_err();
        assert_eq!(error.code(), Some(&SqlState::DATA_CORRUPTED));

        let query = "SELECT id FROM cache_corrupt_toast WHERE body ||| 'marker' ORDER BY id";
        for enabled in [false, true] {
            client
                .batch_execute(&format!(
                    "SET paradedb.enable_mutable_segment_cache={enabled}"
                ))
                .unwrap();
            for _ in 0..2 {
                let error = client.query(query, &[]).unwrap_err();
                assert_eq!(error.code(), Some(&SqlState::DATA_CORRUPTED));
            }
        }

        let mut snapshot = connect();
        snapshot
            .batch_execute(
                "BEGIN ISOLATION LEVEL REPEATABLE READ;
                 SELECT id FROM cache_corrupt_toast;",
            )
            .unwrap();
        client
            .execute("DELETE FROM cache_corrupt_toast WHERE id=2", &[])
            .unwrap();
        for _ in 0..2 {
            let ids: Vec<i64> = client
                .query(query, &[])
                .unwrap()
                .iter()
                .map(|row| row.get(0))
                .collect();
            assert_eq!(ids, [1, 3]);
        }
        let error = snapshot.query(query, &[]).unwrap_err();
        assert_eq!(error.code(), Some(&SqlState::DATA_CORRUPTED));
        snapshot.batch_execute("ROLLBACK").unwrap();

        client
            .batch_execute(
                "TRUNCATE cache_corrupt_toast;
                 INSERT INTO cache_corrupt_toast VALUES (1, 'marker'), (3, 'marker');",
            )
            .unwrap();
        for _ in 0..2 {
            let ids: Vec<i64> = client
                .query(query, &[])
                .unwrap()
                .iter()
                .map(|row| row.get(0))
                .collect();
            assert_eq!(ids, [1, 3]);
        }
        client
            .batch_execute("DROP TABLE cache_corrupt_toast")
            .unwrap();
    }

    #[test]
    fn maintenance_merge_rechecks_heap_visibility() {
        const INLINE_BODY_HASH_COUNT: usize = 128;

        let _schedule = SCHEDULE.lock().unwrap_or_else(|error| error.into_inner());
        let mut client = connect_control();
        let interval: i32 = client
            .query_one(
                "SELECT setting::int FROM pg_settings WHERE name='paradedb.mutable_sweep_interval'",
                &[],
            )
            .unwrap()
            .get(0);
        let result = catch_unwind(AssertUnwindSafe(|| {
            if interval != 0 {
                client
                    .batch_execute("ALTER SYSTEM SET paradedb.mutable_sweep_interval=0")
                    .unwrap();
                client.simple_query("SELECT pg_reload_conf()").unwrap();
            }
            wait_until("periodic flushing paused", || {
                client
                    .query_one(
                        "SELECT current_setting('paradedb.mutable_sweep_interval')::int=0
                     AND NOT EXISTS(SELECT FROM pg_stat_activity
                         WHERE datname=current_database() AND backend_type='pg_search mutable sweep')",
                        &[],
                    )
                    .unwrap()
                    .get(0)
            });
            client
                .batch_execute(
                    "SET max_parallel_workers_per_gather=0;
                 SET paradedb.enable_aggregate_custom_scan=off;",
                )
                .unwrap();
            let mut sizes = Vec::new();
            for enabled in [false, true] {
                let table = format!("cache_dead_merge_{enabled}");
                client.batch_execute(&format!(
                "SET paradedb.enable_mutable_segment_cache={enabled};
                 DROP TABLE IF EXISTS {table};
                 CREATE TABLE {table}(id bigint PRIMARY KEY, body text) WITH(autovacuum_enabled=false);
                 ALTER TABLE {table} ALTER COLUMN body SET STORAGE PLAIN;
                 CREATE INDEX {table}_idx ON {table} USING paradedb(id, body)
                     WITH(mutable_segment_rows=200, target_segment_count=1, layer_sizes='0', background_layer_sizes='0');"
            )).unwrap();
                client.execute(&format!(
                "INSERT INTO {table}
                 SELECT i, 'marker ' || (SELECT string_agg(md5(g::text), ' ') FROM generate_series(1,{INLINE_BODY_HASH_COUNT}) g)
                 FROM generate_series(1,200) i"
            ), &[]).unwrap();
                let query = format!("SELECT count(*) FROM {table} WHERE body ||| 'marker'");
                let plan = client
                    .query(&format!("EXPLAIN (COSTS OFF) {query}"), &[])
                    .unwrap();
                assert!(
                    plan.iter()
                        .any(|row| row.get::<_, String>(0).contains("Custom Scan"))
                );
                assert_eq!(client.query_one(&query, &[]).unwrap().get::<_, i64>(0), 200);
                client
                    .execute(&format!("DELETE FROM {table}"), &[])
                    .unwrap();
                client
                    .batch_execute(&format!(
                        "ALTER INDEX {table}_idx SET(mutable_segment_rows=0)"
                    ))
                    .unwrap();
                assert_eq!(
                    client
                        .query_one(
                            &format!("SELECT paradedb.test_merge_index('{table}_idx')"),
                            &[]
                        )
                        .unwrap()
                        .get::<_, i64>(0),
                    1
                );
                sizes.push(client.query_one(&format!(
                "SELECT coalesce(sum(byte_size),0)::bigint FROM pdb.index_info('{table}_idx') WHERE visible"
            ), &[]).unwrap().get::<_, i64>(0));
                client
                    .batch_execute(&format!("DROP TABLE {table}"))
                    .unwrap();
            }
            assert!(
                sizes[1] <= sizes[0] + 8192,
                "cached merge retained dead contents: {sizes:?}"
            );
        }));
        if interval != 0 {
            client
                .batch_execute(&format!(
                    "ALTER SYSTEM SET paradedb.mutable_sweep_interval={interval}"
                ))
                .unwrap();
            client.simple_query("SELECT pg_reload_conf()").unwrap();
        }
        if let Err(error) = result {
            resume_unwind(error);
        }
    }
}
