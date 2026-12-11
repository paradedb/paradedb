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
#![allow(
    clippy::missing_safety_doc,
    clippy::not_unsafe_ptr_arg_deref,
    rustdoc::private_intra_doc_links,
    unsafe_op_in_unsafe_fn
)]

use std::collections::VecDeque;
use std::panic::AssertUnwindSafe;

use crate::api::version::Version;
use crate::postgres::composite::CompositeSlotValues;
use crate::postgres::node::NodeExt;
use crate::postgres::rel::PgSearchRelation;
use crate::postgres::storage::buffer::BorrowedBuffer;
use crate::postgres::utils;
use crate::schema::{CategorizedFieldData, FieldSource, SearchField};
use pgrx::pg_sys::{self, BlockNumber, ResourceReleasePhase, TransactionId};
use pgrx::{PgList, PgSqlErrorCode, PgTryBuilder, PgTupleDesc};
use tantivy::TantivyDocument;

/// A pinned heap buffer that releases its pin on drop. It stays off the index block tracker
/// that `PinnedBuffer` feeds. That tracker keys blocks by number with no relation, so a heap
/// pin would collide with the index's tracked blocks under the `block_tracker` feature, and a
/// `CREATE INDEX` reads the heap while its own index buffers are tracked.
pub struct HeapBufferPin {
    pg_buffer: pg_sys::Buffer,
    owner: crate::postgres::resowner::ResourceOwnerStamp,
}

impl HeapBufferPin {
    /// Reads and pins `blockno` of `heaprel`'s main fork.
    ///
    /// # Safety
    /// `heaprel` must stay open for the lifetime of the returned pin.
    pub unsafe fn read(heaprel: &PgSearchRelation, blockno: BlockNumber) -> Self {
        let owner = crate::postgres::resowner::ResourceOwnerStamp::current();
        Self {
            pg_buffer: pg_sys::ReadBufferExtended(
                heaprel.as_ptr(),
                pg_sys::ForkNumber::MAIN_FORKNUM,
                blockno,
                pg_sys::ReadBufferMode::RBM_NORMAL,
                std::ptr::null_mut(),
            ),
            owner,
        }
    }

    pub fn buffer(&self) -> pg_sys::Buffer {
        self.pg_buffer
    }
}

struct ReleaseHeapBufferOnMainThread {
    pg_buffer: pg_sys::Buffer,
    owner: crate::postgres::resowner::ResourceOwnerStamp,
}

crate::impl_safe_drop!(ReleaseHeapBufferOnMainThread, |self| {
    let pg_buffer = self.pg_buffer;
    self.owner.run_if_live(|| unsafe {
        pg_sys::ReleaseBuffer(pg_buffer);
    });
});

// NOTE: We intentionally do NOT use `impl_safe_drop!` here because this only forwards the inner
// buffer pin to `drop_on_main_thread`, where `ReleaseHeapBufferOnMainThread` uses
// `impl_safe_drop!`.
impl Drop for HeapBufferPin {
    fn drop(&mut self) {
        crate::postgres::customscan::mpp::drop_on_main_thread(ReleaseHeapBufferOnMainThread {
            pg_buffer: self.pg_buffer,
            owner: self.owner,
        });
    }
}

/// A wrapper for an owned scan and slot for repeated use with table_index_fetch_tuple.
///
/// TODO: Similar to `VisibilityChecker`, but uses an owned slot in the shape of the table, rather
/// than borrowing a slot in the shape of the custom scan.
#[derive(Debug)]
pub struct HeapFetchState {
    pub scan: *mut pg_sys::IndexFetchTableData,
    slot: *mut pg_sys::BufferHeapTupleTableSlot,
    // A virtual view of the fetched tuple, handed to expression evaluation by
    // `fetch_eval_slot`. See that method for why a virtual slot is required.
    virtual_slot: *mut pg_sys::TupleTableSlot,
    owner: crate::postgres::resowner::ResourceOwnerStamp,
    // Hold a reference to the heap relation to keep it open for the lifetime of the scan.
    // The scan stores an internal pointer to the relation, so it must not be closed early.
    _heaprel: PgSearchRelation,

    /// Cached relation size (in blocks) at scan start. Used to cheaply skip
    /// stale ctids pointing to pages truncated by a previous VACUUM.
    nblocks: BlockNumber,
}

impl HeapFetchState {
    /// Create a HeapFetchState which will fetch the entire content of the given relation.
    pub fn new(heaprel: &PgSearchRelation) -> Self {
        Self::for_scan(heaprel, false)
    }

    /// As [`Self::new`], for a scan node that knows whether its query modifies `heaprel`. See
    /// [`utils::table_index_fetch_begin`] for `rel_read_only`.
    pub fn for_scan(heaprel: &PgSearchRelation, rel_read_only: bool) -> Self {
        let owner = crate::postgres::resowner::ResourceOwnerStamp::current();
        unsafe {
            let scan = utils::table_index_fetch_begin(heaprel.as_ptr(), rel_read_only);
            let slot = utils::make_tuple_table_slot(heaprel.rd_att, &pg_sys::TTSOpsBufferHeapTuple);
            let virtual_slot = utils::make_tuple_table_slot(heaprel.rd_att, &pg_sys::TTSOpsVirtual);
            let nblocks =
                pg_sys::RelationGetNumberOfBlocksInFork(heaprel.as_ptr(), heaprel.fork_number());
            Self {
                scan,
                slot: slot.cast(),
                virtual_slot,
                owner,
                _heaprel: heaprel.clone(),
                nblocks,
            }
        }
    }

    /// The slot that holds the most recently fetched tuple, as the generic
    /// `TupleTableSlot` type that executor APIs accept.
    ///
    /// This is the raw storage slot: it is the target of the heap fetch and keeps
    /// the heap buffer pinned. [`Self::buffer_heap_slot`] returns the *same* slot
    /// as its concrete `BufferHeapTupleTableSlot` type, for reading
    /// buffer-heap-only fields. To evaluate a PostgreSQL expression against a
    /// fetched tuple, use [`Self::fetch_eval_slot`] instead, which presents the
    /// tuple as a virtual slot the executor can always consume.
    pub fn slot(&self) -> *mut pg_sys::TupleTableSlot {
        self.slot.cast()
    }

    /// The same slot as [`Self::slot`], but as its concrete
    /// `BufferHeapTupleTableSlot` type so callers can read buffer-heap-only fields
    /// such as `buffer` and `base.tuple`. (Rust raw pointers don't upcast
    /// implicitly, so we expose both rather than casting at every call site.)
    pub fn buffer_heap_slot(&self) -> *mut pg_sys::BufferHeapTupleTableSlot {
        self.slot
    }

