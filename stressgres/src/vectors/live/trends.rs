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

use super::{PANEL_GAP, paint, tile};
use crate::vectors::{Frame, Latency, latency_percentiles, mean_recall};
use cursive_core::Printer;
use cursive_core::style::Color;

const RECALL: Color = Color::Rgb(28, 151, 107);
const P50: Color = Color::Rgb(47, 130, 232);
const P90: Color = Color::Rgb(193, 109, 41);
const UPDATE_QPS: Color = Color::Rgb(145, 80, 205);
const GUIDE: Color = Color::Rgb(104, 114, 132);
const CHART_COUNT: usize = 3;
const CHART_MIN_ROWS: usize = 3;
const TIME_AXIS_ROWS: usize = 1;
const CHART_ROWS: usize = CHART_COUNT * CHART_MIN_ROWS + TIME_AXIS_ROWS;
pub(super) const MIN_HEIGHT: usize = CHART_ROWS + 2;
pub(super) const MIN_WIDTH: usize = 34;
const MIN_AXIS_LABEL_WIDTH: usize = 4;

pub(super) struct Sample {
    elapsed_ms: u128,
    recall: Option<f64>,
    latency: Option<Latency>,
    write_qps: Option<f64>,
    probe_count: usize,
}

impl From<&Frame> for Sample {
    fn from(frame: &Frame) -> Self {
        Self {
            elapsed_ms: frame.elapsed_ms,
            recall: mean_recall(&frame.probes),
            latency: latency_percentiles(&frame.probes),
            write_qps: frame.write_qps,
            probe_count: frame.probes.len(),
        }
    }
}

pub(super) struct History {
    samples: Vec<Sample>,
    latency_scale: f64,
    qps_scale: f64,
}

impl Default for History {
    fn default() -> Self {
        Self {
            samples: Vec::new(),
            latency_scale: 0.1,
            qps_scale: 1.0,
        }
    }
}

impl History {
    pub(super) fn push(&mut self, sample: Sample) {
        if let Some(latency) = sample.latency
            && latency.p90_ms > self.latency_scale
        {
            self.latency_scale = next_scale(latency.p90_ms);
        }
        if let Some(qps) = sample.write_qps
            && qps > self.qps_scale
        {
            self.qps_scale = next_scale(qps);
        }
        self.samples.push(sample);
    }

    pub(super) fn draw(&self, printer: &Printer, frames_back: usize, write_label: &str) {
        let Some(selected) = self.samples.len().checked_sub(frames_back + 1) else {
            return;
        };
        let focus = &self.samples[selected];
        let panel = tile(printer, "Trends");
        let separators = (CHART_COUNT - 1) * PANEL_GAP;
        let gap = if panel.size.y >= CHART_ROWS + separators {
            PANEL_GAP
        } else {
            0
        };
        let space = panel
            .size
            .y
            .saturating_sub(gap * (CHART_COUNT - 1) + TIME_AXIS_ROWS);
        let height = space / CHART_COUNT;
        let stride = height + gap;
        let recall = panel.cropped((panel.size.x, height));
        let latency = panel.offset((0, stride)).cropped((panel.size.x, height));
        let qps = panel
            .offset((0, 2 * stride))
            .cropped((panel.size.x, space - 2 * height));

        let percent = focus
            .recall
            .map_or_else(|| "—".into(), |value| format!("{:.0}%", value * 100.0));
        recall.print(
            (0, 0),
            &format!("Recall@10  {percent} · {} queries", focus.probe_count),
        );
        let latency_title = "Latency (ms)";
        latency.print((0, 0), latency_title);
        let precision = if latency.size.x < MIN_WIDTH { 1 } else { 2 };
        let p50_label = format!(
            "p50 {}",
            read_value(focus.latency.map(|value| value.p50_ms), precision)
        );
        let p90_label = format!(
            "p90 {}",
            read_value(focus.latency.map(|value| value.p90_ms), precision)
        );
        let p50_x = latency_title.len() + 1;
        paint(&latency, P50, |p| p.print((p50_x, 0), &p50_label));
        paint(&latency, P90, |p| {
            p.print((p50_x + p50_label.chars().count() + 1, 0), &p90_label)
        });
        let rate = read_value(focus.write_qps, 1);
        qps.print((0, 0), &format!("{write_label}  {rate}"));

        let recall_series = Series {
            color: RECALL,
            value: |sample| sample.recall,
            bridge_missing: false,
        };
        let p50 = Series {
            color: P50,
            value: |sample| sample.latency.map(|latency| latency.p50_ms),
            bridge_missing: false,
        };
        let p90 = Series {
            color: P90,
            value: |sample| sample.latency.map(|latency| latency.p90_ms),
            bridge_missing: false,
        };
        let write_series = Series {
            color: UPDATE_QPS,
            value: |sample| sample.write_qps,
            bridge_missing: true,
        };
        let latency_limit = self.latency_scale.to_string();
        let qps_limit = self.qps_scale.to_string();
        let axis = latency_limit
            .len()
            .max(qps_limit.len())
            .max(MIN_AXIS_LABEL_WIDTH);
        for (section, maximum, ceiling, series) in [
            (&recall, 1.0, "100%", [recall_series].as_slice()),
            (
                &latency,
                self.latency_scale,
                latency_limit.as_str(),
                [p50, p90].as_slice(),
            ),
            (
                &qps,
                self.qps_scale,
                qps_limit.as_str(),
                [write_series].as_slice(),
            ),
        ] {
            self.chart(
                &section.offset((0, 1)),
                selected,
                axis,
                maximum,
                ceiling,
                series,
            );
        }
        self.time_axis(&panel.offset((axis + 1, panel.size.y - TIME_AXIS_ROWS)));
    }

