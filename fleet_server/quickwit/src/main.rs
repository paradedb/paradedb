// Copyright (c) 2023-2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0-or-later

use std::net::SocketAddr;
use std::num::NonZeroUsize;
use std::path::PathBuf;

use anyhow::Result;
use clap::Parser;
use fleet_server::{Coordinator, Options};

mod placement;
use placement::Quickwit;

/// Serve both query coordination and snapshot-aware segment searches.
#[derive(Parser)]
struct Searcher {
    #[arg(long)]
    listen: SocketAddr,
    /// Reloadable list of searchers eligible for queries coordinated here.
    #[arg(long)]
    workers_file: PathBuf,
    /// Split the ordered worker list into groups of at most this size.
    /// Each coordinator searches within its own group. Use identical lists on all nodes.
    #[arg(long)]
    max_workers_per_query: Option<NonZeroUsize>,
    #[command(flatten)]
    options: Options,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Searcher::parse();
    let group = args.max_workers_per_query.map(|limit| (args.listen, limit));
    let coordinator =
        Coordinator::new(&args.options, args.workers_file, Quickwit::default(), group)?;
    args.options.serve(args.listen, Some(coordinator)).await
}