    /// Fetch the tuple at `ctid` and return it as a virtual slot ready for
    /// PostgreSQL expression evaluation, or `None` if it is not visible.
    ///
    /// The executor may compile a scan `Var` into the `ExecJustScanVarVirt` fast
    /// path (which requires a virtual slot) when the owning plan node advertises
    /// virtual scan-slot ops, as the aggregate custom scan does. Handing it the
    /// buffer-heap fetch slot there trips `Assert(TTS_IS_VIRTUAL(slot))`. A
    /// virtual slot is accepted by both the fast and generic evaluation paths, so
    /// we always present one here.
    pub unsafe fn fetch_eval_slot(
        &self,
        ctid: &mut pg_sys::ItemPointerData,
        snapshot: pg_sys::Snapshot,
    ) -> Option<*mut pg_sys::TupleTableSlot> {
        // `call_again`/`all_dead` are only meaningful when walking a HOT chain
        // for every matching tuple (e.g. a SnapshotAny scan). Callers pass an MVCC
        // snapshot, for which `table_index_fetch_tuple` returns the single visible
        // version directly, so we take that one and ignore both -- as the
        // query-visible path in `mvcc.rs` does.
        let mut call_again = false;
        let mut all_dead = false;
        if !self.fetch_tuple(ctid, snapshot, &mut call_again, &mut all_dead) {
            return None;
        }

        // Present the fetched tuple through the virtual slot. Deform it and
        // shallow-copy the resulting value/null arrays into the virtual slot --
        // byref values still point into the pinned heap buffer, which is sound
        // because the caller evaluates the expression immediately, while this
        // `HeapFetchState` still holds the buffer pin. We deliberately avoid
        // `ExecCopySlot`, which would materialize (palloc + copy) every varlena
        // column on every row.
        let src = self.slot();
        pg_sys::slot_getallattrs(src);
        let natts = (*src).tts_nvalid as usize;
        Some(self.eval_slot(
            std::slice::from_raw_parts((*src).tts_values, natts),
            std::slice::from_raw_parts((*src).tts_isnull, natts),
        ))
    }

    /// Present values from the fetched tuple for immediate expression evaluation.
    /// By-reference datums must remain valid until evaluation finishes.
    unsafe fn eval_slot(
        &self,
        values: &[pg_sys::Datum],
        isnull: &[bool],
    ) -> *mut pg_sys::TupleTableSlot {
        let src = self.slot();
        let dst = self.virtual_slot;
        assert_eq!(values.len(), (*(*dst).tts_tupleDescriptor).natts as usize);
        assert_eq!(values.len(), isnull.len());
        pg_sys::ExecClearTuple(dst);
        std::ptr::copy_nonoverlapping(values.as_ptr(), (*dst).tts_values, values.len());
        std::ptr::copy_nonoverlapping(isnull.as_ptr(), (*dst).tts_isnull, isnull.len());

        // `slot_getsysattr` reads `ctid` and `tableoid` from the slot itself, not
        // from a tuple. Clearing the virtual slot set its `ctid` to an invalid
        // item pointer, so give it the fetched tuple's identity.
        (*dst).tts_tid = (*src).tts_tid;
        (*dst).tts_tableOid = (*src).tts_tableOid;

        pg_sys::ExecStoreVirtualTuple(dst)
    }

    /// Wrapper around `table_index_fetch_tuple` that guards against stale ctids
    /// referencing heap blocks truncated by VACUUM.
    ///
    /// The BM25 `ambulkdelete` correctly removes dead ctids from the index, but only
    /// when VACUUM actually runs. Between VACUUM cycles, the index may still contain
    /// ctids pointing to pages that a *previous* VACUUM truncated. The normal scan path
    /// (top-K) rarely hits these because it fetches few results, but the heap_filter
    /// path fetches ALL matching documents, making truncated-block hits likely.
    ///
    /// Returns `false` if the block has been truncated or the tuple is not visible.
    pub unsafe fn fetch_tuple(
        &self,
        ctid: &mut pg_sys::ItemPointerData,
        snapshot: pg_sys::Snapshot,
        call_again: &mut bool,
        all_dead: &mut bool,
    ) -> bool {
        let (blockno, _) = pgrx::itemptr::item_pointer_get_both(*ctid);
        if blockno >= self.nblocks {
            return false;
        }
        pg_sys::table_index_fetch_tuple(
            self.scan,
            ctid,
            snapshot,
            self.slot(),
            call_again,
            all_dead,
        )
    }
}

struct HeapFetchStateCleanupOnMainThread {
    slot: usize,
    virtual_slot: usize,
    scan: usize,
    owner: crate::postgres::resowner::ResourceOwnerStamp,
    _heaprel: PgSearchRelation,
}

crate::impl_safe_drop!(HeapFetchStateCleanupOnMainThread, |self| {
    let slot = self.slot;
    let virtual_slot = self.virtual_slot;
    let scan = self.scan;
    self.owner.run_if_live(|| unsafe {
        if slot != 0 {
            pg_sys::ExecDropSingleTupleTableSlot(slot as *mut pg_sys::TupleTableSlot);
        }
        if virtual_slot != 0 {
            pg_sys::ExecDropSingleTupleTableSlot(virtual_slot as *mut pg_sys::TupleTableSlot);
        }
        if scan != 0 {
            pg_sys::table_index_fetch_end(scan as *mut pg_sys::IndexFetchTableData);
        }
    });
});

// NOTE: We intentionally do NOT use `impl_safe_drop!` here because this only forwards the cleanup
// payload to `drop_on_main_thread`, where `HeapFetchStateCleanupOnMainThread` uses
// `impl_safe_drop!`.
impl Drop for HeapFetchState {
    fn drop(&mut self) {
        let slot = std::mem::replace(&mut self.slot, std::ptr::null_mut()) as usize;
        let virtual_slot = std::mem::replace(&mut self.virtual_slot, std::ptr::null_mut()) as usize;
        let scan = std::mem::replace(&mut self.scan, std::ptr::null_mut()) as usize;
        crate::postgres::customscan::mpp::drop_on_main_thread(HeapFetchStateCleanupOnMainThread {
            slot,
            virtual_slot,
            scan,
            owner: self.owner,
            _heaprel: self._heaprel.clone(),
        });
    }
}

