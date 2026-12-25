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

use super::columnar::Run;
use super::{Directory, LinkedBytesList, LinkedList, block_number_is_valid};
use pgrx::pg_sys::{self, BlockNumber, Oid, XLogRecPtr};
use std::cell::RefCell;
use std::sync::Arc;

#[derive(Eq, PartialEq)]
struct Key {
    tablespace: Oid,
    file: Oid,
    block: BlockNumber,
    lsn: XLogRecPtr,
}

// Keep at most one index's immutable runs per backend. No relation handles,
// ResourceOwner-managed pins or snapshot decisions survive a query.
thread_local! {
    static RUNS: RefCell<Vec<(Key, Run)>> = const { RefCell::new(Vec::new()) };
}

impl Directory<'_> {
    pub(super) fn cached_runs(&self) -> Vec<Run> {
        let mut previous = RUNS.take();
        let mut retained = Vec::new();
        let mut runs = Vec::new();
        const BYTES_PER_KB: usize = 1024;
        let mut budget = (unsafe { pg_sys::work_mem as usize }).saturating_mul(BYTES_PER_KB);
        #[cfg(feature = "pg15")]
        let (tablespace, file) = (self.index.rd_node.spcNode, self.index.rd_node.relNode);
        #[cfg(not(feature = "pg15"))]
        let (tablespace, file) = (
            self.index.rd_locator.spcOid,
            self.index.rd_locator.relNumber,
        );
        for entry in self
            .state
            .runs
            .into_iter()
            .filter(|run| block_number_is_valid(run.block))
        {
            let block = entry.block;
            let list = LinkedBytesList::open(self.index, block);
            let (_, header) = list.get_start_blockno();
            let lsn = header.page().lsn();
            drop(header);
            let key = Key {
                tablespace,
                file,
                block,
                lsn,
            };
            // finalize_and_write gives each published list header its own WAL record.
            let logged = lsn != 0 && self.index.need_wal();
            let hit = logged
                .then(|| previous.iter().position(|(k, _)| k == &key))
                .flatten();
            let run = if let Some(pos) = hit {
                previous.swap_remove(pos).1
            } else {
                Arc::new(entry.load(self.index, list))
            };
            let bytes = entry.cache_bytes();
            if logged && bytes <= budget {
                budget -= bytes;
                retained.push((key, run.clone()));
            }
            runs.push(run);
        }
        RUNS.set(retained);
        runs
    }
}
