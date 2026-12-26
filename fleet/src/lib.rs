// Copyright (c) 2023-2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Portable segment execution and the versioned interface to a local search coordinator.

use serde::{Deserialize, Serialize};
use std::ops::AddAssign;

mod client;
pub mod engine;
mod visibility;

pub use client::{SearchHandle, configured, get, put};
pub use visibility::{
    Committed, DeleteRun, DeleteSegment, MAX_SEGMENT_BYTES, Run, RunId, SEGMENT_ROWS, Snapshot,
    Visibility, merge, merge_sorted, run_id,
};

pub const MAGIC: [u8; 8] = *b"PDBRPC04";
pub const MAX_FRAME: usize = 512 * 1024 * 1024;
pub const CHUNK_SIZE: usize = 8 * 1024 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct File {
    pub name: String,
    pub len: u64,
    pub key: Option<String>,
    #[serde(with = "serde_bytes")]
    pub inline: Vec<u8>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Segment {
    pub id: [u8; 16],
    pub max_doc: u32,
    pub num_deleted_docs: u32,
    pub files: Vec<File>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Request {
    #[serde(with = "serde_bytes")]
    pub schema: Vec<u8>,
    #[serde(with = "serde_bytes")]
    pub settings: Vec<u8>,
    pub query: engine::QueryPlan,
    pub operation: engine::Operation,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Search {
    pub request: Request,
    pub segments: Vec<Segment>,
    pub snapshot: Snapshot,
    pub runs: Vec<RunId>,
    pub provided: Vec<(RunId, Run)>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Command {
    Get {
        key: String,
        start: u64,
        end: u64,
    },
    Put {
        key: String,
        #[serde(with = "serde_bytes")]
        bytes: Vec<u8>,
    },
    Search(Box<Search>),
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Stats {
    pub workers: u32,
    pub segments: u32,
    pub store_bytes: u64,
    pub run_bytes: u64,
    pub cache_hits: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Response {
    Data(#[serde(with = "serde_bytes")] Vec<u8>),
    Stored,
    Missing(Vec<RunId>),
    Results {
        replies: Vec<engine::Reply>,
        stats: Stats,
    },
}

impl AddAssign for Stats {
    fn add_assign(&mut self, other: Self) {
        self.segments += other.segments;
        self.workers = self.workers.max(other.workers);
        self.store_bytes += other.store_bytes;
        self.run_bytes += other.run_bytes;
        self.cache_hits += other.cache_hits;
    }
}
