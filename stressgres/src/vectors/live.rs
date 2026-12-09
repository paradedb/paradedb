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

mod scatter;
mod trends;

use super::{Frame, Metrics, Observer, Point, Segment, VectorArgs, Workload, execute, mix_seed};
use anyhow::{Result, anyhow, ensure};
use cursive_core::event::{Event, Key};
use cursive_core::style::{Color, ColorStyle, Effect, PaletteColor};
use cursive_core::traits::{Nameable, Resizable};
use cursive_core::view::View;
use cursive_core::{CbSink, Printer, Vec2};
use human_bytes::human_bytes;
use std::collections::HashSet;
use std::collections::hash_map::DefaultHasher;
use std::f32::consts::TAU;
use std::hash::{Hash, Hasher};
use std::io::{self, IsTerminal};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::thread;
use std::time::{Duration, Instant};

const VIEW: &str = "vector-workload";
const MIN_WIDTH: usize = 58;
const MIN_HEIGHT: usize = 21;
const LIVE_HISTORY_LIMIT: usize = 64;
const LIVE_SNAPSHOT_INTERVAL: Duration = Duration::from_millis(200);
const CARD_MIN_WIDTH: usize = 26;
const CARD_HEIGHT: usize = 4;
const COMPACT_CARD_HEIGHT: usize = 3;
const COMPACT_DIAGRAM_ROWS: usize = 10;
const PANEL_GAP: usize = 1;
const MIN_LAYOUT_HEIGHT: usize = 9;
const MIN_SIDE_TILE_WIDTH: usize = CARD_MIN_WIDTH + 6;
const HEADER_ROWS: usize = 3;
const FOOTER_ROWS: usize = 3;
const MERGE_SIZE_ADJUSTMENT: f64 = 1.33;
const POSITION_WHEEL: [[u8; 3]; 8] = [
    [125, 157, 18],
    [23, 161, 77],
    [28, 157, 178],
    [56, 133, 255],
    [177, 112, 255],
    [255, 68, 78],
    [210, 111, 40],
    [186, 139, 18],
];
const WHEEL_LEGEND_STEPS: usize = 24;
const PALETTE: [Color; 8] = [
    Color::Rgb(143, 195, 255),
    Color::Rgb(255, 194, 120),
    Color::Rgb(183, 164, 251),
    Color::Rgb(142, 225, 188),
    Color::Rgb(255, 159, 178),
    Color::Rgb(138, 225, 232),
    Color::Rgb(232, 221, 136),
    Color::Rgb(231, 156, 240),
];
const MUTED: Color = Color::Rgb(109, 118, 134);
const ACCENT: Color = Color::Rgb(24, 148, 119);
const WARNING: Color = Color::Rgb(199, 101, 54);

