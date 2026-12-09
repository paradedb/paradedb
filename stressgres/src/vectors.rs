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

mod cohort;
mod live;

use anyhow::{Context, Result, ensure};
use clap::{Args, ValueEnum};
use cohort::{Cohorts, ORACLE_CHECK_INTERVAL, SWAP_SLOTS, UPDATE_REGIONS};
use postgres::{Client, Config, IsolationLevel, NoTls, Statement};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

const BUILD_SEGMENTS: usize = 4;
const DEFAULT_BATCHES: u32 = 9;
const CLOUDS: [Point; 8] = [
    [-10.0, -7.0],
    [4.0, -7.0],
    [-10.0, 6.0],
    [4.0, 6.0],
    [-5.0, -4.0],
    [9.0, -4.0],
    [-5.0, 9.0],
    [9.0, 9.0],
];
const NEW_CLOUD: Point = [16.0, 12.0];
const CLOUD_RADIUS: f32 = 1.25;
const TOP_K: usize = 10;
const DEFAULT_INITIAL_ROWS: u32 = 10_000;
const MAX_LIVE_ROWS: u64 = 20_000;
const VISUAL_MERGE_LAYERS: &str = "16kb,64kb";
const ANN_SQL: &str = "SELECT id FROM points WHERE id @@@ pdb.all() ORDER BY embedding <-> $1::real[]::vector LIMIT $2";

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum Workload {
    Updates,
    Growth,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum Maintenance {
    Background,
    None,
}

#[derive(Debug, Args)]
pub struct VectorArgs {
    /// PostgreSQL connection string for a development database (defaults to libpq-style PG* settings).
    #[arg(long)]
    database_url: Option<String>,
    #[arg(long, value_enum, default_value = "updates")]
    workload: Workload,
    #[arg(long, default_value_t = DEFAULT_INITIAL_ROWS, value_parser = clap::value_parser!(u32).range(8..))]
    initial_rows: u32,
    /// Random writes per batch, plus a cohort swap in the updates workload.
    #[arg(long, default_value_t = 12, value_parser = clap::value_parser!(u32).range(1..))]
    batch_size: u32,
    /// Stop after this many batches. Live updates run until quit by default.
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    batches: Option<u32>,
    #[arg(long, default_value_t = 42)]
    seed: u64,
    /// Enable background merge layers or use foreground merges only.
    #[arg(long, value_enum, default_value = "background")]
    maintenance: Maintenance,
    /// Optional wait for a second background checkpoint after each write.
    #[arg(long, default_value_t = 0)]
    settle_ms: u64,
    /// Index mutable_segment_rows setting. Zero writes immutable segments directly.
    #[arg(long, default_value_t = 0)]
    mutable_rows: u32,
    /// Build setting for IVF. A low value exercises IVF on a small fixture.
    #[arg(long, default_value_t = 16, value_parser = clap::value_parser!(u32).range(1..=2147483647))]
    ivf_threshold: u32,
    /// Override the session IVF probe budget for the recall queries.
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..=1000000))]
    probe_budget: Option<u32>,
    /// Include a final fresh layout over the same rows using REINDEX.
    #[arg(long)]
    reindex: bool,
    /// Open the live terminal UI.
    #[arg(long)]
    tui: bool,
    /// Open the TUI paused after the bulk build.
    #[arg(long, requires = "tui")]
    paused: bool,
    /// Time between live checkpoints in milliseconds.
    #[arg(long, requires = "tui", default_value_t = 0)]
    interval_ms: u64,
    /// Stream one JSON object per captured checkpoint to a new file.
    #[arg(long)]
    output: Option<PathBuf>,
}

type Point = [f32; 2];
type Rows = BTreeMap<i64, Point>;

struct Run {
    previous: Option<Frame>,
    output: Option<BufWriter<File>>,
    started: Instant,
    batch: usize,
    last_write_sample: (usize, Duration),
    cohorts: Cohorts,
    moved_ids: Vec<i64>,
    observations: usize,
    failed_checkpoints: usize,
}

struct Batch {
    label: String,
    rows: Rows,
}

#[derive(Serialize)]
struct Frame {
    batch: usize,
    phase: &'static str,
    label: String,
    elapsed_ms: u128,
    write_qps: Option<f64>,
    segments: Vec<Segment>,
    metrics: Metrics,
    probes: Vec<Probe>,
    ann_plan: String,
    moved_ids: Vec<i64>,
    issues: Vec<String>,
}

