/*
 * Vendored directly from PostgreSQL 18.7 (REL_18_7), lines 1171-2024 of
 * https://github.com/postgres/postgres/blob/f5c41f6681c910b3f69951bf6fb97c6d74605d25/src/backend/access/heap/heapam_handler.c#L1171-L2024
 * The same functions appear verbatim in 16.16, 17.12 and 19.0.
 * Only the tuplesort_getdatum API and result ownership differ in 15.20.
 *
 * The exact excerpt lives in upstream/heapam_handler.c. build.rs applies
 * heapam.patch in OUT_DIR for slot scans, PG15 support and validation hooks.
 */

/*
 * PostgreSQL Database Management System
 * (also known as Postgres, formerly known as Postgres95)
 *
 * Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
 *
 * Portions Copyright (c) 1994, The Regents of the University of California
 *
 * Permission to use, copy, modify, and distribute this software and its
 * documentation for any purpose, without fee, and without a written agreement
 * is hereby granted, provided that the above copyright notice and this
 * paragraph and the following two paragraphs appear in all copies.
 *
 * IN NO EVENT SHALL THE UNIVERSITY OF CALIFORNIA BE LIABLE TO ANY PARTY FOR
 * DIRECT, INDIRECT, SPECIAL, INCIDENTAL, OR CONSEQUENTIAL DAMAGES, INCLUDING
 * LOST PROFITS, ARISING OUT OF THE USE OF THIS SOFTWARE AND ITS
 * DOCUMENTATION, EVEN IF THE UNIVERSITY OF CALIFORNIA HAS BEEN ADVISED OF THE
 * POSSIBILITY OF SUCH DAMAGE.
 *
 * THE UNIVERSITY OF CALIFORNIA SPECIFICALLY DISCLAIMS ANY WARRANTIES,
 * INCLUDING, BUT NOT LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY
 * AND FITNESS FOR A PARTICULAR PURPOSE.  THE SOFTWARE PROVIDED HEREUNDER IS
 * ON AN "AS IS" BASIS, AND THE UNIVERSITY OF CALIFORNIA HAS NO OBLIGATIONS TO
 * PROVIDE MAINTENANCE, SUPPORT, UPDATES, ENHANCEMENTS, OR MODIFICATIONS.
 */

#include "postgres.h"

#include "access/genam.h"
#include "access/heapam.h"
#include "access/tableam.h"
#include "access/xact.h"
#include "catalog/catalog.h"
#include "catalog/index.h"
#include "commands/progress.h"
#include "executor/executor.h"
#include "miscadmin.h"
#include "pgstat.h"
#include "storage/bufmgr.h"
#include "storage/lmgr.h"
#include "storage/procarray.h"
#include "utils/rel.h"
#include "utils/snapmgr.h"
#include "utils/tuplesort.h"

/* [ParadeDB] Implemented in tableam.rs. */
extern bool paradedb_tracks_index(Relation index);
extern void paradedb_validate_root(Relation index, ItemPointer root, Snapshot snapshot, bool missing);
extern void paradedb_validation_complete(Relation index, Snapshot snapshot);

static BlockNumber heapam_scan_get_blocks_done(HeapScanDesc hscan);

#include "paradedb_heap_scans.inc"

/* [ParadeDB] Install both callbacks for the Rust table AM handler. */
void
paradedb_install_heap_scans(TableAmRoutine *am)
{
	am->index_build_range_scan = heapam_index_build_range_scan;
	am->index_validate_scan = heapam_index_validate_scan;
}
