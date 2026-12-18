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
//! Provides a reference-counted wrapper around an open Postgres [`pg_sys::Relation`].
use crate::api::version::Version;
use crate::api::{CTID_FIELD_NAME, HashSet};
use crate::index::directory::utils::load_index_settings;
use crate::index::set_ivf_clusterer;
use crate::index::setup_tokenizers;
use crate::index::synonym_index::{
    is_synonym_index_relation, refuse_synonym_rule_columns, register_rule_tokenizer,
    validate_synonym_index,
};
use crate::postgres::catalog::{OidExt, is_paradedb_am_name};
use crate::postgres::index::is_partitioned_index;
use crate::postgres::options::BM25IndexOptions;
use crate::postgres::storage::metadata::MetaPage;
use crate::postgres::utils::FieldSource;
use crate::schema::SearchIndexSchema;
use pgrx::pg_sys::WalLevel::WAL_LEVEL_REPLICA;
use pgrx::{PgList, PgTupleDesc, name_data_to_str, pg_sys};
use std::error::Error;
use std::fmt::{Debug, Display, Formatter};
use std::num::NonZeroUsize;
use std::ops::Deref;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, OnceLock};
use tantivy::TantivyError;
use tantivy::directory::RamDirectory;
use tantivy::index::{Index, IndexSettings, Order};
use tantivy::tokenizer::TokenizerManager;

/// What a `paradedb` index is for. A synonym index holds the rules that expand the queries on
/// other indexes, so no scan reads it.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum IndexType {
    Search,
    Synonym,
}

/// High enough that the planner picks any other path for a query on a synonym index's table.
const SYNONYM_INDEX_SCAN_COST: f64 = 1.0e10;

/// Whether an index may serve after a promotion, as cached in [`AmCache`]. `Unknown` is zero
/// because the cache is allocated zeroed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PromotionState {
    Unknown = 0,
    Serving,
    Blocked,
}

/// `amcanreturn`'s answer per index attribute, as cached in [`AmCache`]. `Unknown` is zero
/// because the cache is allocated zeroed.
#[derive(Debug, Clone, Copy)]
#[repr(C, u8)]
pub enum Returnable {
    Unknown = 0,
    Known([bool; pg_sys::INDEX_MAX_KEYS as usize]),
}

/// Per-relation cache behind `rd_amcache`, which PostgreSQL frees on any relcache reset, so a
/// `REINDEX` starts it over. Created only by [`AmCache::get`], zeroed.
#[repr(C)]
pub struct AmCache {
    pub promotion: PromotionState,
    pub returnable: Returnable,
}

impl AmCache {
    /// The index's cache, allocated zeroed in `rd_indexcxt` on first use. A relcache reset
    /// frees it, so callers read or write through the pointer at once and never hold it across
    /// a call that could process invalidations.
    pub unsafe fn get(indexrel: pg_sys::Relation) -> *mut Self {
        if (*indexrel).rd_amcache.is_null() {
            (*indexrel).rd_amcache = pg_sys::MemoryContextAllocZero(
                (*indexrel).rd_indexcxt,
                std::mem::size_of::<Self>(),
            );
        }
        (*indexrel).rd_amcache.cast::<Self>()
    }
}

#[derive(Debug, Clone)]
pub enum SchemaError {
    RelationNotParadeDbIndex,
    Other(TantivyError),
}

impl Display for SchemaError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RelationNotParadeDbIndex => write!(f, "relation is not a ParadeDB index"),
            Self::Other(e) => write!(f, "{e}"),
        }
    }
}

impl Error for SchemaError {}

struct PgSearchRelationInner {
    relation: NonNull<pg_sys::RelationData>,
    need_close: bool,
    lockmode: Option<pg_sys::LOCKMODE>,
    owner: crate::postgres::resowner::ResourceOwnerStamp,
    schema: parking_lot::Mutex<Option<Result<SearchIndexSchema, SchemaError>>>,
    options: BM25IndexOptions,
    index_type: OnceLock<IndexType>,
    is_create_index: AtomicBool,
    fork_number: AtomicI32,
    need_wal: parking_lot::Mutex<Option<bool>>,
}

