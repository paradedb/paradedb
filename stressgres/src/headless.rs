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

use crate::MetricsLine;
use crate::runner::{HARDCODED_IGNORE_ERRORS, SuiteRunner, WorkerState};
use postgres::Row;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde_json::{json, to_writer};
use std::collections::BTreeMap;
use std::env::var_os;
use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

fn get_value(row: &Row, col: &str) -> serde_json::Value {
    let col = col.split(':').next().unwrap();
    if let Ok(v) = row.try_get::<_, Option<i8>>(col) {
        serde_json::Value::from(v)
    } else if let Ok(v) = row.try_get::<_, Option<i16>>(col) {
        serde_json::Value::from(v)
    } else if let Ok(v) = row.try_get::<_, Option<i32>>(col) {
        serde_json::Value::from(v)
    } else if let Ok(v) = row.try_get::<_, Option<i64>>(col) {
        serde_json::Value::from(v)
    } else if let Ok(v) = row.try_get::<_, Option<f32>>(col) {
        serde_json::Value::from(v)
    } else if let Ok(v) = row.try_get::<_, Option<f64>>(col) {
        serde_json::Value::from(v)
    } else if let Ok(v) = row.try_get::<_, Option<Decimal>>(col) {
        serde_json::Value::from(v.and_then(|v| v.to_f64()))
    } else {
        panic!("column `{col}` contains an unrecognized value: {row:?}");
    }
}

