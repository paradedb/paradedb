/* Copyright (c) 2023-2026 ParadeDB, Inc.
 *
 * This file is part of ParadeDB - Postgres for Search and Analytics
 *
 * This program is free software: you can redistribute it and/or modify
 * it under the terms of the GNU Affero General Public License as published by
 * the Free Software Foundation, either version 3 of the License, or
 * (at your option) any later version.
 *
 * This program is distributed in the hope that it will be useful
 * but WITHOUT ANY WARRANTY; without even the implied warranty of
 * MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
 * GNU Affero General Public License for more details.
 *
 * You should have received a copy of the GNU Affero General Public License
 * along with this program. If not, see <http://www.gnu.org/licenses/>.
 */

#include "postgres.h"

#include "access/genam.h"
#include "access/heapam.h"
#include "access/tableam.h"
#include "access/xact.h"
#include "commands/vacuum.h"
#include "miscadmin.h"
#include "storage/bufmgr.h"
#include "utils/inval.h"
#include "utils/memutils.h"
#include "utils/rel.h"
#include "utils/syscache.h"

#include "heap_mutations.h"

#if PG_VERSION_NUM >= 190000
typedef uint32 InsertOptions;
typedef const VacuumParams HeapVacuumParams;
#else
typedef int InsertOptions;
typedef VacuumParams HeapVacuumParams;
#endif

#if PG_VERSION_NUM < 160000
typedef bool TU_UpdateIndexes;
#define TU_All true
#endif

static const TableAmRoutine *heap;
static const VisibilityHooks *hooks;
static bool (*is_paradedb) (Oid);
static uint64 relcache_epoch;

static void
invalidate_indexes(Datum arg, Oid relid)
{
	(void) arg;
	(void) relid;
	/* Changing indisready can invalidate just the index. */
	relcache_epoch++;
}

const VisibilityHooks *
paradedb_visibility_hooks(Relation index)
{
	if (hooks && index->rd_index->indislive && index->rd_index->indisready &&
		index->rd_rel->relpersistence == RELPERSISTENCE_PERMANENT &&
		is_paradedb(index->rd_rel->relam) && hooks->participates(index))
		return hooks;
	return NULL;
}

static void
close_indexes(List *indexes)
{
	ListCell   *cell;

	foreach(cell, indexes)
		index_close(lfirst(cell), RowExclusiveLock);
	list_free(indexes);
}

static List *
open_indexes(Relation rel)
{
	uint64	   *empty_at;

	if (!hooks || !rel->rd_rel->relhasindex ||
		rel->rd_rel->relpersistence != RELPERSISTENCE_PERMANENT)
		return NIL;

	empty_at = rel->rd_amcache;
	if (empty_at && *empty_at == relcache_epoch)
		return NIL;

	for (;;)
	{
		uint64		epoch = relcache_epoch;
		List	   *oids = RelationGetIndexList(rel);
		List	   *indexes = NIL;
		ListCell   *cell;

		foreach(cell, oids)
		{
			Oid			oid = lfirst_oid(cell);
			Relation	idx;

			if (!is_paradedb(GetSysCacheOid1(RELOID, Anum_pg_class_relam, ObjectIdGetDatum(oid))))
				continue;
			idx = try_index_open(oid, RowExclusiveLock);
			if (!idx)
				continue;
			if (paradedb_visibility_hooks(idx))
				indexes = lappend(indexes, idx);
			else
				index_close(idx, RowExclusiveLock);
		}
		list_free(oids);

		if (epoch != relcache_epoch)
		{
			close_indexes(indexes);
			CHECK_FOR_INTERRUPTS();
			continue;
		}
		if (indexes == NIL)
		{
			if (!rel->rd_amcache)
				rel->rd_amcache = MemoryContextAlloc(CacheMemoryContext, sizeof(uint64));
			*((uint64 *) rel->rd_amcache) = epoch;
		}
		return indexes;
	}
}

static List *
insert_indexes(Relation rel, InsertOptions options)
{
	List	   *indexes = open_indexes(rel);

	if (indexes && (options & TABLE_INSERT_FROZEN))
		ereport(ERROR,
				(errcode(ERRCODE_FEATURE_NOT_SUPPORTED),
				 errmsg("COPY FREEZE is unsupported with independent index visibility")));
	return indexes;
}

static void
inserted(List *indexes, TupleTableSlot **slots, int nslots, CommandId cid, uint32 token)
{
	FullTransactionId xid = GetCurrentFullTransactionId();
	ListCell   *cell;

	foreach(cell, indexes)
		for (int i = 0; i < nslots; i++)
			hooks->inserted(lfirst(cell), &slots[i]->tts_tid, xid, cid, token);
}

static void
tuple_insert(Relation rel, TupleTableSlot *slot, CommandId cid,
			 InsertOptions options, BulkInsertState bistate)
{
	List	   *indexes = insert_indexes(rel, options);

	heap->tuple_insert(rel, slot, cid, options, bistate);
	if (indexes)
	{
		inserted(indexes, &slot, 1, cid, 0);
		close_indexes(indexes);
	}
}

static void
multi_insert(Relation rel, TupleTableSlot **slots, int nslots, CommandId cid,
			 InsertOptions options, BulkInsertState bistate)
{
	List	   *indexes = insert_indexes(rel, options);

	heap->multi_insert(rel, slots, nslots, cid, options, bistate);
	if (indexes)
	{
		inserted(indexes, slots, nslots, cid, 0);
		close_indexes(indexes);
	}
}

