// Copyright (c) 2023-2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0-or-later

use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};
use fleet_server::{Options, Root, inventory};

#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    mode: Mode,
}

#[derive(Subcommand)]
enum Mode {
    /// Serve a PostgreSQL instance on a private Unix socket.
    Root {
        #[arg(long)]
        socket: PathBuf,
        /// Comma-separated worker addresses. Omit to execute within the coordinator.
        #[arg(long, value_delimiter = ',', conflicts_with = "workers_file")]
        workers: Vec<SocketAddr>,
        /// Replace this file atomically to resize the fleet. An empty file selects local execution.
        #[arg(long)]
        workers_file: Option<PathBuf>,
        /// Forward each query to one coordinator from this reloadable list.
        #[arg(long, conflicts_with_all = ["workers", "workers_file"])]
        coordinators_file: Option<PathBuf>,
        #[command(flatten)]
        options: Options,
    },
    /// List candidate orphaned objects without modifying the bucket.
    Inventory {
        #[command(flatten)]
        roots: inventory::Inventory,
        #[command(flatten)]
        options: Options,
    },
    /// Serve gRPC requests for assigned segments.
    Worker {
        #[arg(long)]
        listen: SocketAddr,
        #[command(flatten)]
        options: Options,
    },
}

#[tokio::main(worker_threads = 2)]
async fn main() -> Result<()> {
    match Cli::parse().mode {
        Mode::Root {
            socket,
            workers,
            workers_file,
            coordinators_file,
            options,
        } => {
            Root::new(&options, &workers, workers_file, coordinators_file)?
                .serve(&socket)
                .await
        }
        Mode::Inventory { roots, options } => options.inventory(roots).await,
        Mode::Worker { listen, options } => options.serve(listen, None).await,
    }
}
