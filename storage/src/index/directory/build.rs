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

use super::remote::Scratch;
use crate::api::{HashMap, HashSet};
use crate::index::directory::mvcc::PgTempFile;
use crate::postgres::buffile::TempFileOwner;
use crate::postgres::customscan::mpp::run_on_main_thread;
use crate::postgres::resowner::ResourceOwnerStamp;
use crate::postgres::storage::block::SegmentFileDetails;
#[cfg(feature = "pg_test")]
use crate::postgres::storage::coordination_test;
use parking_lot::Mutex;
use pgrx::pg_sys;
use std::fmt;
use std::io::{self, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use tantivy::directory::error::{DeleteError, LockError, OpenReadError, OpenWriteError};
use tantivy::directory::{
    AntiCallToken, DirectoryLock, FileHandle, FileSlice, InnerWritePtr, Lock, OwnedBytes,
    TempFilePtr, TerminatingWrite, WatchCallback, WatchHandle,
};
use tantivy::index::SegmentId;
use tantivy::{Directory, HasLen};

type SharedFile = Arc<Mutex<BuildFile>>;

/// Worker-local segment components. Only final build outputs enter the index relation.
#[derive(Clone)]
pub struct BuildDirectory {
    remote: bool,
    files: Arc<Mutex<HashMap<PathBuf, SharedFile>>>,
    owner: ResourceOwnerStamp,
    #[cfg(unix)]
    temp_paths: Arc<Mutex<HashSet<PathBuf>>>,
}

impl fmt::Debug for BuildDirectory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BuildDirectory")
            .field("files", &self.files.lock().len())
            .finish()
    }
}

impl BuildDirectory {
    pub fn for_s3() -> Self {
        Self {
            remote: true,
            ..Self::new()
        }
    }

    pub(crate) fn is_s3(&self) -> bool {
        self.remote
    }

    pub fn new() -> Self {
        Self {
            remote: false,
            files: Default::default(),
            owner: ResourceOwnerStamp::current(),
            #[cfg(unix)]
            temp_paths: Default::default(),
        }
    }

    pub fn segment_byte_size(&self, segment_id: SegmentId) -> u64 {
        self.files
            .lock()
            .iter()
            .filter(|(path, _)| path.segment_id() == Some(segment_id))
            .map(|(_, file)| file.lock().len as u64)
            .sum()
    }

    pub fn available_disk_bytes(&self) -> Option<u64> {
        #[cfg(unix)]
        {
            self.temp_paths
                .lock()
                .iter()
                .filter_map(|path| rustix::fs::statvfs(path).ok())
                .map(|stat| stat.f_bavail.saturating_mul(stat.f_frsize))
                .min()
        }
        #[cfg(not(unix))]
        {
            None
        }
    }

    pub fn segment_files(&self, segment_ids: impl IntoIterator<Item = SegmentId>) -> Vec<PathBuf> {
        let ids: HashSet<_> = segment_ids.into_iter().collect();
        self.files
            .lock()
            .keys()
            .filter(|path| path.segment_id().is_some_and(|id| ids.contains(&id)))
            .cloned()
            .collect()
    }
}

impl Default for BuildDirectory {
    fn default() -> Self {
        Self::new()
    }
}

impl Directory for BuildDirectory {
    fn get_file_handle(&self, path: &Path) -> Result<Arc<dyn FileHandle>, OpenReadError> {
        let file = self
            .files
            .lock()
            .get(path)
            .cloned()
            .ok_or_else(|| OpenReadError::FileDoesNotExist(path.to_path_buf()))?;
        let len = file.lock().len;
        Ok(Arc::new(BuildFileReader::new(file, len)))
    }

