// Copyright (c) 2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0

use crate::TIMEOUT;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, Method, Response, Uri};
use base64::{Engine, engine::general_purpose::STANDARD};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::runtime::{Builder, Runtime};
use tokio::sync::watch;
use tokio::task::yield_now;
use tokio::time::sleep;
use tokio_stream::{StreamExt, once};
use url::form_urlencoded;

pub fn checksum(data: &[u8]) -> String {
    STANDARD.encode(Sha256::digest(data))
}

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub struct Request {
    pub method: Method,
    pub key: String,
    pub version: Option<String>,
    pub range: Option<String>,
}

impl Request {
    pub(crate) fn byte_range(&self) -> Option<(usize, usize)> {
        let (first, last) = self
            .range
            .as_deref()?
            .strip_prefix("bytes=")?
            .split_once('-')?;
        Some((first.parse().ok()?, last.parse().ok()?))
    }
}

#[derive(Clone, PartialEq, Debug)]
pub struct Object {
    pub key: String,
    pub version: String,
    pub data: Bytes,
    pub checksum: String,
}

#[derive(Clone, Copy, Debug)]
pub enum GetFault {
    Version,
    Range,
    Length,
    TruncatedBody,
}

#[derive(Default)]
pub struct Bucket {
    pub requests: Vec<Request>,
    pub objects: Vec<Object>,
    parts: HashMap<String, BTreeMap<usize, Bytes>>,
    pub downloaded: usize,
    pub upload_time: Duration,
    pub head_time: Duration,
    pub get_delay: Duration,
    pub offline: bool,
    pub suspended: bool,
    pub reject: bool,
    pub reject_after: Option<usize>,
    pub reject_part: Option<usize>,
    pub bad_digest: bool,
    pub corrupt_offset: Option<usize>,
    pub null_version: bool,
    pub corrupt: bool,
    pub transient: bool,
    pub malformed: VecDeque<GetFault>,
    pub pause_key: Option<String>,
    pub pause_read_at: Option<usize>,
    pub stall_body_at: Option<usize>,
    pub pause_read_covering: Option<usize>,
}

impl Bucket {
    pub fn clear(&mut self) {
        self.requests.clear();
        self.downloaded = 0;
        self.upload_time = Duration::ZERO;
        self.head_time = Duration::ZERO;
    }

    pub fn gets(&self) -> Vec<Request> {
        self.requests
            .iter()
            .filter(|r| r.method == Method::GET && r.range.is_some())
            .cloned()
            .collect()
    }

    pub fn puts(&self) -> usize {
        self.requests
            .iter()
            .filter(|r| r.method == Method::PUT)
            .count()
    }

    pub fn uploads(&self) -> usize {
        self.requests
            .iter()
            .filter(|r| matches!(r.method, Method::POST | Method::PUT | Method::DELETE))
            .count()
    }

    fn metadata(&self, params: &HashMap<String, String>) -> Option<String> {
        if params.contains_key("versions") {
            let prefix = params.get("prefix").map_or("", String::as_str);
            let listing: String = self.objects.iter()
                .map(|o| (o.key.splitn(3, '/').nth(2).unwrap(), o))
                .filter(|(key, _)| key.starts_with(prefix))
                .map(|(key, o)| format!(
                    "<Version><Key>{key}</Key><VersionId>{}</VersionId><Size>{}</Size></Version>",
                    o.version, o.data.len()
                ))
                .collect();
            Some(format!(
                "<ListVersionsResult><IsTruncated>false</IsTruncated>{listing}</ListVersionsResult>"
            ))
        } else if params.contains_key("versioning") {
            let status = if self.suspended {
                "Suspended"
            } else {
                "Enabled"
            };
            Some(format!(
                "<VersioningConfiguration><Status>{status}</Status></VersioningConfiguration>"
            ))
        } else if params.contains_key("publicAccessBlock") {
            Some("<PublicAccessBlockConfiguration><BlockPublicAcls>true</BlockPublicAcls><IgnorePublicAcls>true</IgnorePublicAcls><BlockPublicPolicy>true</BlockPublicPolicy><RestrictPublicBuckets>true</RestrictPublicBuckets></PublicAccessBlockConfiguration>".into())
        } else if params.contains_key("encryption") {
            Some("<ServerSideEncryptionConfiguration><Rule><ApplyServerSideEncryptionByDefault><SSEAlgorithm>AES256</SSEAlgorithm></ApplyServerSideEncryptionByDefault></Rule></ServerSideEncryptionConfiguration>".into())
        } else {
            None
        }
    }

