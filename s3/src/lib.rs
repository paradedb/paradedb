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

use anyhow::{Context, Result, anyhow, bail, ensure};
use aws_config::BehaviorVersion;
use aws_sdk_s3::config::{Region, retry::RetryConfig, timeout::TimeoutConfig};
use aws_sdk_s3::types::{
    BucketVersioningStatus, ChecksumAlgorithm, ChecksumMode, CompletedMultipartUpload,
    CompletedPart,
};
use aws_sdk_s3::{Client, Config};
use base64::prelude::{BASE64_STANDARD, Engine};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::error::Error;
use std::fmt::{self, Display, Formatter};
use std::future::Future;
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, mpsc};
use std::time::{Duration, Instant};
use tokio::runtime::{Builder, Runtime};
use tokio::sync::OnceCell;

pub type DigestBytes = [u8; 32];
pub const BLOCK_BYTES: usize = 256 * 1024;
const MIN_PART_BYTES: usize = 8 * 1024 * 1024;
const MAX_PART_BYTES: usize = 5 * 1024 * 1024 * 1024;
const MAX_PARTS: usize = 10_000;
const POLL: Duration = Duration::from_millis(20);
const STALL_WARNING: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_ATTEMPTS: u32 = 3;

pub fn digest(data: &[u8]) -> DigestBytes {
    Sha256::digest(data).into()
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub bucket: String,
    pub region: String,
    #[serde(default)]
    pub prefix: String,
    pub endpoint: Option<String>,
}

impl Profile {
    pub fn key_prefix(&self) -> String {
        match self.prefix.trim_matches('/') {
            "" => String::new(),
            prefix => format!("{prefix}/"),
        }
    }
}

#[derive(Debug)]
pub enum MalformedGet {
    Checksum,
    Headers,
    Body { received: usize },
}

impl Display for MalformedGet {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Checksum => write!(f, "S3 checksum mismatch"),
            Self::Headers => f.write_str("S3 response has wrong version, length or range"),
            Self::Body { received } => write!(f, "invalid S3 response body after {received} bytes"),
        }
    }
}

impl Error for MalformedGet {}

#[derive(Debug)]
pub struct RequestCancelled;

impl Display for RequestCancelled {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("S3 request cancelled")
    }
}

impl Error for RequestCancelled {}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Object {
    pub key: String,
    pub version: String,
    pub length: usize,
}

#[derive(Clone, Default)]
pub struct GetObserver(Arc<[AtomicU64; 2]>);

impl GetObserver {
    fn publish(&self, index: usize, received: usize) -> bool {
        // Zero means unissued. A sealed slot stays at MAX even if an aborted task resumes.
        self.0[index].fetch_max(received as u64 + 1, Ordering::Relaxed) != u64::MAX
    }

    pub fn finish(self) -> (u64, u64) {
        let mut requests = 0;
        let mut bytes = 0;
        for slot in self.0.iter() {
            let value = slot.swap(u64::MAX, Ordering::Relaxed);
            if value != 0 && value != u64::MAX {
                requests += 1;
                bytes += value - 1;
            }
        }
        (requests, bytes)
    }
}

#[derive(Clone, Debug)]
pub struct Store {
    profile: Profile,
    client: Arc<OnceCell<Client>>,
    cancelled: fn() -> bool,
    stalled: fn(),
    #[cfg(feature = "pg_test")]
    pub test_request_timeout: Option<Duration>,
}

type CachedClient = (Profile, Arc<OnceCell<Client>>);
thread_local! {
    static LAST_CLIENT: RefCell<Option<CachedClient>> = const { RefCell::new(None) };
}

static RUNTIME: LazyLock<Runtime> = LazyLock::new(|| {
    Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("S3 runtime")
});

pub fn part_bytes(length: usize) -> Result<usize> {
    let required = length.div_ceil(MAX_PARTS);
    ensure!(
        (1..=MAX_PART_BYTES).contains(&required),
        "invalid S3 upload length"
    );
    Ok(required.max(MIN_PART_BYTES).next_multiple_of(BLOCK_BYTES))
}

enum Event<T> {
    Complete(Result<T>),
    Range(usize, Result<Vec<u8>>),
}