pub(super) fn run(args: &VectorArgs) -> Result<()> {
    ensure!(
        io::stdin().is_terminal() && io::stdout().is_terminal(),
        "--tui requires an interactive terminal"
    );
    let mut ui = cursive::default();
    let mut theme = ui.current_theme().clone();
    for color in [
        PaletteColor::Background,
        PaletteColor::View,
        PaletteColor::Primary,
        PaletteColor::Secondary,
    ] {
        theme.palette[color] = Color::TerminalDefault;
    }
    ui.set_theme(theme);

    let (commands, receiver) = channel();
    let sink = ui.cb_sink().clone();
    ui.add_fullscreen_layer(
        LiveView {
            paused: args.paused,
            commands: commands.clone(),
            frames: Vec::new(),
            trends: trends::History::default(),
            status: RunStatus::Building,
            history: None,
            selected: None,
            color: ColorMode::Position,
            older: false,
            show_moves: true,
            limits: Vec::new(),
            probe_budget: None,
            scatter: scatter::Scatter::new(args.workload),
            expanded_trends: false,
            write_label: match args.workload {
                Workload::Updates => "Update QPS",
                Workload::Growth => "Insert QPS",
            },
        }
        .with_name(VIEW)
        .full_screen(),
    );

    for (key, action) in [
        (Event::Char(' '), Action::TogglePause),
        (Event::Char('n'), Action::Step),
        (Event::Key(Key::Left), Action::Earlier),
        (Event::Key(Key::Right), Action::Later),
        (Event::Key(Key::Up), Action::PreviousSegment),
        (Event::Key(Key::Down), Action::NextSegment),
        (Event::Char('a'), Action::AllSegments),
        (Event::Char('c'), Action::CycleColor),
        (Event::Char('o'), Action::Older),
        (Event::Char('m'), Action::ToggleMoves),
        (Event::Char('t'), Action::ToggleTrends),
    ] {
        ui.add_global_callback(key, move |ui| {
            ui.call_on_name(VIEW, |view: &mut LiveView| view.action(action));
        });
    }
    ui.add_global_callback('q', |ui| ui.quit());
    ui.add_global_callback(Event::CtrlChar('c'), |ui| ui.quit());

    thread::scope(|scope| {
        let worker = scope.spawn(move || {
            let mut observer = LiveObserver {
                paused: args.paused,
                paused_duration: Duration::ZERO,
                interval: Duration::from_millis(args.interval_ms),
                receiver,
                sink,
                last_frame: Instant::now(),
            };
            let outcome = execute(args, &mut observer);
            let status = match &outcome {
                Ok(()) => RunStatus::Complete,
                Err(error) => RunStatus::Failed(format!("{error:#}")),
            };
            observer.update(move |view| view.status = status);
            outcome
        });
        let terminal = ui
            .try_run()
            .map_err(|error| anyhow!("open the terminal UI: {error}"));
        let _ = commands.send(Command::Quit);
        let workload = worker
            .join()
            .map_err(|_| anyhow!("vector workload worker panicked"))?;
        terminal.and(workload)
    })
}

enum Command {
    Pause(bool),
    Step,
    Quit,
}

struct LiveObserver {
    paused: bool,
    paused_duration: Duration,
    interval: Duration,
    receiver: Receiver<Command>,
    sink: CbSink,
    last_frame: Instant,
}

impl LiveObserver {
    fn update(&self, action: impl FnOnce(&mut LiveView) + Send + 'static) {
        let _ = self.sink.send(Box::new(move |ui| {
            ui.call_on_name(VIEW, action);
        }));
    }
}

impl Observer for LiveObserver {
    fn layout(&mut self, limits: Vec<i64>, probe_budget: i32) {
        self.update(move |view| {
            view.limits = limits;
            view.probe_budget = Some(probe_budget);
        });
    }

    fn capture(&self) -> bool {
        self.paused || self.last_frame.elapsed() >= LIVE_SNAPSHOT_INTERVAL
    }

    fn paused_duration(&self) -> Duration {
        self.paused_duration
    }

    fn frame(&mut self, frame: &Frame) {
        self.last_frame = Instant::now();
        let sample = trends::Sample::from(frame);
        let frame = LiveFrame::from(frame);
        self.update(move |view| {
            view.trends.push(sample);
            view.frames.push(frame);
            if view.frames.len() > LIVE_HISTORY_LIMIT {
                view.frames.remove(0);
                view.history = view.history.map(|index| index.saturating_sub(1));
            }
            view.status = RunStatus::Waiting;
        });
    }

    fn advance(&mut self, delay: Duration) -> bool {
        let mut stepping = false;
        let started = Instant::now();
        loop {
            let command = if self.paused && !stepping {
                let paused_at = Instant::now();
                let command = self.receiver.recv().ok();
                self.paused_duration += paused_at.elapsed();
                command
            } else {
                let wait = if stepping {
                    delay
                } else {
                    delay.max(self.interval)
                };
                match self
                    .receiver
                    .recv_timeout(wait.saturating_sub(started.elapsed()))
                {
                    Ok(command) => Some(command),
                    Err(RecvTimeoutError::Timeout) => break,
                    Err(RecvTimeoutError::Disconnected) => None,
                }
            };
            match command {
                Some(Command::Pause(paused)) => {
                    self.paused = paused;
                    stepping = false;
                }
                Some(Command::Step) => {
                    self.paused = true;
                    stepping = true;
                }
                Some(Command::Quit) | None => return false,
            }
        }
        if self.paused || !self.interval.is_zero() {
            self.update(|view| view.status = RunStatus::Working);
        }
        true
    }
}