#[derive(Deserialize, Serialize)]
struct Segment {
    id: String,
    mutable: bool,
    bytes: Option<u64>,
    centroid: Option<Point>,
    format: Option<String>,
    cells: usize,
    points: Vec<IndexedPoint>,
    awaiting_cleanup_omitted: usize,
    index_deleted_omitted: usize,
}

#[derive(Deserialize, Serialize)]
struct IndexedPoint {
    id: i64,
    ctid: String,
    index_alive: bool,
    xy: Option<Point>,
    cells: Vec<usize>,
    #[serde(default)]
    live: bool,
}

#[derive(Clone, Default, Serialize)]
struct Metrics {
    live: usize,
    unpartitioned: usize,
    awaiting_cleanup: usize,
    index_deleted: usize,
    relocated: usize,
    added_segments: Vec<String>,
    retired_segments: Vec<String>,
}

#[derive(Serialize)]
struct Probe {
    xy: Point,
    exact: Vec<i64>,
    actual: Vec<i64>,
    recall: f64,
    latency_ms: f64,
}

impl VectorArgs {
    fn batch_limit(&self) -> Option<u32> {
        self.batches.or_else(|| {
            (!self.tui || self.reindex || !matches!(self.workload, Workload::Updates))
                .then_some(DEFAULT_BATCHES)
        })
    }
}

pub fn run(args: VectorArgs) -> Result<()> {
    ensure!(
        args.initial_rows <= DEFAULT_INITIAL_ROWS,
        "initial rows must be at most {DEFAULT_INITIAL_ROWS}"
    );
    match args.workload {
        Workload::Updates => ensure!(
            args.batch_size <= args.initial_rows,
            "update batch size exceeds the live row count"
        ),
        Workload::Growth => {
            let writes = u64::from(args.batch_size)
                * u64::from(args.batch_limit().unwrap_or(DEFAULT_BATCHES));
            ensure!(
                u64::from(args.initial_rows) + writes <= MAX_LIVE_ROWS,
                "growth workload exceeds {MAX_LIVE_ROWS} live rows"
            );
        }
    }
    if args.tui {
        live::run(&args)
    } else {
        execute(&args, &mut Headless)
    }
}

trait Observer {
    fn layout(&mut self, _limits: Vec<i64>, _probe_budget: i32) {}

    fn frame(&mut self, frame: &Frame);

    fn advance(&mut self, delay: Duration) -> bool {
        thread::sleep(delay);
        true
    }

    fn capture(&self) -> bool {
        true
    }

    fn paused_duration(&self) -> Duration {
        Duration::ZERO
    }
}

struct Headless;

impl Observer for Headless {
    fn frame(&mut self, frame: &Frame) {
        let recall = mean_recall(&frame.probes);
        eprintln!(
            "#{:<2} {:<12} {:>4} live  {:>4} unpartitioned  {:>3} segments  mean recall {}  {} issues",
            frame.batch,
            frame.phase,
            frame.metrics.live,
            frame.metrics.unpartitioned,
            frame.segments.len(),
            recall.map_or_else(
                || "—".into(),
                |value| format!("{value:.0}%", value = value * 100.0)
            ),
            frame.issues.len(),
        );
    }
}

fn execute(args: &VectorArgs, observer: &mut impl Observer) -> Result<()> {
    let conn = match &args.database_url {
        Some(url) => url.parse::<Config>().context("parse --database-url")?,
        None => local_connection()?,
    };
    let mut db = conn
        .connect(NoTls)
        .context("connect to the development database")?;
    db.batch_execute(
        "CREATE FUNCTION pg_temp.stressgres_vector_snapshot(regclass, text, text, text[]) RETURNS jsonb
         AS 'pg_search', 'stressgres_vector_snapshot_with_live_rows_wrapper' LANGUAGE C STRICT",
    )
    .context("load the vector diagnostic (install pg_search from this checkout and connect as a superuser)")?;
    let pid: i32 = db.query_one("SELECT pg_backend_pid()", &[])?.get(0);
    let schema = format!("stressgres_vectors_{pid}");
    let output = args
        .output
        .as_ref()
        .map(|path| {
            File::create_new(path)
                .map(BufWriter::new)
                .with_context(|| format!("create {}", path.display()))
        })
        .transpose()?;
    db.batch_execute(&format!("CREATE SCHEMA {schema}"))?;

    let result = capture_run(&mut db, &schema, args, output, observer);
    let cleanup = db.batch_execute(&format!("DROP SCHEMA {schema} CASCADE"));
    cleanup.with_context(|| format!("remove {schema} (workload result: {result:?})"))?;
    result
}