/// Heap attributes (0-based) referenced by an index expression, or [`ExprHeapAttrs::All`]
/// when the expression contains an unknown or whole-row `Var` (`varattno == 0`).
#[derive(Debug, Clone, PartialEq, Eq)]
enum ExprHeapAttrs {
    Known(Vec<usize>),
    All,
}

fn collect_expr_heap_attrs(expr_node: *mut pg_sys::Node) -> ExprHeapAttrs {
    let mut attnos = Vec::new();
    for var in expr_node.collect_nodes::<pg_sys::Var>() {
        let var = unsafe { &*var };
        if var.varlevelsup != 0 || var.varattno == 0 {
            return ExprHeapAttrs::All;
        }
        if var.varattno > 0 {
            let attno = (var.varattno - 1) as usize;
            if !attnos.contains(&attno) {
                attnos.push(attno);
            }
        }
    }
    ExprHeapAttrs::Known(attnos)
}

/// Precomputes sorted, deduplicated 0-based varlena attribute indices that [`HeapDocFetcher`]
/// must detoast per row for `sources`.
///
/// Falls back to all non-dropped varlena attributes when a referenced expression has
/// [`ExprHeapAttrs::All`] or an out-of-range expression index.
fn compute_detoast_attnos<'a>(
    varlena_attrs: &[bool],
    sources: impl IntoIterator<Item = &'a FieldSource>,
    expr_attrs: &[ExprHeapAttrs],
) -> Vec<usize> {
    let natts = varlena_attrs.len();
    let mut required = vec![false; natts];
    let mut fallback_all = false;

    for source in sources {
        match *source {
            FieldSource::Heap { attno } => {
                if attno < natts {
                    required[attno] = true;
                }
            }
            FieldSource::Expression { att_idx, .. }
            | FieldSource::CompositeField {
                expression_idx: att_idx,
                ..
            } => match expr_attrs.get(att_idx) {
                Some(ExprHeapAttrs::Known(attnos)) => {
                    for &attno in attnos {
                        if attno < natts {
                            required[attno] = true;
                        }
                    }
                }
                Some(ExprHeapAttrs::All) | None => {
                    fallback_all = true;
                    break;
                }
            },
        }
    }

    varlena_attrs
        .iter()
        .enumerate()
        .filter_map(|(i, &is_varlena)| (is_varlena && (fallback_all || required[i])).then_some(i))
        .collect()
}

/// A wrapper for expression evaluation state.
#[derive(Debug)]
pub struct ExpressionState {
    econtext: *mut pg_sys::ExprContext,
    expr_states: Vec<*mut pg_sys::ExprState>,
    expr_attrs: Vec<ExprHeapAttrs>,
}

impl ExpressionState {
    /// Create an ExpressionState for the given index relation.
    pub fn new(indexrel: &PgSearchRelation) -> Self {
        unsafe {
            Self::new_in_context(indexrel, &mut pgrx::PgMemoryContexts::TopTransactionContext)
        }
    }

    /// The memory context must outlive the returned expression state.
    pub unsafe fn new_in_context(
        indexrel: &PgSearchRelation,
        memory_context: &mut pgrx::PgMemoryContexts,
    ) -> Self {
        memory_context.switch_to(|_| {
            let index_exprs = pg_sys::RelationGetIndexExpressions(indexrel.as_ptr());
            let mut econtext = std::ptr::null_mut();
            let mut expr_attrs = Vec::new();
            let expr_states = if !index_exprs.is_null() {
                econtext = pg_sys::CreateStandaloneExprContext();
                let expr_list: PgList<pg_sys::Node> = PgList::from_pg(index_exprs);
                expr_list
                    .iter_ptr()
                    .map(|expr_node| {
                        expr_attrs.push(collect_expr_heap_attrs(expr_node));
                        pg_sys::ExecInitExpr(expr_node.cast(), std::ptr::null_mut())
                    })
                    .collect()
            } else {
                vec![]
            };

            Self {
                econtext,
                expr_states,
                expr_attrs,
            }
        })
    }

    /// Evaluate expressions for the tuple in the given slot.
    pub fn evaluate(&self, slot: *mut pg_sys::TupleTableSlot) -> Vec<(pg_sys::Datum, bool)> {
        self.evaluate_selected(slot, |_| true)
    }

    pub fn evaluate_selected(
        &self,
        slot: *mut pg_sys::TupleTableSlot,
        mut required: impl FnMut(usize) -> bool,
    ) -> Vec<(pg_sys::Datum, bool)> {
        let mut expr_results = Vec::new();
        if !self.econtext.is_null() {
            unsafe {
                (*self.econtext).ecxt_scantuple = slot;
            }
            for (index, expr_state) in self.expr_states.iter().enumerate() {
                if !required(index) {
                    expr_results.push((pg_sys::Datum::from(0), true));
                    continue;
                }
                let mut is_null = false;
                let datum =
                    unsafe { pg_sys::ExecEvalExpr(*expr_state, self.econtext, &mut is_null) };
                expr_results.push((datum, is_null));
            }
        }
        expr_results
    }
}

/// Rebuilds the index document for individual ctids by re-fetching their rows from the heap.
///
/// Bundles the per-relation state needed to turn one ctid into the `TantivyDocument` the index
/// holds for it. Fetches reuse the [`HeapFetchState`]'s buffer pins, so feeding ctids in heap
/// order keeps same-block fetches on a pinned buffer.
///
/// Query-visible mode (`query_visible: true`) fetches each ctid with the active MVCC snapshot
/// so that detoasting is safe: that registered snapshot holds back the global xmin horizon,
/// preventing a concurrent VACUUM from reclaiming the external TOAST chunks we read. Fetching
/// such rows with `SnapshotAny` could instead select DEAD / RECENTLY_DEAD versions whose TOAST
/// has already been (or is being) freed, raising spurious "missing/unexpected chunk number ...
/// in pg_toast_*" errors.
///
/// Maintenance mode (`query_visible: false`) must index every live ctid regardless of any
/// single snapshot, since the resulting segment may serve future snapshots, so it fetches with
/// `SnapshotAny` and filters dead tuples with `HeapTupleSatisfiesVacuum`, walking HOT chains
/// for a live member. See: <https://github.com/paradedb/paradedb/issues/5365>
pub struct HeapDocFetcher<'a> {
    fetch_state: &'a HeapFetchState,
    expression_state: &'a ExpressionState,
    heaprel: &'a PgSearchRelation,
    heaptupdesc: &'a PgTupleDesc<'a>,
    categorized_fields: &'a [(SearchField, CategorizedFieldData)],
    created_by_version: Option<Version>,
    oldest_xmin: pg_sys::TransactionId,
    snapshot_conflict_horizon: pg_sys::TransactionId,
    query_visible: bool,
    root_ctids: bool,
    detoast_attnos: Vec<usize>,
    required_exprs: Vec<bool>,
    has_required_exprs: bool,
    cached_nblocks: BlockNumber,
    values: Vec<pg_sys::Datum>,
    isnull: Vec<bool>,
}