static void
tuple_insert_speculative(Relation rel, TupleTableSlot *slot, CommandId cid,
						 InsertOptions options, BulkInsertState bistate, uint32 token)
{
	List	   *indexes = insert_indexes(rel, options);

	heap->tuple_insert_speculative(rel, slot, cid, options, bistate, token);
	if (indexes)
	{
		inserted(indexes, &slot, 1, cid, token);
		close_indexes(indexes);
	}
}

static void
tuple_complete_speculative(Relation rel, TupleTableSlot *slot, uint32 token, bool succeeded)
{
	List	   *indexes = open_indexes(rel);
	ListCell   *cell;

	heap->tuple_complete_speculative(rel, slot, token, succeeded);
	foreach(cell, indexes)
		hooks->completed(lfirst(cell), &slot->tts_tid, GetCurrentFullTransactionId(), token, succeeded);
	close_indexes(indexes);
}

/* The pin preserves the mapping across the native write, which needs the lock itself. */
static Buffer
pin_root(Relation rel, ItemPointer tid, ItemPointer root)
{
	Buffer		buf = ReadBuffer(rel, ItemPointerGetBlockNumber(tid));
	OffsetNumber off = ItemPointerGetOffsetNumber(tid);
	Page		page;
	ItemId		item;

	LockBuffer(buf, BUFFER_LOCK_SHARE);
	page = BufferGetPage(buf);
	*root = *tid;
	item = off <= PageGetMaxOffsetNumber(page) ? PageGetItemId(page, off) : NULL;
	if (!item || !ItemIdIsNormal(item))
		ItemPointerSetInvalid(root);
	else if (HeapTupleHeaderIsHeapOnly((HeapTupleHeader) PageGetItem(page, item)))
	{
		OffsetNumber roots[MaxHeapTuplesPerPage];

		heap_get_root_tuples(page, roots);
		ItemPointerSetOffsetNumber(root, roots[off - 1]);
	}
	LockBuffer(buf, BUFFER_LOCK_UNLOCK);
	return buf;
}

static void
retire(List *indexes, ItemPointer root, CommandId cid)
{
	FullTransactionId xid = GetCurrentFullTransactionId();
	ListCell   *cell;

	if (!ItemPointerIsValid(root))
		elog(ERROR, "could not resolve HOT root for index visibility");
	foreach(cell, indexes)
		hooks->retired(lfirst(cell), root, xid, cid);
}

static TM_Result
#if PG_VERSION_NUM >= 190000
tuple_delete(Relation rel, ItemPointer tid, CommandId cid, uint32 options,
			 Snapshot snapshot, Snapshot crosscheck, bool wait, TM_FailureData *tmfd)
#else
tuple_delete(Relation rel, ItemPointer tid, CommandId cid,
			 Snapshot snapshot, Snapshot crosscheck, bool wait, TM_FailureData *tmfd,
			 bool changing_part)
#endif
{
	List	   *indexes = open_indexes(rel);
	ItemPointerData root;
	Buffer		buf = indexes ? pin_root(rel, tid, &root) : InvalidBuffer;
	TM_Result	result;

#if PG_VERSION_NUM >= 190000
	result = heap->tuple_delete(rel, tid, cid, options, snapshot, crosscheck, wait, tmfd);
#else
	result = heap->tuple_delete(rel, tid, cid, snapshot, crosscheck, wait, tmfd, changing_part);
#endif
	if (indexes)
	{
		if (result == TM_Ok)
			retire(indexes, &root, cid);
		ReleaseBuffer(buf);
		close_indexes(indexes);
	}
	return result;
}

static TM_Result
tuple_update(Relation rel, ItemPointer tid, TupleTableSlot *slot, CommandId cid,
#if PG_VERSION_NUM >= 190000
			 uint32 options,
#endif
			 Snapshot snapshot, Snapshot crosscheck, bool wait,
			 TM_FailureData *tmfd, LockTupleMode *lockmode, TU_UpdateIndexes *update_indexes)
{
	List	   *indexes = open_indexes(rel);
	ItemPointerData root;
	Buffer		buf = indexes ? pin_root(rel, tid, &root) : InvalidBuffer;
	TM_Result	result;

	result = heap->tuple_update(rel, tid, slot, cid,
#if PG_VERSION_NUM >= 190000
								options,
#endif
								snapshot, crosscheck, wait, tmfd, lockmode, update_indexes);
	if (indexes)
	{
		if (result == TM_Ok && *update_indexes == TU_All)
		{
			retire(indexes, &root, cid);
			inserted(indexes, &slot, 1, cid, 0);
		}
		ReleaseBuffer(buf);
		close_indexes(indexes);
	}
	return result;
}

static void
relation_vacuum(Relation rel, HeapVacuumParams *params, BufferAccessStrategy strategy)
{
	List	   *indexes = open_indexes(rel);
	ListCell   *cell;

	foreach(cell, indexes)
		hooks->vacuum(lfirst(cell), rel, true);
	heap->relation_vacuum(rel, params, strategy);
	foreach(cell, indexes)
		hooks->vacuum(lfirst(cell), rel, false);
	close_indexes(indexes);
}

void
paradedb_install_heap_mutations(TableAmRoutine *am, bool (*check_am) (Oid),
							   const VisibilityHooks *callbacks)
{
	heap = GetHeapamTableAmRoutine();
	is_paradedb = check_am;
	hooks = callbacks;
	if (hooks)
		CacheRegisterRelcacheCallback(invalidate_indexes, (Datum) 0);

	am->tuple_insert = tuple_insert;
	am->multi_insert = multi_insert;
	am->tuple_insert_speculative = tuple_insert_speculative;
	am->tuple_complete_speculative = tuple_complete_speculative;
	am->tuple_delete = tuple_delete;
	am->tuple_update = tuple_update;
	am->relation_vacuum = relation_vacuum;
}