fn local_connection() -> Result<Config> {
    let mut config = Config::new();
    let host = env::var("PGHOST").unwrap_or_else(|_| "/tmp".into());
    let port = env::var("PGPORT").map_or(Ok(5432), |port| port.parse())?;
    let user = env::var("PGUSER")
        .or_else(|_| env::var("USER"))
        .context("specify --database-url or PGUSER")?;
    let database = env::var("PGDATABASE").unwrap_or_else(|_| user.clone());
    config.host(&host).port(port).user(&user).dbname(&database);
    if let Ok(password) = env::var("PGPASSWORD") {
        config.password(password);
    }
    Ok(config)
}

fn capture_run(
    db: &mut Client,
    schema: &str,
    args: &VectorArgs,
    output: Option<BufWriter<File>>,
    observer: &mut impl Observer,
) -> Result<()> {
    db.query_one(
        "SELECT set_config('search_path', $1 || ', ' || current_setting('search_path'), false),
                set_config('paradedb.vector_clustering_threshold', $2, false)",
        &[&schema, &args.ivf_threshold.to_string()],
    )?;
    if let Some(budget) = args.probe_budget {
        db.query_one(
            "SELECT set_config('paradedb.vector_cluster_max_probe', $1, false)",
            &[&budget.to_string()],
        )?;
    }
    db.batch_execute(
        "SET plan_cache_mode = force_custom_plan;
         SET max_parallel_maintenance_workers = 0;
         CREATE TABLE points (id bigint PRIMARY KEY, embedding vector(2) NOT NULL)",
    )?;

    let write_batch = db.prepare(
        "INSERT INTO points SELECT id, ARRAY[x, y]::vector
         FROM unnest($1::bigint[], $2::real[], $3::real[]) AS batch(id, x, y)
         ON CONFLICT (id) DO UPDATE SET embedding = EXCLUDED.embedding",
    )?;
    let cohorts = Cohorts::for_run(args);
    let mut expected = seed_rows(args, cohorts);
    apply(db, &write_batch, &expected)?;
    let (foreground_layers, background_layers) = match args.maintenance {
        Maintenance::Background => ("0", VISUAL_MERGE_LAYERS),
        Maintenance::None => (VISUAL_MERGE_LAYERS, "0"),
    };
    db.batch_execute(&format!(
        "CREATE INDEX points_idx ON points USING paradedb (id, embedding vector_l2_ops)
         WITH (partition_by = 'embedding', target_segment_count = {},
               mutable_segment_rows = {}, layer_sizes = '{foreground_layers}',
               background_layer_sizes = '{background_layers}')",
        BUILD_SEGMENTS, args.mutable_rows,
    ))?;
    let layers = db.query_one(
        "SELECT paradedb.combined_layer_sizes('points_idx')::bigint[],
                current_setting('paradedb.vector_cluster_max_probe')::int",
        &[],
    )?;
    observer.layout(layers.get(0), layers.get(1));
    let mut run = Run {
        previous: None,
        output,
        started: Instant::now(),
        batch: 0,
        last_write_sample: (0, Duration::ZERO),
        cohorts,
        moved_ids: Vec::new(),
        observations: 0,
        failed_checkpoints: 0,
    };
    run.observe(db, &expected, "build", "Bulk build", observer)?;
    let limit = args.batch_limit().map(|batches| batches as usize);
    let mut regions: Vec<_> = (0..args.initial_rows as usize)
        .map(|row| row % UPDATE_REGIONS)
        .collect();
    let mut row_indices: Vec<_> = (cohorts.reserved_rows()..regions.len()).collect();
    run.last_write_sample = (0, run.started.elapsed());
    let completed = loop {
        if limit == Some(run.batch) {
            break true;
        }
        if !observer.advance(Duration::ZERO) {
            break false;
        }
        let batch = next_batch(
            args,
            run.batch,
            expected.len(),
            cohorts,
            &mut regions,
            &mut row_indices,
        );
        apply(db, &write_batch, &batch.rows)?;
        run.moved_ids = batch
            .rows
            .iter()
            .filter_map(|(id, to)| {
                expected
                    .get(id)
                    .is_some_and(|from| from != to)
                    .then_some(*id)
            })
            .collect();
        expected.extend(batch.rows);
        run.batch += 1;
        let settle = matches!(args.maintenance, Maintenance::Background) && args.settle_ms > 0;
        if limit.is_some() || observer.capture() || settle {
            run.observe(db, &expected, "commit", &batch.label, observer)?;
        }
        if settle {
            if !observer.advance(Duration::from_millis(args.settle_ms)) {
                break false;
            }
            run.observe(
                db,
                &expected,
                "background",
                "After background observation window",
                observer,
            )?;
        }
    };
    if completed && args.reindex && observer.advance(Duration::ZERO) {
        db.batch_execute("REINDEX INDEX points_idx")?;
        run.moved_ids.clear();
        run.observe(
            db,
            &expected,
            "reindex",
            "Fresh build over final rows",
            observer,
        )?;
    }
    ensure!(
        run.failed_checkpoints == 0,
        "{} checkpoints failed index checks",
        run.failed_checkpoints
    );
    Ok(())
}

