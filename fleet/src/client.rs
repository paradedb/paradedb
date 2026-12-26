// Copyright (c) 2023-2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0-or-later

use crate::engine::Reply;
use crate::{
    Command, MAGIC, MAX_FRAME, Request, Response, Search, Segment, Stats, Visibility, run_id,
};
use anyhow::{Context, Result, bail, ensure};
use std::env;
use std::io::{self, ErrorKind, Read, Write};
use std::ops::Range;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

const INTERRUPT_INTERVAL: Duration = Duration::from_millis(100);
const RPC_TIMEOUT: Duration = Duration::from_secs(120);

fn socket() -> Option<&'static PathBuf> {
    static SOCKET: OnceLock<Option<PathBuf>> = OnceLock::new();
    SOCKET
        .get_or_init(|| {
            env::var_os("PARADEDB_FLEET_SOCKET")
                .filter(|p| !p.is_empty())
                .map(PathBuf::from)
        })
        .as_ref()
}

pub fn configured() -> bool {
    socket().is_some()
}

struct Connection {
    stream: UnixStream,
    deadline: Instant,
}

impl Connection {
    fn send(command: &Command, interrupt: &impl Fn() -> Result<()>) -> Result<Self> {
        let path = socket().context("this index needs PARADEDB_FLEET_SOCKET")?;
        let bytes = postcard::to_allocvec(command)?;
        ensure!(
            bytes.len() <= MAX_FRAME,
            "search request exceeds the coordinator frame limit"
        );
        let stream = UnixStream::connect(path)
            .with_context(|| format!("connecting to search coordinator at {}", path.display()))?;
        stream.set_write_timeout(Some(INTERRUPT_INTERVAL))?;
        stream.set_read_timeout(Some(INTERRUPT_INTERVAL))?;
        let mut connection = Self {
            stream,
            deadline: Instant::now() + RPC_TIMEOUT,
        };
        for mut buf in [
            MAGIC.as_slice(),
            &(bytes.len() as u64).to_be_bytes(),
            &bytes,
        ] {
            while !buf.is_empty() {
                let n = connection.transfer(interrupt, |stream| stream.write(buf))?;
                buf = &buf[n..];
            }
        }
        Ok(connection)
    }

    fn transfer(
        &mut self,
        interrupt: &impl Fn() -> Result<()>,
        mut io: impl FnMut(&mut UnixStream) -> io::Result<usize>,
    ) -> Result<usize> {
        loop {
            interrupt()?;
            ensure!(
                Instant::now() < self.deadline,
                "search coordinator timed out"
            );
            match io(&mut self.stream) {
                Ok(0) => bail!("search coordinator disconnected"),
                Ok(n) => return Ok(n),
                Err(e)
                    if matches!(
                        e.kind(),
                        ErrorKind::Interrupted | ErrorKind::WouldBlock | ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                Err(e) => return Err(e.into()),
            }
        }
    }

    fn read(&mut self, mut buf: &mut [u8], interrupt: &impl Fn() -> Result<()>) -> Result<()> {
        while !buf.is_empty() {
            let n = self.transfer(interrupt, |stream| stream.read(buf))?;
            buf = &mut buf[n..];
        }
        Ok(())
    }

    fn receive(mut self, interrupt: &impl Fn() -> Result<()>) -> Result<Response> {
        let mut magic = [0; MAGIC.len()];
        self.read(&mut magic, interrupt)?;
        ensure!(magic == MAGIC, "incompatible search coordinator");
        let mut len = [0; size_of::<u64>()];
        self.read(&mut len, interrupt)?;
        let len = usize::try_from(u64::from_be_bytes(len))?;
        ensure!(len <= MAX_FRAME, "oversized search response");
        let mut bytes = vec![0; len];
        self.read(&mut bytes, interrupt)?;
        postcard::from_bytes::<Result<Response, String>>(&bytes)?.map_err(anyhow::Error::msg)
    }
}

pub fn get(key: &str, range: Range<u64>, interrupt: impl Fn() -> Result<()>) -> Result<Vec<u8>> {
    let n = range
        .end
        .checked_sub(range.start)
        .context("invalid remote file range")?;
    if n == 0 {
        return Ok(vec![]);
    }
    let command = Command::Get {
        key: key.to_owned(),
        start: range.start,
        end: range.end,
    };
    let Response::Data(data) = Connection::send(&command, &interrupt)?.receive(&interrupt)? else {
        bail!("unexpected segment read response")
    };
    ensure!(data.len() as u64 == n, "incomplete read of {key}");
    Ok(data)
}

pub fn put(key: &str, bytes: &[u8], interrupt: impl Fn() -> Result<()>) -> Result<()> {
    let cmd = Command::Put {
        key: key.to_owned(),
        bytes: bytes.to_vec(),
    };
    ensure!(
        matches!(
            Connection::send(&cmd, &interrupt)?.receive(&interrupt)?,
            Response::Stored
        ),
        "segment upload was not acknowledged"
    );
    Ok(())
}

/// The caller retains the segment pins until this handle completes or is dropped.
pub struct SearchHandle {
    command: Command,
    visibility: Arc<Visibility>,
    connection: Connection,
}

impl SearchHandle {
    pub fn start(
        request: Request,
        segments: Vec<Segment>,
        visibility: Arc<Visibility>,
        interrupt: impl Fn(),
    ) -> Result<Self> {
        let command = Command::Search(Box::new(Search {
            request,
            segments,
            snapshot: visibility.snapshot.clone(),
            runs: visibility.runs.iter().map(run_id).collect(),
            provided: vec![],
        }));
        let connection = Connection::send(&command, &|| {
            interrupt();
            Ok(())
        })?;
        Ok(Self {
            command,
            visibility,
            connection,
        })
    }

    pub fn finish(mut self, interrupt: impl Fn()) -> Result<(Vec<Reply>, Stats)> {
        let interrupt = || {
            interrupt();
            Ok(())
        };
        // On a miss, supply the missing runs. If another run is evicted during that
        // round trip, supply the full pinned set exactly once to avoid livelock.
        loop {
            let Command::Search(search) = &mut self.command else {
                unreachable!()
            };
            match self.connection.receive(&interrupt)? {
                Response::Results { replies, stats } => {
                    ensure!(
                        replies.len() == search.segments.len()
                            && stats.segments as usize == replies.len(),
                        "incomplete search response"
                    );
                    return Ok((replies, stats));
                }
                Response::Missing(ids) => {
                    let all = !search.provided.is_empty();
                    ensure!(
                        search.provided.len() < search.runs.len(),
                        "coordinator rejected provided runs"
                    );
                    search.provided = search
                        .runs
                        .iter()
                        .copied()
                        .zip(self.visibility.runs.iter().cloned())
                        .filter(|(id, _)| all || ids.contains(id))
                        .collect();
                    ensure!(
                        !search.provided.is_empty(),
                        "unknown visibility run requested"
                    );
                    self.connection = Connection::send(&self.command, &interrupt)?;
                }
                _ => bail!("unexpected search coordinator response"),
            }
        }
    }
}