pub fn run(
    suite_runner: Arc<SuiteRunner>,
    log_file: Option<PathBuf>,
    log_interval_ms: u64,
    runtime_ms: Option<u128>,
) -> anyhow::Result<()> {
    let mut writer: Box<dyn Write + Send> = match &log_file {
        Some(path) => Box::new(File::create(path)?),
        None => Box::new(std::io::stdout()),
    };

    let log_interval = std::time::Duration::from_millis(log_interval_ms);
    let operations = var_os("STRESSGRES_OPERATIONS").map(|file| (file, completed(&suite_runner)));
    let start_time = std::time::Instant::now();
    eprintln!("Running suite...");
    let mut last_progress = 0;
    while suite_runner.alive() {
        let duration = start_time.elapsed();
        for runner in suite_runner.runners().chain(suite_runner.monitor_runners()) {
            if runner.errored() {
                break;
            }

            let stats = runner.runtime_stats();
            let job = runner.job();

            for (conninfo, runtime_stats) in stats {
                let mut columns = serde_json::Map::new();
                for col in &job.log_columns {
                    let Ok(results) = runtime_stats.results.clone() else {
                        break;
                    };

                    if let Some(first_row) = results.first() {
                        let value = get_value(first_row, col);
                        columns.insert(col.to_string(), value);
                    }
                }

                if !runner.is_monitor() {
                    // don't log these stats for monitor jobs
                    // they make the generated graphs super busy for little value
                    if job.log_tps {
                        columns.insert("tps".into(), serde_json::Value::from(runtime_stats.tps()));
                    }
                    columns.insert(
                        "cpu".into(),
                        serde_json::Value::from(runtime_stats.cpu_usage),
                    );
                    columns.insert(
                        "mem".into(),
                        serde_json::Value::from(runtime_stats.mem_usage),
                    );
                }

                let metrics_line = MetricsLine {
                    duration,
                    job_title: job.title(),
                    server_name: conninfo.server().name.clone(),
                    metrics: columns,
                };
                // Serialise the whole line (JSON plus newline) into one buffer and write it in a
                // single call, then flush. Fault injection can SIGKILL the process at any point;
                // a field-by-field `to_writer` could leave a half-written object in the stream
                // that downstream parses as invalid JSON. One write plus a flush keeps every
                // emitted line whole (only a kill mid-syscall can still clip the final line).
                let mut line = serde_json::to_vec(&metrics_line)?;
                line.push(b'\n');
                writer.write_all(&line)?;
                writer.flush()?;
            }
        }

        if let Some(runtime_ms) = runtime_ms {
            let pct_complete =
                (duration.as_millis() as f64 / runtime_ms as f64 * 100.0).floor() as u32;
            if pct_complete > 0 && pct_complete > last_progress {
                eprintln!("{pct_complete}%");
                last_progress = pct_complete;
            }
        }
        std::thread::sleep(log_interval);
        if let Some(runtime_ms) = runtime_ms
            && duration.as_millis() >= runtime_ms
        {
            break;
        }
    }
    writer.flush()?;
    drop(writer);
    if let Some((file, before)) = operations {
        let after = completed(&suite_runner);
        let elapsed = start_time.elapsed().as_secs_f64();
        let mut jobs = Vec::new();
        for (key, initial) in before {
            let count = after[&key] - initial;
            let (job_title, server_name, logged) = key;
            jobs.push(json!({ "job_title": job_title, "server_name": server_name,
                "logged": logged, "completed": count, "elapsed": elapsed }));
        }
        to_writer(File::create(file)?, &jobs)?;
    }

    if suite_runner.errored() {
        for runner in suite_runner.monitor_runners().chain(suite_runner.runners()) {
            for (conninfo, runtime_stats) in runner.runtime_stats() {
                let job = runner.job();

                if let Some(e) = runtime_stats.assert_error {
                    eprintln!(
                        "ASSERTION ERROR: job={}, server={}, {}",
                        job.title(),
                        conninfo.server().name,
                        e
                    );
                } else if let Err(e) = runtime_stats.results {
                    eprintln!(
                        "SQL ERROR: job={}, server={}, {}",
                        job.title(),
                        conninfo.server().name,
                        e
                    );
                }
            }
        }
    }

    let terminate_start = std::time::Instant::now();
    let shutdown_timeout = std::time::Duration::from_secs(60);
    suite_runner.terminate_with_timeout(shutdown_timeout);

    let finished = Arc::new(AtomicBool::new(false));
    {
        let finished = finished.clone();
        let suite_runner = suite_runner.clone();
        std::thread::spawn(move || {
            let errors = suite_runner.wait_for_finish();

            let mut reported_errors = 0;
            for error in errors {
                let errstr = error.to_string();
                if HARDCODED_IGNORE_ERRORS.iter().any(|p| errstr.contains(p))
                    || suite_runner
                        .suite()
                        .ignore_errors()
                        .iter()
                        .any(|pattern| errstr.contains(pattern))
                {
                    eprintln!("IGNORING TERMINATION ERROR: {errstr}");
                    continue;
                }

                reported_errors += 1;
                eprintln!("TERMINATION ERROR: {errstr}")
            }

            // only unsuccessfully exit if we reported errors to the user
            if reported_errors > 0 {
                std::process::exit(1);
            }

            finished.store(true, std::sync::atomic::Ordering::Relaxed);
        })
    };

    while terminate_start.elapsed() < shutdown_timeout {
        if finished.load(std::sync::atomic::Ordering::Relaxed) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }

    if !finished.load(std::sync::atomic::Ordering::Relaxed) {
        let mut any_worker_active = false;
        for runner in suite_runner.runners().chain(suite_runner.monitor_runners()) {
            if runner.worker_active() {
                runner.log_shutdown_diagnostics();
            }
            match runner.worker_state() {
                WorkerState::Stopped => {}
                WorkerState::RunningQuery => {
                    any_worker_active = true;
                    eprintln!(
                        "job still active at shutdown timeout (awaiting query/transaction response): {}",
                        runner.title()
                    );
                }
                WorkerState::Active => {
                    any_worker_active = true;
                    eprintln!(
                        "job still active at shutdown timeout (connecting or idle): {}",
                        runner.title()
                    );
                }
            }
        }
        if !any_worker_active {
            eprintln!("all job workers exited; suite still running teardown at shutdown timeout");
        }
        eprintln!("suite did not finish after 60 seconds");
        std::process::exit(1);
    }

    Ok(())
}

fn completed(suite: &SuiteRunner) -> BTreeMap<(String, String, bool), usize> {
    let mut totals = BTreeMap::new();
    for runner in suite.runners().chain(suite.monitor_runners()) {
        if runner.job().sql.trim().is_empty() {
            continue;
        }
        let logged = !runner.is_monitor() || !runner.job().log_columns.is_empty();
        for (conn, stats) in runner.runtime_stats() {
            let key = (runner.title(), conn.server().name.clone(), logged);
            *totals.entry(key).or_default() += stats.completed;
        }
    }
    totals
}
