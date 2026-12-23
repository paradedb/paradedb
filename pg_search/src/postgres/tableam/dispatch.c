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

#include "postgres.h"

#include "access/heapam.h"
#include "access/tableam.h"

#if PG_VERSION_NUM >= 190000
typedef uint32 InsertOptions;
typedef const struct VacuumParams VacuumOptions;
#else
typedef int InsertOptions;
typedef struct VacuumParams VacuumOptions;
#endif
#if PG_VERSION_NUM < 160000
typedef bool TU_UpdateIndexes;
#endif

extern bool paradedb_may_track(Relation rel);

static const TableAmRoutine *native_heap;
static TableAmRoutine tracked;

/* Call heap from C so an ERROR on the fast path never jumps over Rust. */
static inline const TableAmRoutine *
dispatch(Relation rel)
{
	return paradedb_may_track(rel) ? &tracked : native_heap;
}

static void
dispatch_insert(Relation rel, TupleTableSlot *slot, CommandId cid,
				InsertOptions options, BulkInsertState state)
{
	dispatch(rel)->tuple_insert(rel, slot, cid, options, state);
}

static void
dispatch_multi_insert(Relation rel, TupleTableSlot **slots, int count,
					  CommandId cid, InsertOptions options, BulkInsertState state)
{
	dispatch(rel)->multi_insert(rel, slots, count, cid, options, state);
}

static void
dispatch_insert_speculative(Relation rel, TupleTableSlot *slot, CommandId cid,
							InsertOptions options, BulkInsertState state, uint32 token)
{
	dispatch(rel)->tuple_insert_speculative(rel, slot, cid, options, state, token);
}

static void
dispatch_complete_speculative(Relation rel, TupleTableSlot *slot,
							  uint32 token, bool succeeded)
{
	dispatch(rel)->tuple_complete_speculative(rel, slot, token, succeeded);
}

#if PG_VERSION_NUM >= 190000
static TM_Result
dispatch_delete(Relation rel, ItemPointer tid, CommandId cid, uint32 options,
				Snapshot snapshot, Snapshot crosscheck, bool wait, TM_FailureData *failure)
{
	return dispatch(rel)->tuple_delete(rel, tid, cid, options, snapshot, crosscheck,
									   wait, failure);
}

static TM_Result
dispatch_update(Relation rel, ItemPointer tid, TupleTableSlot *slot, CommandId cid,
				uint32 options, Snapshot snapshot, Snapshot crosscheck, bool wait,
				TM_FailureData *failure, LockTupleMode *mode, TU_UpdateIndexes *indexes)
{
	return dispatch(rel)->tuple_update(rel, tid, slot, cid, options, snapshot, crosscheck,
									   wait, failure, mode, indexes);
}
#else
static TM_Result
dispatch_delete(Relation rel, ItemPointer tid, CommandId cid, Snapshot snapshot,
				Snapshot crosscheck, bool wait, TM_FailureData *failure, bool changing_part)
{
	return dispatch(rel)->tuple_delete(rel, tid, cid, snapshot, crosscheck,
									   wait, failure, changing_part);
}

static TM_Result
dispatch_update(Relation rel, ItemPointer tid, TupleTableSlot *slot, CommandId cid,
				Snapshot snapshot, Snapshot crosscheck, bool wait,
				TM_FailureData *failure, LockTupleMode *mode, TU_UpdateIndexes *indexes)
{
	return dispatch(rel)->tuple_update(rel, tid, slot, cid, snapshot, crosscheck,
									   wait, failure, mode, indexes);
}
#endif

static void
dispatch_vacuum(Relation rel, VacuumOptions *params, BufferAccessStrategy strategy)
{
	dispatch(rel)->relation_vacuum(rel, params, strategy);
}

void
paradedb_install_mutation_dispatch(TableAmRoutine *am)
{
	native_heap = GetHeapamTableAmRoutine();
	tracked = *am;
	am->tuple_insert = dispatch_insert;
	am->multi_insert = dispatch_multi_insert;
	am->tuple_insert_speculative = dispatch_insert_speculative;
	am->tuple_complete_speculative = dispatch_complete_speculative;
	am->tuple_delete = dispatch_delete;
	am->tuple_update = dispatch_update;
	am->relation_vacuum = dispatch_vacuum;
}