    fn chart(
        &self,
        printer: &Printer,
        selected: usize,
        axis: usize,
        maximum: f64,
        ceiling: &str,
        series: &[Series],
    ) {
        let plot = printer.offset((axis + 1, 0));
        let (width, height) = (plot.size.x, plot.size.y);
        if width < 2 || height < 2 {
            return;
        }
        paint(printer, GUIDE, |p| {
            p.print((axis - ceiling.len(), 0), ceiling);
            p.print((axis - 1, height - 1), "0");
            p.print_vline((axis, 0), height, "│");
            p.print((axis, 0), "┌");
            p.print((axis, height - 1), "└");
        });
        paint(&plot, GUIDE, |p| {
            p.print_hline((0, 0), width, "─");
            p.print_hline((0, height - 1), width, "─");
            if selected + 1 < self.samples.len() {
                p.print_vline((column(&self.samples, selected, width), 0), height, "┊");
            }
        });
        for line in series {
            let mut trace = Trace::new(width, height);
            let mut previous = None;
            for (index, sample) in self.samples.iter().enumerate() {
                let Some(value) = (line.value)(sample) else {
                    if !line.bridge_missing {
                        previous = None;
                    }
                    continue;
                };
                let x = column(&self.samples, index, width);
                let y = ((1.0 - (value / maximum).clamp(0.0, 1.0)) * (height - 1) as f64).round()
                    as usize;
                trace.add((x, y), SAMPLE);
                if let Some(start) = previous {
                    trace.join(start, (x, y));
                }
                previous = Some((x, y));
            }
            paint(&plot, line.color, |p| {
                for (index, &connections) in trace.cells.iter().enumerate() {
                    if connections != 0 {
                        p.print((index % width, index / width), glyph(connections));
                    }
                }
            });
        }
    }

    fn time_axis(&self, printer: &Printer) {
        let seconds = |sample: &Sample| format!("{:.1}s", sample.elapsed_ms as f64 / 1_000.0);
        let start = seconds(&self.samples[0]);
        let end = seconds(self.samples.last().unwrap());
        printer.print((0, 0), &start);
        if printer.size.x >= start.len() + end.len() + 2 {
            printer.print((printer.size.x - end.len(), 0), &end);
        }
    }
}

struct Series {
    color: Color,
    value: fn(&Sample) -> Option<f64>,
    bridge_missing: bool,
}

