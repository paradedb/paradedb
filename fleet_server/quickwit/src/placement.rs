// Copyright (c) 2023-2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0-or-later

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, Weak};

use anyhow::{Context, Result, anyhow, ensure};
use bytesize::ByteSize;
use fleet::{MAX_FRAME, Segment};
use fleet_server::REQUEST_TIMEOUT;
use fleet_server::{Peer, Placement};
use quickwit_proto::types::NodeId;
use quickwit_search::{
    Job, SearchJobPlacer, SearcherNode, SearcherPool, create_search_client_from_channel,
};
use tonic::async_trait;
use tower::timeout::Timeout;

struct SegmentJob {
    ordinal: usize,
    split_id: String,
    cost: usize,
}

impl Job for SegmentJob {
    fn split_id(&self) -> &str {
        &self.split_id
    }

    fn cost(&self) -> usize {
        self.cost
    }
}

#[derive(Default)]
pub struct Quickwit {
    clients: Mutex<HashMap<SocketAddr, (Weak<Peer>, SearcherNode)>>,
}

impl Quickwit {
    fn placer(&self, peers: &[Arc<Peer>]) -> Result<SearchJobPlacer> {
        let mut clients = self
            .clients
            .lock()
            .map_err(|_| anyhow!("searcher cache poisoned"))?;
        clients.retain(|_, (owner, _)| owner.strong_count() > 0);
        // Each query has its own candidate pool. Client clones share Quickwit's load cache.
        let nodes = peers.iter().map(|peer| {
            let address = peer.address;
            if let Some((owner, node)) = clients.get(&address)
                && owner.as_ptr() == Arc::as_ptr(peer)
            {
                return (address, node.clone());
            }
            let node = SearcherNode {
                node_id: NodeId::from_str(&address.to_string()),
                client: create_search_client_from_channel(
                    address,
                    Timeout::new(peer.channel(), REQUEST_TIMEOUT),
                    ByteSize(MAX_FRAME as u64),
                ),
            };
            clients.insert(address, (Arc::downgrade(peer), node.clone()));
            (address, node)
        });
        Ok(SearchJobPlacer::new(SearcherPool::from_iter(nodes)))
    }
}

#[async_trait]
impl Placement for Quickwit {
    async fn assign(&self, segments: &[Segment], peers: &[Arc<Peer>]) -> Result<Vec<usize>> {
        let workers: HashMap<_, _> = peers
            .iter()
            .enumerate()
            .map(|(i, peer)| (peer.address, i))
            .collect();
        ensure!(workers.len() == peers.len(), "duplicate searcher address");
        let jobs = segments
            .iter()
            .enumerate()
            .map(|(ordinal, segment)| SegmentJob {
                ordinal,
                split_id: format!("{:032x}", u128::from_be_bytes(segment.id)),
                cost: segment.max_doc.max(1) as usize,
            })
            .collect();
        let assignments = self
            .placer(peers)?
            .assign_jobs(jobs, &HashSet::new())
            .await?;
        let mut assigned = vec![None; segments.len()];
        for (client, jobs) in assignments {
            let &worker = workers
                .get(&client.grpc_addr())
                .context("unknown Quickwit searcher")?;
            for job in jobs {
                let slot = assigned
                    .get_mut(job.ordinal)
                    .context("unknown Quickwit segment")?;
                ensure!(
                    slot.replace(worker).is_none(),
                    "duplicate Quickwit assignment"
                );
            }
        }
        assigned
            .into_iter()
            .collect::<Option<Vec<_>>>()
            .context("incomplete Quickwit assignment")
    }
}