#[derive(Clone, Copy)]
enum Action {
    TogglePause,
    Step,
    Earlier,
    Later,
    PreviousSegment,
    NextSegment,
    AllSegments,
    CycleColor,
    Older,
    ToggleMoves,
    ToggleTrends,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ColorMode {
    Position,
    Partition,
    Segment,
    Ivf,
}

impl ColorMode {
    fn next(self) -> Self {
        match self {
            Self::Position => Self::Partition,
            Self::Partition => Self::Segment,
            Self::Segment => Self::Ivf,
            Self::Ivf => Self::Position,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Position => "Position wheel",
            Self::Partition => "Partition",
            Self::Segment => "Segment",
            Self::Ivf => "IVF cell within segment",
        }
    }
}

enum RunStatus {
    Building,
    Waiting,
    Working,
    Complete,
    Failed(String),
}

struct LiveFrame {
    batch: usize,
    phase: &'static str,
    label: String,
    segments: Vec<LiveSegment>,
    metrics: Metrics,
    moved_ids: HashSet<i64>,
    issue_count: usize,
    first_issue: Option<String>,
}

impl From<&Frame> for LiveFrame {
    fn from(frame: &Frame) -> Self {
        Self {
            batch: frame.batch,
            phase: frame.phase,
            label: frame.label.clone(),
            segments: frame.segments.iter().map(LiveSegment::from).collect(),
            metrics: frame.metrics.clone(),
            moved_ids: frame.moved_ids.iter().copied().collect(),
            issue_count: frame.issues.len(),
            first_issue: frame.issues.first().cloned(),
        }
    }
}

struct LiveSegment {
    id: String,
    mutable: bool,
    bytes: Option<u64>,
    centroid: Option<Point>,
    format: Option<String>,
    older_omitted: usize,
    live: usize,
    points: Vec<LivePoint>,
}

impl From<&Segment> for LiveSegment {
    fn from(segment: &Segment) -> Self {
        let mut points: Vec<_> = segment
            .points
            .iter()
            .map(|point| {
                let turn = point.xy.map(wheel_turn);
                let visual = LivePoint {
                    id: point.id,
                    rank: mix_seed(0, point.id as u64),
                    xy: point.xy,
                    live: point.live,
                    position: turn.map_or(MUTED, wheel_color),
                    cell: point.cells.first().copied(),
                };
                (
                    (!point.live, turn.unwrap_or_default().to_bits(), point.id),
                    visual,
                )
            })
            .collect();
        points.sort_unstable_by_key(|(order, _)| *order);
        Self {
            id: segment.id.clone(),
            mutable: segment.mutable,
            bytes: segment.bytes,
            centroid: segment.centroid,
            format: segment.format.clone(),
            older_omitted: segment.awaiting_cleanup_omitted + segment.index_deleted_omitted,
            live: points.iter().take_while(|(_, point)| point.live).count(),
            points: points.into_iter().map(|(_, point)| point).collect(),
        }
    }
}

struct LivePoint {
    id: i64,
    rank: u64,
    xy: Option<Point>,
    live: bool,
    position: Color,
    cell: Option<usize>,
}

struct LiveView {
    paused: bool,
    commands: Sender<Command>,
    frames: Vec<LiveFrame>,
    trends: trends::History,
    status: RunStatus,
    history: Option<usize>,
    selected: Option<String>,
    color: ColorMode,
    older: bool,
    show_moves: bool,
    limits: Vec<i64>,
    probe_budget: Option<i32>,
    scatter: scatter::Scatter,
    expanded_trends: bool,
    write_label: &'static str,
}

impl LiveView {
    fn action(&mut self, action: Action) {
        match action {
            Action::TogglePause => {
                self.paused = !self.paused;
                let _ = self.commands.send(Command::Pause(self.paused));
            }
            Action::Step => {
                self.paused = true;
                self.history = None;
                let _ = self.commands.send(Command::Step);
            }
            Action::Earlier => {
                if self.frames.len() > 1 {
                    self.history = Some(self.frame_index().saturating_sub(1));
                }
            }
            Action::Later => {
                self.history = self
                    .history
                    .filter(|&index| index + 1 < self.frames.len() - 1)
                    .map(|index| index + 1);
            }
            Action::NextSegment => self.select_segment(1),
            Action::PreviousSegment => self.select_segment(-1),
            Action::AllSegments => self.selected = None,
            Action::CycleColor => self.color = self.color.next(),
            Action::Older => self.older = !self.older,
            Action::ToggleMoves => self.show_moves = !self.show_moves,
            Action::ToggleTrends => self.expanded_trends = !self.expanded_trends,
        }
    }