impl PgSearchRelationInner {
    // `PgSearchRelationInner` is intentionally `!Send` and `!Sync` so bare `PgSearchRelation`
    // values cannot be sent across threads without an explicit wrapper (such as `MainThread` or
    // `RelationBufferAccess`), but it must still use atomic reference counting (`Arc`, not `Rc`)
    // because wrapped clones can be dropped concurrently on worker threads and the main thread.
    #[allow(clippy::arc_with_non_send_sync)]
    fn new(
        relation: NonNull<pg_sys::RelationData>,
        need_close: bool,
        lockmode: Option<pg_sys::LOCKMODE>,
    ) -> Arc<Self> {
        let owner = if need_close {
            crate::postgres::resowner::ResourceOwnerStamp::current()
        } else {
            crate::postgres::resowner::ResourceOwnerStamp::untracked()
        };
        Arc::new(Self {
            relation,
            need_close,
            lockmode,
            owner,
            schema: parking_lot::Mutex::new(None),
            options: unsafe { BM25IndexOptions::from_relation(relation.as_ptr()) },
            index_type: OnceLock::new(),
            is_create_index: AtomicBool::new(false),
            fork_number: AtomicI32::new(pg_sys::ForkNumber::MAIN_FORKNUM),
            need_wal: parking_lot::Mutex::new(None),
        })
    }
}

struct RelationCloseOnMainThread {
    relation: usize,
    lockmode: Option<pg_sys::LOCKMODE>,
    owner: crate::postgres::resowner::ResourceOwnerStamp,
}

crate::impl_safe_drop!(RelationCloseOnMainThread, |self| {
    let rel = self.relation as pg_sys::Relation;
    let lockmode = self.lockmode;
    self.owner.run_if_live(|| unsafe {
        match lockmode {
            Some(lockmode) => pg_sys::relation_close(rel, lockmode),
            None => pg_sys::RelationClose(rel),
        }
    });
});

/// Represents an opened Postgres relation to be used by pg_search.
///
/// [`PgSearchRelation`] is atomically reference counted and will close the underlying
/// [`pg_sys::Relation`] on the Postgres main thread when the last reference is dropped,
/// skipping cleanup once the originating `ResourceOwner` has started release or outside a
/// live transaction.
///
/// Instances of [`PgSearchRelation`] can be closed as necessary.
#[derive(Clone)]
#[repr(transparent)]
pub struct PgSearchRelation(Option<Arc<PgSearchRelationInner>>);

impl Debug for PgSearchRelation {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PgSearchRelation")
            .field("relation", &self.oid())
            .field("lockmode", &self.lockmode())
            .finish()
    }
}

// NOTE: We intentionally do NOT use `impl_safe_drop!` here because this only forwards the final
// `RelationCloseOnMainThread` cleanup to `drop_on_main_thread`, where its own `Drop` impl uses
// `impl_safe_drop!`.
impl Drop for PgSearchRelation {
    fn drop(&mut self) {
        let Some(arc) = self.0.take() else {
            return;
        };
        let Some(inner) = Arc::into_inner(arc) else {
            return;
        };
        if inner.need_close {
            crate::postgres::customscan::mpp::drop_on_main_thread(RelationCloseOnMainThread {
                relation: inner.relation.as_ptr() as usize,
                lockmode: inner.lockmode,
                owner: inner.owner,
            });
        }
    }
}

impl Deref for PgSearchRelation {
    type Target = pg_sys::RelationData;

    fn deref(&self) -> &Self::Target {
        // SAFETY: the backing pointer is always correct for use by Rust as we couldn't have
        // gotten here otherwise
        unsafe { self.as_ptr().as_ref().unwrap_unchecked() }
    }
}

impl PgSearchRelation {
    /// Take ownership of a [`pg_sys::Relation`] pointer previously created by Postgres
    ///
    /// This relation will not be closed when we're dropped.
    pub unsafe fn from_pg(relation: pg_sys::Relation) -> Self {
        Self(Some(PgSearchRelationInner::new(
            NonNull::new(relation)
                .expect("PgSearchRelation::from_pg: provided relation cannot be NULL"),
            false,
            None,
        )))
    }

    /// Open a relation with the specified [`pg_sys::Oid`].
    ///
    /// This relation will be closed when we're the last of our reference-counted clones to be dropped.
    pub fn open(oid: pg_sys::Oid) -> Self {
        unsafe {
            // SAFETY: RelationIdGetRelation() should return a valid RelationData pointer
            // unless no pg_class row could be found (suggesting the relation was just dropped)
            let relation = pg_sys::RelationIdGetRelation(oid);
            if relation.is_null() {
                panic!("relation not found, suggesting it was just dropped");
            }

            Self(Some(PgSearchRelationInner::new(
                NonNull::new_unchecked(relation),
                true,
                None,
            )))
        }
    }