/// Helper matching PostgreSQL's `HeapTupleHeaderGetRawXmax` macro.
/// In `pgrx`, `HeapTupleHeaderGetRawXmin` is provided in `htup.rs`, but
/// `HeapTupleHeaderGetRawXmax` is only available in `pg_sys` starting with PostgreSQL 18.
#[inline(always)]
unsafe fn heap_tuple_header_get_raw_xmax(
    tup: *const pg_sys::HeapTupleHeaderData,
) -> pg_sys::TransactionId {
    unsafe { (*tup).t_choice.t_heap.t_xmax }
}

/// Helper matching PostgreSQL's `MultiXactIdGetUpdateXid` logic.
/// Returns the transaction ID that deleted or updated this tuple, or `InvalidTransactionId`
/// if the tuple's xmax is invalid, lock-only, or belongs to a MultiXact without an update member.
unsafe fn heap_tuple_get_update_xid(
    tup: *const pg_sys::HeapTupleHeaderData,
) -> pg_sys::TransactionId {
    let infomask = u32::from((*tup).t_infomask);
    if infomask & pg_sys::HEAP_XMAX_INVALID != 0 {
        return pg_sys::InvalidTransactionId;
    }
    if infomask & pg_sys::HEAP_XMAX_LOCK_ONLY != 0 {
        return pg_sys::InvalidTransactionId;
    }
    let raw_xmax = heap_tuple_header_get_raw_xmax(tup);
    if raw_xmax == pg_sys::InvalidTransactionId {
        return pg_sys::InvalidTransactionId;
    }
    if infomask & pg_sys::HEAP_XMAX_IS_MULTI != 0 {
        let mut members: *mut pg_sys::MultiXactMember = std::ptr::null_mut();
        let nmembers = pg_sys::GetMultiXactIdMembers(raw_xmax, &mut members, false, false);
        if nmembers <= 0 || members.is_null() {
            return pg_sys::InvalidTransactionId;
        }
        let mut update_xid = pg_sys::InvalidTransactionId;
        for i in 0..nmembers as usize {
            let member = *members.add(i);
            if member.status >= pg_sys::MultiXactStatus::MultiXactStatusNoKeyUpdate {
                update_xid = member.xid;
                break;
            }
        }
        pg_sys::pfree(members as *mut std::ffi::c_void);
        update_xid
    } else {
        raw_xmax
    }
}

/// A recently-dead tuple can lose its TOAST chunks when another backend releases
/// the snapshot retaining it. Only suppress corruption once its deleter is removable.
unsafe fn detoast_recently_dead(
    heaprel: &PgSearchRelation,
    xmax: TransactionId,
    detoast: impl FnOnce(),
) -> bool {
    unsafe {
        let heaprel = heaprel.as_ptr();
        let parent = pg_sys::CurrentResourceOwner;
        let owner = pg_sys::ResourceOwnerCreate(parent, c"mutable segment detoast".as_ptr());
        pg_sys::CurrentResourceOwner = owner;
        PgTryBuilder::new(AssertUnwindSafe(|| {
            detoast();
            true
        }))
        .catch_when(PgSqlErrorCode::ERRCODE_DATA_CORRUPTED, |error| {
            if xmax != pg_sys::InvalidTransactionId {
                // GlobalVisCheckRemovableXid can reuse this query's earlier horizon.
                pg_sys::GetOldestNonRemovableTransactionId(heaprel);
                if pg_sys::GlobalVisCheckRemovableXid(heaprel, xmax) {
                    return false;
                }
            }
            error.rethrow()
        })
        .finally(|| {
            pg_sys::CurrentResourceOwner = parent;
            // A failed detoast can leave TOAST pins and relation locks behind.
            for phase in [
                ResourceReleasePhase::RESOURCE_RELEASE_BEFORE_LOCKS,
                ResourceReleasePhase::RESOURCE_RELEASE_LOCKS,
                ResourceReleasePhase::RESOURCE_RELEASE_AFTER_LOCKS,
            ] {
                pg_sys::ResourceOwnerRelease(owner, phase, false, false);
            }
            pg_sys::ResourceOwnerDelete(owner);
        })
        .execute()
    }
}

#[derive(Debug, thiserror::Error)]
#[error("cannot safely read a recently dead tuple with external TOAST data")]
pub struct RecentlyDeadExternalToast;

impl<'a> HeapDocFetcher<'a> {
    pub fn new(
        fetch_state: &'a HeapFetchState,
        expression_state: &'a ExpressionState,
        heaprel: &'a PgSearchRelation,
        heaptupdesc: &'a PgTupleDesc<'a>,
        categorized_fields: &'a [(SearchField, CategorizedFieldData)],
        created_by_version: Option<Version>,
        query_visible: bool,
    ) -> Self {
        let oldest_xmin = unsafe { pg_sys::GetOldestNonRemovableTransactionId(heaprel.as_ptr()) };
        let varlena_attrs: Vec<bool> = (0..heaptupdesc.len())
            .map(|i| {
                let att = heaptupdesc.get(i).expect("valid attribute");
                !att.is_dropped() && att.attlen == -1
            })
            .collect();
        let detoast_attnos = compute_detoast_attnos(
            &varlena_attrs,
            categorized_fields.iter().map(|(_, cat)| &cat.source),
            &expression_state.expr_attrs,
        );
        let mut required_exprs = vec![false; expression_state.expr_states.len()];
        for (_, cat) in categorized_fields {
            if let FieldSource::Expression { att_idx, .. }
            | FieldSource::CompositeField {
                expression_idx: att_idx,
                ..
            } = cat.source
                && let Some(required) = required_exprs.get_mut(att_idx)
            {
                *required = true;
            }
        }
        let has_required_exprs = required_exprs.iter().any(|&required| required);
        Self {
            fetch_state,
            expression_state,
            heaprel,
            heaptupdesc,
            categorized_fields,
            created_by_version,
            oldest_xmin,
            snapshot_conflict_horizon: pg_sys::InvalidTransactionId,
            query_visible,
            root_ctids: false,
            detoast_attnos,
            required_exprs,
            has_required_exprs,
            cached_nblocks: fetch_state.nblocks,
            values: vec![pg_sys::Datum::null(); heaptupdesc.len()],
            isnull: vec![false; heaptupdesc.len()],
        }
    }