    fn frame_index(&self) -> usize {
        self.history
            .unwrap_or_else(|| self.frames.len().saturating_sub(1))
    }

    fn select_segment(&mut self, delta: isize) {
        let Some(frame) = self.frames.get(self.frame_index()) else {
            return;
        };
        let segments: Vec<_> = self
            .lanes(frame)
            .into_iter()
            .flat_map(|lane| lane.segments)
            .collect();
        let current = segments
            .iter()
            .position(|segment| self.selected.as_ref() == Some(&segment.id));
        let index = current.map_or(0, |index| index.saturating_add_signed(delta));
        if let Some(segment) = segments.get(index) {
            self.selected = Some(segment.id.clone());
        }
    }

    fn lanes<'a>(&self, frame: &'a LiveFrame) -> Vec<Lane<'a>> {
        let mut lanes = vec![Lane::new(match self.limits.last() {
            Some(limit) => format!("Above {}", human_bytes(*limit as f64)),
            None => "Immutable".into(),
        })];
        lanes.extend(
            self.limits
                .iter()
                .rev()
                .map(|limit| Lane::new(format!("Up to {}", human_bytes(*limit as f64)))),
        );
        let mutable = lanes.len();
        lanes.push(Lane::new("Mutable".into()));
        let unpartitioned = lanes.len();
        lanes.push(Lane::new("Unpartitioned".into()));