    /// Open a relation with the specified [`pg_sys::Oid`]
    ///
    /// Like [`Self::with_lock`], but fallible
    pub fn try_open(oid: pg_sys::Oid, lockmode: pg_sys::LOCKMODE) -> Option<Self> {
        // SAFETY: See `open`
        unsafe {
            let relation = pg_sys::try_relation_open(oid, lockmode);
            if relation.is_null() {
                None
            } else {
                Some(Self(Some(PgSearchRelationInner::new(
                    NonNull::new_unchecked(relation),
                    true,
                    None,
                ))))
            }
        }
    }

    /// Open a relation with the specified [`pg_sys::Oid`] under the specified [`pg_sys::LOCKMODE`].
    ///
    /// This relation will be closed when we're the last of our reference-counted clones to be dropped.
    pub fn with_lock(oid: pg_sys::Oid, lockmode: pg_sys::LOCKMODE) -> Self {
        unsafe {
            // SAFETY: relation_open() always returns a valid RelationData pointer
            let relation = pg_sys::relation_open(oid, lockmode);
            Self(Some(PgSearchRelationInner::new(
                NonNull::new_unchecked(relation),
                true,
                Some(lockmode),
            )))
        }
    }

    pub fn set_is_create_index(&mut self) {
        self.0
            .as_ref()
            .unwrap()
            .is_create_index
            .store(true, Ordering::Relaxed);
    }

    pub fn is_create_index(&self) -> bool {
        self.0
            .as_ref()
            .unwrap()
            .is_create_index
            .load(Ordering::Relaxed)
    }

    pub fn set_fork_number(&mut self, fork_number: pg_sys::ForkNumber::Type) {
        self.0
            .as_ref()
            .unwrap()
            .fork_number
            .store(fork_number, Ordering::Relaxed);
    }

    pub fn fork_number(&self) -> pg_sys::ForkNumber::Type {
        self.0.as_ref().unwrap().fork_number.load(Ordering::Relaxed)
    }

    /// Returns false if in the middle of a `REINDEX CONCURRENTLY`
    /// and the index is not yet ready to serve queries
    pub fn is_valid(&self) -> bool {
        unsafe { (*(*self.as_ptr()).rd_index).indisvalid }
    }

    /// Returns false if the index should not receive writes yet, such as during
    /// the early stages of `CREATE INDEX CONCURRENTLY` or `REINDEX CONCURRENTLY`.
    pub fn is_ready(&self) -> bool {
        unsafe { (*(*self.as_ptr()).rd_index).indisready }
    }

    /// Returns false if the index is in a concurrent drop phase and should not
    /// be touched by callers.
    pub fn is_live(&self) -> bool {
        unsafe { (*(*self.as_ptr()).rd_index).indislive }
    }

    /// Returns true when Postgres considers this index safe to inspect as a
    /// complete, usable index.
    pub fn is_usable(&self) -> bool {
        self.is_valid() && self.is_ready() && self.is_live()
    }

    /// Returns true when Postgres is actively validating this index during
    /// `CREATE INDEX CONCURRENTLY` or `REINDEX INDEX CONCURRENTLY`.
    pub fn is_validating(&self) -> bool {
        if self.is_valid() || !self.is_ready() || !self.is_live() {
            return false;
        }
        unsafe {
            pg_sys::pgstat_clear_backend_activity_snapshot();
            let index_oid = u32::from(self.oid()) as i64;
            let index_oid_param = u32::from(pg_sys::PROGRESS_CREATEIDX_INDEX_OID) as usize;
            let phase_param = pg_sys::PROGRESS_CREATEIDX_PHASE as usize;
            for backend in 1..=pg_sys::pgstat_fetch_stat_numbackends() {
                #[cfg(feature = "pg15")]
                let status = pg_sys::pgstat_fetch_stat_beentry(backend);
                #[cfg(not(feature = "pg15"))]
                let status = {
                    let entry = pg_sys::pgstat_get_local_beentry_by_index(backend);
                    if entry.is_null() {
                        continue;
                    }
                    &raw mut (*entry).backendStatus
                };
                if !status.is_null()
                    && (*status).st_databaseid == pg_sys::MyDatabaseId
                    && (*status).st_progress_command
                        == pg_sys::ProgressCommandType::PROGRESS_COMMAND_CREATE_INDEX
                    && (*status).st_progress_param[index_oid_param] == index_oid
                    && matches!(
                        (*status).st_progress_param[phase_param],
                        p if p == pg_sys::PROGRESS_CREATEIDX_PHASE_VALIDATE_IDXSCAN as i64
                            || p == pg_sys::PROGRESS_CREATEIDX_PHASE_VALIDATE_SORT as i64
                            || p == pg_sys::PROGRESS_CREATEIDX_PHASE_VALIDATE_TABLESCAN as i64
                    )
                {
                    return true;
                }
            }
        }
        false
    }

