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
use super::{Committed, Outcome};
use super::{Directory, XmaxIndex};
use pgrx::pg_sys;
use std::cell::RefCell;
use std::sync::Arc;
use tantivy::index::SegmentId;

#[derive(Eq, PartialEq)]
enum Key {
    Immutable(SegmentId),
    Pending(Vec<(SegmentId, u32)>),
}

// Cached runs own their bytes. Only immutable segments and final transaction
// outcomes survive a query. A mutable segment's ID and bound name a fixed prefix.
thread_local! {
    static RUNS: RefCell<Vec<(Key, Run)>> = const { RefCell::new(Vec::new()) };
}

struct RunCache {
    previous: Vec<(Key, Run)>,
    retained: Vec<(Key, Run)>,
}

impl RunCache {
    fn get(&mut self, key: Key, load: impl FnOnce() -> (DeleteRun, bool)) -> Run {
        let (run, reusable) = match self.previous.iter().position(|(k, _)| k == &key) {
            Some(pos) => (self.previous.swap_remove(pos).1, true),
            None => {
                let (entries, reusable) = load();
                (Arc::new(entries), reusable)
            }
        };
        if reusable {
            self.retained.push((key, run.clone()));
        }
        run
    }
}

impl Directory<'_> {
    pub(super) fn cached_runs(
        &self,
        pending: impl FnOnce(usize) -> (Vec<Committed>, bool),
    ) -> Option<Vec<Run>> {
        const BYTES_PER_KB: usize = 1024;
        const PENDING_BYTES: usize = size_of::<Committed>() + 2 * size_of::<(u64, Outcome)>();
        // Budget both cold loads and cached runs. A pending delete may need
        // outcomes for its own transaction and its parent.
        let budget = unsafe { pg_sys::work_mem as usize } * BYTES_PER_KB;
        let pending_versions: Vec<_> = self
            .entries
            .iter()
            .filter(|e| e.is_mutable())
            .map(|e| (e.segment_id(), e.max_doc()))
            .collect();
        let slots = pending_versions
            .iter()
            .map(|(_, n)| *n as usize)
            .sum::<usize>();
        let bytes = self.segments().map(XmaxIndex::cache_bytes).sum::<usize>();
        if bytes + slots * PENDING_BYTES > budget {
            RUNS.take();
            return None;
        }

        let mut cache = RunCache {
            previous: RUNS.take(),
            retained: Vec::new(),
        };
        let mut runs = Vec::new();
        if slots != 0 {
            let resolved = cache.get(Key::Pending(pending_versions), || {
                let (entries, reusable) = pending(slots);
                (DeleteRun::from(entries.as_slice()), reusable)
            });
            if !resolved.is_empty() {
                runs.push(resolved);
            }
        }
        for entry in self.segments() {
            runs.push(cache.get(Key::Immutable(entry.segment_id()), || {
                (DeleteRun::from(vec![self.load(entry)]), true)
            }));
        }
        RUNS.set(cache.retained);
        Some(runs)
    }
}