        for segment in &frame.segments {
            let lane = if segment.centroid.is_none() {
                unpartitioned
            } else if segment.mutable {
                mutable
            } else {
                let bytes = segment.bytes.unwrap_or_default();
                let adjusted = (bytes as f64 * MERGE_SIZE_ADJUSTMENT).round() as i64;
                self.limits.len() - self.limits.partition_point(|limit| *limit < adjusted)
            };
            lanes[lane].segments.push(segment);
        }
        if lanes[mutable].segments.is_empty() {
            lanes.remove(mutable);
        }
        lanes
    }

    fn draw_layout(&self, printer: &Printer, frame: &LiveFrame) {
        let split = (printer.size.x - PANEL_GAP) / 2;
        self.draw_diagram(
            &tile(&printer.cropped((split, printer.size.y)), "Segments"),
            frame,
        );
        self.scatter.draw(
            &tile(&printer.offset((split + PANEL_GAP, 0)), "Vector space"),
            self,
            frame,
        );
    }

    fn draw_diagram(&self, printer: &Printer, frame: &LiveFrame) {
        let columns = (printer.size.x / (CARD_MIN_WIDTH + 1)).max(1);
        let card_width = printer.size.x / columns - 1;
        let lanes = self.lanes(frame);
        let normal_rows = lanes.len()
            + lanes
                .iter()
                .map(|lane| lane.segments.len().div_ceil(columns) * CARD_HEIGHT)
                .sum::<usize>();
        let compact = printer.size.y < COMPACT_DIAGRAM_ROWS || normal_rows > printer.size.y;
        let card_height = if columns == 1 || compact {
            COMPACT_CARD_HEIGHT
        } else {
            CARD_HEIGHT
        };
        let mut rows = Vec::new();
        let mut selected_row = None;
        for lane in lanes {
            if compact && lane.segments.is_empty() {
                continue;
            }
            rows.push(DiagramRow::Heading(lane.label, lane.segments.len()));
            for group in lane.segments.chunks(columns) {
                if group
                    .iter()
                    .any(|seg| self.selected.as_ref() == Some(&seg.id))
                {
                    selected_row = Some(rows.len());
                }
                rows.push(DiagramRow::Cards(group.to_vec()));
            }
        }
        let height = |row: &DiagramRow| match row {
            DiagramRow::Heading(..) => 1,
            DiagramRow::Cards(_) => card_height,
        };
        let offset = selected_row.map_or(0, |selected| {
            let mut used = card_height;
            let mut start = selected;
            while start > 0 && used + height(&rows[start - 1]) <= printer.size.y {
                start -= 1;
                used += height(&rows[start]);
            }
            start
        });
        let mut y = 0;
        for row in rows.iter().skip(offset) {
            if y + height(row) > printer.size.y {
                break;
            }
            match row {
                DiagramRow::Heading(label, count) => printer.with_effect(Effect::Bold, |p| {
                    let unit = if *count == 1 { "segment" } else { "segments" };
                    p.print((1, y), &format!(" {label}  ·  {count} {unit} "));
                }),
                DiagramRow::Cards(segments) => {
                    for (column, segment) in segments.iter().enumerate() {
                        let card = printer
                            .offset((column * (card_width + 1), y))
                            .cropped((card_width, card_height));
                        self.draw_segment(
                            &card,
                            segment,
                            frame.metrics.added_segments.contains(&segment.id),
                        );
                    }
                }
            }
            y += height(row);
        }
    }

    fn draw_segment(&self, printer: &Printer, segment: &LiveSegment, added: bool) {
        let selected = self.selected.as_ref() == Some(&segment.id);
        let width = printer.size.x;
        let bottom = printer.size.y - 1;
        let border = if selected || added { ACCENT } else { MUTED };
        let live = segment.live;
        let kind = if segment.mutable {
            "mut"
        } else {
            segment.format.as_deref().unwrap_or("imm")
        };
        let prefix = if selected { ">" } else { " " };
        draw_border(printer, border);
        paint(printer, border, |p| {
            p.print(
                (1, 0),
                &format!("{prefix}{} {kind} · {live} ", &segment.id[..8]),
            );
        });

        let visible = if self.older {
            segment.points.len()
        } else {
            live
        };
        let points = &segment.points[..visible];
        let stride = width - 4;
        let cell_count = stride * (bottom - 1);
        let density = points.len().div_ceil(cell_count).max(1);
        for (index, group) in points.chunks(density).enumerate() {
            let point = &group[group.len() / 2];
            let color = if point.live {
                point_color(self.color, segment, point)
            } else {
                MUTED
            };
            paint(printer, color, |p| {
                p.print((2 + index % stride, 1 + index / stride), "●")
            });
        }
        let mut details = segment
            .bytes
            .map_or_else(|| "memory".to_owned(), |bytes| human_bytes(bytes as f64));
        let hidden = if self.older { segment.older_omitted } else { 0 };
        if density > 1 {
            details.push_str(&format!(" · ~{density}/dot"));
        }
        if hidden > 0 {
            let more = format!(" · +{hidden}");
            if details.len() + more.len() <= width - 4 {
                details.push_str(&more);
            }
        }
        printer.print((2, bottom), &format!(" {details} "));
    }
}