    /// Allows the user to decide for themselves if this [`PgSearchRelation`] instance (and all its
    /// clones) need to do WAL or not.
    pub fn set_need_wal(&mut self, need_wal: bool) {
        *self.0.as_ref().unwrap().need_wal.lock() = Some(need_wal);
    }

    /// Returns true if Postgres thinks this relation needs WAL *or* instead returns the WAL-ness
    /// based on a prior call to `set_need_wal`.
    pub fn need_wal(&self) -> bool {
        let rel = self.as_ptr();
        *self
            .0
            .as_ref()
            .unwrap()
            .need_wal
            .lock()
            .get_or_insert_with(|| relation_needs_wal(rel))
    }

    pub fn lockmode(&self) -> Option<pg_sys::LOCKMODE> {
        // SAFETY: self.0 is always Some
        unsafe { self.0.as_ref().unwrap_unchecked().lockmode }
    }

    pub fn oid(&self) -> pg_sys::Oid {
        // SAFETY: self.as_ptr() is always a valid pointer
        unsafe { (*self.as_ptr()).rd_id }
    }

    pub fn rel_oid(&self) -> Option<pg_sys::Oid> {
        if self.rd_index.is_null() {
            None
        } else {
            unsafe { Some((*self.rd_index).indrelid) }
        }
    }

    pub fn name(&self) -> &str {
        unsafe { name_data_to_str(&(*self.rd_rel).relname) }
    }

    pub fn namespace(&self) -> &str {
        unsafe {
            core::ffi::CStr::from_ptr(pg_sys::get_namespace_name((*self.rd_rel).relnamespace))
        }
        .to_str()
        .expect("unable to convert namespace name to UTF8")
    }