const LEFT: u8 = 1;
const RIGHT: u8 = 2;
const UP: u8 = 4;
const DOWN: u8 = 8;
const SAMPLE: u8 = 16;
const TRACE_GLYPHS: [&str; 16] = [
    "─", "─", "─", "─", "│", "╯", "╰", "┴", "│", "╮", "╭", "┬", "│", "┤", "├", "┼",
];

struct Trace {
    width: usize,
    cells: Vec<u8>,
}

impl Trace {
    fn new(width: usize, height: usize) -> Self {
        Self {
            width,
            cells: vec![0; width * height],
        }
    }

    fn add(&mut self, (x, y): (usize, usize), connection: u8) {
        self.cells[y * self.width + x] |= connection;
    }

    fn join(&mut self, (x0, y0): (usize, usize), (x1, y1): (usize, usize)) {
        if x0 == x1 {
            self.vertical(x0, y0, y1);
            return;
        }
        let mut last_y = y0;
        for x in x0 + 1..=x1 {
            let fraction = (x - x0) as f64 / (x1 - x0) as f64;
            let y = (y0 as f64 * (1.0 - fraction) + y1 as f64 * fraction).round() as usize;
            self.add((x - 1, last_y), RIGHT);
            self.add((x, last_y), LEFT);
            self.vertical(x, last_y, y);
            last_y = y;
        }
    }

    fn vertical(&mut self, x: usize, a: usize, b: usize) {
        for y in a.min(b)..a.max(b) {
            self.add((x, y), DOWN);
            self.add((x, y + 1), UP);
        }
    }
}

fn glyph(connections: u8) -> &'static str {
    TRACE_GLYPHS[usize::from(connections & !SAMPLE)]
}

fn column(frames: &[Sample], index: usize, width: usize) -> usize {
    let first = frames[0].elapsed_ms;
    let last = frames[frames.len() - 1].elapsed_ms;
    if last == first {
        return (width - 1) * index / frames.len().saturating_sub(1).max(1);
    }
    let elapsed = frames[index].elapsed_ms - first;
    ((elapsed as f64 / (last - first) as f64) * (width - 1) as f64).round() as usize
}

fn next_scale(max: f64) -> f64 {
    let magnitude = 10.0_f64.powf(max.log10().floor());
    [1.0, 2.0, 5.0, 10.0]
        .into_iter()
        .map(|unit| unit * magnitude)
        .find(|&step| step >= max)
        .unwrap_or(max)
}

fn read_value(value: Option<f64>, precision: usize) -> String {
    value.map_or_else(|| "—".into(), |value| format!("{value:.precision$}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trend_keeps_early_samples_and_never_reduces_scales() {
        let mut history = History::default();
        for sequence in 0..130 {
            let p90_ms = if sequence == 4 { 125.0 } else { 1.0 };
            history.push(Sample {
                elapsed_ms: sequence * 200,
                recall: Some(1.0),
                latency: Some(Latency {
                    p50_ms: 0.5,
                    p90_ms,
                }),
                write_qps: Some(if sequence == 4 { 230.0 } else { 1.0 }),
                probe_count: 10,
            });
        }
        assert_eq!(history.samples.len(), 130);
        assert_eq!(history.samples[0].elapsed_ms, 0);
        assert_eq!(history.latency_scale, 200.0);
        assert_eq!(history.qps_scale, 500.0);
        assert_eq!(column(&history.samples, 0, 40), 0);
        assert_eq!(column(&history.samples, 129, 40), 39);
    }

    #[test]
    fn trend_joins_horizontal_and_vertical_segments() {
        let mut trace = Trace::new(4, 3);
        trace.join((0, 0), (3, 2));
        assert_eq!(&trace.cells[0..4], &[RIGHT, LEFT | DOWN, 0, 0]);
        assert_eq!(
            &trace.cells[4..8],
            &[0, UP | RIGHT, LEFT | RIGHT, LEFT | DOWN]
        );
        assert_eq!(trace.cells[11], UP);
    }
}
