// Copyright (c) 2023-2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0-or-later

use anyhow::{Context, Error, Result, bail, ensure};
use fleet::engine::{Operation, Reply};
use fleet::{Response, Search, Stats};
use std::mem::take;
use tantivy::aggregation::intermediate_agg_result::IntermediateAggregationResults;
use tokio::task::spawn_blocking;

pub enum Replies {
    Count {
        total: u64,
        max: u64,
    },
    Aggregate {
        merged: IntermediateAggregationResults,
        empty: Vec<u8>,
    },
    Ordered(Vec<Option<Reply>>),
}

impl Replies {
    pub fn new(search: &Search) -> Result<Self> {
        Ok(match search.request.operation {
            Operation::Count => Self::Count {
                total: 0,
                max: search
                    .segments
                    .iter()
                    .map(|s| u64::from(s.max_doc.saturating_sub(s.num_deleted_docs)))
                    .sum(),
            },
            Operation::Aggregate { .. } if search.segments.len() > 1 => Self::Aggregate {
                merged: IntermediateAggregationResults::default(),
                empty: postcard::to_allocvec(&IntermediateAggregationResults::default())?,
            },
            _ => Self::Ordered(vec![None; search.segments.len()]),
        })
    }

    pub async fn insert(&mut self, index: usize, reply: Reply) -> Result<()> {
        match (self, reply) {
            (Self::Ordered(slots), reply) => slots[index] = Some(reply),
            (Self::Count { total, max }, Reply::Count(n)) => {
                *total = total.checked_add(n).context("count overflow")?;
                ensure!(*total <= *max, "count exceeds available documents");
            }
            (Self::Aggregate { merged, empty }, Reply::Aggregate(bytes)) => {
                if bytes != *empty {
                    let mut accumulator = take(merged);
                    *merged = spawn_blocking(move || {
                        accumulator.merge_fruits(postcard::from_bytes(&bytes)?)?;
                        Ok::<_, Error>(accumulator)
                    })
                    .await??;
                }
            }
            _ => bail!("inconsistent aggregate reply"),
        }
        Ok(())
    }

    pub async fn finish(self, stats: Stats) -> Result<Response> {
        // The protocol expects one slot per segment. Preserve the merged partial
        // in the first slot and use identities for the rest. Only PG finalizes.
        let padded = |value, identity| {
            let mut replies = vec![identity; stats.segments as usize];
            if let Some(first) = replies.first_mut() {
                *first = value;
            }
            replies
        };
        let replies = match self {
            Self::Count { total, .. } => padded(Reply::Count(total), Reply::Count(0)),
            Self::Aggregate { merged, empty } => {
                let bytes = spawn_blocking(move || postcard::to_allocvec(&merged)).await??;
                padded(Reply::Aggregate(bytes), Reply::Aggregate(empty))
            }
            Self::Ordered(slots) => slots
                .into_iter()
                .collect::<Option<Vec<_>>>()
                .context("missing segment reply")?,
        };
        Ok(Response::Results { replies, stats })
    }
}
