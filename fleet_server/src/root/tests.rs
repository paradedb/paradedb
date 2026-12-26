// Copyright (c) 2023-2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0-or-later

use std::num::NonZeroU32;

use fleet::engine::Operation;
use fleet::engine::fixtures::fixture;
use fleet::{File, run_id};
use object_store::memory::InMemory;
use tantivy::aggregation::intermediate_agg_result::{
    IntermediateAggregationResult, IntermediateAggregationResults, IntermediateBucketResult,
};
use tempfile::tempdir;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::Status;
use tonic::transport::{Error as TransportError, Server};

use super::*;
use crate::MIB;
use crate::disk::Disk;
use crate::rpc::Node;
use crate::rpc::worker_server::WorkerServer;
use crate::worker::RunCache;

fn store() -> Store {
    Store::new(Arc::new(InMemory::new()), MIB)
}

fn worker(store: Store) -> Worker {
    Worker::new(store, MIB, NonZeroU32::MIN)
}

fn pool(file: Option<PathBuf>) -> Pool {
    Pool {
        tls: None,
        file,
        peers: Mutex::default(),
    }
}

#[tokio::test]
async fn immutable_chunks_and_exact_ranges() -> Result<()> {
    let store = store();
    let key = "segments/test.fast.0";
    store.put(key, b"abc".to_vec()).await?;
    store.put(key, b"abc".to_vec()).await?;
    assert!(store.put(key, b"abd".to_vec()).await.is_err());
    assert_eq!(store.read(key, 1..3).await?, b"bc");
    assert!(store.read(key, 2..4).await.is_err());
    assert!(store.read("segments/../private", 0..1).await.is_err());
    assert!(store.read("other/segment", 0..1).await.is_err());
    Ok(())
}

#[tokio::test]
async fn membership_change_keeps_channels_and_inflight_assignments() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("workers");
    let pool = pool(Some(path.clone()));
    fs::write(&path, "127.0.0.1:9001,127.0.0.1:9002")?;
    let first = pool.snapshot()?;
    fs::write(&path, "127.0.0.1:9002\n127.0.0.1:9003\n")?;
    let next = pool.snapshot()?;
    assert!(Arc::ptr_eq(&first[1], &next[0]));
    assert_eq!(first[0].address.port(), 9001);
    fs::write(&path, "127.0.0.1:9001,127.0.0.1:9001")?;
    assert!(pool.snapshot().is_err());
    fs::write(&path, "")?;
    assert!(pool.snapshot()?.is_empty());
    assert!(Peer::new("192.0.2.1:9001".parse()?, None).is_err());
    Ok(())
}

#[tokio::test]
async fn cold_run_cache_requires_matching_contents() -> Result<()> {
    let (request, segment, visibility) = fixture()?;
    let id = run_id(&visibility.runs[0]);
    let mut search = Search {
        request,
        segments: vec![segment],
        snapshot: visibility.snapshot,
        runs: vec![id],
        provided: vec![],
    };
    let cache = RunCache::new(MIB);
    assert_eq!(cache.resolve(&search).await?.unwrap_err(), vec![id]);
    search.provided.push((id, Arc::default()));
    assert!(cache.resolve(&search).await.is_err());
    search.provided[0].1 = visibility.runs[0].clone();
    assert_eq!(cache.resolve(&search).await?.unwrap(), visibility.runs);
    search.provided.clear();
    assert_eq!(cache.resolve(&search).await?.unwrap(), visibility.runs);
    Ok(())
}

async fn upload(store: &Store, mut segment: Segment) -> Result<Segment> {
    let mut files = Vec::new();
    for file in segment.files {
        for (part, bytes) in file
            .inline
            .chunks(file.inline.len().div_ceil(2))
            .enumerate()
        {
            let key = format!("segments/{}.{part}", file.name);
            store.put(&key, bytes.to_vec()).await?;
            files.push(File {
                name: file.name.clone(),
                len: bytes.len() as u64,
                inline: vec![],
                key: Some(key),
            });
        }
    }
    segment.files = files;
    Ok(segment)
}