    pub fn tuple_desc(&self) -> PgTupleDesc<'_> {
        unsafe { PgTupleDesc::from_pg_unchecked(self.rd_att) }
    }

    pub fn reltuples(&self) -> Option<f32> {
        let reltuples = unsafe { (*self.rd_rel).reltuples };

        if reltuples == 0f32 {
            None
        } else {
            Some(reltuples)
        }
    }

    pub fn as_ptr(&self) -> pg_sys::Relation {
        // SAFETY: self.0 is always Some
        unsafe { self.0.as_ref().unwrap_unchecked().relation.as_ptr() }
    }

    /// Bytes available to a non-privileged process on the filesystem backing this relation's
    /// tablespace. Returns `None` if the free space can't be determined.
    #[cfg(unix)]
    pub fn available_disk_bytes(&self) -> Option<u64> {
        let path = unsafe {
            let reltablespace = (*(*self.as_ptr()).rd_rel).reltablespace;
            let spc = if reltablespace == pg_sys::InvalidOid {
                pg_sys::MyDatabaseTableSpace
            } else {
                reltablespace
            };
            let db = if spc == pg_sys::GLOBALTABLESPACE_OID {
                pg_sys::InvalidOid
            } else {
                pg_sys::MyDatabaseId
            };

            // GetDatabasePath returns a palloc'd path relative to the data directory, which is the
            // backend's working directory; statvfs resolves it (and any tablespace symlink)
            // correctly.
            let path = pg_sys::GetDatabasePath(db, spc);
            if path.is_null() {
                return None;
            }
            let owned = std::ffi::CStr::from_ptr(path).to_owned();
            pg_sys::pfree(path.cast());
            owned
        };

        let stat = rustix::fs::statvfs(path.as_c_str()).ok()?;
        Some(stat.f_bavail.saturating_mul(stat.f_frsize))
    }

    #[cfg(not(unix))]
    pub fn available_disk_bytes(&self) -> Option<u64> {
        // No portable way to query filesystem free space here.
        None
    }

    pub fn heap_relation(&self) -> Option<PgSearchRelation> {
        if self.rd_index.is_null() {
            None
        } else {
            unsafe { Some(PgSearchRelation::open((*self.rd_index).indrelid)) }
        }
    }

    pub fn indices(
        &self,
        lockmode: pg_sys::LOCKMODE,
    ) -> impl Iterator<Item = PgSearchRelation> + use<> {
        // SAFETY: we know self.as_ptr() is a valid pointer as we created it
        let list =
            unsafe { PgList::<pg_sys::Oid>::from_pg(pg_sys::RelationGetIndexList(self.as_ptr())) };

        list.iter_oid()
            .filter(|oid| *oid != pg_sys::InvalidOid)
            .map(|oid| PgSearchRelation::with_lock(oid, lockmode))
            .collect::<Vec<_>>()
            .into_iter()
    }

    /// True when this index must not serve queries: its taint page carries the flag that a
    /// standby's WAL replay set when the primary named the index in its rmgr record. Only
    /// `REINDEX` clears it, by starting a fresh file. Always false while the server is in
    /// recovery, where the standby read gate applies instead, and for a partitioned index, which
    /// has no pages; each leaf answers for itself when it is scanned.
    pub fn blocked_after_promotion(&self) -> bool {
        if unsafe { pg_sys::RecoveryInProgress() } || is_partitioned_index(self.oid()) {
            return false;
        }
        // Recovery is over, so the answer cannot change for this index file.
        match unsafe { (*AmCache::get(self.as_ptr())).promotion } {
            PromotionState::Serving => false,
            PromotionState::Blocked => true,
            PromotionState::Unknown => {
                let blocked = MetaPage::open(self).standby_tainted();
                unsafe {
                    (*AmCache::get(self.as_ptr())).promotion = if blocked {
                        PromotionState::Blocked
                    } else {
                        PromotionState::Serving
                    };
                }
                blocked
            }
        }
    }

    /// The error a blocked index raises, with the `REINDEX` hint.
    pub fn report_blocked_after_promotion(&self) -> ! {
        crate::postgres::utils::report_community_limit(
            format!(
                "index \"{}\" was replicated from another server and this server has since been promoted; failover is supported on ParadeDB Enterprise, not ParadeDB Community",
                self.name()
            ),
            Some(format!(
                "Run `REINDEX INDEX {}` to rebuild the index on this server.",
                pgrx::spi::quote_qualified_identifier(self.namespace(), self.name())
            )),
        )
    }

    /// Zero-based heap attribute sets proven unique by valid, immediate, non-partial
    /// unique indexes (single-column or composite). Expression key columns have no
    /// heap attribute number and are excluded.
    pub fn unique_column_attno_sets(&self) -> Vec<Vec<usize>> {
        self.indices(pg_sys::AccessShareLock as _)
            .filter_map(|index| unsafe {
                // SAFETY: rd_index is set for every index relation and lives as long as it.
                let info = &*index.rd_index;
                if !info.indisunique
                    || !info.indisvalid
                    || !info.indimmediate
                    || info.indnkeyatts < 1
                    || !pg_sys::RelationGetIndexPredicate(index.as_ptr()).is_null()
                {
                    return None;
                }
                let nkeyatts = info.indnkeyatts as usize;
                let values = std::slice::from_raw_parts(info.indkey.values.as_ptr(), nkeyatts);
                let mut attnos = Vec::with_capacity(nkeyatts);
                for &attno in values {
                    // An expression key has attno == 0 (no heap attribute).
                    let zero_based = usize::try_from(attno - 1).ok()?;
                    attnos.push(zero_based);
                }
                Some(attnos)
            })
            .collect()
    }

    /// Zero-based heap attributes that a single-column unique index proves unique. The
    /// filter is the one `relation_has_unique_index_for` applies, minus partial indexes,
    /// whose predicate the query would have to imply. A deferrable constraint allows
    /// duplicates inside a transaction, so `indimmediate` is required as well.
    pub fn unique_column_attnos(&self) -> HashSet<usize> {
        self.unique_column_attno_sets()
            .into_iter()
            .filter(|set| set.len() == 1)
            .map(|set| set[0])
            .collect()
    }

    /// Returns true if a valid, immediate, non-partial unique index on this index's
    /// heap relation has all of its key attributes covered by `key_attnos` (1-based
    /// PostgreSQL `AttrNumber`s), and every such key attribute maps to a non-multi-valued,
    /// raw-sortable columnar field in this ParadeDB index so fast-field equality matches
    /// heap equality.
    pub fn has_unique_index_for_attnos(&self, key_attnos: &[pg_sys::AttrNumber]) -> bool {
        let Some(heap) = self.heap_relation() else {
            return false;
        };
        let Ok(schema) = self.schema() else {
            return false;
        };
        let options = self.options();
        let covered_raw_attnos: HashSet<usize> = key_attnos
            .iter()
            .filter_map(|&attno| usize::try_from(attno - 1).ok())
            .filter(|&zero_based| {
                options.attributes().iter().any(|(name, attr)| {
                    matches!(attr.source, FieldSource::Heap { attno } if attno == zero_based)
                        && !options.is_multi_valued(name)
                        && schema
                            .search_field(name)
                            .is_some_and(|f| f.is_raw_sortable())
                })
            })
            .collect();
        if covered_raw_attnos.is_empty() {
            return false;
        }
        heap.unique_column_attno_sets()
            .into_iter()
            .any(|set| set.iter().all(|attno| covered_raw_attnos.contains(attno)))
    }

    /// Search fields whose columnar value is unique across the heap. A normalizer folds
    /// distinct heap values onto one term and an array field emits one term per element, so
    /// neither carries the heap's constraint over; an expression field has no heap column to
    /// carry it from.
    pub fn unique_fields(&self) -> HashSet<String> {
        let heap = self.heap_relation().expect("relation must be an index");
        let unique_attnos = heap.unique_column_attnos();
        let schema = self.schema().expect("relation must be a ParadeDB index");
        let options = self.options();
        options
            .attributes()
            .iter()
            .filter_map(|(name, attr)| {
                let FieldSource::Heap { attno } = attr.source else {
                    return None;
                };
                (unique_attnos.contains(&attno)
                    && !options.is_multi_valued(name)
                    && schema
                        .search_field(name)
                        .is_some_and(|f| f.is_raw_sortable()))
                .then(|| name.to_string())
            })
            .collect()
    }

    pub fn options(&self) -> &BM25IndexOptions {
        unsafe {
            // SAFETY: self.0 is always Some
            &self.0.as_ref().unwrap_unchecked().options
        }
    }

    fn index_type(&self) -> IndexType {
        let inner = self.0.as_ref().unwrap();
        *inner.index_type.get_or_init(|| {
            // SAFETY: the relation is open, and the check runs only for an index.
            if !self.rd_index.is_null() && unsafe { is_synonym_index_relation(self.as_ptr()) } {
                IndexType::Synonym
            } else {
                IndexType::Search
            }
        })
    }

    /// The valid `USING paradedb` index of this table that scans read, or [`None`].
    ///
    /// Filters out indexes that aren't yet `indisvalid` (e.g. mid-`CREATE INDEX CONCURRENTLY`
    /// or a failed `REINDEX`). When more than one valid ParadeDB index exists on the relation
    /// (only possible via `CREATE INDEX CONCURRENTLY`, which bypasses the single-ParadeDB-index
    /// check), the highest-OID one is chosen so that the index added most recently wins.
    pub fn paradedb_index(&self) -> Option<PgSearchRelation> {
        self.indices(pg_sys::AccessShareLock as _)
            .filter(|index| unsafe {
                pg_sys::get_index_isvalid(index.oid())
                    && (*index.rd_rel).relam.is_paradedb_am()
                    && index.index_type() == IndexType::Search
            })
            .max_by_key(|index| index.oid().to_u32())
    }

    /// True when this table has an index of a ParadeDB access method, valid or not. It compares
    /// names, so a utility hook can call it without filling the cache of `OidExt::is_paradedb_am`.
    pub fn has_paradedb_index(&self) -> bool {
        self.indices(pg_sys::AccessShareLock as _)
            .any(|index| unsafe {
                let name = pg_sys::get_am_name((*index.rd_rel).relam);
                !name.is_null() && is_paradedb_am_name(std::ffi::CStr::from_ptr(name))
            })
    }

    /// True when `ALTER TABLE` refuses this table, by the rule of `CheckTableNotInUse`. The caller
    /// must hold no other reference to the relation.
    pub fn is_in_use(&self) -> bool {
        let expected_refcnt = if self.rd_isnailed { 2 } else { 1 };
        self.rd_refcnt != expected_refcnt || unsafe { pg_sys::AfterTriggerPendingOnRel(self.oid()) }
    }

    /// Raises an ERROR when `heap` already has a ParadeDB index and this index is a second one.
    /// A synonym index serves no query on its table, so a table can hold several of them, such as
    /// a partial index per set or one per tokenizer.
    pub fn refuse_second_index(&self, heap: &PgSearchRelation) {
        if self.index_type() != IndexType::Search {
            return;
        }
        for existing_index in heap.indices(pg_sys::AccessShareLock as _) {
            if existing_index.oid() == self.oid() {
                // the index we're about to build already exists on the table.
                continue;
            }

            let rd_rel = unsafe { &*existing_index.rd_rel };
            if rd_rel.relam.is_paradedb_am() && existing_index.index_type() == IndexType::Search {
                panic!("a relation may only have one ParadeDB index");
            }
        }
    }

    /// The cost of a scan of an index that no scan can read, or `None` for any other index. The
    /// rule field of a synonym index holds the keys of rules, so it can't answer a query on its
    /// own table, and hot-standby or post-promotion blocked indexes cannot serve queries either.
    pub fn unusable_scan_cost(&self) -> Option<f64> {
        if crate::postgres::utils::in_hot_standby() || self.blocked_after_promotion() {
            return Some(SYNONYM_INDEX_SCAN_COST);
        }
        match self.index_type() {
            IndexType::Search => None,
            IndexType::Synonym => Some(SYNONYM_INDEX_SCAN_COST),
        }
    }

    /// Registers the tokenizers that the kind of this index adds to those of its fields.
    pub fn register_type_tokenizers(&self, manager: &TokenizerManager) {
        match self.index_type() {
            IndexType::Search => {}
            IndexType::Synonym => register_rule_tokenizer(self.options(), manager),
        }
    }

    /// Raises an ERROR when the columns or the options do not fit the kind of this index.
    pub fn validate_index_type(&self) {
        match self.index_type() {
            IndexType::Search => refuse_synonym_rule_columns(self.options()),
            IndexType::Synonym => validate_synonym_index(self.options()),
        }
    }

    pub fn target_segment_count(&self) -> usize {
        self.explicit_target_segment_count()
            .unwrap_or_else(|| self.options().default_target_segment_count())
    }

    /// The target the user asked for, by GUC or reloption, or `None` when the default applies.
    pub fn explicit_target_segment_count(&self) -> Option<usize> {
        match self.index_type() {
            IndexType::Search => self.options().explicit_target_segment_count(),
            // An expansion looks a token up in every segment of a synonym index, so its merges
            // fold it back to one.
            IndexType::Synonym => Some(1),
        }
    }

    pub fn mutable_segment_rows(&self) -> Option<NonZeroUsize> {
        match self.index_type() {
            IndexType::Search => self.options().mutable_segment_rows(),
            // A lookup reads the terms of the rule field, and a mutable segment holds only ctids.
            IndexType::Synonym => None,
        }
    }

    pub fn schema(&self) -> Result<SearchIndexSchema, SchemaError> {
        let arc = self.0.as_ref().unwrap();
        let mut guard = arc.schema.lock();
        let schema = guard.get_or_insert_with(|| {
            if !unsafe { (*self.rd_rel).relam.is_paradedb_am() } {
                return Err(SchemaError::RelationNotParadeDbIndex);
            }

            SearchIndexSchema::open(self).map_err(SchemaError::Other)
        });

        match schema {
            Ok(schema) => Ok(schema.clone()),
            Err(e) => Err(e.clone()),
        }
    }

    pub fn settings(&self) -> tantivy::Result<IndexSettings> {
        MetaPage::open(self).settings()
    }

    pub fn create_in_memory_index(&self, directory: RamDirectory) -> anyhow::Result<Index> {
        let schema = self.schema()?;
        let tantivy_schema: tantivy::schema::Schema = schema.clone().into();
        let settings = load_index_settings(self)?.ok_or_else(|| {
            anyhow::anyhow!("index settings were not persisted before in-memory segment creation")
        })?;
        // Throwaway materializations do not need the stats plugin.
        let mut index = Index::create(directory, tantivy_schema, settings)?;
        let memory_limit = (unsafe { pg_sys::maintenance_work_mem as usize }).saturating_mul(1024);
        set_ivf_clusterer(&mut index, self.options(), memory_limit);
        setup_tokenizers(self, &mut index)?;
        Ok(index)
    }

    /// True when this ParadeDB index's segments were built in ascending ctid
    /// order. Reads the sort order stored in the tantivy settings rather than
    /// the current `sort_by` index option, which can be altered after segments
    /// exist.
    pub fn is_ctid_sorted_asc(&self) -> bool {
        let Ok(settings) = self.settings() else {
            return false;
        };
        matches!(
            settings.sort_by_field.as_ref(),
            Some(sort) if sort.field == CTID_FIELD_NAME && sort.order == Order::Asc
        )
    }

    /// This opens the MetaPage on every call, so use it carefully
    pub fn created_by_version(&self) -> Option<Version> {
        MetaPage::open(self).created_by_version()
    }

    /// Get the index info for this relation.
    pub fn index_info(&self) -> *mut pg_sys::IndexInfo {
        unsafe { pg_sys::BuildIndexInfo(self.as_ptr()) }
    }

    /// Extract index expressions from the index info.
    pub fn index_expressions(&self) -> PgList<pg_sys::Expr> {
        unsafe { PgList::<pg_sys::Expr>::from_pg((*self.index_info()).ii_Expressions) }
    }

    /// Check if a field supports aggregate pushdown.
    ///
    /// Returns `Ok(false)` for NUMERIC fields, `Ok(true)` for other fields,
    /// or an error if the schema cannot be loaded.
    pub fn supports_tantivy_aggregate(&self, field: &str) -> Result<bool, SchemaError> {
        self.schema().map(|s| s.supports_tantivy_aggregate(field))
    }

    /// Return the heap relation's `parallel_workers` reloption (`ALTER TABLE ... SET
    /// (parallel_workers = N)`), or `None` when unset (`-1`) or non-heap. Mirrors PostgreSQL's
    /// `RelationGetParallelWorkers(relation, -1)`.
    pub fn parallel_workers(&self) -> Option<u32> {
        unsafe {
            let relkind = (*self.rd_rel).relkind;
            if relkind != pg_sys::RELKIND_RELATION as core::ffi::c_char
                && relkind != pg_sys::RELKIND_MATVIEW as core::ffi::c_char
            {
                return None;
            }
            if self.rd_options.is_null() {
                return None;
            }
            let opts = &*(self.rd_options as *const pg_sys::StdRdOptions);
            u32::try_from(opts.parallel_workers).ok()
        }
    }
}