    /// The ctids this fetcher will receive are HOT chain roots from a table scan (what an index
    /// build callback hands over), not exact member ctids. In maintenance mode the fetch must
    /// then walk past superseded chain members to the live tail: the member whose values the
    /// inline build callback delivered for the root. Without this, a chain whose root is still
    /// RECENTLY_DEAD, or DELETE_IN_PROGRESS in this transaction, would have the superseded
    /// version's values indexed under the root ctid.
    ///
    /// Exact-ctid callers (rebuilding docs for ctids that an index entry points at) must NOT
    /// set this: with the index in place, HOT guarantees the chain members agree on indexed
    /// columns, and the first surviving member is the version the entry was made for.
    pub fn with_root_ctids(mut self) -> Self {
        self.root_ctids = true;
        self
    }

    /// Snapshot-conflict horizon for dead heap versions omitted during materialization.
    pub fn snapshot_conflict_horizon(&self) -> pg_sys::TransactionId {
        self.snapshot_conflict_horizon
    }

    /// Fetch `ctid` and build the document the index would hold for it, or `None` when there is
    /// nothing to index at `ctid`: its block was truncated by a previous VACUUM, the tuple is
    /// not visible to the active snapshot (query-visible mode), or every version in its HOT
    /// chain is dead (maintenance mode).
    pub unsafe fn fetch_doc(
        &mut self,
        ctid: u64,
    ) -> Result<Option<TantivyDocument>, RecentlyDeadExternalToast> {
        unsafe {
            // Guard against stale ctids referencing heap blocks truncated by VACUUM.
            // Reuse HeapFetchState's cached nblocks on the fast path and only re-query
            // Postgres if blockno >= cached_nblocks (relation grew or stale truncated ctid).
            let blockno = utils::u64_ctid_block_number(ctid);
            if blockno >= self.cached_nblocks {
                self.cached_nblocks = pg_sys::RelationGetNumberOfBlocksInFork(
                    self.heaprel.as_ptr(),
                    self.heaprel.fork_number(),
                );
                if blockno >= self.cached_nblocks {
                    return Ok(None);
                }
            }

            let mut ipd = pg_sys::ItemPointerData::default();
            utils::u64_to_item_pointer(ctid, &mut ipd);

            // See the struct docs for why the two modes fetch with different snapshots.
            let fetch_snapshot = if self.query_visible {
                pg_sys::GetActiveSnapshot()
            } else {
                &raw mut pg_sys::SnapshotAnyData
            };
            let mut call_again = false;
            'next_hot_chain: loop {
                let fetched = pg_sys::table_index_fetch_tuple(
                    self.fetch_state.scan,
                    &mut ipd,
                    fetch_snapshot,
                    self.fetch_state.slot(),
                    // call_again: This parameter will be set to true if this `ctid` points to multiple
                    // tuples as part of a HOT chain. We must attempt to find one live version of the
                    // tuple, and it may not be the first one in the chain.
                    &mut call_again,
                    // all_dead: Can hypothetically signal that a `ctid` is dead in all
                    // transactions: in practice, never actually seems to be anything but false
                    // when used with `SnapshotAnyData`.
                    &mut false,
                );

                if !fetched {
                    // Either the tuple is not visible to `fetch_snapshot` (query-visible mode) or
                    // heap page pruning removed it (SnapshotAny mode). In both cases there is no
                    // content to index for this ctid.
                    return Ok(None);
                }

                let (mut htsv_result, hot_updated, has_external) = if self.query_visible {
                    (pg_sys::HTSV_Result::HEAPTUPLE_LIVE, false, false)
                } else {
                    let buffer = (*self.fetch_state.buffer_heap_slot()).buffer;
                    let _lock = BorrowedBuffer::from_pg(buffer);
                    let tuple = (*self.fetch_state.buffer_heap_slot()).base.tuple;
                    (
                        pg_sys::HeapTupleSatisfiesVacuum(tuple, self.oldest_xmin, buffer),
                        u32::from((*(*tuple).t_data).t_infomask2) & pg_sys::HEAP_HOT_UPDATED != 0,
                        u32::from((*(*tuple).t_data).t_infomask) & pg_sys::HEAP_HASEXTERNAL != 0,
                    )
                };

                if htsv_result == pg_sys::HTSV_Result::HEAPTUPLE_RECENTLY_DEAD {
                    // Check if the tuple's deleter is actually removable under the current global
                    // visibility horizon. `self.oldest_xmin` might be stale or conservative
                    // compared to on-access pruning or concurrent VACUUM, which use
                    // `GlobalVisTestIsRemovableXid`. If the deleting XID is removable according to
                    // `GlobalVisCheckRemovableXid`, VACUUM / pruning could have already freed its
                    // TOAST chunks and marked line pointers LP_DEAD. Thus, we must treat it as
                    // DEAD to avoid attempting to detoast missing chunks.
                    let tuple = (*self.fetch_state.buffer_heap_slot()).base.tuple;
                    let xmax = heap_tuple_get_update_xid((*tuple).t_data);
                    if xmax != pg_sys::InvalidTransactionId
                        && pg_sys::GlobalVisCheckRemovableXid(self.heaprel.as_ptr(), xmax)
                    {
                        htsv_result = pg_sys::HTSV_Result::HEAPTUPLE_DEAD;
                    }
                }

                // Exact index CTIDs can retain historical versions whose TOAST is unsafe to read.
                if !self.root_ctids
                    && has_external
                    && htsv_result == pg_sys::HTSV_Result::HEAPTUPLE_RECENTLY_DEAD
                {
                    pg_sys::ExecClearTuple(self.fetch_state.slot());
                    return Err(RecentlyDeadExternalToast);
                }

                // The raw HOT bit is enough here. `HeapTupleHeaderIsHotUpdated` also wants a
                // valid xmax and xmin, and under the visibility check taken in the same locked
                // block an aborted updater reads as LIVE and an aborted inserter as DEAD, so
                // neither reaches this branch.
                if self.root_ctids
                    && hot_updated
                    && (htsv_result == pg_sys::HTSV_Result::HEAPTUPLE_RECENTLY_DEAD
                        || htsv_result == pg_sys::HTSV_Result::HEAPTUPLE_DELETE_IN_PROGRESS)
                {
                    // This member survives for old snapshots, but a newer HOT member carries
                    // the values the build callback delivered for this root. Skip forward so
                    // the segment holds the live version, matching what
                    // heapam_index_build_range_scan indexes for a broken HOT chain. A member
                    // that was deleted outright (not HOT-updated) is indexed below instead,
                    // as heapam does: a pre-existing snapshot may still need to see it. Under
                    // SnapshotAny `call_again` is set after every fetch, so it says nothing
                    // about whether the chain goes on; the tuple's own HOT flag does.
                    pg_sys::ExecClearTuple(self.fetch_state.slot());
                    continue 'next_hot_chain;
                }

                if htsv_result != pg_sys::HTSV_Result::HEAPTUPLE_DEAD {
                    // Keep the heap tuple pinned until all values have been read. A separate
                    // TOAST vacuum can still remove chunks of a tuple that becomes DEAD.
                    let htup = pg_sys::ExecFetchSlotHeapTuple(
                        self.fetch_state.slot(),
                        false,
                        std::ptr::null_mut(),
                    );
                    pg_sys::heap_deform_tuple(
                        htup,
                        self.heaptupdesc.as_ptr(),
                        self.values.as_mut_ptr(),
                        self.isnull.as_mut_ptr(),
                    );
                    if !self.detoast_attnos.is_empty() {
                        let mut detoast = || {
                            for &i in &self.detoast_attnos {
                                if !self.isnull[i] {
                                    let ptr = self.values[i].cast_mut_ptr();
                                    self.values[i] =
                                        pg_sys::Datum::from(pg_sys::pg_detoast_datum(ptr));
                                }
                            }
                        };
                        if htsv_result == pg_sys::HTSV_Result::HEAPTUPLE_RECENTLY_DEAD {
                            let xmax = heap_tuple_get_update_xid((*htup).t_data);
                            if !detoast_recently_dead(self.heaprel, xmax, detoast) {
                                htsv_result = pg_sys::HTSV_Result::HEAPTUPLE_DEAD;
                            }
                        } else {
                            detoast();
                        }
                    }
                }

                if htsv_result == pg_sys::HTSV_Result::HEAPTUPLE_DEAD {
                    // Dropping indexed content needs the same standby snapshot conflict
                    // as dropping the heap tuple, even if a buffer pin prevented pruning.
                    {
                        let buffer = (*self.fetch_state.buffer_heap_slot()).buffer;
                        let _lock = BorrowedBuffer::from_pg(buffer);
                        let tuple = (*self.fetch_state.buffer_heap_slot()).base.tuple;
                        #[cfg(feature = "pg15")]
                        pg_sys::HeapTupleHeaderAdvanceLatestRemovedXid(
                            (*tuple).t_data,
                            &mut self.snapshot_conflict_horizon,
                        );
                        #[cfg(not(feature = "pg15"))]
                        pg_sys::HeapTupleHeaderAdvanceConflictHorizon(
                            (*tuple).t_data,
                            &mut self.snapshot_conflict_horizon,
                        );
                    }
                    // table_index_fetch_tuple stored this dead tuple in a buffer-backed slot. Since
                    // this branch skips the tuple, clear the slot before any HOT-chain retry or ctid
                    // skip so the slot releases its buffer pin.
                    pg_sys::ExecClearTuple(self.fetch_state.slot());

                    // If this tuple was HOT-updated, the chain continues to a newer member: find
                    // the first one that is live. Otherwise, the tuple was deleted outright (or
                    // updated non-HOT, where the new version has its own ctid), so there is no
                    // live version for this ctid.
                    if hot_updated {
                        continue 'next_hot_chain;
                    } else {
                        return Ok(None);
                    }
                }

                // The tuple and its TOAST values are ready to index.
                break;
            }

            let expr_results = if !self.has_required_exprs {
                Vec::new()
            } else {
                let eval_slot = self.fetch_state.eval_slot(&self.values, &self.isnull);
                self.expression_state
                    .evaluate_selected(eval_slot, |idx| self.required_exprs[idx])
            };

            let mut doc = TantivyDocument::new();

            // Unpack all composites upfront from expr_results
            let unpacked_composites = CompositeSlotValues::from_composites(
                self.categorized_fields.iter().filter_map(|(_, cat)| {
                    if let FieldSource::CompositeField {
                        expression_idx,
                        composite_type_oid,
                        ..
                    } = cat.source
                    {
                        let (datum, is_null) = expr_results[expression_idx];
                        Some((expression_idx, datum, is_null, composite_type_oid))
                    } else {
                        None
                    }
                }),
            );

            utils::row_to_search_document(
                self.categorized_fields.iter().map(|(field, categorized)| {
                    let (datum, is_null) = utils::resolve_field_value(
                        &categorized.source,
                        &self.values,
                        &self.isnull,
                        &expr_results,
                        &unpacked_composites,
                    );
                    (datum, is_null, field, categorized)
                }),
                &mut doc,
                self.created_by_version,
            );

            // Eagerly release the buffer pin now that all datum values have
            // been detoasted into palloc'd memory. Without this, the pin would
            // stay held until the next table_index_fetch_tuple call (which
            // replaces the slot contents) or until HeapFetchState is dropped at
            // end-of-query, unnecessarily blocking VACUUM on this buffer.
            pg_sys::ExecClearTuple(self.fetch_state.slot());

            Ok(Some(doc))
        }
    }
}