async fn query(root: &Root, search: Search) -> Result<(Vec<Reply>, Stats)> {
    let (mut client, server) = UnixStream::pair()?;
    let call = async {
        let data = postcard::to_allocvec(&Command::Search(Box::new(search)))?;
        client.write_all(&MAGIC).await?;
        client.write_u64(data.len() as u64).await?;
        client.write_all(&data).await?;
        assert_eq!(client.read_u64().await?, u64::from_be_bytes(MAGIC));
        let mut bytes = vec![0; client.read_u64().await? as usize];
        client.read_exact(&mut bytes).await?;
        let reply = postcard::from_bytes::<Result<Response, String>>(&bytes)?.unwrap();
        let Response::Results { replies, stats } = reply else {
            bail!("expected search results")
        };
        Ok((replies, stats))
    };
    let (answer, ()) = tokio::try_join!(call, root.connection(server))?;
    Ok(answer)
}

async fn serve_worker(
    store: Store,
) -> Result<(SocketAddr, JoinHandle<Result<(), TransportError>>)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let service = WorkerServer::new(Node::new(worker(store), None));
    let server = tokio::spawn(
        Server::builder()
            .add_service(service)
            .serve_with_incoming(TcpListenerStream::new(listener)),
    );
    Ok((address, server))
}

#[tokio::test]
async fn retry_counts_each_segment_once_and_caches_only_immutable_data() -> Result<()> {
    let store = store();
    let (live, server) = serve_worker(store.clone()).await?;
    let dead = TcpListener::bind("127.0.0.1:0").await?;
    let pool = pool(None);
    pool.set(&[dead.local_addr()?, live])?;
    drop(dead);
    let (request, first, visibility) = fixture()?;
    let (_, second, _) = fixture()?;
    let mut search = Search {
        request,
        segments: vec![upload(&store, first).await?, upload(&store, second).await?],
        snapshot: visibility.snapshot,
        runs: visibility.runs.iter().map(run_id).collect(),
        provided: visibility
            .runs
            .into_iter()
            .map(|run| (run_id(&run), run))
            .collect(),
    };
    let root = Root {
        store: store.clone(),
        local: worker(store),
        pool,
        next_coordinator: None,
    };
    let (replies, cold) = query(&root, search.clone()).await?;
    assert!(matches!(
        replies.as_slice(),
        [Reply::Count(8), Reply::Count(0)]
    ));
    assert_eq!((cold.segments, cold.workers, cold.cache_hits), (2, 1, 0));
    assert!(cold.store_bytes > 0 && cold.run_bytes > 0);

    search.provided.clear();
    search.snapshot.xmin = 1;
    search.snapshot.xmax = 4;
    search.snapshot.active.clear();
    let (replies, warm) = query(&root, search.clone()).await?;
    assert!(matches!(
        replies.as_slice(),
        [Reply::Count(6), Reply::Count(0)]
    ));
    assert_eq!(
        (warm.cache_hits, warm.store_bytes, warm.run_bytes),
        (2, 0, 0)
    );

    search.segments[0].files[0].len += 1;
    assert!(
        root.dispatch(Command::Search(Box::new(search)))
            .await
            .is_err()
    );
    server.abort();
    Ok(())
}

#[tokio::test]
async fn workers_and_coordinator_reduce_aggregates_without_losing_segments() -> Result<()> {
    let store = store();
    let (first, a) = serve_worker(store.clone()).await?;
    let (second, b) = serve_worker(store.clone()).await?;
    let pool = pool(None);
    pool.set(&[first, second])?;
    let root = Root {
        store: store.clone(),
        local: worker(store),
        pool,
        next_coordinator: None,
    };
    let (request, segment, visibility) = fixture()?;
    let mut search = Search {
        request,
        segments: vec![segment, fixture()?.1, fixture()?.1, fixture()?.1],
        snapshot: visibility.snapshot,
        runs: visibility.runs.iter().map(run_id).collect(),
        provided: visibility
            .runs
            .into_iter()
            .map(|run| (run_id(&run), run))
            .collect(),
    };
    let (replies, stats) = query(&root, search.clone()).await?;
    assert_eq!((stats.workers, stats.segments), (2, 4));
    assert!(matches!(
        replies.as_slice(),
        [
            Reply::Count(16),
            Reply::Count(0),
            Reply::Count(0),
            Reply::Count(0)
        ]
    ));
    search.request.operation = Operation::Aggregate {
        aggregations: br#"{"categories":{"terms":{"field":"category"}}}"#.to_vec(),
        memory_limit: MIB,
        bucket_limit: 10,
    };
    let Response::Results { replies: local, .. } = root.local.search(search.clone()).await? else {
        bail!("expected local aggregate results")
    };
    let (remote, stats) = query(&root, search).await?;
    assert_eq!((stats.workers, stats.segments), (2, 4));
    for replies in [local, remote] {
        assert_eq!(replies.len(), 4);
        for (i, reply) in replies.into_iter().enumerate() {
            let Reply::Aggregate(bytes) = reply else {
                bail!("expected aggregation")
            };
            let partial: IntermediateAggregationResults = postcard::from_bytes(&bytes)?;
            if i != 0 {
                assert_eq!(partial.keys().count(), 0);
                continue;
            }
            let Some(IntermediateAggregationResult::Bucket(IntermediateBucketResult::Terms {
                buckets,
            })) = partial.get("categories")
            else {
                bail!("missing categories")
            };
            let mut counts = buckets
                .entries()
                .iter()
                .map(|(_, entry)| entry.doc_count)
                .collect::<Vec<_>>();
            counts.sort_unstable();
            assert_eq!(counts, [4, 12]);
        }
    }
    a.abort();
    b.abort();
    Ok(())
}