    fn upload(
        &mut self,
        req: Request,
        headers: HeaderMap,
        params: HashMap<String, String>,
        mut data: Bytes,
    ) -> Response<Body> {
        let key = req.key;
        if req.method == Method::POST && params.contains_key("uploads") {
            self.parts.insert(key, BTreeMap::new());
            return Response::new(Body::from(
                "<InitiateMultipartUploadResult><UploadId>part-id</UploadId></InitiateMultipartUploadResult>",
            ));
        }
        if req.method == Method::DELETE && params.contains_key("uploadId") {
            self.parts.remove(&key);
            return empty(204);
        }
        if self.reject
            || self
                .reject_after
                .is_some_and(|limit| self.objects.len() >= limit)
        {
            return empty(403);
        }
        if let Some(number) = params.get("partNumber") {
            let number = number.parse().unwrap();
            if Some(number) == self.reject_part {
                return empty(403);
            }
            let sum = checksum(&data);
            if headers
                .get("x-amz-checksum-sha256")
                .is_none_or(|v| v != sum.as_str())
            {
                return empty(400);
            }
            self.parts.get_mut(&key).unwrap().insert(number, data);
            return Response::builder()
                .header("etag", "\"part\"")
                .header("x-amz-checksum-sha256", sum)
                .body(Body::empty())
                .unwrap();
        }
        if headers.get("if-none-match").is_none_or(|v| v != "*")
            || self.objects.iter().any(|o| o.key == key)
        {
            return empty(412);
        }
        let multi = req.method == Method::POST;
        let sum = if multi {
            let parts: Vec<_> = self.parts.remove(&key).unwrap().into_values().collect();
            let digests: Vec<_> = parts.iter().flat_map(Sha256::digest).collect();
            data = Bytes::from(parts.concat());
            format!("{}-{}", checksum(&digests), parts.len())
        } else {
            let sum = checksum(&data);
            if headers
                .get("x-amz-checksum-sha256")
                .is_none_or(|v| v != sum.as_str())
            {
                return empty(400);
            }
            sum
        };
        let version = format!("v{}", self.objects.len());
        let response=Response::builder()
            .header("x-amz-version-id", if self.null_version {"null"} else {&version})
            .header("etag","\"object\"")
            .header("x-amz-checksum-sha256",checksum(&data))
            .body(if multi {Body::from("<CompleteMultipartUploadResult><ETag>\"multi\"</ETag></CompleteMultipartUploadResult>")} else {Body::empty()}).unwrap();
        self.objects.push(Object {
            key,
            version,
            data,
            checksum: sum,
        });
        response
    }
}

#[derive(Clone, Default)]
pub struct Gate {
    paused: Arc<watch::Sender<bool>>,
    entered: Arc<watch::Sender<bool>>,
}

impl Gate {
    pub fn pause(&self) {
        self.entered.send_replace(false);
        self.paused.send_replace(true);
    }

    pub fn release(&self) {
        self.paused.send_replace(false);
    }

    pub fn wait(&self) {
        crate::wait_until(TIMEOUT, || *self.entered.borrow());
    }

    async fn arrive(&self) {
        let mut paused = self.paused.subscribe();
        self.entered.send_replace(true);
        tokio::time::timeout(TIMEOUT, paused.wait_for(|blocked| !blocked))
            .await
            .unwrap()
            .unwrap();
    }
}

#[derive(Clone, Default)]
pub struct Store {
    inner: Arc<Mutex<Bucket>>,
    pub read: Gate,
    pub verify: Gate,
}

impl Store {
    pub fn lock(&self) -> MutexGuard<'_, Bucket> {
        self.inner.lock().unwrap()
    }

    pub fn start(&self) -> (Runtime, String) {
        let runtime = Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let listener = runtime.block_on(TcpListener::bind("127.0.0.1:0")).unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new()
            .fallback(handle)
            .layer(DefaultBodyLimit::disable())
            .with_state(self.clone());
        runtime.spawn(async move { axum::serve(listener, app).await.unwrap() });
        (runtime, endpoint)
    }
}

fn empty(status: u16) -> Response<Body> {
    Response::builder()
        .status(status)
        .body(Body::empty())
        .unwrap()
}