fn seed_rows(args: &VectorArgs, cohorts: Cohorts) -> Rows {
    let mut rows = (0..args.initial_rows)
        .map(|row| {
            let id = i64::from(row) + 1;
            let point = match args.workload {
                Workload::Updates => {
                    cohorts.background(row as usize % UPDATE_REGIONS, args.seed, id)
                }
                Workload::Growth => jitter(CLOUDS[row as usize % CLOUDS.len()], args.seed, id),
            };
            (id, point)
        })
        .collect();
    cohorts.seed(&mut rows);
    rows
}

fn next_batch(
    args: &VectorArgs,
    step: usize,
    live_rows: usize,
    cohorts: Cohorts,
    regions: &mut [usize],
    row_indices: &mut [usize],
) -> Batch {
    match args.workload {
        Workload::Updates => {
            let batch_seed = mix_seed(args.seed, step as u64 + 1);
            let mut rows = Rows::new();
            for slot in 0..args.batch_size as usize {
                let drawn =
                    slot + mix_seed(batch_seed, slot as u64) as usize % (row_indices.len() - slot);
                row_indices.swap(slot, drawn);
                let row = row_indices[slot];
                let id = row as i64 + 1;
                let offset = 1 + mix_seed(!batch_seed, id as u64) as usize % (UPDATE_REGIONS - 1);
                let destination = (regions[row] + offset) % UPDATE_REGIONS;
                regions[row] = destination;
                rows.insert(id, cohorts.background(destination, batch_seed, id));
            }
            let random_writes = rows.len();
            let label = match cohorts.swap(&mut rows, step) {
                Some(query) => {
                    format!("Q{query} swap {SWAP_SLOTS} neighbors + {random_writes} random moves")
                }
                None => format!("Move {random_writes} points between regions"),
            };
            Batch { label, rows }
        }
        Workload::Growth => {
            let phase = 3 * step / args.batch_limit().unwrap_or(DEFAULT_BATCHES) as usize;
            let first_id = i64::try_from(live_rows).unwrap() + 1;
            let rows = (0..args.batch_size)
                .map(|row| {
                    let id = first_id + i64::from(row);
                    let center = match phase {
                        0 => CLOUDS[(id as usize - 1) % CLOUDS.len()],
                        1 => CLOUDS[1],
                        _ => NEW_CLOUD,
                    };
                    (id, jitter(center, args.seed, id))
                })
                .collect();
            let label = [
                "Grow all clouds",
                "Concentrate writes in one cloud",
                "Add a distant cloud",
            ][phase];
            Batch {
                label: label.into(),
                rows,
            }
        }
    }
}