    fn open_unfinished(&self, path: &Path, len: usize) -> Result<FileSlice, OpenReadError> {
        let file = self
            .files
            .lock()
            .get(path)
            .cloned()
            .ok_or_else(|| OpenReadError::FileDoesNotExist(path.to_path_buf()))?;
        let mut guard = file.lock();
        let limit = guard.len;
        let WriteState::Checkpointed(reader) = &mut guard.state else {
            return Err(OpenReadError::wrap_io_error(
                io::Error::new(io::ErrorKind::InvalidInput, "file is not at a checkpoint"),
                path.to_path_buf(),
            ));
        };
        if len > limit {
            return Err(OpenReadError::wrap_io_error(
                io::Error::new(io::ErrorKind::InvalidInput, "read exceeds checkpoint"),
                path.to_path_buf(),
            ));
        }
        let prefix = reader.upgrade().unwrap_or_else(|| {
            let prefix = Arc::new(BuildFileReader::new(file.clone(), limit));
            *reader = Arc::downgrade(&prefix);
            prefix
        });
        Ok(FileSlice::new(prefix).slice(..len))
    }

    fn delete(&self, path: &Path) -> Result<(), DeleteError> {
        self.files
            .lock()
            .remove(path)
            .map(|_| ())
            .ok_or_else(|| DeleteError::FileDoesNotExist(path.to_path_buf()))
    }

    fn exists(&self, path: &Path) -> Result<bool, OpenReadError> {
        Ok(self.files.lock().contains_key(path))
    }

    fn open_write_inner(&self, path: &Path) -> Result<InnerWritePtr, OpenWriteError> {
        let mut files = self.files.lock();
        if files.contains_key(path) {
            return Err(OpenWriteError::FileAlreadyExists(path.to_path_buf()));
        }
        let file = run_on_main_thread(|_| {
            assert_eq!(self.owner, ResourceOwnerStamp::current());
            Arc::new(Mutex::new(BuildFile {
                scratch: self.remote.then(Scratch::default),
                state: WriteState::Writing,
                file: StagedBytes::Disk(TempFileOwner::new(unsafe {
                    pg_sys::PrepareTempTablespaces();
                    pg_sys::OpenTemporaryFile(false)
                })),
                len: 0,
            }))
        });
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let directory = file
                .lock()
                .file
                .with(|handle| {
                    let name = unsafe { std::ffi::CStr::from_ptr(pg_sys::FilePathName(handle)) };
                    Ok(Path::new(std::ffi::OsStr::from_bytes(name.to_bytes()))
                        .parent()
                        .expect("temporary file directory")
                        .to_path_buf())
                })
                .map_err(|error| OpenWriteError::wrap_io_error(error, path.to_path_buf()))?;
            self.temp_paths.lock().insert(directory);
        }
        files.insert(path.to_path_buf(), file.clone());
        Ok(Box::new(BuildFileWriter(file)))
    }

    fn open_temp_file(&self) -> io::Result<TempFilePtr> {
        Ok(Box::new(PgTempFile::create(self.remote)))
    }

    fn atomic_read(&self, path: &Path) -> Result<Vec<u8>, OpenReadError> {
        Err(OpenReadError::FileDoesNotExist(path.to_path_buf()))
    }

    fn atomic_write(&self, _path: &Path, _data: &[u8]) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "build directories only store segment components",
        ))
    }

    fn sync_directory(&self) -> io::Result<()> {
        Ok(())
    }

    fn acquire_lock(&self, _lock: &Lock) -> Result<DirectoryLock, LockError> {
        Ok(DirectoryLock::from(Box::new(())))
    }

    fn watch(&self, _callback: WatchCallback) -> tantivy::Result<WatchHandle> {
        Err(tantivy::TantivyError::InvalidArgument(
            "build directories do not support commit watches".into(),
        ))
    }

    fn list_managed_files(&self) -> tantivy::Result<std::collections::HashSet<PathBuf>> {
        Ok(self.files.lock().keys().cloned().collect())
    }

    fn register_files_as_managed(
        &self,
        _files: Vec<PathBuf>,
        _overwrite: bool,
    ) -> tantivy::Result<()> {
        Ok(())
    }

    fn supports_garbage_collection(&self) -> bool {
        false
    }
}

enum StagedBytes {
    Disk(TempFileOwner<pg_sys::File>),
    Inline(Box<[u8]>),
}

impl StagedBytes {
    fn with<T>(&self, action: impl FnOnce(pg_sys::File) -> io::Result<T>) -> io::Result<T> {
        match self {
            Self::Disk(file) => file.with(action),
            Self::Inline(_) => Err(io::Error::other("component already finalized")),
        }
    }
}