fn draw_border(printer: &Printer, color: Color) {
    let size = printer.size;
    paint(printer, color, |p| {
        p.print_hline((1, 0), size.x - 2, "─");
        p.print_hline((1, size.y - 1), size.x - 2, "─");
        p.print_vline((0, 1), size.y - 2, "│");
        p.print_vline((size.x - 1, 1), size.y - 2, "│");
        p.print((0, 0), "╭");
        p.print((size.x - 1, 0), "╮");
        p.print((0, size.y - 1), "╰");
        p.print((size.x - 1, size.y - 1), "╯");
    });
}

fn tile<'a, 'b>(printer: &Printer<'a, 'b>, title: &str) -> Printer<'a, 'b> {
    let size = printer.size;
    if size.x >= 2 && size.y >= 2 {
        draw_border(printer, MUTED);
        printer.with_effect(Effect::Bold, |p| {
            let caption = p.cropped((size.x - 2, 1));
            caption.print((1, 0), &format!(" {title} "));
        });
    }
    printer
        .offset((2, 1))
        .cropped((size.x.saturating_sub(4), size.y.saturating_sub(2)))
}

fn surface(printer: &Printer, foreground: Color, background: Color, draw: impl FnOnce(&Printer)) {
    printer.with_color(ColorStyle::new(foreground, background), draw);
}

struct Lane<'a> {
    label: String,
    segments: Vec<&'a LiveSegment>,
}

impl Lane<'_> {
    fn new(label: String) -> Self {
        Self {
            label,
            segments: Vec::new(),
        }
    }
}

enum DiagramRow<'a> {
    Heading(String, usize),
    Cards(Vec<&'a LiveSegment>),
}

fn wheel_turn([x, y]: Point) -> f32 {
    (y.atan2(x) / TAU).rem_euclid(1.0)
}

fn wheel_color(turn: f32) -> Color {
    let steps = POSITION_WHEEL.len();
    let position = turn * steps as f32;
    let start = position.floor() as usize;
    let left = POSITION_WHEEL[start % steps];
    let right = POSITION_WHEEL[(start + 1) % steps];
    let fraction = position.fract();
    let channel = |axis: usize| {
        (f32::from(left[axis]) * (1.0 - fraction) + f32::from(right[axis]) * fraction).round() as u8
    };
    Color::Rgb(channel(0), channel(1), channel(2))
}

