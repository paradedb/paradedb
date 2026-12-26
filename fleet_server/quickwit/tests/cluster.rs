// Copyright (c) 2023-2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0-or-later

use std::env;
use std::fmt::Write;
use std::fs;
use std::net::TcpListener;
use std::path::Path;
use std::process::{Child, Command};
use std::time::Duration;

use anyhow::{Error, Result, ensure};
use clap::Parser;
use fleet::SearchHandle;
use fleet::engine::Reply;
use fleet::engine::fixtures::fixture;
use fleet_server::{Options, Root};
use quickwit_proto::search::GetLoadRequest;
use quickwit_proto::search::search_service_client::SearchServiceClient;
use tempfile::tempdir;
use tokio::time::{sleep, timeout};
use tonic::transport::Endpoint;

const STARTUP_TIMEOUT: Duration = Duration::from_secs(15);
const POLL_INTERVAL: Duration = Duration::from_millis(20);
const STORAGE: [&str; 4] = ["--bucket", "test", "--region", "us-east-1"];
const CLIENT: &str = "PARADEDB_QUICKWIT_TEST_CLIENT";
const GROUP_SIZE: usize = 2;
const WORKER_COUNT: usize = GROUP_SIZE + 1;

#[derive(Parser)]
struct Gateway {
    #[command(flatten)]
    options: Options,
}

struct Searcher(Child);

impl Drop for Searcher {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn start(listener: TcpListener, workers: &Path) -> Result<Searcher> {
    let address = listener.local_addr()?;
    drop(listener);
    let mut server = Searcher(
        Command::new(env!("CARGO_BIN_EXE_fleet_searcher"))
            .args(STORAGE)
            .arg("--listen")
            .arg(address.to_string())
            .arg("--workers-file")
            .arg(workers)
            .arg("--max-workers-per-query")
            .arg(GROUP_SIZE.to_string())
            .spawn()?,
    );
    let endpoint = Endpoint::from_shared(format!("http://{address}"))?;
    let channel = timeout(STARTUP_TIMEOUT, async {
        loop {
            ensure!(server.0.try_wait()?.is_none(), "searcher exited at startup");
            if let Ok(channel) = endpoint.connect().await {
                return Ok::<_, Error>(channel);
            }
            sleep(POLL_INTERVAL).await;
        }
    })
    .await??;
    let load = SearchServiceClient::new(channel)
        .get_load(GetLoadRequest {})
        .await?;
    assert_eq!(load.into_inner().load_job_cost, 0);
    Ok(server)
}

fn query_all_roots() -> Result<()> {
    let (request, first, current) = fixture()?;
    let segments = vec![first, fixture()?.1, fixture()?.1, fixture()?.1];
    let mut older = current.clone();
    older.snapshot.xmin = 1;
    older.snapshot.xmax = 4;
    older.snapshot.active.clear();

    // Equal-cost segments and idle workers should fill each group, including the final singleton.
    for (view, visible) in [(&current, 4), (&older, 3)] {
        for i in 0..WORKER_COUNT {
            let handle = SearchHandle::start(
                request.clone(),
                segments.clone(),
                view.clone().into(),
                || {},
            )?;
            let (replies, stats) = handle.finish(|| {})?;
            assert_eq!(stats.segments as usize, segments.len());
            assert_eq!(stats.store_bytes, 0);
            let start = i / GROUP_SIZE * GROUP_SIZE;
            let size = GROUP_SIZE.min(WORKER_COUNT - start);
            assert_eq!(stats.workers as usize, size);
            let expected = visible * segments.len() as u64;
            assert!(matches!(&replies[0], Reply::Count(n) if *n == expected));
            assert!(
                replies[1..]
                    .iter()
                    .all(|reply| matches!(reply, Reply::Count(0)))
            );
        }
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quickwit_cluster() -> Result<()> {
    if env::var_os(CLIENT).is_some() {
        return query_all_roots();
    }

    let dir = tempdir()?;
    let workers = dir.path().join("workers");
    let socket = dir.path().join("gateway.sock");
    let mut listeners = Vec::new();
    let mut addresses = String::new();
    for _ in 0..WORKER_COUNT {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        writeln!(addresses, "{}", listener.local_addr()?)?;
        listeners.push(listener);
    }
    fs::write(&workers, addresses)?;
    let mut searchers = Vec::new();
    for listener in listeners {
        searchers.push(start(listener, &workers).await?);
    }

    let gateway = Gateway::try_parse_from(["gateway"].into_iter().chain(STORAGE))?;
    let root = Root::new(&gateway.options, &[], None, Some(workers))?;
    let path = socket.clone();
    let server = tokio::spawn(async move { root.serve(&path).await });
    timeout(STARTUP_TIMEOUT, async {
        while !socket.exists() && !server.is_finished() {
            sleep(POLL_INTERVAL).await;
        }
    })
    .await?;
    if server.is_finished() {
        return server.await?;
    }

    // SearchHandle reads a process-wide socket path once.
    let result = Command::new(env::current_exe()?)
        .args(["--exact", "quickwit_cluster", "--nocapture"])
        .env("PARADEDB_FLEET_SOCKET", &socket)
        .env(CLIENT, "1")
        .status()?;
    server.abort();
    ensure!(result.success(), "isolated client failed with {result}");
    Ok(())
}