enum WriteState {
    Writing,
    Checkpointed(Weak<BuildFileReader>),
    Resumed,
    Finished,
}

struct BuildFile {
    state: WriteState,
    scratch: Option<Scratch>,
    file: StagedBytes,
    len: usize,
}

impl BuildFile {
    fn read_exact_at(&self, data: &mut [u8], offset: usize) -> io::Result<()> {
        if let StagedBytes::Inline(bytes) = &self.file {
            data.copy_from_slice(&bytes[offset..offset + data.len()]);
            return Ok(());
        }
        let mut offset: pg_sys::off_t = offset.try_into().map_err(io::Error::other)?;
        pgrx::check_for_interrupts();
        self.file.with(|file| {
            let mut data = data;
            while !data.is_empty() {
                let n = unsafe {
                    pg_sys::FileRead(
                        file,
                        data.as_mut_ptr().cast(),
                        data.len().min(i32::MAX as usize) as _,
                        offset,
                        pg_sys::WaitEventIO::WAIT_EVENT_BUFFILE_READ,
                    )
                };
                if n < 0 {
                    return Err(io::Error::last_os_error());
                }
                if n == 0 {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                offset += n as pg_sys::off_t;
                data = &mut data[n as usize..];
            }
            Ok(())
        })
    }
}

struct BuildFileWriter(SharedFile);

impl Write for BuildFileWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        // Other component BufWriters may flush on drop while a PostgreSQL error unwinds.
        if std::thread::panicking() {
            return Ok(data.len());
        }
        let mut file = self.0.lock();
        if let WriteState::Checkpointed(reader) = &file.state
            && reader.strong_count() != 0
        {
            return Err(io::Error::new(
                io::ErrorKind::ResourceBusy,
                "checkpoint reader is still open",
            ));
        }
        let offset = file.len;
        let new_len = offset.checked_add(data.len()).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "build temporary file is too large",
            )
        })?;
        let _: pg_sys::off_t = new_len.try_into().map_err(io::Error::other)?;
        pgrx::check_for_interrupts();
        if let Some(scratch) = &mut file.scratch {
            scratch.reserve(data.len())?;
        }
        file.file.with(|handle| {
            let mut offset = offset as pg_sys::off_t;
            let mut remaining = data;
            while !remaining.is_empty() {
                let n = unsafe {
                    pg_sys::FileWrite(
                        handle,
                        remaining.as_ptr().cast_mut().cast(),
                        remaining.len().min(i32::MAX as usize) as _,
                        offset,
                        pg_sys::WaitEventIO::WAIT_EVENT_BUFFILE_WRITE,
                    )
                };
                if n < 0 {
                    return Err(io::Error::last_os_error());
                }
                if n == 0 {
                    return Err(io::ErrorKind::WriteZero.into());
                }
                offset += n as pg_sys::off_t;
                remaining = &remaining[n as usize..];
            }
            Ok(())
        })?;
        if new_len > offset && matches!(file.state, WriteState::Checkpointed(_)) {
            file.state = WriteState::Resumed;
        }
        file.len = new_len;
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        // Writes go directly to the VFD; scratch data does not need durable flushing.
        Ok(())
    }
}

impl TerminatingWrite for BuildFileWriter {
    fn checkpoint(&mut self) -> io::Result<()> {
        self.flush()?;
        let mut file = self.0.lock();
        if !matches!(file.state, WriteState::Writing) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "component already checkpointed",
            ));
        }
        file.state = WriteState::Checkpointed(Weak::new());
        #[cfg(feature = "pg_test")]
        if file.scratch.is_some() {
            drop(file);
            run_on_main_thread(|_| unsafe {
                coordination_test::pause(
                    c"pg_search.test_vector_checkpoint_ready",
                    c"pg_search.test_vector_checkpoint_gate",
                )
            });
        }
        Ok(())
    }

    fn terminate_ref(&mut self, _token: AntiCallToken) -> io::Result<()> {
        const SMALL_COMPONENT_BYTES: usize = 512;
        self.flush()?;
        let mut file = self.0.lock();
        file.state = WriteState::Finished;
        if file.scratch.is_some() && file.len <= SMALL_COMPONENT_BYTES {
            // Release the temporary file for small, finalized components but retain the reservation.
            let mut data = vec![0; file.len];
            file.read_exact_at(&mut data, 0)?;
            file.file = StagedBytes::Inline(data.into_boxed_slice());
        }
        Ok(())
    }
}