/// Streams ctids in the order given and prefetches their heap blocks `distance` blocks ahead,
/// so that a block miss overlaps with the work on the blocks before it rather than stalling on
/// it. The ctids are expected in heap order: a block's rows then arrive together and the block
/// is prefetched once, when its first row enters the window.
pub struct PrefetchWindow<'a, I: Iterator<Item = u64>> {
    heaprel: &'a PgSearchRelation,
    source: I,
    window: VecDeque<u64>,
    distance: usize,
    /// Distinct blocks among the ctids in `window`.
    blocks_in_window: usize,
}

impl<'a, I: Iterator<Item = u64>> PrefetchWindow<'a, I> {
    /// `distance` is in blocks; `maintenance_io_concurrency` is the usual choice for a build.
    pub fn new(heaprel: &'a PgSearchRelation, source: I, distance: usize) -> Self {
        Self {
            heaprel,
            source,
            window: VecDeque::new(),
            distance,
            blocks_in_window: 0,
        }
    }
}

impl<I: Iterator<Item = u64>> Iterator for PrefetchWindow<'_, I> {
    type Item = u64;

    fn next(&mut self) -> Option<u64> {
        // Keep the block being read plus `distance` more in the window.
        while self.blocks_in_window <= self.distance {
            let Some(ctid) = self.source.next() else {
                break;
            };
            let block = utils::u64_ctid_block_number(ctid);
            if self
                .window
                .back()
                .map(|&last| utils::u64_ctid_block_number(last))
                != Some(block)
            {
                self.blocks_in_window += 1;
                if self.distance > 0 {
                    unsafe {
                        pg_sys::PrefetchBuffer(
                            self.heaprel.as_ptr(),
                            pg_sys::ForkNumber::MAIN_FORKNUM,
                            block,
                        );
                    }
                }
            }
            self.window.push_back(ctid);
        }
        let ctid = self.window.pop_front()?;
        if self
            .window
            .front()
            .map(|&next| utils::u64_ctid_block_number(next))
            != Some(utils::u64_ctid_block_number(ctid))
        {
            self.blocks_in_window -= 1;
        }
        Some(ctid)
    }
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use super::*;
    use pgrx::pg_sys::Oid;
    use pgrx::prelude::*;

    #[pg_test]
    fn recently_dead_toast_error_cleanup() {
        Spi::run(
            "CREATE EXTENSION IF NOT EXISTS pg_surgery;
             CREATE TABLE recently_dead_toast(body text) WITH(autovacuum_enabled=false);
             ALTER TABLE recently_dead_toast ALTER COLUMN body SET STORAGE EXTERNAL;
             INSERT INTO recently_dead_toast VALUES (repeat(md5('toast') || ' ', 200));
             DO $$
             DECLARE toast_relation regclass;
             BEGIN
                 SELECT reltoastrelid INTO toast_relation FROM pg_class
                 WHERE oid='recently_dead_toast'::regclass;
                 EXECUTE format('SELECT heap_force_kill(%L::regclass, array_agg(ctid)) FROM %s',
                                toast_relation, toast_relation);
             END $$;",
        )
        .unwrap();
        let oid = Spi::get_one::<Oid>("SELECT 'recently_dead_toast'::regclass::oid")
            .unwrap()
            .unwrap();
        let relation = PgSearchRelation::open(oid);
        let toast = PgSearchRelation::open(unsafe {
            (*relation.as_ptr()).rd_rel.as_ref().unwrap().reltoastrelid
        });
        Spi::connect(|client| {
            let row = client
                .select("SELECT body FROM recently_dead_toast", None, &[])
                .unwrap()
                .first();
            let datum = row.get_datum_by_ordinal(1).unwrap().unwrap();
            unsafe {
                let parent = pg_sys::CurrentResourceOwner;
                let refcount = (*toast.as_ptr()).rd_refcnt;
                // Exercise both outcomes with an actual missing TOAST chunk. The frozen XID
                // models a deleter that became removable between the first check and detoast.
                for removable in [false, true] {
                    let xmax = if removable {
                        pg_sys::FrozenTransactionId
                    } else {
                        pg_sys::GetCurrentTransactionId()
                    };
                    let skipped = PgTryBuilder::new(AssertUnwindSafe(|| {
                        !detoast_recently_dead(&relation, xmax, || {
                            pg_sys::pg_detoast_datum(datum.cast_mut_ptr());
                        })
                    }))
                    .catch_when(PgSqlErrorCode::ERRCODE_DATA_CORRUPTED, |_| false)
                    .execute();
                    assert_eq!(skipped, removable);
                    assert_eq!({ pg_sys::CurrentResourceOwner }, parent);
                    assert_eq!((*toast.as_ptr()).rd_refcnt, refcount);
                }
                let healthy = "healthy".into_datum().unwrap();
                assert!(detoast_recently_dead(
                    &relation,
                    pg_sys::FrozenTransactionId,
                    || {
                        pg_sys::pg_detoast_datum(healthy.cast_mut_ptr());
                    }
                ));
                assert_eq!({ pg_sys::CurrentResourceOwner }, parent);
            }
        });
    }

    #[pg_test]
    fn fetch_doc_skips_unindexed_external_toast() {
        use tantivy::schema::Value;

        Spi::run(
            "CREATE EXTENSION IF NOT EXISTS pg_surgery;
             CREATE TABLE selective_detoast (
                 id int,
                 unindexed_toast text,
                 indexed_body text,
                 expr_part text
             ) WITH (autovacuum_enabled = false);
             ALTER TABLE selective_detoast ALTER COLUMN unindexed_toast SET STORAGE EXTERNAL;
             INSERT INTO selective_detoast VALUES (
                 42,
                 repeat(md5('unused') || ' ', 200),
                 'hello world',
                 'expr'
             );
             CREATE INDEX selective_detoast_idx ON selective_detoast USING paradedb (
                 id,
                 indexed_body,
                 ((expr_part || ' ok')::pdb.literal('alias=combined'))
             );
             DO $$
             DECLARE toast_relation regclass;
             BEGIN
                 SELECT reltoastrelid INTO toast_relation FROM pg_class
                 WHERE oid = 'selective_detoast'::regclass;
                 EXECUTE format('SELECT heap_force_kill(%L::regclass, array_agg(ctid)) FROM %s',
                                toast_relation, toast_relation);
             END $$;",
        )
        .unwrap();

        let heap_oid = Spi::get_one::<Oid>("SELECT 'selective_detoast'::regclass::oid")
            .unwrap()
            .unwrap();
        let index_oid = Spi::get_one::<Oid>("SELECT 'selective_detoast_idx'::regclass::oid")
            .unwrap()
            .unwrap();
        let ctid_ipd =
            Spi::get_one::<pg_sys::ItemPointerData>("SELECT ctid FROM selective_detoast")
                .unwrap()
                .unwrap();
        let ctid = utils::item_pointer_to_u64(ctid_ipd);

        let heaprel = PgSearchRelation::open(heap_oid);
        let indexrel = PgSearchRelation::open(index_oid);
        let heaptupdesc = unsafe { PgTupleDesc::from_pg_unchecked(heaprel.rd_att) };
        let search_schema = indexrel.schema().unwrap();
        let categorized_fields = search_schema.categorized_fields();
        let fetch_state = HeapFetchState::new(&heaprel);
        let expression_state = ExpressionState::new(&indexrel);
        let mut fetcher = HeapDocFetcher::new(
            &fetch_state,
            &expression_state,
            &heaprel,
            &heaptupdesc,
            categorized_fields.as_slice(),
            indexrel.created_by_version(),
            false,
        );

        assert_eq!(fetcher.detoast_attnos, vec![2, 3]);
        let doc = unsafe { fetcher.fetch_doc(ctid) }
            .expect("unindexed external TOAST should not be read")
            .expect("live row should produce a document");

        let id_field = search_schema.search_field("id").unwrap().field();
        let body_field = search_schema.search_field("indexed_body").unwrap().field();
        let combined_field = search_schema.search_field("combined").unwrap().field();
        assert_eq!(doc.get_first(id_field).and_then(|v| v.as_i64()), Some(42));
        assert_eq!(
            doc.get_first(body_field).and_then(|v| v.as_str()),
            Some("hello world")
        );
        assert_eq!(
            doc.get_first(combined_field).and_then(|v| v.as_str()),
            Some("expr ok")
        );
    }

    #[pg_test]
    fn fetch_doc_reuses_cached_nblocks_and_refreshes_on_growth() {
        use tantivy::schema::Value;

        Spi::run(
            "CREATE TABLE cached_nblocks_test (
                 id int,
                 body text
             ) WITH (fillfactor = 10, autovacuum_enabled = false);
             INSERT INTO cached_nblocks_test VALUES (1, 'first');
             CREATE INDEX cached_nblocks_test_idx
                 ON cached_nblocks_test USING paradedb (id, body);",
        )
        .unwrap();

        let heap_oid = Spi::get_one::<Oid>("SELECT 'cached_nblocks_test'::regclass::oid")
            .unwrap()
            .unwrap();
        let index_oid = Spi::get_one::<Oid>("SELECT 'cached_nblocks_test_idx'::regclass::oid")
            .unwrap()
            .unwrap();

        let heaprel = PgSearchRelation::open(heap_oid);
        let indexrel = PgSearchRelation::open(index_oid);
        let heaptupdesc = unsafe { PgTupleDesc::from_pg_unchecked(heaprel.rd_att) };
        let search_schema = indexrel.schema().unwrap();
        let categorized_fields = search_schema.categorized_fields();
        let fetch_state = HeapFetchState::new(&heaprel);
        let expression_state = ExpressionState::new(&indexrel);
        let mut fetcher = HeapDocFetcher::new(
            &fetch_state,
            &expression_state,
            &heaprel,
            &heaptupdesc,
            categorized_fields.as_slice(),
            indexrel.created_by_version(),
            false,
        );

        let initial_nblocks = fetcher.cached_nblocks;
        assert!(initial_nblocks >= 1);

        // Stale ctid far past EOF returns None without crashing.
        let stale_ctid = ((initial_nblocks as u64 + 100) << 16) | 1;
        assert!(unsafe { fetcher.fetch_doc(stale_ctid) }.unwrap().is_none());
        assert_eq!(fetcher.cached_nblocks, initial_nblocks);

        // Grow the table past initial_nblocks after HeapFetchState::new cached nblocks.
        Spi::run(
            "INSERT INTO cached_nblocks_test
             SELECT g, repeat('pad', 100) FROM generate_series(2, 200) g;",
        )
        .unwrap();

        let grown_ipd = Spi::get_one::<pg_sys::ItemPointerData>(&format!(
            "SELECT ctid FROM cached_nblocks_test
             WHERE (ctid::text::point)[0]::int >= {initial_nblocks}
             ORDER BY id DESC LIMIT 1;"
        ))
        .unwrap()
        .unwrap();
        let grown_ctid = utils::item_pointer_to_u64(grown_ipd);
        let grown_block = utils::u64_ctid_block_number(grown_ctid);
        assert!(grown_block >= initial_nblocks);

        let doc = unsafe { fetcher.fetch_doc(grown_ctid) }
            .unwrap()
            .expect("grown block should refresh cached_nblocks");
        assert!(fetcher.cached_nblocks > grown_block);
        let id_field = search_schema.search_field("id").unwrap().field();
        assert_eq!(doc.get_first(id_field).and_then(|v| v.as_i64()), Some(200));
    }
}

