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

//! What opening an index cost: reader opens and the materialization of mutable segments, which
//! are rebuilt from the table or loaded from the shared mutable segment cache.

use std::time::Duration;

/// Open and mutable-segment materialization cost, recorded by the index's directory wherever the
/// open happens.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct OpenStats {
    /// Mutable segments indexed from their heap tuples.
    pub mutable_rebuilt: u64,
    /// Mutable segments loaded from the shared mutable segment cache.
    pub mutable_cached: u64,
    /// Heap tuples fetched to rebuild mutable segments.
    pub rebuild_heap_fetches: u64,
    /// Nanoseconds materializing mutable segments, cache lookups included.
    pub rebuild_ns: u64,
    /// Nanoseconds opening readers, materializations during the open included.
    pub open_ns: u64,
    /// Of `rebuild_ns`, the part spent inside a reader open.
    rebuild_in_open_ns: u64,
}

impl OpenStats {
    /// Records one mutable segment's materialization: `heap_fetches` when it was rebuilt,
    /// `None` when the cache held it.
    pub(crate) fn record_materialization(&mut self, heap_fetches: Option<u64>, elapsed: Duration) {
        match heap_fetches {
            Some(fetches) => {
                self.mutable_rebuilt += 1;
                self.rebuild_heap_fetches += fetches;
            }
            None => self.mutable_cached += 1,
        }
        self.rebuild_ns += elapsed.as_nanos() as u64;
    }

    /// Records one reader open that took `elapsed`, given `rebuild_ns` before it began.
    pub(crate) fn record_open(&mut self, elapsed: Duration, rebuild_before: u64) {
        self.open_ns += elapsed.as_nanos() as u64;
        self.rebuild_in_open_ns += self.rebuild_ns - rebuild_before;
    }

    /// Nanoseconds spent opening readers or materializing mutable segments, each counted once.
    pub fn opening_ns(&self) -> u64 {
        self.open_ns + self.rebuild_ns - self.rebuild_in_open_ns
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::OpenStats;

    /// A rebuild inside an open counts once; one after it adds to the open.
    #[test]
    fn opening_counts_rebuilds_once() {
        let mut stats = OpenStats::default();
        let before = stats.rebuild_ns;
        stats.record_materialization(Some(10), Duration::from_nanos(30));
        stats.record_open(Duration::from_nanos(50), before);
        stats.record_materialization(None, Duration::from_nanos(5));
        assert_eq!(
            (
                stats.mutable_rebuilt,
                stats.mutable_cached,
                stats.rebuild_heap_fetches
            ),
            (1, 1, 10)
        );
        assert_eq!((stats.rebuild_ns, stats.open_ns), (35, 50));
        assert_eq!(stats.opening_ns(), 55);
    }
}
