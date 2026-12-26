// Copyright (c) 2023-2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! PostgreSQL talks only to its local coordinator. The network service accepts read-only searches.

use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, ensure};
use clap::{Args, Parser, Subcommand};
use object_store::aws::{AmazonS3Builder, AmazonS3ConfigKey, Checksum};
use object_store::path::Path as ObjectPath;
use object_store::prefix::PrefixStore;
use url::{Host, Url};

use disk::Disk;
use root::Root;
use rpc::Tls;
use store::Store;
use worker::Worker;

mod disk;
mod inventory;
mod replies;
mod root;
mod rpc;
mod store;
mod worker;

const MIB: u64 = 1024 * 1024;
const DEFAULT_DISK_CACHE_MIB: u64 = 4096;
const DEFAULT_CACHE_MIB: &str = "512";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_CONNECTIONS: usize = 128;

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

#[derive(Args)]
struct Options {
    #[arg(long)]
    bucket: String,
    /// Object prefix shared by the coordinator and all workers.
    #[arg(long, default_value = "")]
    prefix: String,
    #[arg(long)]
    region: Option<String>,
    /// HTTP is only permitted on loopback for local testing.
    #[arg(long)]
    endpoint: Option<Url>,
    /// Directory containing ca.pem, cert.pem and key.pem for mutual TLS.
    #[arg(long)]
    tls_dir: Option<PathBuf>,
    /// Approximate retained memory per process, excluding active searches.
    #[arg(long, default_value = DEFAULT_CACHE_MIB)]
    cache_mib: NonZeroU32,
    /// Private disk cache directory. Use a different directory per process.
    #[arg(long)]
    cache_dir: Option<PathBuf>,
    /// Byte budget in MiB for cached objects (defaults to 4 GiB when enabled).
    #[arg(long, requires = "cache_dir")]
    disk_cache_mib: Option<NonZeroU32>,
    /// Maximum simultaneous segment executions.
    #[arg(long, default_value = "1")]
    slots: NonZeroU32,
}

impl Options {
    fn cache_bytes(&self) -> u64 {
        u64::from(self.cache_mib.get()) * MIB
    }

    fn store(&self, range_cache_bytes: u64) -> Result<Store> {
        let mut builder = AmazonS3Builder::from_env()
            .with_bucket_name(&self.bucket)
            .with_checksum_algorithm(Checksum::SHA256)
            .with_allow_http(false);
        if let Some(endpoint) = &self.endpoint {
            let local = match endpoint.host() {
                Some(Host::Ipv4(ip)) => ip.is_loopback(),
                Some(Host::Ipv6(ip)) => ip.is_loopback(),
                Some(Host::Domain("localhost")) => true,
                _ => false,
            };
            ensure!(
                endpoint.scheme() == "https" || (endpoint.scheme() == "http" && local),
                "S3 endpoint requires HTTPS outside loopback"
            );
            builder = builder
                .with_config(
                    AmazonS3ConfigKey::S3Endpoint,
                    endpoint.as_str().trim_end_matches('/'),
                )
                .with_allow_http(endpoint.scheme() == "http");
        }
        if let Some(region) = &self.region {
            builder = builder.with_region(region);
        }
        let endpoint = builder
            .get_config_value(&AmazonS3ConfigKey::S3Endpoint)
            .or_else(|| builder.get_config_value(&AmazonS3ConfigKey::Endpoint));
        let region = builder.get_config_value(&AmazonS3ConfigKey::Region);
        let prefix = ObjectPath::parse(&self.prefix)?;
        let scoped = PrefixStore::new(builder.build()?, prefix.clone());
        let mut store = Store::new(Arc::new(scoped), range_cache_bytes);
        if let Some(dir) = &self.cache_dir {
            let namespace =
                postcard::to_allocvec(&(endpoint, region, &self.bucket, prefix.as_ref()))?;
            let mib = self
                .disk_cache_mib
                .map_or(DEFAULT_DISK_CACHE_MIB, |n| u64::from(n.get()));
            store.disk = Some(Arc::new(Disk::open(
                dir,
                blake3::hash(&namespace),
                mib * MIB,
            )?));
        }
        Ok(store)
    }

    fn tls(&self) -> Result<Option<Tls>> {
        self.tls_dir.as_deref().map(Tls::read).transpose()
    }
}

#[tokio::main(worker_threads = 2)]
async fn main() -> Result<()> {
    match Cli::parse().mode {
        Mode::Root {
            socket,
            workers,
            workers_file,
            options,
        } => {
            Root::new(&options, &workers, workers_file)?
                .serve(&socket)
                .await
        }
        Mode::Inventory { roots, options } => {
            inventory::run(options.store(0)?.s3.as_ref(), roots).await
        }
        Mode::Worker { listen, options } => {
            let worker = Worker::new(options.store(0)?, options.cache_bytes(), options.slots);
            rpc::serve(worker, listen, options.tls()?).await
        }
    }
}