/// Reads a build file through a one-block cache.
///
/// Merges mostly read chunks of a file sequentially, often a byte at a time. Caching a block
/// at-a-time turns many small reads into larger one. Writers only append and readers fix the file
/// length when they open, so a cached block cannot go stale.
///
/// Blocks are `pg_sys::BLCKSZ` sized and aligned
struct BuildFileReader {
    file: SharedFile,
    len: usize,
    /// The last block read: its starting offset and its bytes, clipped to `len`.
    block: Mutex<Option<(usize, OwnedBytes)>>,
}

impl BuildFileReader {
    const BLOCK_LEN: usize = pg_sys::BLCKSZ as usize;

    fn new(file: SharedFile, len: usize) -> Self {
        Self {
            file,
            len,
            block: Mutex::new(None),
        }
    }

    /// Returns the start offset and bytes of the block containing `offset`, which must be below
    /// `len`.
    fn block(&self, offset: usize) -> io::Result<(usize, OwnedBytes)> {
        assert!(offset < self.len);
        let start = offset / Self::BLOCK_LEN * Self::BLOCK_LEN;
        let mut block = self.block.lock();
        if let Some((cached_start, bytes)) = &*block
            && *cached_start == start
        {
            // block is cached, use it.
            return Ok((start, bytes.clone()));
        }
        let end = start.saturating_add(Self::BLOCK_LEN).min(self.len);
        let mut data = vec![0; end - start];
        self.file.lock().read_exact_at(&mut data, start)?;
        let bytes = OwnedBytes::new(data);
        *block = Some((start, bytes.clone()));
        Ok((start, bytes))
    }
}

impl fmt::Debug for BuildFileReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BuildFileReader")
            .field("len", &self.len)
            .finish()
    }
}

impl HasLen for BuildFileReader {
    fn len(&self) -> usize {
        self.len
    }
}