fn mix_seed(seed: u64, sequence: u64) -> u64 {
    // SplitMix64 finalizer keeps a fixture independent of rand versions.
    let mut bits = seed.wrapping_add(sequence.wrapping_mul(0x9e37_79b9_7f4a_7c15));
    bits = (bits ^ (bits >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    bits = (bits ^ (bits >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    bits ^ (bits >> 31)
}

fn jitter(center: Point, seed: u64, id: i64) -> Point {
    let [x, y] = sample_components(mix_seed(seed, id as u64));
    let axis = |part: u16| (f32::from(part) / f32::from(u16::MAX) * 2.0 - 1.0) * CLOUD_RADIUS;
    [center[0] + axis(x), center[1] + axis(y)]
}

fn sample_components(bits: u64) -> [u16; 2] {
    [bits as u16, (bits >> 16) as u16]
}

fn apply(db: &mut Client, statement: &Statement, rows: &Rows) -> Result<()> {
    let ids: Vec<_> = rows.keys().copied().collect();
    let (xs, ys): (Vec<_>, Vec<_>) = rows.values().map(|&[x, y]| (x, y)).unzip();
    db.execute(statement, &[&ids, &xs, &ys])?;
    Ok(())
}

impl Run {
    fn observe(
        &mut self,
        db: &mut Client,
        expected: &Rows,
        phase: &'static str,
        label: &str,
        observer: &mut impl Observer,
    ) -> Result<()> {
        let elapsed = self.started.elapsed();
        let write_qps = if phase == "commit" {
            let active = elapsed.saturating_sub(observer.paused_duration());
            let (previous_batch, previous_active) = self.last_write_sample;
            self.last_write_sample = (self.batch, active);
            let interval = active.saturating_sub(previous_active);
            (!interval.is_zero())
                .then(|| (self.batch - previous_batch) as f64 / interval.as_secs_f64())
        } else {
            None
        };
        let mut tx = db
            .build_transaction()
            .isolation_level(IsolationLevel::RepeatableRead)
            .read_only(true)
            .start()?;
        let heap: BTreeMap<i64, (String, Point)> = tx
            .query("SELECT id, ctid::text, embedding::real[] FROM points", &[])?
            .into_iter()
            .map(|row| {
                let xy: Vec<f32> = row.get(2);
                (row.get(0), (row.get(1), [xy[0], xy[1]]))
            })
            .collect();
        let live_ctids: Vec<_> = heap.values().map(|(ctid, _)| ctid.as_str()).collect();
        let json: String = tx
        .query_one(
            "SELECT pg_temp.stressgres_vector_snapshot('points_idx', 'embedding', 'id', $1)::text",
            &[&live_ctids],
        )?
        .get(0);
        let mut segments: Vec<Segment> = serde_json::from_str(&json)?;
        segments.sort_unstable_by(|left, right| left.id.cmp(&right.id));
        let (metrics, mut issues) = inspect(&mut segments, self.previous.as_ref(), expected, &heap);

        if self.previous.is_none() {
            let mut centroids = segments.iter().filter_map(|segment| segment.centroid);
            ensure!(
                centroids
                    .next()
                    .is_some_and(|first| centroids.any(|next| next != first)),
                "bulk build produced fewer than two distinct vector partitions; increase --initial-rows"
            );
        }
        let k = i64::try_from(TOP_K)?;
        let cohort_truth: Vec<_> = self.cohorts.truth(self.batch).collect();
        let first_probe = cohort_truth.first().map_or(CLOUDS[0], |(xy, _)| *xy);
        let ann_plan = tx
            .query(
                &format!("EXPLAIN (COSTS OFF) {ANN_SQL}"),
                &[&first_probe.as_slice(), &k],
            )?
            .into_iter()
            .map(|row| row.get::<_, String>(0))
            .collect::<Vec<_>>()
            .join("\n");
        let mut probes = Vec::new();
        if ann_plan.contains("Custom Scan (ParadeDB Base Scan)")
            && ann_plan.contains("TopKScanExecState")
            && ann_plan.contains("TopK Order By: embedding <->")
        {
            let audit =
                self.observations.is_multiple_of(ORACLE_CHECK_INTERVAL) || phase == "reindex";
            let truth: Vec<_> = if cohort_truth.is_empty() {
                CLOUDS
                    .into_iter()
                    .chain([[0.0, 0.0], NEW_CLOUD])
                    .map(|xy| exact_truth(xy, expected))
                    .collect()
            } else {
                cohort_truth
                    .into_iter()
                    .map(|(xy, exact)| {
                        if audit && exact_truth(xy, expected).exact != exact {
                            issues.push(format!(
                                "Cohort oracle differs from exact neighbors at {xy:?}"
                            ));
                        }
                        let accepted = exact.iter().copied().collect();
                        Truth {
                            xy,
                            exact,
                            accepted,
                        }
                    })
                    .collect()
            };
            let nearest_neighbors = tx.prepare(ANN_SQL)?;
            for truth in truth {
                let started = Instant::now();
                let result = tx.query(&nearest_neighbors, &[&truth.xy.as_slice(), &k])?;
                let latency_ms = started.elapsed().as_secs_f64() * 1_000.0;
                let actual = result.into_iter().map(|row| row.get::<_, i64>(0)).collect();
                probes.push(measure_recall(
                    truth,
                    actual,
                    expected,
                    &mut issues,
                    latency_ms,
                ));
            }
        } else {
            issues.push("EXPLAIN did not show a ParadeDB vector Top K scan".into());
        }
        tx.commit()?;

        let frame = Frame {
            batch: self.batch,
            phase,
            label: label.into(),
            elapsed_ms: elapsed.as_millis(),
            write_qps,
            segments,
            metrics,
            probes,
            ann_plan,
            moved_ids: self.moved_ids.clone(),
            issues,
        };
        self.observations += 1;
        self.failed_checkpoints += usize::from(!frame.issues.is_empty());
        if let Some(output) = &mut self.output {
            serde_json::to_writer(&mut *output, &frame)?;
            output.write_all(b"\n")?;
            output.flush()?;
        }
        observer.frame(&frame);
        self.previous = Some(frame);
        Ok(())
    }
}

fn inspect(
    segments: &mut [Segment],
    previous: Option<&Frame>,
    expected: &Rows,
    heap: &BTreeMap<i64, (String, Point)>,
) -> (Metrics, Vec<String>) {
    let mut metrics = Metrics::default();
    let mut issues = Vec::new();
    let mut seen = BTreeSet::new();
    let old_segments: BTreeSet<_> = previous
        .into_iter()
        .flat_map(|frame| &frame.segments)
        .map(|segment| segment.id.as_str())
        .collect();
    let old_locations: BTreeMap<_, _> = previous
        .into_iter()
        .flat_map(|frame| &frame.segments)
        .flat_map(|segment| {
            segment
                .points
                .iter()
                .filter(|point| point.live)
                .map(|point| (point.id, (point, segment.id.as_str())))
        })
        .collect();
    for segment in segments.iter_mut() {
        metrics.awaiting_cleanup += segment.awaiting_cleanup_omitted;
        metrics.index_deleted += segment.index_deleted_omitted;
        if !old_segments.contains(segment.id.as_str()) {
            metrics.added_segments.push(segment.id.clone());
        }
        for point in &mut segment.points {
            point.live = point.index_alive
                && heap
                    .get(&point.id)
                    .is_some_and(|(ctid, _)| *ctid == point.ctid);
            if !point.index_alive {
                metrics.index_deleted += 1;
            } else if !point.live {
                metrics.awaiting_cleanup += 1;
            } else {
                metrics.live += 1;
                let prior = old_locations
                    .get(&point.id)
                    .filter(|(old, _)| old.ctid == point.ctid);
                if segment.centroid.is_none() {
                    metrics.unpartitioned += 1;
                }
                if !seen.insert(point.id) {
                    issues.push(format!("Duplicate live index row {}", point.id));
                }
                if point.xy.as_ref() != expected.get(&point.id) {
                    issues.push(format!("Indexed coordinates differ for row {}", point.id));
                }
                if let Some((_, old_segment)) = prior {
                    metrics.relocated += usize::from(*old_segment != segment.id);
                }
            }
        }
    }
    let new_segments: BTreeSet<_> = segments.iter().map(|segment| segment.id.as_str()).collect();
    metrics.retired_segments = old_segments
        .difference(&new_segments)
        .map(|id| (*id).into())
        .collect();
    for (id, xy) in expected {
        if !seen.contains(id) {
            issues.push(format!("Missing live index row {id}"));
        }
        if heap.get(id).map(|(_, point)| point) != Some(xy) {
            issues.push(format!("Heap differs from workload at row {id}"));
        }
    }
    if heap.len() != expected.len() {
        issues.push(format!(
            "Expected {} heap rows, found {}",
            expected.len(),
            heap.len()
        ));
    }
    (metrics, issues)
}

struct Truth {
    xy: Point,
    exact: Vec<i64>,
    accepted: BTreeSet<i64>,
}

fn exact_truth(xy: Point, expected: &Rows) -> Truth {
    let mut exact: Vec<_> = expected
        .iter()
        .map(|(&id, point)| {
            let squared = point
                .iter()
                .zip(xy)
                .map(|(&a, b)| (f64::from(a) - f64::from(b)).powi(2))
                .sum::<f64>();
            (id, squared)
        })
        .collect();
    let k = TOP_K.min(exact.len());
    let rank = |a: &(i64, f64), b: &(i64, f64)| a.1.total_cmp(&b.1).then(a.0.cmp(&b.0));
    let (_, kth, _) = exact.select_nth_unstable_by(k - 1, rank);
    let cutoff = kth.1;
    exact[..k].sort_unstable_by(rank);
    let accepted: BTreeSet<_> = exact
        .iter()
        .filter(|point| point.1 <= cutoff)
        .map(|point| point.0)
        .collect();
    Truth {
        xy,
        exact: exact[..k].iter().map(|point| point.0).collect(),
        accepted,
    }
}

fn measure_recall(
    truth: Truth,
    actual: Vec<i64>,
    expected: &Rows,
    issues: &mut Vec<String>,
    latency_ms: f64,
) -> Probe {
    let Truth {
        xy,
        exact,
        accepted,
    } = truth;
    let unique: BTreeSet<_> = actual.iter().copied().collect();
    if actual.len() != unique.len() || actual.iter().any(|id| !expected.contains_key(id)) {
        issues.push(format!("ANN returned duplicate or unknown IDs at {xy:?}"));
    }
    let recall = unique.intersection(&accepted).count() as f64 / exact.len() as f64;
    Probe {
        xy,
        exact,
        actual,
        recall,
        latency_ms,
    }
}

fn mean_recall(probes: &[Probe]) -> Option<f64> {
    (!probes.is_empty())
        .then(|| probes.iter().map(|probe| probe.recall).sum::<f64>() / probes.len() as f64)
}

#[derive(Clone, Copy)]
struct Latency {
    p50_ms: f64,
    p90_ms: f64,
}

fn latency_percentiles(probes: &[Probe]) -> Option<Latency> {
    if probes.is_empty() {
        return None;
    }
    let mut samples: Vec<_> = probes.iter().map(|probe| probe.latency_ms).collect();
    samples.sort_unstable_by(f64::total_cmp);
    let nearest_rank = |percentile: usize| samples[(samples.len() * percentile).div_ceil(100) - 1];
    Some(Latency {
        p50_ms: nearest_rank(50),
        p90_ms: nearest_rank(90),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{Cli, Command};
    use clap::Parser;

    #[test]
    fn cohort_oracle_matches_exact_ranking_during_random_churn() {
        let Command::Vectors(args) = Cli::parse_from(["stressgres", "vectors"]).command else {
            panic!("expected vector workload")
        };
        let cohorts = Cohorts::for_run(&args);
        let mut rows = seed_rows(&args, cohorts);
        let mut regions: Vec<_> = (0..rows.len()).map(|row| row % UPDATE_REGIONS).collect();
        let mut random_rows: Vec<_> = (cohorts.reserved_rows()..rows.len()).collect();
        let initial_truth: Vec<_> = cohorts.truth(0).collect();
        assert_eq!(initial_truth.len(), 10);

        for batch in 0..ORACLE_CHECK_INTERVAL {
            let truth: Vec<_> = cohorts.truth(batch).collect();
            for (xy, exact) in &truth {
                assert_eq!(&exact_truth(*xy, &rows).exact, exact, "batch {batch}");
            }
            let update = next_batch(
                &args,
                batch,
                rows.len(),
                cohorts,
                &mut regions,
                &mut random_rows,
            );
            let random_writes = update
                .rows
                .keys()
                .filter(|&&id| id > cohorts.reserved_rows() as i64)
                .count();
            assert_eq!(random_writes, args.batch_size as usize);
            assert_eq!(update.rows.len(), random_writes + 2 * SWAP_SLOTS);

            let next_truth: Vec<_> = cohorts.truth(batch + 1).collect();
            assert_eq!(
                truth
                    .iter()
                    .zip(&next_truth)
                    .filter(|(old, new)| old != new)
                    .count(),
                1
            );
            let replaced = truth
                .iter()
                .zip(&next_truth)
                .flat_map(|((_, a), (_, b))| a.iter().zip(b))
                .filter(|(a, b)| a != b)
                .count();
            assert_eq!(replaced, SWAP_SLOTS);
            rows.extend(update.rows);
        }
        assert_eq!(rows.len(), args.initial_rows as usize);
    }
}