#[cfg(test)]
mod unit_tests {
    use super::*;

    #[test]
    fn compute_detoast_attnos_skips_unindexed_and_fixed_columns() {
        // Columns: 0: id (fixed), 1: _id (varlena), 2: url (varlena), 3: text (varlena), 4: emb (varlena)
        let varlena_attrs = [false, true, true, true, true];
        let sources = [
            FieldSource::Heap { attno: 0 },
            FieldSource::Heap { attno: 3 },
            FieldSource::Heap { attno: 4 },
        ];
        assert_eq!(
            compute_detoast_attnos(&varlena_attrs, &sources, &[]),
            vec![3, 4]
        );
    }

    #[test]
    fn compute_detoast_attnos_includes_expression_and_composite_vars() {
        let varlena_attrs = [false, true, true, true, true];
        let sources = [
            FieldSource::Expression {
                att_idx: 0,
                attno: None,
            },
            FieldSource::CompositeField {
                index_attno: 1,
                expression_idx: 1,
                field_idx: 0,
                composite_type_oid: pg_sys::InvalidOid,
            },
        ];
        let expr_attrs = [
            ExprHeapAttrs::Known(vec![0, 3]),
            ExprHeapAttrs::Known(vec![2]),
        ];
        assert_eq!(
            compute_detoast_attnos(&varlena_attrs, &sources, &expr_attrs),
            vec![2, 3]
        );
    }