impl FileHandle for BuildFileReader {
    fn read_bytes(&self, range: Range<usize>) -> io::Result<OwnedBytes> {
        let end = range.end.min(self.len);
        if range.start > end {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid file range",
            ));
        }
        if range.start == end {
            return Ok(OwnedBytes::empty());
        }
        if range.start / Self::BLOCK_LEN == (end - 1) / Self::BLOCK_LEN {
            let (start, block) = self.block(range.start)?;
            let range = range.start - start..end - start;
            // Copy partial reads so that a caller retaining a few bytes does not pin the block.
            return Ok(if range.len() == block.len() {
                block
            } else {
                OwnedBytes::new(block[range].to_vec())
            });
        }
        // Reads spanning blocks are usually large; read them directly.
        let mut data = vec![0; end - range.start];
        let file = self.file.lock();
        file.read_exact_at(&mut data, range.start)?;
        Ok(OwnedBytes::new(data))
    }

    fn read_byte(&self, offset: usize) -> io::Result<u8> {
        if offset >= self.len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "byte offset is outside the file",
            ));
        }
        let (start, block) = self.block(offset)?;
        Ok(block[offset - start])
    }

    fn storage_block_len(&self) -> Option<usize> {
        Some(Self::BLOCK_LEN)
    }
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use super::*;
    use pgrx::prelude::*;

    #[pg_test]
    fn test_stage_checkpoint_readers() {
        let directory = BuildDirectory::for_s3();
        let path = Path::new("component.vec");
        let block = BuildFileReader::BLOCK_LEN;
        let bytes: Vec<_> = (0..=u8::MAX).cycle().take(block * 2 + 1).collect();
        assert!(directory.open_unfinished(path, 0).is_err());
        let mut writer = directory.open_write(path).unwrap();
        writer.write_all(&bytes).unwrap();
        assert!(directory.open_unfinished(path, 0).is_err());
        writer.checkpoint().unwrap();
        assert!(directory.open_unfinished(path, bytes.len() + 1).is_err());
        assert_eq!(directory.open_unfinished(path, 0).unwrap().len(), 0);
        let short = directory.open_unfinished(path, block).unwrap();
        assert_eq!(short.read_bytes().unwrap().as_slice(), &bytes[..block]);
        let reader = directory
            .clone()
            .open_unfinished(path, bytes.len())
            .unwrap();
        assert_eq!(reader.storage_block_len(), Some(block));
        let child = reader.slice(block - 1..);
        drop(reader);
        drop(short);
        let tail = vec![1; writer.capacity() + 1];
        let busy = writer.write_all(&tail).unwrap_err();
        assert_eq!(busy.kind(), io::ErrorKind::ResourceBusy);
        assert_eq!(directory.files.lock()[path].lock().len, bytes.len());
        assert_eq!(child.read_bytes().unwrap().as_slice(), &bytes[block - 1..]);
        drop(child);
        writer.write_all(&tail).unwrap();
        assert!(directory.open_unfinished(path, bytes.len()).is_err());
        assert!(writer.checkpoint().is_err());
        writer.terminate().unwrap();
        let finished = directory.open_read(path).unwrap();
        assert_eq!(
            finished.read_bytes().unwrap().as_slice(),
            [bytes, tail].concat()
        );
        assert!(directory.open_unfinished(path, 0).is_err());

        let path = Path::new("short.vec");
        let mut writer = directory.open_write(path).unwrap();
        writer.write_all(b"end").unwrap();
        writer.checkpoint().unwrap();
        writer.terminate().unwrap();
        assert!(directory.open_unfinished(path, 3).is_err());
    }

    #[pg_test]
    fn test_build_directory_interleaved_io_and_delete() {
        let directory = BuildDirectory::new();
        let path = Path::new("component.fast");
        let block_len = pg_sys::BLCKSZ as usize;
        let data: Vec<_> = (1..=255).cycle().take(block_len * 3).collect();
        let mut writer = directory.open_write(path).unwrap();
        writer.write_all(&data).unwrap();
        writer.flush().unwrap();
        let reader = directory.clone().open_read(path).unwrap();
        assert_eq!(reader.storage_block_len(), Some(block_len));
        for offset in [0, block_len - 1, block_len, data.len() - 1] {
            assert_eq!(reader.read_byte(offset).unwrap(), data[offset]);
        }
        let cross_block = block_len - 2..block_len + 2;
        assert_eq!(
            reader
                .read_bytes_slice(cross_block.clone())
                .unwrap()
                .as_ref(),
            &data[cross_block]
        );
        writer.write_all(b"tail").unwrap();
        writer.terminate().unwrap();
        assert_eq!(
            reader.read_byte(data.len()).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(reader.read_bytes().unwrap().as_ref(), data);
        let final_reader = directory.open_read(path).unwrap();
        assert_eq!(final_reader.read_byte(data.len()).unwrap(), b't');
        assert_eq!(
            final_reader
                .read_byte(final_reader.len())
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            final_reader
                .read_bytes_slice(data.len()..data.len() + 4)
                .unwrap()
                .as_ref(),
            b"tail"
        );
        directory.delete(path).unwrap();
        assert!(!directory.exists(path).unwrap());
        assert_eq!(
            reader.read_bytes_slice(0..32).unwrap().as_ref(),
            &data[..32]
        );
    }

    #[pg_test]
    fn test_build_file_reader_caches_last_block() {
        let directory = BuildDirectory::new();
        let path = Path::new("cached.fast");
        let block_len = pg_sys::BLCKSZ as usize;
        let data: Vec<_> = (0..=250).cycle().take(block_len * 2 + 10).collect();
        let mut writer = directory.open_write(path).unwrap();
        writer.write_all(&data).unwrap();
        writer.terminate().unwrap();
        let file = directory.files.lock().get(path).unwrap().clone();
        let reader = BuildFileReader::new(file, data.len());
        let cached_start = || reader.block.lock().as_ref().map(|(start, _)| *start);

        assert_eq!(cached_start(), None);
        for offset in [1, 0, block_len - 1] {
            assert_eq!(reader.read_byte(offset).unwrap(), data[offset]);
        }
        assert_eq!(cached_start(), Some(0));
        assert_eq!(reader.read_bytes(3..9).unwrap().as_ref(), &data[3..9]);
        assert_eq!(cached_start(), Some(0));

        // Reads spanning blocks bypass the cache.
        let cross_block = block_len - 2..block_len + 2;
        assert_eq!(
            reader.read_bytes(cross_block.clone()).unwrap().as_ref(),
            &data[cross_block]
        );
        assert_eq!(cached_start(), Some(0));

        // The final block is clipped to the reader's length.
        let tail = block_len * 2..data.len();
        assert_eq!(
            reader.read_bytes(tail.clone()).unwrap().as_ref(),
            &data[tail]
        );
        assert_eq!(cached_start(), Some(block_len * 2));
        assert_eq!(
            reader.block.lock().as_ref().unwrap().1.len(),
            data.len() - block_len * 2
        );
        assert_eq!(reader.read_byte(block_len).unwrap(), data[block_len]);
        assert_eq!(cached_start(), Some(block_len));
        assert!(
            reader
                .read_bytes(data.len()..data.len())
                .unwrap()
                .is_empty()
        );
    }

    #[pg_test]
    fn test_build_directory_many_components_without_resident_buffers() {
        let directory = BuildDirectory::new();
        let memory_before = Spi::get_one::<i64>(
            "SELECT total_bytes FROM pg_backend_memory_contexts WHERE name = 'TopTransactionContext'",
        ).unwrap().unwrap();
        let components = 1200_i64;
        for i in 0..components {
            let mut writer = directory
                .open_write(Path::new(&format!("{i}.fast")))
                .unwrap();
            writer.write_all(&i.to_le_bytes()).unwrap();
            writer.terminate().unwrap();
        }
        let memory_after = Spi::get_one::<i64>(
            "SELECT total_bytes FROM pg_backend_memory_contexts WHERE name = 'TopTransactionContext'",
        ).unwrap().unwrap();
        assert!(memory_after - memory_before < components * pg_sys::BLCKSZ as i64 / 2);
        for i in 0..components {
            let path = PathBuf::from(format!("{i}.fast"));
            assert_eq!(
                directory
                    .open_read(&path)
                    .unwrap()
                    .read_bytes()
                    .unwrap()
                    .as_ref(),
                i.to_le_bytes()
            );
            directory.delete(&path).unwrap();
        }
    }

    #[pg_test]
    fn test_build_directory_crosses_physical_file_boundary() {
        Spi::run("SET LOCAL temp_file_limit = '-1'").unwrap();
        let directory = BuildDirectory::new();
        let path = Path::new("large.fast");
        let mut writer = directory.open_write(path).unwrap();
        let boundary = 1 << 30;
        directory.files.lock().get(path).unwrap().lock().len = boundary - 4;
        writer.write_all(b"abcdefgh").unwrap();
        writer.terminate().unwrap();
        let reader = directory.open_read(path).unwrap();
        assert_eq!(
            reader
                .read_bytes_slice(boundary - 4..boundary + 4)
                .unwrap()
                .as_ref(),
            b"abcdefgh"
        );
        assert_eq!(
            reader
                .read_bytes_slice(boundary..boundary + 4)
                .unwrap()
                .as_ref(),
            b"efgh"
        );
    }

    #[pg_test]
    #[should_panic(expected = "temporary file size exceeds")]
    fn test_build_directory_preserves_temp_limit_error() {
        Spi::run("SET LOCAL temp_file_limit = '1kB'").unwrap();
        let directory = BuildDirectory::new();
        let mut buffered = directory.open_write(Path::new("buffered.fast")).unwrap();
        buffered.write_all(b"buffered").unwrap();
        let mut writer = directory.open_write(Path::new("overflow.fast")).unwrap();
        writer.write_all(&[0; pg_sys::BLCKSZ as usize * 2]).unwrap();
    }
}