fn relation_needs_wal(relation: pg_sys::Relation) -> bool {
    // #define InvalidSubTransactionId		((SubTransactionId) 0)
    const INVALID_SUB_TRANSACTION_ID: pg_sys::SubTransactionId = 0;

    // /*
    //  * Is WAL-logging necessary for archival or log-shipping, or can we skip
    //  * WAL-logging if we fsync() the data before committing instead?
    //  */
    // #define XLogIsNeeded() (wal_level >= WAL_LEVEL_REPLICA)
    unsafe fn xlog_is_needed() -> bool {
        pg_sys::wal_level >= WAL_LEVEL_REPLICA as i32
    }

    // /*
    //  * RelationIsPermanent
    //  *		True if relation is permanent.
    //  */
    // #define RelationIsPermanent(relation) \
    // 	((relation)->rd_rel->relpersistence == RELPERSISTENCE_PERMANENT)

    unsafe fn relation_is_permanent(relation: pg_sys::Relation) -> bool {
        (*(*relation).rd_rel).relpersistence
            == pg_sys::RELPERSISTENCE_PERMANENT as core::ffi::c_char
    }

    // /*
    //  * RelationNeedsWAL
    //  *		True if relation needs WAL.
    //  *
    //  * Returns false if wal_level = minimal and this relation is created or
    //  * truncated in the current transaction.  See "Skipping WAL for New
    //  * RelFileLocator" in src/backend/access/transam/README.
    //  */
    // #define RelationNeedsWAL(relation)										\
    // 	(RelationIsPermanent(relation) && (XLogIsNeeded() ||				\
    // 	  (relation->rd_createSubid == InvalidSubTransactionId &&			\
    // 	   relation->rd_firstRelfilelocatorSubid == InvalidSubTransactionId)))

    #[cfg(feature = "pg15")]
    unsafe {
        relation_is_permanent(relation)
            && (xlog_is_needed()
                || ((*relation).rd_createSubid == INVALID_SUB_TRANSACTION_ID
                    && (*relation).rd_firstRelfilenodeSubid == INVALID_SUB_TRANSACTION_ID))
    }
    #[cfg(not(feature = "pg15"))]
    unsafe {
        relation_is_permanent(relation)
            && (xlog_is_needed()
                || ((*relation).rd_createSubid == INVALID_SUB_TRANSACTION_ID
                    && (*relation).rd_firstRelfilelocatorSubid == INVALID_SUB_TRANSACTION_ID))
    }
}