async fn handle(
    State(store): State<Store>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response<Body> {
    let params: HashMap<_, _> = form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes())
        .into_owned()
        .collect();
    let req = Request {
        method,
        key: uri.path().to_string(),
        version: params.get("versionId").cloned(),
        range: headers.get("range").map(|v| v.to_str().unwrap().to_owned()),
    };
    let (object, pause, pause_read_at, covering, get_delay) = {
        let mut bucket = store.lock();
        bucket.requests.push(req.clone());
        if bucket.offline
            || !headers
                .get("authorization")
                .is_some_and(|v| v.as_bytes().starts_with(b"AWS4-HMAC-SHA256"))
        {
            return empty(403);
        }
        if let Some(metadata) = bucket.metadata(&params) {
            return Response::new(Body::from(metadata));
        }
        if matches!(req.method, Method::PUT | Method::POST | Method::DELETE) {
            let start = Instant::now();
            let response = bucket.upload(req, headers, params, body);
            bucket.upload_time += start.elapsed();
            return response;
        }
        let Some(o) = bucket
            .objects
            .iter()
            .find(|o| o.key == req.key && Some(&o.version) == req.version.as_ref())
        else {
            return empty(404);
        };
        (
            o.clone(),
            bucket.pause_key.as_ref().is_none_or(|key| key == &o.key),
            bucket.pause_read_at,
            bucket.pause_read_covering,
            bucket.get_delay,
        )
    };
    let len = object.data.len();
    if req.method == Method::HEAD {
        let start = Instant::now();
        store.verify.arrive().await;
        let response = Response::builder()
            .header("x-amz-version-id", object.version)
            .header(
                "x-amz-checksum-sha256",
                if store.lock().bad_digest {
                    checksum(b"incorrect")
                } else {
                    object.checksum
                },
            )
            .header("content-length", len)
            .body(Body::empty())
            .unwrap();
        store.lock().head_time += start.elapsed();
        return response;
    }
    let Some((first, last)) = req.byte_range() else {
        return empty(400);
    };
    if first > last || last >= len {
        return empty(416);
    }
    if !get_delay.is_zero() {
        sleep(get_delay).await;
    }
    if pause
        && pause_read_at.is_none_or(|offset| offset == first)
        && covering.is_none_or(|byte| (first..=last).contains(&byte))
    {
        store.read.arrive().await
    }
    let mut data = object.data.slice(first..=last);
    let mut bucket = store.lock();
    let mut version = object.version;
    let mut range = format!("bytes {first}-{last}/{len}");
    let stall_body = bucket.stall_body_at == Some(first);
    let fault = if stall_body {
        Some(GetFault::TruncatedBody)
    } else {
        bucket.malformed.pop_front()
    };
    let corrupt_at = match bucket.corrupt_offset {
        Some(offset) if (first..=last).contains(&offset) => Some(offset),
        None if bucket.transient => Some(first),
        _ if bucket.corrupt => Some(first),
        _ => None,
    };
    if let Some(fault) = fault {
        match fault {
            GetFault::Version => version.push_str("-wrong"),
            GetFault::Range => range = format!("bytes {first}-{last}/{}", len + 1),
            GetFault::Length | GetFault::TruncatedBody => data.truncate(data.len() - 1),
        }
    } else if let Some(offset) = corrupt_at {
        if bucket.transient {
            bucket.transient = false;
            bucket.corrupt_offset = None;
        }
        let mut bytes = data.to_vec();
        bytes[offset - first] ^= 1;
        data = bytes.into();
    }
    bucket.downloaded += data.len();
    let mut response = Response::builder().status(206);
    let body = if matches!(fault, Some(GetFault::TruncatedBody)) {
        response = response.header("content-length", last - first + 1);
        let close = once(()).then(move |_| async move {
            if stall_body {
                sleep(TIMEOUT).await;
            }
            yield_now().await;
            Err(io::Error::from(io::ErrorKind::UnexpectedEof))
        });
        Body::from_stream(once(Ok(data)).chain(close))
    } else {
        Body::from(data)
    };
    response
        .header("x-amz-version-id", version)
        .header("content-range", range)
        .body(body)
        .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;

    #[test]
    fn corruption_targets_the_selected_object_byte_once() {
        const DATA: &[u8] = b"0123456789";
        let store = Store::default();
        store.lock().objects.push(Object {
            key: "/key".into(),
            version: "v1".into(),
            data: Bytes::from_static(DATA),
            checksum: checksum(DATA),
        });
        let runtime = Builder::new_current_thread().enable_all().build().unwrap();
        let read = |range| {
            let mut headers = HeaderMap::new();
            headers.insert("authorization", "AWS4-HMAC-SHA256 fixture".parse().unwrap());
            headers.insert("range", range);
            runtime.block_on(async {
                let response = handle(
                    State(store.clone()),
                    Method::GET,
                    "/key?versionId=v1".parse().unwrap(),
                    headers,
                    Bytes::new(),
                )
                .await;
                to_bytes(response.into_body(), DATA.len()).await.unwrap()
            })
        };
        store.lock().corrupt_offset = Some(6);
        store.lock().transient = true;
        assert_eq!(read("bytes=0-1".parse().unwrap()), "01");
        assert_eq!(read("bytes=2-8".parse().unwrap()), "2345778");
        assert_eq!(read("bytes=2-8".parse().unwrap()), "2345678");
    }
}
