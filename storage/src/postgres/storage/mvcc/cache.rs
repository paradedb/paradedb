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

use super::columnar::{DeleteRun, Run};
use super::{Directory, XmaxIndex};
use pgrx::pg_sys;
use std::cell::RefCell;
use std::sync::Arc;
use tantivy::index::SegmentId;

#[derive(Eq, PartialEq)]
enum Key {
    Immutable(SegmentId),
}

// Cached runs own their bytes. Only immutable segments and final transaction
// outcomes survive a query. A mutable segment's ID and bound name a fixed prefix.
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
        for entry in self.segments() {
            let key = Key::Immutable(entry.segment_id());
            let run = if let Some(pos) = previous.iter().position(|(k, _)| k == &key) {
                previous.swap_remove(pos).1
            } else {
                Arc::new(DeleteRun::from(vec![self.load(entry)]))
            };
            let bytes = XmaxIndex::cache_bytes(entry);
            if bytes <= budget {
                budget -= bytes;
                retained.push((key, run.clone()));
            }
            runs.push(run);
        }
        RUNS.set(retained);
        runs
    }
}