impl Store {
    pub fn new(profile: Profile, cancelled: fn() -> bool, stalled: fn()) -> Self {
        let client = LAST_CLIENT.with_borrow_mut(|last| {
            if let Some((previous, client)) = last
                && previous == &profile
            {
                return client.clone();
            }
            let client = Arc::new(OnceCell::new());
            *last = Some((profile.clone(), client.clone()));
            client
        });
        Self {
            profile,
            client,
            cancelled,
            stalled,
            #[cfg(feature = "pg_test")]
            test_request_timeout: None,
        }
    }

    fn run<T, F, Fut>(&self, call: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(Client, String) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        self.run_with_ranges(
            move |client, bucket, _| call(client, bucket),
            |_, _| unreachable!(),
        )
    }

    fn run_with_ranges<T, F, Fut>(
        &self,
        call: F,
        mut receive: impl FnMut(usize, Result<Vec<u8>>),
    ) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(Client, String, mpsc::Sender<Event<T>>) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        let store = self.clone();
        let timeout = REQUEST_TIMEOUT;
        #[cfg(feature = "pg_test")]
        let timeout = self.test_request_timeout.unwrap_or(timeout).min(timeout);
        let (tx, rx) = mpsc::channel();
        let task = RUNTIME.spawn(async move {
            let client = store
                .client
                .get_or_init(|| async {
                    let shared = aws_config::defaults(BehaviorVersion::latest())
                        .region(Region::new(store.profile.region.clone()))
                        .retry_config(RetryConfig::standard().with_max_attempts(MAX_ATTEMPTS))
                        .timeout_config(
                            TimeoutConfig::builder()
                                .operation_timeout(REQUEST_TIMEOUT)
                                .build(),
                        )
                        .load()
                        .await;
                    let mut config = Config::from(&shared).to_builder();
                    if let Some(url) = &store.profile.endpoint {
                        config = config.endpoint_url(url).force_path_style(true);
                    }
                    Client::from_conf(config.build())
                })
                .await
                .clone();
            let result =
                tokio::time::timeout(timeout, call(client, store.profile.bucket, tx.clone())).await;
            let _ = tx.send(Event::Complete(
                result.unwrap_or_else(|_| Err(anyhow!("S3 operation timed out"))),
            ));
        });
        let start = Instant::now();
        let mut warned = false;
        loop {
            match rx.recv_timeout(POLL) {
                Ok(Event::Complete(result)) => return result,
                Ok(Event::Range(index, result)) => receive(index, result),
                Err(mpsc::RecvTimeoutError::Disconnected) => bail!("S3 task stopped"),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if !warned && start.elapsed() >= STALL_WARNING {
                        (self.stalled)();
                        warned = true;
                    }
                    let timed_out = start.elapsed() >= timeout;
                    if timed_out || (self.cancelled)() {
                        task.abort();
                        // The last sender drops with the task. Bound the wait for its current poll.
                        let stop = Instant::now();
                        while rx.recv_timeout(POLL.saturating_sub(stop.elapsed())).is_ok() {}
                        if timed_out {
                            bail!("S3 operation timed out");
                        }
                        bail!(RequestCancelled);
                    }
                }
            }
        }
    }

    pub fn validate(&self) -> Result<()> {
        self.run(|client, bucket| async move {
            let versions = client
                .get_bucket_versioning()
                .bucket(&bucket)
                .send()
                .await
                .context("checking S3 bucket versioning")?;
            ensure!(
                versions.status() == Some(&BucketVersioningStatus::Enabled),
                "S3 bucket must have versioning enabled"
            );
            let public = client
                .get_public_access_block()
                .bucket(&bucket)
                .send()
                .await
                .context("checking S3 public access")?;
            let cfg = public
                .public_access_block_configuration()
                .context("S3 public access block missing")?;
            ensure!(
                [
                    cfg.block_public_acls(),
                    cfg.ignore_public_acls(),
                    cfg.block_public_policy(),
                    cfg.restrict_public_buckets()
                ]
                .iter()
                .all(|flag| *flag == Some(true)),
                "S3 bucket must block public access"
            );
            let encryption = client
                .get_bucket_encryption()
                .bucket(bucket)
                .send()
                .await
                .context("checking S3 encryption")?;
            ensure!(
                encryption
                    .server_side_encryption_configuration()
                    .is_some_and(|cfg| cfg
                        .rules()
                        .iter()
                        .any(|rule| rule.apply_server_side_encryption_by_default().is_some())),
                "S3 bucket requires default encryption"
            );
            Ok(())
        })
    }

    pub fn visit_versions(&self, mut visit: impl FnMut(String, String, i64)) -> Result<()> {
        let prefix = self.profile.key_prefix();
        let mut marker = None;
        let mut version = None;
        loop {
            let prefix = prefix.clone();
            let page = self.run(move |client, bucket| async move {
                client
                    .list_object_versions()
                    .bucket(bucket)
                    .prefix(prefix)
                    .set_key_marker(marker)
                    .set_version_id_marker(version)
                    .send()
                    .await
                    .context("listing S3 versions")
            })?;
            for item in page.versions() {
                visit(
                    item.key().context("missing S3 key")?.to_owned(),
                    item.version_id().context("missing S3 version")?.to_owned(),
                    item.size().context("missing S3 size")?,
                );
            }
            if page.is_truncated() != Some(true) {
                return Ok(());
            }
            marker = Some(page.next_key_marker.context("missing S3 marker")?);
            version = page.next_version_id_marker;
        }
    }

    pub fn read(&self, object: &Object, range: Range<usize>) -> Result<Vec<u8>> {
        self.read_with_progress(object, range, None)
    }

    pub fn read_with_progress(
        &self,
        object: &Object,
        range: Range<usize>,
        observer: Option<GetObserver>,
    ) -> Result<Vec<u8>> {
        ensure!(
            range.start <= range.end && range.end <= object.length,
            "invalid S3 range"
        );
        if range.is_empty() {
            return Ok(Vec::new());
        }
        let object = object.clone();
        self.run(move |client, bucket| async move {
            Self::get(&client, &bucket, &object, range, observer.as_ref(), 0).await
        })
    }

    pub fn read_pair(
        &self,
        object: &Object,
        first: Range<usize>,
        second: Range<usize>,
        observer: Option<GetObserver>,
        receive: impl FnMut(usize, Result<Vec<u8>>),
    ) -> Result<()> {
        for range in [&first, &second] {
            ensure!(
                !range.is_empty() && range.end <= object.length,
                "invalid S3 range"
            );
        }
        let object = object.clone();
        self.run_with_ranges(
            move |client, bucket, tx| async move {
                let fetch = async |index, range| {
                    let result =
                        Self::get(&client, &bucket, &object, range, observer.as_ref(), index).await;
                    let _ = tx.send(Event::Range(index, result));
                };
                tokio::join!(fetch(0, first), fetch(1, second));
                Ok(())
            },
            receive,
        )
    }

    async fn get(
        client: &Client,
        bucket: &str,
        object: &Object,
        range: Range<usize>,
        observer: Option<&GetObserver>,
        index: usize,
    ) -> Result<Vec<u8>> {
        let span = format!("{}-{}", range.start, range.end - 1);
        let publish = |received| observer.is_none_or(|o| o.publish(index, received));
        ensure!(publish(0), RequestCancelled);
        let response = client
            .get_object()
            .bucket(bucket)
            .key(&object.key)
            .version_id(&object.version)
            .range(format!("bytes={span}"))
            .send()
            .await
            .context("S3 range GET failed")?;
        let expected = format!("bytes {span}/{}", object.length);
        ensure!(
            response.version_id() == Some(&object.version)
                && response.content_range() == Some(&expected)
                && response.content_length() == Some(range.len() as i64),
            MalformedGet::Headers
        );
        let mut body = response.body;
        let mut data = Vec::with_capacity(range.len());
        let mut received = 0;
        while let Some(chunk) = body
            .try_next()
            .await
            .context(MalformedGet::Body { received })?
        {
            received += chunk.len();
            ensure!(publish(received), RequestCancelled);
            ensure!(received <= range.len(), MalformedGet::Body { received });
            data.extend_from_slice(&chunk);
        }
        ensure!(received == range.len(), MalformedGet::Body { received });
        Ok(data)
    }

    pub fn upload(
        &self,
        key: String,
        length: usize,
        mut read: impl FnMut(Range<usize>) -> Result<Vec<u8>>,
    ) -> Result<Object> {
        let part_bytes = part_bytes(length)?;
        let (version, checksum) = if length <= part_bytes {
            let data = read(0..length)?;
            let key = key.clone();
            self.run(move |client, bucket| async move {
                let checksum = BASE64_STANDARD.encode(digest(&data));
                let response = client
                    .put_object()
                    .bucket(bucket)
                    .key(key)
                    .if_none_match("*")
                    .checksum_sha256(&checksum)
                    .body(data.into())
                    .send()
                    .await
                    .context("S3 PUT failed")?;
                Ok((response.version_id, checksum))
            })?
        } else {
            let object_key = key.clone();
            let upload = self.run(move |client, bucket| async move {
                client
                    .create_multipart_upload()
                    .bucket(bucket)
                    .key(object_key)
                    .checksum_algorithm(ChecksumAlgorithm::Sha256)
                    .send()
                    .await
                    .context("starting S3 multipart upload")?
                    .upload_id
                    .context("missing upload ID")
            })?;
            let result = self.multipart(&key, &upload, length, part_bytes, &mut read);
            if result.is_err() {
                let key = key.clone();
                let _ = self.run(move |client, bucket| async move {
                    client
                        .abort_multipart_upload()
                        .bucket(bucket)
                        .key(key)
                        .upload_id(upload)
                        .send()
                        .await?;
                    Ok(())
                });
            }
            result?
        };
        let version = version
            .filter(|v| !v.is_empty() && v != "null")
            .context("S3 returned no valid version ID")?;
        let object = Object {
            key,
            version,
            length,
        };
        let check = object.clone();
        self.run(move |client, bucket| async move {
            let response = client
                .head_object()
                .bucket(bucket)
                .key(check.key)
                .version_id(&check.version)
                .checksum_mode(ChecksumMode::Enabled)
                .send()
                .await
                .context("verifying S3 object")?;
            ensure!(
                response.version_id() == Some(&check.version)
                    && response.content_length() == Some(length as i64)
                    && response.checksum_sha256() == Some(&checksum),
                "S3 upload verification failed"
            );
            Ok(())
        })?;
        Ok(object)
    }

    fn multipart(
        &self,
        key: &str,
        upload: &str,
        length: usize,
        part_bytes: usize,
        read: &mut impl FnMut(Range<usize>) -> Result<Vec<u8>>,
    ) -> Result<(Option<String>, String)> {
        let mut parts = Vec::new();
        let mut composite = Sha256::new();
        for start in (0..length).step_by(part_bytes) {
            let bytes = read(start..(start + part_bytes).min(length))?;
            let hash = digest(&bytes);
            composite.update(hash);
            let number = i32::try_from(parts.len() + 1)?;
            let (key, upload) = (key.to_owned(), upload.to_owned());
            parts.push(self.run(move |client, bucket| async move {
                let sum = BASE64_STANDARD.encode(hash);
                let part = client
                    .upload_part()
                    .bucket(bucket)
                    .key(key)
                    .upload_id(upload)
                    .part_number(number)
                    .checksum_sha256(&sum)
                    .body(bytes.into())
                    .send()
                    .await
                    .context("uploading S3 part")?;
                ensure!(
                    part.checksum_sha256() == Some(&sum),
                    "S3 part checksum mismatch"
                );
                Ok(CompletedPart::builder()
                    .checksum_sha256(sum)
                    .part_number(number)
                    .e_tag(part.e_tag.context("missing S3 ETag")?)
                    .build())
            })?);
        }
        let checksum = format!(
            "{}-{}",
            BASE64_STANDARD.encode(composite.finalize()),
            parts.len()
        );
        let (key, upload) = (key.to_owned(), upload.to_owned());
        self.run(move |client, bucket| async move {
            let parts = CompletedMultipartUpload::builder()
                .set_parts(Some(parts))
                .build();
            let response = client
                .complete_multipart_upload()
                .bucket(bucket)
                .key(key)
                .upload_id(upload)
                .if_none_match("*")
                .multipart_upload(parts)
                .send()
                .await
                .context("completing S3 upload")?;
            Ok((response.version_id, checksum))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::pending;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicBool;
    use std::thread;

    fn test_store() -> Store {
        Store::new(
            Profile {
                bucket: "test".into(),
                region: "us-east-1".into(),
                prefix: String::new(),
                endpoint: Some("http://127.0.0.1:9".into()),
            },
            || false,
            || {},
        )
    }

    static RUNTIME_TEST: Mutex<()> = Mutex::new(());

    #[test]
    fn cancellation_samples_partial_progress_while_worker_is_blocked() {
        static STARTED: AtomicBool = AtomicBool::new(false);
        const PARTIAL: usize = 17;
        let _runtime = RUNTIME_TEST.lock().unwrap();
        let mut store = test_store();
        store.run(|_, _| async { Ok(()) }).unwrap();
        store.cancelled = || STARTED.load(Ordering::Acquire);
        let (release, gate) = mpsc::channel();
        let (finished, worker) = mpsc::channel();
        let observer = GetObserver::default();
        let progress = observer.clone();
        let result = store.run(move |_, _| async move {
            progress.publish(0, 0);
            progress.publish(0, PARTIAL);
            STARTED.store(true, Ordering::Release);
            let released = gate.recv_timeout(STALL_WARNING).is_ok();
            progress.publish(0, PARTIAL + 1);
            progress.publish(1, 0);
            let _ = finished.send(released);
            Ok(())
        });
        let at_return = observer.clone().finish();
        release.send(()).unwrap();
        assert!(worker.recv_timeout(STALL_WARNING).unwrap());
        assert!(result.unwrap_err().is::<RequestCancelled>());
        assert_eq!(at_return, (1, PARTIAL as u64));
        assert_eq!(observer.finish(), (0, 0));
    }

    #[test]
    fn sealed_transfer_cancels_late_gets_before_dispatch() {
        let _runtime = RUNTIME_TEST.lock().unwrap();
        let object = Object {
            key: "late".into(),
            version: "v0".into(),
            length: 2,
        };
        let observer = GetObserver::default();
        assert_eq!(observer.clone().finish(), (0, 0));
        let mut cancelled = [false; 2];
        test_store()
            .read_pair(
                &object,
                0..1,
                1..2,
                Some(observer.clone()),
                |index, result| {
                    let error = result.unwrap_err();
                    assert!(error.is::<RequestCancelled>(), "{error:#}");
                    cancelled[index] = true;
                },
            )
            .unwrap();
        assert_eq!(cancelled, [true, true]);
        assert_eq!(observer.finish(), (0, 0));
    }

    #[test]
    fn cancellation_waits_for_in_flight_accounting() {
        let _runtime = RUNTIME_TEST.lock().unwrap();
        struct LastChunk(mpsc::Sender<()>);

        impl Drop for LastChunk {
            fn drop(&mut self) {
                thread::sleep(POLL / 4);
                let _ = self.0.send(());
            }
        }

        let mut store = test_store();
        store.run(|_, _| async { Ok(()) }).unwrap();
        store.cancelled = || true;
        let (tx, rx) = mpsc::channel();
        let chunk = LastChunk(tx);
        let result = store.run(move |_, _| async move {
            let _chunk = chunk;
            pending::<Result<()>>().await
        });
        assert!(result.unwrap_err().is::<RequestCancelled>());
        rx.try_recv().expect("accounting still in flight");
    }

    #[test]
    fn invalid_and_empty_ranges_do_not_initialize_a_client() {
        let store = test_store();
        let object = Object {
            key: "empty".into(),
            version: "v0".into(),
            length: 0,
        };
        assert_eq!(store.read(&object, 0..0).unwrap(), Vec::<u8>::new());
        assert!(store.read(&object, 0..1).is_err());
        assert!(store.client.get().is_none());
    }

    #[test]
    fn large_object_parts() {
        const GIB: usize = 1024 * 1024 * 1024;
        const MAX_BYTES: usize = 5 * GIB * MAX_PARTS;
        let fixed_limit = MIN_PART_BYTES * MAX_PARTS;
        for (length, expected) in [
            (1, MIN_PART_BYTES),
            (fixed_limit, MIN_PART_BYTES),
            (fixed_limit + 1, MIN_PART_BYTES + BLOCK_BYTES),
            (95 * GIB, 39 * BLOCK_BYTES),
            (MAX_BYTES, 5 * GIB),
        ] {
            let bytes = part_bytes(length).unwrap();
            assert_eq!(bytes, expected);
            assert!(bytes.is_multiple_of(BLOCK_BYTES));
            assert!(length.div_ceil(bytes) <= MAX_PARTS);
        }
        for invalid in [0, MAX_BYTES + 1, usize::MAX] {
            assert!(part_bytes(invalid).is_err());
        }
    }
}