    #[test]
    fn compute_detoast_attnos_falls_back_on_unknown_or_whole_row_expression() {
        let varlena_attrs = [false, true, true, false, true];
        let sources = [FieldSource::Expression {
            att_idx: 0,
            attno: None,
        }];
        assert_eq!(
            compute_detoast_attnos(&varlena_attrs, &sources, &[ExprHeapAttrs::All]),
            vec![1, 2, 4]
        );
        // Out-of-range expression index also falls back safely.
        assert_eq!(
            compute_detoast_attnos(&varlena_attrs, &sources, &[]),
            vec![1, 2, 4]
        );
    }

    #[test]
    fn compute_detoast_attnos_respects_partial_sources_and_deduplicates() {
        let varlena_attrs = [true, true, true];
        let sources = [
            FieldSource::Heap { attno: 2 },
            FieldSource::Expression {
                att_idx: 0,
                attno: Some(2),
            },
        ];
        let expr_attrs = [ExprHeapAttrs::Known(vec![2]), ExprHeapAttrs::Known(vec![1])];
        // Expression 1 (attno 1) is not referenced by `sources`, and attno 2 is deduplicated.
        assert_eq!(
            compute_detoast_attnos(&varlena_attrs, &sources, &expr_attrs),
            vec![2]
        );
    }
}
