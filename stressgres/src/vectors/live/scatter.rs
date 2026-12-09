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

use super::{LiveFrame, LiveView, Point, paint, point_color};
use crate::vectors::cohort::{UPDATE_MAX, UPDATE_MIN};
use crate::vectors::{CLOUD_RADIUS, CLOUDS, NEW_CLOUD, Workload};
use cursive_core::Printer;
use cursive_core::style::Color;
use std::cmp::Reverse;

const DOT_MASKS: [[u8; 2]; 4] = [[0x01, 0x08], [0x02, 0x10], [0x04, 0x20], [0x40, 0x80]];
const DOT_COLUMNS: usize = DOT_MASKS[0].len();
const DOT_ROWS: usize = DOT_MASKS.len();
const BRAILLE_BASE: u32 = '⠀' as u32;
const Y_LABEL_WIDTH: usize = 5;
const FOOTER_ROWS: usize = 2;
const TARGET_DOT_SPACING: usize = 3;
const FIT_FILL: f32 = 0.9;
const AXIS: Color = Color::Rgb(104, 114, 132);
const NEUTRAL_POINT: Rgb = [112, 120, 135];
const MOVED_PRIORITY: u8 = 3;

type Rgb = [u8; 3];

pub(super) struct Scatter {
    min: Point,
    max: Point,
    center: Point,
}

impl Scatter {
    pub(super) fn new(workload: Workload) -> Self {
        let (mut min, mut max) = (UPDATE_MIN, UPDATE_MAX);
        if matches!(workload, Workload::Growth) {
            for [x, y] in CLOUDS.into_iter().chain([NEW_CLOUD]) {
                min[0] = min[0].min(x - CLOUD_RADIUS);
                min[1] = min[1].min(y - CLOUD_RADIUS);
                max[0] = max[0].max(x + CLOUD_RADIUS);
                max[1] = max[1].max(y + CLOUD_RADIUS);
            }
        }
        Self {
            min,
            max,
            center: [(min[0] + max[0]) / 2.0, (min[1] + max[1]) / 2.0],
        }
    }