impl View for LiveView {
    fn draw(&self, printer: &Printer) {
        let size = printer.size;
        if size.x < MIN_WIDTH || size.y < MIN_HEIGHT {
            printer.print(
                (0, 0),
                "Enlarge terminal to see the live vector layout. q quits.",
            );
            return;
        }
        let printer = tile(printer, "Stressgres · Vector maintenance");
        let size = printer.size;
        let status = match &self.status {
            RunStatus::Building => "Building the initial index…",
            RunStatus::Waiting if self.paused => "Paused",
            RunStatus::Waiting => "Running",
            RunStatus::Working => "Capturing next checkpoint…",
            RunStatus::Complete => "Complete",
            RunStatus::Failed(error) => error,
        };
        let status_color = if matches!(self.status, RunStatus::Failed(_)) {
            WARNING
        } else {
            ACCENT
        };
        paint(&printer, status_color, |p| {
            p.with_effect(Effect::Bold, |p| p.print((0, 0), status))
        });

        if let Some(frame) = self.frames.get(self.frame_index()) {
            let m = &frame.metrics;
            let i = self.frame_index() + 1;
            let mode = if self.history.is_some() {
                " · History"
            } else {
                ""
            };
            printer.print(
                (status.chars().count() + 3, 0),
                &format!(
                    "{i}/{}  Batch {} · {} · {}{mode}",
                    self.frames.len(),
                    frame.batch,
                    frame.phase,
                    frame.label
                ),
            );
            printer.print(
                (0, 1),
                &format!(
                    "Live {}   Unpartitioned {}   Older {}",
                    m.live,
                    m.unpartitioned,
                    m.awaiting_cleanup + m.index_deleted,
                ),
            );
            if let Some(issue) = &frame.first_issue {
                paint(&printer, WARNING, |p| {
                    p.print(
                        (0, 2),
                        &format!("{} checks failed · {issue}", frame.issue_count),
                    );
                });
            } else {
                printer.print(
                    (0, 2),
                    &format!(
                        "+{} / −{} segments   {} relocated   Probe budget {}",
                        m.added_segments.len(),
                        m.retired_segments.len(),
                        m.relocated,
                        self.probe_budget.unwrap_or_default(),
                    ),
                );
            }

            let area = printer
                .offset((0, HEADER_ROWS))
                .cropped((size.x, size.y - HEADER_ROWS - FOOTER_ROWS));
            let trend_offset = self.frames.len() - 1 - self.frame_index();
            let trends_width = (area.size.x / 3).max(trends::MIN_WIDTH);
            let layout_width = area.size.x.saturating_sub(trends_width + PANEL_GAP);
            if self.expanded_trends {
                self.trends.draw(&area, trend_offset, self.write_label);
            } else if layout_width >= 2 * MIN_SIDE_TILE_WIDTH + PANEL_GAP {
                self.draw_layout(&area.cropped((layout_width, area.size.y)), frame);
                self.trends.draw(
                    &area.offset((layout_width + PANEL_GAP, 0)),
                    trend_offset,
                    self.write_label,
                );
            } else if area.size.y >= MIN_LAYOUT_HEIGHT + trends::MIN_HEIGHT + PANEL_GAP {
                let trend_height = (area.size.y / 2).max(trends::MIN_HEIGHT);
                let layout_height = area.size.y - trend_height - PANEL_GAP;
                self.draw_layout(&area.cropped((area.size.x, layout_height)), frame);
                self.trends.draw(
                    &area.offset((0, layout_height + PANEL_GAP)),
                    trend_offset,
                    self.write_label,
                );
            } else {
                self.draw_layout(&area, frame);
            }
        }
        let y = size.y - FOOTER_ROWS;
        if self.expanded_trends {
            printer.print(
                (0, y),
                "QPS counts committed batches per second while running",
            );
        } else if matches!(self.color, ColorMode::Position) {
            printer.print((0, y), "Position");
            for step in 0..WHEEL_LEGEND_STEPS {
                let color = wheel_color(step as f32 / WHEEL_LEGEND_STEPS as f32);
                surface(&printer, color, color, |p| p.print((9 + step, y), " "));
            }
        } else {
            printer.print((0, y), &format!("Color: {}", self.color.label()));
        }
        printer.print(
            (0, y + 1),
            "Space Pause  n Step  ←→ History  ↑↓ Segment  a All",
        );
        printer.print((0, y + 2), "t Trends  c Color  o Older  m Moves  q Quit");
    }

    fn required_size(&mut self, available: Vec2) -> Vec2 {
        available
    }
}

fn point_color(mode: ColorMode, segment: &LiveSegment, point: &LivePoint) -> Color {
    match mode {
        ColorMode::Position => point.position,
        ColorMode::Partition => partition_color(segment),
        ColorMode::Segment => palette_hash(&segment.id),
        ColorMode::Ivf => point
            .cell
            .map_or(MUTED, |cell| PALETTE[cell % PALETTE.len()]),
    }
}

fn palette_hash(value: &impl Hash) -> Color {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    PALETTE[(hasher.finish() % PALETTE.len() as u64) as usize]
}

fn partition_color(segment: &LiveSegment) -> Color {
    segment
        .centroid
        .map_or(MUTED, |xy| palette_hash(&xy.map(f32::to_bits)))
}

fn paint(printer: &Printer, color: Color, paint: impl FnOnce(&Printer)) {
    printer.with_color(ColorStyle::new(color, Color::TerminalDefault), paint);
}
