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

use super::{Point, Rows, TOP_K, VectorArgs, Workload, mix_seed, sample_components};
use std::f32::consts::TAU;

const COHORTS_PER_QUERY: usize = 4;
pub(super) const SWAP_SLOTS: usize = 2;
const SLOT_GROUPS: usize = TOP_K / SWAP_SLOTS;
const ROWS_PER_QUERY: usize = COHORTS_PER_QUERY * TOP_K;
const INNER_RADIUS: f32 = 0.25;
const OUTER_RADIUS: f32 = 0.8;
const QUERY_CLEARANCE: f32 = OUTER_RADIUS + 0.1;
const REGION_COLUMNS: usize = 4;
const REGION_ROWS: usize = 2;
pub(super) const UPDATE_REGIONS: usize = REGION_COLUMNS * REGION_ROWS;
pub(super) const UPDATE_MIN: Point = [-12.0, -11.0];
pub(super) const UPDATE_MAX: Point = [12.0, 11.0];
const QUERY_CENTERS: [Point; 10] = [
    [-7.5, -5.5],
    [6.5, -5.5],
    [-7.5, 7.5],
    [6.5, 7.5],
    [-1.5, -7.0],
    [1.0, -3.5],
    [-1.5, 6.0],
    [1.0, 9.0],
    [-8.0, 0.5],
    [7.0, 0.5],
];

pub(super) const ORACLE_CHECK_INTERVAL: usize = 64;

#[derive(Clone, Copy)]
pub(super) struct Cohorts {
    queries: usize,
    seed: u64,
}

impl Cohorts {
    pub(super) fn for_run(args: &VectorArgs) -> Self {
        let available = args.initial_rows.saturating_sub(args.batch_size) as usize;
        let queries = if matches!(args.workload, Workload::Updates) {
            (available / ROWS_PER_QUERY).min(QUERY_CENTERS.len())
        } else {
            0
        };
        Self {
            queries,
            seed: args.seed,
        }
    }

    pub(super) fn reserved_rows(self) -> usize {
        self.queries * ROWS_PER_QUERY
    }

    pub(super) fn seed(self, rows: &mut Rows) {
        for query in 0..self.queries {
            for cohort in 0..COHORTS_PER_QUERY {
                for slot in 0..TOP_K {
                    self.place(rows, query, cohort, slot, (cohort == 0).then_some(0));
                }
            }
        }
    }

    pub(super) fn swap(self, rows: &mut Rows, step: usize) -> Option<usize> {
        if self.queries == 0 {
            return None;
        }
        let query = step % self.queries;
        let old_cycle = step / self.queries;
        let cycle = old_cycle + 1;
        let first_slot = (old_cycle % SLOT_GROUPS) * SWAP_SLOTS;
        for slot in first_slot..first_slot + SWAP_SLOTS {
            self.place(rows, query, active_cohort(old_cycle, slot), slot, None);
            self.place(rows, query, active_cohort(cycle, slot), slot, Some(cycle));
        }
        Some(query + 1)
    }

    pub(super) fn truth(self, batch: usize) -> impl Iterator<Item = (Point, Vec<i64>)> {
        (0..self.queries).map(move |query| {
            let cycle = batch / self.queries + usize::from(query < batch % self.queries);
            let ids = (0..TOP_K)
                .map(|slot| row_id(query, active_cohort(cycle, slot), slot))
                .collect();
            (QUERY_CENTERS[query], ids)
        })
    }

    pub(super) fn background(self, region: usize, seed: u64, id: i64) -> Point {
        let width = (UPDATE_MAX[0] - UPDATE_MIN[0]) / REGION_COLUMNS as f32;
        let height = (UPDATE_MAX[1] - UPDATE_MIN[1]) / REGION_ROWS as f32;
        let x0 = UPDATE_MIN[0] + width * (region % REGION_COLUMNS) as f32;
        let y0 = UPDATE_MIN[1] + height * (region / REGION_COLUMNS) as f32;
        let unit = |part: u16| f32::from(part) / (f32::from(u16::MAX) + 1.0);
        let mut bits = mix_seed(seed, id as u64);
        loop {
            let [x, y] = sample_components(bits);
            let point = [x0 + width * unit(x), y0 + height * unit(y)];
            if QUERY_CENTERS[..self.queries].iter().all(|[cx, cy]| {
                (point[0] - cx).powi(2) + (point[1] - cy).powi(2) > QUERY_CLEARANCE.powi(2)
            }) {
                return point;
            }
            bits = mix_seed(bits, id as u64);
        }
    }

    fn place(
        self,
        rows: &mut Rows,
        query: usize,
        cohort: usize,
        slot: usize,
        active_cycle: Option<usize>,
    ) {
        let id = row_id(query, cohort, slot);
        let xy = if let Some(cycle) = active_cycle {
            let [x, y] = QUERY_CENTERS[query];
            let radius =
                INNER_RADIUS + (OUTER_RADIUS - INNER_RADIUS) * slot as f32 / (TOP_K - 1) as f32;
            let spokes = TOP_K * COHORTS_PER_QUERY;
            let angle = TAU * (slot * COHORTS_PER_QUERY + cycle % spokes) as f32 / spokes as f32;
            let (sin, cos) = angle.sin_cos();
            [x + radius * cos, y + radius * sin]
        } else {
            self.background((query + 2 * cohort) % UPDATE_REGIONS, self.seed, id)
        };
        rows.insert(id, xy);
    }
}

fn active_cohort(cycle: usize, slot: usize) -> usize {
    let group = slot / SWAP_SLOTS;
    (cycle / SLOT_GROUPS + usize::from(group < cycle % SLOT_GROUPS)) % COHORTS_PER_QUERY
}

fn row_id(query: usize, cohort: usize, slot: usize) -> i64 {
    ((query * COHORTS_PER_QUERY + cohort) * TOP_K + slot) as i64 + 1
}