    pub(super) fn draw(&self, printer: &Printer, view: &LiveView, frame: &LiveFrame) {
        let columns = printer.size.x.saturating_sub(Y_LABEL_WIDTH + 1);
        let rows = printer.size.y.saturating_sub(FOOTER_ROWS);
        if columns < 2 || rows < 2 {
            return;
        }
        let width = columns * DOT_COLUMNS;
        let height = rows * DOT_ROWS;
        let visible_selection = view
            .selected
            .as_ref()
            .filter(|id| frame.segments.iter().any(|seg| seg.id == **id));
        let show_moves =
            view.show_moves && visible_selection.is_none() && !frame.moved_ids.is_empty();

        let scale = ((width - 1) as f32 / (self.max[0] - self.min[0]))
            .min((height - 1) as f32 / (self.max[1] - self.min[1]))
            * FIT_FILL;
        let anchor_y = (self.max[1] - self.min[1]) * scale / 2.0;
        let project = |[x, y]: Point| {
            (
                ((width - 1) as f32 / 2.0 + (x - self.center[0]) * scale).round() as isize,
                (anchor_y - (y - self.center[1]) * scale).round() as isize,
            )
        };
        let (left, bottom) = project(self.min);
        let (right, top) = project(self.max);
        let (axis_x, axis_y) = project([0.0, 0.0]);
        let visible_x = left.max(0)..=right.min(width as isize - 1);
        let visible_y = top.max(0)..=bottom.min(height as isize - 1);
        let view_area = visible_x.clone().count() * visible_y.clone().count();
        let grid = printer.offset((Y_LABEL_WIDTH, 0));
        let grouped_x = |dot: isize| dot as usize / DOT_COLUMNS;
        let grouped_y = |dot: isize| dot as usize / DOT_ROWS;
        let left_col = grouped_x(*visible_x.start());
        let right_col = grouped_x(*visible_x.end());
        let top_row = grouped_y(*visible_y.start());
        let bottom_row = grouped_y(*visible_y.end());
        paint(&grid, AXIS, |p| {
            if visible_x.contains(&axis_x) {
                p.print_vline((grouped_x(axis_x), top_row), bottom_row - top_row + 1, "│");
            }
            if visible_y.contains(&axis_y) {
                p.print_hline((left_col, grouped_y(axis_y)), right_col - left_col + 1, "─");
            }
            if visible_x.contains(&axis_x) && visible_y.contains(&axis_y) {
                p.print((grouped_x(axis_x), grouped_y(axis_y)), "┼");
            }
        });

        let mut cells = vec![None::<Dot>; width * height];
        let cell_index = |(x, y): (isize, isize)| {
            (x >= 0 && x < width as isize && y >= 0 && y < height as isize)
                .then(|| y as usize * width + x as usize)
        };
        let mut in_view = 0;
        for segment in &frame.segments {
            let selected = visible_selection.is_none_or(|id| id == &segment.id);
            let displayed = if view.older {
                segment.points.len()
            } else {
                segment.live
            };
            for point in &segment.points[..displayed] {
                let Some(index) = point.xy.and_then(|xy| cell_index(project(xy))) else {
                    continue;
                };
                in_view += 1;
                let tint = rgb(point_color(view.color, segment, point));
                let (priority, tint) = match (point.live, selected) {
                    (true, true) if show_moves && frame.moved_ids.contains(&point.id) => {
                        (MOVED_PRIORITY, tint)
                    }
                    (true, true) => (2, tint),
                    (true, false) => (1, blend(tint, NEUTRAL_POINT, 0.7)),
                    (false, _) => (0, NEUTRAL_POINT),
                };
                let dot = Dot {
                    tint,
                    priority,
                    rank: point.rank,
                };
                if cells[index].is_none_or(|old| dot.order() < old.order()) {
                    cells[index] = Some(dot);
                }
            }
        }
        let mut visible: Vec<_> = cells
            .into_iter()
            .enumerate()
            .filter_map(|(index, dot)| dot.map(|dot| (index, dot)))
            .collect();
        let moved = visible
            .iter()
            .filter(|(_, dot)| dot.priority == MOVED_PRIORITY)
            .count();
        let cap = (view_area / TARGET_DOT_SPACING).max(moved);
        if visible.len() > cap {
            visible.select_nth_unstable_by_key(cap, |(index, dot)| (dot.order(), *index));
            visible.truncate(cap);
        }
        let mut glyphs = vec![None::<Glyph>; columns * rows];
        for (index, dot) in visible {
            let (x, y) = (index % width, index / width);
            let cell = y / DOT_ROWS * columns + x / DOT_COLUMNS;
            let bit = DOT_MASKS[y % DOT_ROWS][x % DOT_COLUMNS];
            match &mut glyphs[cell] {
                Some(glyph) => {
                    glyph.mask |= bit;
                    if dot.order() < glyph.dot.order() {
                        glyph.dot = dot;
                    }
                }
                slot @ None => *slot = Some(Glyph { mask: bit, dot }),
            }
        }
        let mut shown = 0;
        for (index, glyph) in glyphs.into_iter().enumerate() {
            let Some(glyph) = glyph else { continue };
            let at = (index % columns, index / columns);
            let mut buffer = [0; 4];
            let symbol = if glyph.dot.priority == MOVED_PRIORITY {
                shown += 1;
                "•"
            } else {
                shown += glyph.mask.count_ones();
                char::from_u32(BRAILLE_BASE + u32::from(glyph.mask))
                    .unwrap()
                    .encode_utf8(&mut buffer)
            };
            paint(&grid, color(glyph.dot.tint), |p| p.print(at, symbol));
        }

        let x_labels = [self.min[0], self.center[0], self.max[0]];
        for x in x_labels {
            let (column, _) = project([x, 0.0]);
            let label = format!("{x:.1}");
            printer.print(
                (
                    Y_LABEL_WIDTH + grouped_x(column).saturating_sub(label.len() / 2),
                    bottom_row + 1,
                ),
                &label,
            );
        }
        let mut last_row = None;
        for y in [self.max[1], self.center[1], self.min[1]] {
            let (_, row) = project([0.0, y]);
            let row = grouped_y(row);
            if last_row != Some(row) {
                let label = format!("{y:.1}");
                printer.print(
                    (
                        (Y_LABEL_WIDTH + left_col).saturating_sub(label.len() + 1),
                        row,
                    ),
                    &label,
                );
                last_row = Some(row);
            }
        }
        let footer_y = printer.size.y - 1;
        let count = format!("{shown}/{in_view} dots");
        printer.print((0, footer_y), &count);
        if moved > 0 {
            printer.print((count.len(), footer_y), " · large dots moved");
        }
    }
}

#[derive(Clone, Copy)]
struct Glyph {
    mask: u8,
    dot: Dot,
}

#[derive(Clone, Copy)]
struct Dot {
    tint: Rgb,
    priority: u8,
    rank: u64,
}

impl Dot {
    fn order(self) -> (Reverse<u8>, u64) {
        (Reverse(self.priority), self.rank)
    }
}

fn rgb(color: Color) -> Rgb {
    match color {
        Color::Rgb(red, green, blue) => [red, green, blue],
        _ => NEUTRAL_POINT,
    }
}

fn color([red, green, blue]: Rgb) -> Color {
    Color::Rgb(red, green, blue)
}

fn blend(a: Rgb, b: Rgb, weight: f32) -> Rgb {
    std::array::from_fn(|i| {
        (f32::from(a[i]) * (1.0 - weight) + f32::from(b[i]) * weight).round() as u8
    })
}