#[tokio::test]
async fn scheduling_is_balanced_and_accounts_for_queue_pressure() -> Result<()> {
    let peers = pool(None).set(&[
        "127.0.0.1:9001".parse()?,
        "127.0.0.1:9002".parse()?,
        "127.0.0.1:9003".parse()?,
    ])?;
    let mut segments = (1..=24_u8)
        .map(|i| Segment {
            id: [i; 16],
            max_doc: u32::from(i),
            num_deleted_docs: 0,
            files: vec![],
        })
        .collect::<Vec<_>>();
    let order = assign(&segments, &peers)?;
    let mut loads = vec![0; peers.len()];
    for (&i, segment) in order.iter().zip(&segments) {
        loads[i] += segment.max_doc;
    }
    assert_eq!(loads, [100; 3]);
    segments.reverse();
    assert_eq!(
        assign(&segments, &peers)?,
        order.into_iter().rev().collect::<Vec<_>>()
    );
    {
        let _busy = peers[0].reserve(documents(&segments));
        assert!(!assign(&segments, &peers)?.contains(&0));
    }
    assert_eq!(peers[0].outstanding(), 0);
    segments.push(segments[0].clone());
    assert!(assign(&segments, &peers).is_err());
    Ok(())
}

#[tokio::test]
async fn restart_reuses_disk_chunks_without_s3() -> Result<()> {
    let dir = tempdir()?;
    let key = blake3::hash(b"pdb-test");
    let (_, segment, _) = fixture()?;
    let mut source = store();
    source.disk = Some(Arc::new(Disk::open(dir.path(), key, MIB)?));
    let segment = upload(&source, segment).await?;
    let (files, bytes) = source.files(&segment).await?;
    assert!(bytes > 0);
    drop(source);

    let mut restarted = store();
    restarted.disk = Some(Arc::new(Disk::open(dir.path(), key, MIB)?));
    let (reused, bytes) = restarted.files(&segment).await?;
    assert_eq!(files, reused);
    assert_eq!(bytes, 0);
    Ok(())
}

#[tokio::test]
async fn bounded_groups_follow_membership_order_and_never_expand() -> Result<()> {
    let pool = pool(None);
    let nodes: Vec<_> = (1..=5)
        .map(|port| SocketAddr::from(([127, 0, 0, 1], port)))
        .collect();
    let peers = pool.set(&nodes)?;
    let width = NonZeroUsize::new(2).unwrap();
    let addresses = |local| -> Result<Vec<_>> {
        Ok(pool
            .healthy(Some((local, width)))?
            .iter()
            .map(|peer| peer.address)
            .collect())
    };
    assert_eq!(addresses(nodes[0])?, nodes[..2]);
    assert_eq!(addresses(nodes[3])?, nodes[2..4]);
    assert_eq!(addresses(nodes[4])?, nodes[4..]);
    assert!(peers[2].retry(&Error::new(Status::unavailable("offline"))));
    assert_eq!(addresses(nodes[3])?, nodes[3..4]);
    pool.set(&nodes[..4])?;
    assert!(addresses(nodes[4]).is_err());
    Ok(())
}
