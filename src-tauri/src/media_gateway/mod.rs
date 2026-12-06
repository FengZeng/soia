mod backends;
mod disc_image;
mod lease;
mod local_file_delivery;
mod registry;

#[cfg(test)]
#[path = "tests/local_cast.rs"]
mod local_cast_tests;

use lease::{CastMediaLease, CastMediaLeaseRegistry, ResourceRegistration};
use local_file_delivery::{mp4_payload_bounds, LocalFileDelivery, LocalFileGet};
pub(crate) use backends::ProgressiveRemuxFormat;
pub(crate) use disc_image::probe_network_disc_image;
use registry::MediaSourceRegistry;

use log::{debug, info, warn};
use percent_encoding::percent_decode_str;
use reqwest::header::{
    HeaderMap, HeaderName, HeaderValue, ACCEPT_ENCODING, ACCEPT_RANGES, CONTENT_ENCODING,
    CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, ETAG, IF_RANGE, LOCATION, RANGE, USER_AGENT,
};
use reqwest::blocking::{Client as BlockingClient, Response as BlockingResponse};
use futures_util::future::BoxFuture;
use futures_util::stream::{self, Stream, StreamExt};
use reqwest::{Client, Method, Response, StatusCode};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fs::File;
use std::future::Future;
use std::io::{Read, Seek, SeekFrom};
use std::net::{IpAddr, Ipv4Addr, TcpListener as StdTcpListener};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tauri::AppHandle;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use url::Url;

const HTTP_USER_AGENT: &str = "Lavf/61.7.100";
const MAX_REQUEST_HEADER_BYTES: usize = 128 * 1024;
const FETCH_REMOTE_MAX_RETRIES: usize = 2;
const MAX_HTTP_REDIRECTS: usize = 10;
const FETCH_REMOTE_RETRY_DELAY: Duration = Duration::from_millis(500);
const UPSTREAM_RETRY_AFTER_MAX_DELAY: Duration = Duration::from_secs(30);
pub(crate) const UPSTREAM_READ_TIMEOUT: Duration = Duration::from_secs(30);
const PARALLEL_RANGE_MIN_BYTES: u64 = 16 * 1024 * 1024;
const PARALLEL_RANGE_CHUNK_BYTES: u64 = 2 * 1024 * 1024;
const PARALLEL_RANGE_CONNECTIONS: usize = 3;
const PARALLEL_RANGE_SETTING_LABEL: &str = "NETWORK_PARALLEL_DOWNLOAD";
const SMB_STREAM_CHUNK_BYTES: u64 = 4 * 1024 * 1024;
const SMB_PIPELINE_DEPTH: usize = 4;
const DOWNLOAD_SPEED_WINDOW: Duration = Duration::from_secs(2);
const DOWNLOAD_SPEED_STALE_AFTER: Duration = Duration::from_secs(2);
const DOWNLOAD_SPEED_MIN_SAMPLE_DURATION: Duration = Duration::from_millis(250);
const LOCAL_FILE_READ_CHUNK_BYTES: usize = 256 * 1024;
#[allow(dead_code)]
const CAST_MEDIA_LEASE_TTL: Duration = Duration::from_secs(2 * 60 * 60);
const CAST_MEDIA_LEASE_CLEANUP_INTERVAL: Duration = Duration::from_secs(60);

type BasicAuth = (String, String);
pub(crate) type ProxyHeaders = Vec<(String, String)>;

#[derive(Default)]
pub(crate) struct HttpSourceOptions {
    pub(crate) basic_auth: Option<BasicAuth>,
    pub(crate) tls_certificate: Option<String>,
    pub(crate) headers: ProxyHeaders,
}

/// A direct, seekable byte source for FFmpeg custom AVIO inputs.  It deliberately bypasses the
/// loopback HTTP listener while retaining the gateway's request policy (proxy, headers, retries
/// and Range requests).
#[derive(Clone)]
pub(crate) struct FfmpegAvioInput {
    upstream: Arc<HttpUpstream>,
    available_at: Option<i64>,
    app_handle: AppHandle,
    download_speed_meter: DownloadSpeedMeterHandle,
}

pub(crate) struct FfmpegByteStream {
    upstream: Arc<HttpUpstream>,
    available_at: Option<i64>,
    client: BlockingClient,
    response: Option<BlockingResponse>,
    position: u64,
    size: Option<u64>,
    parallel_reader: Option<ParallelRangeReader>,
    parallel_slots: Arc<Semaphore>,
    parallel_version: Option<RangeVersion>,
    can_probe_parallel: bool,
    cancelled: Arc<AtomicBool>,
    download_speed_recorder: DownloadSpeedRecorder,
}

#[derive(Clone)]
struct FfmpegRangeRequest {
    upstream: Arc<HttpUpstream>,
    available_at: Option<i64>,
    client: BlockingClient,
    cancelled: Arc<AtomicBool>,
    version: Option<RangeVersion>,
}

struct ParallelRangeReader {
    request: FfmpegRangeRequest,
    size: u64,
    chunks: BTreeMap<u64, ParallelRangeChunk>,
    pending: HashSet<u64>,
    slots: Arc<Semaphore>,
    cancelled: Arc<AtomicBool>,
    receiver: mpsc::Receiver<ParallelRangeResult>,
    sender: mpsc::Sender<ParallelRangeResult>,
    download_speed_recorder: DownloadSpeedRecorder,
}

struct ParallelRangeResult {
    start: u64,
    data: Result<ParallelRangeChunk, String>,
}

struct ParallelRangeChunk {
    bytes: Vec<u8>,
    _permit: OwnedSemaphorePermit,
}

static LOOPBACK_MEDIA_BASE_URL: OnceLock<String> = OnceLock::new();
static MEDIA_GATEWAY_PINNED_CLIENT: Mutex<Option<(String, Client)>> = Mutex::new(None);
static MEDIA_GATEWAY_CLIENT: OnceLock<Mutex<Option<CachedClient>>> = OnceLock::new();
static MEDIA_GATEWAY_PARALLEL_RANGE_ENABLED: AtomicBool = AtomicBool::new(false);
static MEDIA_SOURCE_REGISTRY: OnceLock<Mutex<MediaSourceRegistry>> =
    OnceLock::new();
static ACTIVE_MEDIA_SOURCES: OnceLock<Mutex<Option<Vec<Arc<dyn MediaSourceBackend>>>>> =
    OnceLock::new();
#[allow(dead_code)]
static CAST_MEDIA_LEASES: OnceLock<Mutex<CastMediaLeaseRegistry>> = OnceLock::new();
#[allow(dead_code)]
static LAN_MEDIA_PORT: OnceLock<u16> = OnceLock::new();

struct CachedClient {
    proxy_key: Option<String>,
    client: Client,
}

#[derive(Clone)]
struct DownloadSpeedSample {
    // Attribute a completed read across its actual wall-clock interval so large range/SMB
    // chunks do not quantize the two-second rolling rate into whole MiB/s steps.
    started_at: Instant,
    finished_at: Instant,
    bytes: u64,
}

#[derive(Clone)]
pub(crate) struct DownloadSpeedMeter {
    generation: u64,
    generation_started_at: Instant,
    last_download_at: Option<Instant>,
    samples: VecDeque<DownloadSpeedSample>,
}

pub(crate) type DownloadSpeedMeterHandle = Arc<Mutex<DownloadSpeedMeter>>;

pub(crate) fn new_download_speed_meter() -> DownloadSpeedMeterHandle {
    Arc::new(Mutex::new(DownloadSpeedMeter::default()))
}

impl Default for DownloadSpeedMeter {
    fn default() -> Self {
        Self {
            generation: 0,
            generation_started_at: Instant::now(),
            last_download_at: None,
            samples: VecDeque::new(),
        }
    }
}

impl DownloadSpeedMeter {
    fn record_transfer(
        &mut self,
        generation: u64,
        bytes: usize,
        started_at: Instant,
        finished_at: Instant,
    ) {
        self.record_transfer_at(generation, bytes, started_at, finished_at);
    }

    fn record_transfer_at(
        &mut self,
        generation: u64,
        bytes: usize,
        started_at: Instant,
        finished_at: Instant,
    ) {
        if generation != self.generation || bytes == 0 {
            return;
        }
        let started_at = started_at.min(finished_at);
        let starts_new_burst = self.last_download_at.is_none()
            || self.last_download_at.is_some_and(|last_download_at| {
                started_at
                    .checked_duration_since(last_download_at)
                    .is_some_and(|idle| idle > DOWNLOAD_SPEED_STALE_AFTER)
            });
        if starts_new_burst {
            self.samples.clear();
            self.generation_started_at = started_at;
        } else {
            self.generation_started_at = self.generation_started_at.min(started_at);
        }
        self.prune_samples(finished_at);
        self.samples.push_back(DownloadSpeedSample {
            started_at,
            finished_at,
            bytes: bytes as u64,
        });
        self.last_download_at = Some(
            self.last_download_at
                .map_or(finished_at, |last_download_at| last_download_at.max(finished_at)),
        );
    }

    fn speed_bps(&self) -> f64 {
        self.speed_bps_at(Instant::now())
    }

    fn speed_bps_at(&self, now: Instant) -> f64 {
        let Some(last_download_at) = self.last_download_at else {
            return 0.0;
        };
        if now.duration_since(last_download_at) > DOWNLOAD_SPEED_STALE_AFTER {
            return 0.0;
        }
        let window_start = now
            .checked_sub(DOWNLOAD_SPEED_WINDOW)
            .unwrap_or(self.generation_started_at)
            .max(self.generation_started_at);
        let downloaded_bytes = self
            .samples
            .iter()
            .map(|sample| sample.bytes_in_window(window_start, now))
            .sum::<f64>();
        let elapsed = now
            .duration_since(window_start)
            .max(DOWNLOAD_SPEED_MIN_SAMPLE_DURATION)
            .as_secs_f64();
        downloaded_bytes / elapsed
    }

    fn begin_generation(&mut self) -> u64 {
        self.begin_generation_at(Instant::now())
    }

    fn begin_generation_at(&mut self, now: Instant) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.generation_started_at = now;
        self.last_download_at = None;
        self.samples.clear();
        self.generation
    }

    fn prune_samples(&mut self, now: Instant) {
        let cutoff = now.checked_sub(DOWNLOAD_SPEED_WINDOW);
        while self
            .samples
            .front()
            .is_some_and(|sample| {
                cutoff.is_some_and(|cutoff| sample.finished_at < cutoff)
            })
        {
            self.samples.pop_front();
        }
    }
}

impl DownloadSpeedSample {
    fn bytes_in_window(&self, window_start: Instant, window_end: Instant) -> f64 {
        if self.finished_at < window_start || self.started_at > window_end {
            return 0.0;
        }
        let transfer_duration = self.finished_at.duration_since(self.started_at);
        if transfer_duration.is_zero() {
            return self.bytes as f64;
        }
        let overlap_start = self.started_at.max(window_start);
        let overlap_end = self.finished_at.min(window_end);
        let Some(overlap) = overlap_end.checked_duration_since(overlap_start) else {
            return 0.0;
        };
        self.bytes as f64 * overlap.as_secs_f64() / transfer_duration.as_secs_f64()
    }
}

pub(crate) struct DownloadSpeedActivation {
    previous_backends: Option<Vec<Arc<dyn MediaSourceBackend>>>,
    previous_meters: Vec<(DownloadSpeedMeterHandle, DownloadSpeedMeter)>,
    committed: bool,
}

impl DownloadSpeedActivation {
    pub(crate) fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for DownloadSpeedActivation {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        for (meter, previous_meter) in self.previous_meters.drain(..) {
            if let Ok(mut current_meter) = meter.lock() {
                *current_meter = previous_meter;
            }
        }
        if let Ok(mut active_backends) = ACTIVE_MEDIA_SOURCES
            .get_or_init(|| Mutex::new(None))
            .lock()
        {
            *active_backends = self.previous_backends.take();
        }
    }
}

pub(crate) struct DownloadSpeedGeneration {
    previous_meters: Vec<(DownloadSpeedMeterHandle, DownloadSpeedMeter)>,
    committed: bool,
}

impl DownloadSpeedGeneration {
    pub(crate) fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for DownloadSpeedGeneration {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        for (meter, previous_meter) in self.previous_meters.drain(..) {
            if let Ok(mut current_meter) = meter.lock() {
                *current_meter = previous_meter;
            }
        }
    }
}

#[derive(Clone)]
struct DownloadSpeedRecorder {
    meter: DownloadSpeedMeterHandle,
    generation: u64,
}

impl DownloadSpeedRecorder {
    fn new(meter: DownloadSpeedMeterHandle) -> Self {
        let generation = meter.lock().map(|meter| meter.generation).unwrap_or(0);
        Self { meter, generation }
    }

    fn record_transfer(&self, bytes: usize, started_at: Instant, finished_at: Instant) {
        if let Ok(mut meter) = self.meter.lock() {
            meter.record_transfer(self.generation, bytes, started_at, finished_at);
        }
    }
}

#[derive(Clone, Copy)]
struct ByteRange {
    start: u64,
    end: u64,
}

impl ByteRange {
    fn chunk(start: u64, end: u64) -> Self {
        Self {
            start,
            end: start.saturating_add(PARALLEL_RANGE_CHUNK_BYTES - 1).min(end),
        }
    }

    fn len(self) -> u64 {
        self.end - self.start + 1
    }
}

#[derive(Clone)]
struct ParallelRangePlan {
    response_start: u64,
    response_end: u64,
    total_size: u64,
    content_length: u64,
    version: RangeVersion,
}

#[derive(Clone)]
struct RangeVersion {
    resolved_url: Url,
    etag: HeaderValue,
}

impl RangeVersion {
    fn response_etag(headers: &HeaderMap) -> Option<&HeaderValue> {
        let values = headers.get_all(ETAG);
        let mut tags = values.iter();
        let etag = tags.next()?;
        tags.next().is_none().then_some(etag)
    }

    fn from_response(resolved_url: &Url, headers: &HeaderMap) -> Option<Self> {
        let etag = Self::response_etag(headers)?;
        let value = etag.as_bytes();
        if value.len() < 2
            || !value.starts_with(b"\"")
            || !value.ends_with(b"\"")
            || value[1..value.len() - 1]
                .iter()
                .any(|&byte| byte <= b' ' || byte == b'"' || byte == 0x7f)
        {
            return None;
        }
        Some(Self {
            resolved_url: resolved_url.clone(),
            etag: etag.clone(),
        })
    }

    fn validate(
        &self,
        status: StatusCode,
        resolved_url: &Url,
        headers: &HeaderMap,
    ) -> Result<(), String> {
        if status != StatusCode::PARTIAL_CONTENT {
            return Err(format!("upstream returned {status} for a conditional Range request"));
        }
        // A strong ETag identifies a version of a particular resource, including after redirects.
        if resolved_url != &self.resolved_url || Self::response_etag(headers) != Some(&self.etag) {
            return Err("upstream resource changed during range requests".to_string());
        }
        Ok(())
    }
}

pub(crate) trait MediaSourceBackend: Send + Sync {
    fn label(&self) -> &'static str;

    fn origin(&self) -> &str;

    fn matches_loopback_smb_source(&self, _origin: &str, _open_url: &str) -> bool {
        false
    }

    fn download_speed_meter(&self) -> &DownloadSpeedMeterHandle;

    fn local_file_tail_delivery(&self) -> Option<u64> { None }

    fn shutdown(&self) {}

    fn handle<'a>(
        &'a self,
        app_handle: Option<&'a AppHandle>,
        stream: &'a mut TcpStream,
        method: &'a str,
        range: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), String>>;
}

#[derive(Clone)]
struct CastMediaEndpoint {
    public_base_url: String,
    lease_token: String,
}

pub(crate) struct HttpUpstream {
    url: Url,
    basic_auth: Option<BasicAuth>,
    tls_certificate: Option<String>,
    headers: ProxyHeaders,
    credential_scope: Option<uuid::Uuid>,
}

impl HttpUpstream {
    pub(crate) fn new(url: Url, options: HttpSourceOptions) -> Self {
        let basic_auth = options.basic_auth.or_else(|| url_basic_auth(&url));
        let tls_certificate = options.tls_certificate
            .filter(|certificate| url.scheme() == "https" && !certificate.trim().is_empty());
        let headers = normalize_headers(&options.headers);
        let has_credentials = basic_auth.is_some()
            || tls_certificate.is_some()
            || headers.iter().any(|(name, _)| is_private_header(name));
        Self {
            url,
            basic_auth,
            tls_certificate,
            headers,
            credential_scope: has_credentials.then(uuid::Uuid::new_v4),
        }
    }

    fn request_headers(&self, forward_credentials: bool) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
        for (name, value) in &self.headers {
            if !forward_credentials && is_private_header(name) {
                continue;
            }
            if let (Ok(name), Ok(value)) = (HeaderName::from_bytes(name.as_bytes()), HeaderValue::from_str(value)) {
                headers.append(name, value);
            }
        }
        if !headers.contains_key(USER_AGENT) {
            headers.insert(USER_AGENT, HeaderValue::from_static(HTTP_USER_AGENT));
        }
        headers
    }

    fn hls_child(&self, playlist_url: &Url, child_url: Url) -> Self {
        let playlist_origin = playlist_url.origin();
        // A redirect can change the base URL without transferring its source's credentials.
        let same_origin = child_url.origin() == playlist_origin
            && self.url.origin() == playlist_origin;
        let basic_auth = url_basic_auth(&child_url)
            .or_else(|| self.basic_auth.clone().filter(|_| same_origin));
        let headers = self.headers
            .iter()
            .filter(|(name, _)| same_origin || !is_private_header(name))
            .cloned()
            .collect();
        Self {
            url: child_url,
            basic_auth,
            tls_certificate: if same_origin { self.tls_certificate.clone() } else { None },
            headers,
            credential_scope: self.credential_scope.filter(|_| same_origin),
        }
    }

    fn hls_resource_key(&self) -> String {
        // The same URL may be referenced from several credential scopes within one cast lease.
        match self.credential_scope {
            Some(scope) => format!("hls:{scope}:{}", self.url),
            None => format!("hls::{}", self.url),
        }
    }
}

struct HttpMediaSourceBackend {
    upstream: HttpUpstream,
    available_at: Option<i64>,
    download_speed_meter: DownloadSpeedMeterHandle,
    cast_endpoint: Option<CastMediaEndpoint>,
}

impl HttpMediaSourceBackend {
    fn new(url: Url, options: HttpSourceOptions) -> Self {
        Self {
            upstream: HttpUpstream::new(url, options),
            available_at: None,
            download_speed_meter: new_download_speed_meter(),
            cast_endpoint: None,
        }
    }

    fn for_cast(url: Url, cast_endpoint: CastMediaEndpoint, options: HttpSourceOptions) -> Self {
        Self {
            cast_endpoint: Some(cast_endpoint),
            ..Self::new(url, options)
        }
    }
}

impl MediaSourceBackend for HttpMediaSourceBackend {
    fn label(&self) -> &'static str {
        "http"
    }

    fn origin(&self) -> &str {
        self.upstream.url.as_str()
    }

    fn download_speed_meter(&self) -> &DownloadSpeedMeterHandle {
        &self.download_speed_meter
    }

    fn handle<'a>(
        &'a self,
        app_handle: Option<&'a AppHandle>,
        stream: &'a mut TcpStream,
        method: &'a str,
        range: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(handle_http_stream_source(app_handle, stream, method, range, self))
    }
}

/// Serves one locally generated CMAF playlist. Each completed init/segment file is registered as
/// a separate lease-protected resource before it is mentioned to the receiver.
struct HlsCmafMediaSourceBackend {
    session: Arc<backends::HlsCmafSession>,
    endpoint: CastMediaEndpoint,
    origin_label: String,
}

impl HlsCmafMediaSourceBackend {
    fn new(
        session: Arc<backends::HlsCmafSession>,
        endpoint: CastMediaEndpoint,
    ) -> Self {
        let origin_label = format!("cmaf:{}", session.origin());
        Self {
            session,
            endpoint,
            origin_label,
        }
    }

    async fn handle_playlist(&self, stream: &mut TcpStream, method: &str) -> Result<(), String> {
        self.session.wait_until_ready().await?;
        let playlist = self.session.playlist()?;
        let body = self.rewrite_playlist(&playlist)?.into_bytes();
        write_response(
            stream,
            200,
            "OK",
            "application/vnd.apple.mpegurl",
            Some(body.len() as u64),
            None,
            None,
        )
        .await?;
        if method != "HEAD" {
            stream.write_all(&body).await.map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    fn rewrite_playlist(&self, playlist: &str) -> Result<String, String> {
        playlist
            .lines()
            .map(|line| self.rewrite_playlist_line(line))
            .collect::<Result<Vec<_>, _>>()
            .map(|lines| lines.join("\n"))
    }

    fn rewrite_playlist_line(&self, line: &str) -> Result<String, String> {
        if line.trim().is_empty() {
            return Ok(line.to_string());
        }
        if !line.starts_with('#') {
            return self.resource_url(line.trim());
        }
        let mut rewritten = String::with_capacity(line.len());
        let mut rest = line;
        while let Some(index) = rest.find("URI=\"") {
            let (before, after_prefix) = rest.split_at(index);
            rewritten.push_str(before);
            rewritten.push_str("URI=\"");
            let uri_start = &after_prefix[5..];
            let Some(end) = uri_start.find('\"') else {
                return Err("invalid CMAF playlist URI attribute".to_string());
            };
            rewritten.push_str(&self.resource_url(&uri_start[..end])?);
            rest = &uri_start[end..];
        }
        rewritten.push_str(rest);
        Ok(rewritten)
    }

    fn resource_url(&self, name: &str) -> Result<String, String> {
        let path = self
            .session
            .resource_path(name)
            .ok_or_else(|| format!("CMAF resource is not ready: {name}"))?;
        let origin = format!("{}:{name}", self.origin_label);
        if let Some(source_id) = cast_media_leases()
            .lock()
            .ok()
            .and_then(|leases| leases.resource_source(&self.endpoint.lease_token, &origin))
        {
            return Ok(format!(
                "{}/cast/{}/resource/{source_id}",
                self.endpoint.public_base_url, self.endpoint.lease_token,
            ));
        }
        let backend = Arc::new(LocalFileMediaSourceBackend::new(&path)?);
        let source_id = register_media_source(backend)
            .ok_or_else(|| "failed to register CMAF cast resource".to_string())?;
        let registration = cast_media_leases()
            .lock()
            .ok()
            .map(|mut leases| {
                leases.register_resource(&self.endpoint.lease_token, origin, source_id.clone())
            })
            .unwrap_or(ResourceRegistration::LeaseUnavailable);
        match registration {
            ResourceRegistration::Registered => {}
            ResourceRegistration::Existing(existing_source_id) => {
                remove_media_sources(vec![source_id]);
                return Ok(format!(
                    "{}/cast/{}/resource/{existing_source_id}",
                    self.endpoint.public_base_url, self.endpoint.lease_token,
                ));
            }
            ResourceRegistration::LeaseUnavailable => {
                remove_media_sources(vec![source_id]);
                return Err("CMAF cast lease is no longer available".to_string());
            }
            ResourceRegistration::AtCapacity => {
                remove_media_sources(vec![source_id]);
                return Err("CMAF cast resource limit reached".to_string());
            }
        }
        Ok(format!(
            "{}/cast/{}/resource/{source_id}",
            self.endpoint.public_base_url, self.endpoint.lease_token,
        ))
    }
}

impl MediaSourceBackend for HlsCmafMediaSourceBackend {
    fn label(&self) -> &'static str {
        "hls-cmaf"
    }

    fn origin(&self) -> &str {
        &self.origin_label
    }

    fn download_speed_meter(&self) -> &DownloadSpeedMeterHandle {
        self.session.download_speed_meter()
    }

    fn shutdown(&self) {
        self.session.cancel();
    }

    fn handle<'a>(
        &'a self,
        _app_handle: Option<&'a AppHandle>,
        stream: &'a mut TcpStream,
        method: &'a str,
        _range: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move { self.handle_playlist(stream, method).await })
    }
}

/// Read-only backend for one already-resolved local file. It never accepts a path from an HTTP
/// request and opens a separate file handle per request, so concurrent Range reads do not share a
/// seek cursor.
struct LocalFileMediaSourceBackend {
    path: PathBuf,
    origin_label: String,
    file_size: u64,
    download_speed_meter: DownloadSpeedMeterHandle,
    delivery: LocalFileDelivery,
}

impl LocalFileMediaSourceBackend {
    fn new(path: &Path) -> Result<Self, String> {
        let path = std::fs::canonicalize(path).map_err(|error| error.to_string())?;
        let metadata = std::fs::metadata(&path).map_err(|error| error.to_string())?;
        if !metadata.is_file() {
            return Err("cast local media source is not a regular file".to_string());
        }
        let origin_label = path
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .map(|name| format!("file:{name}"))
            .unwrap_or_else(|| "file:<unnamed>".to_string());
        Ok(Self {
            path,
            origin_label,
            file_size: metadata.len(),
            download_speed_meter: Arc::new(Mutex::new(DownloadSpeedMeter::default())),
            delivery: LocalFileDelivery::default(),
        })
    }

    fn validate_file_state(&self) -> Result<(), String> {
        let metadata = std::fs::metadata(&self.path)
            .map_err(|_| "cast local media file is no longer available".to_string())?;
        if !metadata.is_file() || metadata.len() != self.file_size {
            return Err("cast local media file changed during the cast session".to_string());
        }
        Ok(())
    }

    async fn handle_local_file(
        &self,
        stream: &mut TcpStream,
        method: &str,
        range: Option<&str>,
        mut delivery: Option<LocalFileGet<'_>>,
    ) -> Result<(), String> {
        self.validate_file_state()?;
        let (status, reason, start, content_length, content_range) = match range {
            None => (200, "OK", 0, self.file_size, None),
            Some(range) => match parse_single_byte_range(range, self.file_size) {
                Some((start, end)) => (
                    206,
                    "Partial Content",
                    start,
                    end.saturating_sub(start).saturating_add(1),
                    Some(format!("bytes {start}-{end}/{}", self.file_size)),
                ),
                None => {
                    write_response(
                        stream,
                        416,
                        "Range Not Satisfiable",
                        infer_media_mime(&self.path),
                        Some(0),
                        Some(&format!("bytes */{}", self.file_size)),
                        Some("bytes"),
                    )
                    .await?;
                    return Ok(());
                }
            },
        };
        write_response(
            stream,
            status,
            reason,
            infer_media_mime(&self.path),
            Some(content_length),
            content_range.as_deref(),
            Some("bytes"),
        )
        .await?;
        if method == "HEAD" || content_length == 0 {
            return Ok(());
        }

        let path = self.path.clone();
        let mut file = tauri::async_runtime::spawn_blocking(move || -> Result<File, String> {
            let mut file = File::open(path).map_err(|error| error.to_string())?;
            file.seek(SeekFrom::Start(start)).map_err(|error| error.to_string())?;
            Ok(file)
        })
        .await
        .map_err(|error| format!("local file open task failed: {error}"))??;
        let mut remaining = content_length;
        let recorder = DownloadSpeedRecorder::new(self.download_speed_meter.clone());
        while remaining > 0 {
            let read_len = remaining.min(LOCAL_FILE_READ_CHUNK_BYTES as u64) as usize;
            let read_started_at = Instant::now();
            let (next_file, bytes) = tauri::async_runtime::spawn_blocking(move || -> Result<(File, Vec<u8>), String> {
                let mut bytes = vec![0; read_len];
                let read = file.read(&mut bytes).map_err(|error| error.to_string())?;
                bytes.truncate(read);
                Ok((file, bytes))
            })
            .await
            .map_err(|error| format!("local file read task failed: {error}"))??;
            file = next_file;
            if bytes.is_empty() {
                return Err("cast local media file was truncated during streaming".to_string());
            }
            recorder.record_transfer(bytes.len(), read_started_at, Instant::now());
            stream.write_all(&bytes).await.map_err(|error| error.to_string())?;
            remaining = remaining.saturating_sub(bytes.len() as u64);
        }
        if let Some(delivery) = delivery.as_mut() {
            let file_size = self.file_size;
            if start + content_length == file_size
                && self.path.extension().is_some_and(|extension| extension.eq_ignore_ascii_case("mp4"))
            {
                let covered_payload = tauri::async_runtime::spawn_blocking(move || {
                    file.metadata().is_ok_and(|metadata| metadata.len() == file_size)
                        && mp4_payload_bounds(&mut file, file_size).is_some_and(|payload| start <= payload.start)
                }).await.unwrap_or(false);
                if covered_payload {
                    delivery.mark_tail_complete();
                }
            }
        }
        Ok(())
    }
}

impl MediaSourceBackend for LocalFileMediaSourceBackend {
    fn label(&self) -> &'static str { "local-file" }

    fn origin(&self) -> &str { &self.origin_label }

    fn download_speed_meter(&self) -> &DownloadSpeedMeterHandle { &self.download_speed_meter }

    fn local_file_tail_delivery(&self) -> Option<u64> { self.delivery.completed_tail() }

    fn handle<'a>(
        &'a self,
        _app_handle: Option<&'a AppHandle>,
        stream: &'a mut TcpStream,
        method: &'a str,
        range: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), String>> {
        let delivery = (method == "GET").then(|| self.delivery.begin_get());
        Box::pin(self.handle_local_file(stream, method, range, delivery))
    }
}

pub(crate) fn infer_media_mime(path: &Path) -> &'static str {
    match path.extension().and_then(|extension| extension.to_str()).unwrap_or_default().to_ascii_lowercase().as_str() {
        "mp4" | "m4v" => "video/mp4",
        "m4s" => "video/iso.segment",
        "mkv" => "video/x-matroska",
        "webm" => "video/webm",
        "ts" => "video/mp2t",
        "m3u8" => "application/vnd.apple.mpegurl",
        "avi" => "video/x-msvideo",
        "mov" => "video/quicktime",
        "mp3" => "audio/mpeg",
        "flac" => "audio/flac",
        "aac" => "audio/aac",
        _ => "application/octet-stream",
    }
}

struct SmbMediaSourceBackend {
    origin: String,
    open_url: String,
    allow_loopback_reuse: bool,
    file: Arc<Mutex<Option<crate::network::protocols::smb::SmbPlaybackFile>>>,
    download_speed_meter: DownloadSpeedMeterHandle,
}

impl SmbMediaSourceBackend {
    fn new(origin: String, open_url: String, allow_loopback_reuse: bool) -> Self {
        Self {
            origin,
            open_url,
            allow_loopback_reuse,
            file: Arc::new(Mutex::new(None)),
            download_speed_meter: Arc::new(Mutex::new(DownloadSpeedMeter::default())),
        }
    }

    async fn ensure_open(&self) -> Result<(), String> {
        {
            let guard = self.file.lock().map_err(|error| error.to_string())?;
            if guard.is_some() {
                return Ok(());
            }
        }
        let opened =
            crate::network::protocols::smb::open_playback_url(self.open_url.clone()).await?;
        let mut guard = self.file.lock().map_err(|error| error.to_string())?;
        if guard.is_none() {
            *guard = Some(opened);
        }
        Ok(())
    }

    fn clear_playback_file(&self) {
        if let Ok(mut guard) = self.file.lock() {
            *guard = None;
        }
    }

    async fn file_size(&self) -> Result<Option<u64>, String> {
        self.ensure_open().await?;
        let guard = self.file.lock().map_err(|error| error.to_string())?;
        Ok(guard.as_ref().and_then(|f| f.file_size()))
    }

    fn smb_chunk_size(
        file: &Arc<Mutex<Option<crate::network::protocols::smb::SmbPlaybackFile>>>,
    ) -> u64 {
        let negotiated = file
            .lock()
            .ok()
            .and_then(|guard| guard.as_ref()?.max_read_size())
            .map(u64::from)
            .unwrap_or(SMB_STREAM_CHUNK_BYTES);
        let chunk_size = negotiated.min(SMB_STREAM_CHUNK_BYTES).max(64 * 1024);
        debug!("media gateway: SMB chunk size negotiated={negotiated} effective={chunk_size}");
        chunk_size
    }

    async fn read_range(
        &self,
        offset: u64,
        length: usize,
    ) -> Result<crate::network::protocols::smb::SmbReadRangeResult, String> {
        match self.read_range_once(offset, length).await {
            Ok(result) => Ok(result),
            Err(first_error) => {
                warn!(
                    "media gateway: SMB persistent read failed, reconnecting url={} offset={} length={} error={first_error}",
                    redact_url(&self.origin),
                    offset,
                    length
                );
                self.clear_playback_file();
                self.read_range_once(offset, length).await
            }
        }
    }

    async fn read_range_once(
        &self,
        offset: u64,
        length: usize,
    ) -> Result<crate::network::protocols::smb::SmbReadRangeResult, String> {
        self.ensure_open().await?;
        let file = self.file.clone();
        tauri::async_runtime::spawn_blocking(move || {
            let mut guard = file.lock().map_err(|error| error.to_string())?;
            let f = guard
                .as_mut()
                .ok_or_else(|| "SMB file is not open".to_string())?;
            f.read_range(offset, length)
        })
        .await
        .map_err(|error| format!("SMB read task failed: {error}"))?
    }

    async fn read_pipeline(
        &self,
        requests: &[(u64, u32)],
    ) -> Result<crate::network::protocols::smb::SmbReadRangeResult, String> {
        match self.read_pipeline_once(requests).await {
            Ok(result) => Ok(result),
            Err(first_error) => {
                warn!(
                    "media gateway: SMB pipeline read failed, reconnecting url={} error={first_error}",
                    redact_url(&self.origin),
                );
                self.clear_playback_file();
                self.read_pipeline_once(requests).await
            }
        }
    }

    async fn read_pipeline_once(
        &self,
        requests: &[(u64, u32)],
    ) -> Result<crate::network::protocols::smb::SmbReadRangeResult, String> {
        self.ensure_open().await?;
        let file = self.file.clone();
        let requests = requests.to_vec();
        tauri::async_runtime::spawn_blocking(move || {
            let mut guard = file.lock().map_err(|error| error.to_string())?;
            let f = guard
                .as_mut()
                .ok_or_else(|| "SMB file is not open".to_string())?;
            f.read_pipeline(&requests)
        })
        .await
        .map_err(|error| format!("SMB pipeline task failed: {error}"))?
    }

    async fn handle_smb_stream_source(
        &self,
        stream: &mut TcpStream,
        method: &str,
        range: Option<&str>,
    ) -> Result<(), String> {
        handle_smb_stream_source(self, stream, method, &self.origin, range).await
    }
}

impl MediaSourceBackend for SmbMediaSourceBackend {
    fn label(&self) -> &'static str {
        "smb"
    }

    fn origin(&self) -> &str {
        &self.origin
    }

    fn matches_loopback_smb_source(&self, origin: &str, open_url: &str) -> bool {
        self.allow_loopback_reuse && self.origin == origin && self.open_url == open_url
    }

    fn download_speed_meter(&self) -> &DownloadSpeedMeterHandle {
        &self.download_speed_meter
    }

    fn handle<'a>(
        &'a self,
        _app_handle: Option<&'a AppHandle>,
        stream: &'a mut TcpStream,
        method: &'a str,
        range: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move { self.handle_smb_stream_source(stream, method, range).await })
    }
}

enum RequestHeaderRead {
    Empty,
    Complete(Vec<u8>),
    TooLarge,
    Incomplete,
}

pub(crate) fn set_parallel_range_enabled(enabled: bool) {
    MEDIA_GATEWAY_PARALLEL_RANGE_ENABLED.store(enabled, Ordering::Release);
    info!(
        "media gateway: parallel range download {}",
        if enabled { "enabled" } else { "disabled" }
    );
}

fn parallel_range_enabled() -> bool {
    MEDIA_GATEWAY_PARALLEL_RANGE_ENABLED.load(Ordering::Acquire)
}

fn initialize_parallel_range_setting(app_handle: &AppHandle) {
    let enabled = crate::store::ui_state_store::load_setting_value(
        app_handle,
        PARALLEL_RANGE_SETTING_LABEL,
    )
    .ok()
    .flatten()
    .map(|value| !value.eq_ignore_ascii_case("off"))
    .unwrap_or(false);
    set_parallel_range_enabled(enabled);
}

pub(crate) fn create_loopback_media_url_with_headers(
    url: &str,
    headers: &[(String, String)],
    available_at: Option<i64>,
) -> Option<String> {
    let options = HttpSourceOptions { headers: headers.to_vec(), ..Default::default() };
    let mut backend = HttpMediaSourceBackend::new(parse_http_url(url)?, options);
    backend.available_at = available_at;
    let proxied = create_loopback_media_url_for_source(Arc::new(backend))?;
    info!("media gateway: rewrote yt-dlp stream url={}", redact_url(url));
    Some(proxied)
}

/// Creates the input passed to FFmpeg's custom AVIO bridge.  Unlike
/// a loopback proxy URL, this does not start or use the loopback listener.
pub(crate) fn create_ffmpeg_avio_input(
    app_handle: AppHandle,
    source_url: &str,
    headers: &[(String, String)],
    available_at: Option<i64>,
    download_speed_meter: DownloadSpeedMeterHandle,
) -> Result<FfmpegAvioInput, String> {
    let url = parse_http_url(source_url)
        .ok_or_else(|| "FFmpeg AVIO only accepts HTTP(S) sources".to_string())?;
    let options = HttpSourceOptions { headers: headers.to_vec(), ..Default::default() };
    Ok(FfmpegAvioInput {
        upstream: Arc::new(HttpUpstream::new(url, options)),
        available_at,
        app_handle,
        download_speed_meter,
    })
}

impl FfmpegAvioInput {
    pub(crate) fn open(
        &self,
        cancelled: Arc<AtomicBool>,
    ) -> Result<FfmpegByteStream, String> {
        Ok(FfmpegByteStream {
            upstream: self.upstream.clone(),
            available_at: self.available_at,
            client: build_blocking_client(&self.app_handle)?,
            response: None,
            position: 0,
            size: None,
            parallel_reader: None,
            parallel_slots: Arc::new(Semaphore::new(PARALLEL_RANGE_CONNECTIONS)),
            parallel_version: None,
            can_probe_parallel: true,
            cancelled,
            download_speed_recorder: DownloadSpeedRecorder::new(self.download_speed_meter.clone()),
        })
    }
}

impl FfmpegByteStream {
    pub(crate) fn read(&mut self, buffer: &mut [u8]) -> Result<usize, String> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err("FFmpeg input was cancelled".to_string());
        }
        if buffer.is_empty() {
            return Ok(0);
        }
        if self.size.is_some_and(|size| self.position >= size) {
            return Ok(0);
        }
        if self.parallel_reader.is_none() && self.response.is_none() {
            self.try_start_parallel_reader();
        }
        if let Some(reader) = self.parallel_reader.as_mut() {
            match reader.read_at(self.position, buffer) {
                Ok(read) => {
                    if read > 0 {
                        self.can_probe_parallel = false;
                    }
                    self.position = self.position.saturating_add(read as u64);
                    return Ok(read);
                }
                Err(error) => {
                    warn!(
                        "media gateway: disabling FFmpeg AVIO parallel range prefetch at offset={} error={error}",
                        self.position
                    );
                    self.parallel_reader = None;
                    if self.cancelled.load(Ordering::Acquire) {
                        return Err(error);
                    }
                }
            }
        }
        if self.response.is_none() {
            self.open_at(self.position)?;
        }

        for attempt in 0..=FETCH_REMOTE_MAX_RETRIES {
            let started_at = Instant::now();
            match self
                .response
                .as_mut()
                .expect("response was opened above")
                .read(buffer)
            {
                Ok(read) => {
                    self.download_speed_recorder
                        .record_transfer(read, started_at, Instant::now());
                    self.position = self.position.saturating_add(read as u64);
                    return Ok(read);
                }
                Err(error) if attempt < FETCH_REMOTE_MAX_RETRIES => {
                    debug!(
                        "media gateway: restarting FFmpeg AVIO range read at offset={} after error={error}",
                        self.position
                    );
                    self.response = None;
                    std::thread::sleep(FETCH_REMOTE_RETRY_DELAY);
                    self.open_at(self.position)?;
                }
                Err(error) => {
                    return Err(format!("media gateway response read failed: {error}"));
                }
            }
        }
        unreachable!("the retry loop always returns")
    }

    pub(crate) fn seek(&mut self, offset: i64, whence: i32) -> Result<i64, String> {
        const SEEK_SET: i32 = 0;
        const SEEK_CUR: i32 = 1;
        const SEEK_END: i32 = 2;
        const AVSEEK_SIZE: i32 = 0x10000;

        if whence == AVSEEK_SIZE {
            return self
                .size()
                .map(|size| size.min(i64::MAX as u64) as i64);
        }
        if self.cancelled.load(Ordering::Acquire) {
            return Err("FFmpeg input was cancelled".to_string());
        }
        let base = match whence & 0xffff {
            SEEK_SET => 0,
            SEEK_CUR => self.position,
            SEEK_END => self.size()?,
            _ => return Err("FFmpeg requested an unsupported seek mode".to_string()),
        };
        let position = if offset >= 0 {
            base.checked_add(offset as u64)
        } else {
            base.checked_sub(offset.unsigned_abs())
        }
        .ok_or_else(|| "FFmpeg requested an invalid input seek position".to_string())?;
        self.position = position;
        self.response = None;
        self.parallel_reader = None;
        Ok(position.min(i64::MAX as u64) as i64)
    }

    fn size(&mut self) -> Result<u64, String> {
        if let Some(size) = self.size {
            return Ok(size);
        }
        let response = self.request_at(0, Some(0))?;
        let size = response_size(&response, 0)?
            .ok_or_else(|| "media gateway source did not report a content length".to_string())?;
        self.size = Some(size);
        Ok(size)
    }

    fn open_at(&mut self, position: u64) -> Result<(), String> {
        // Before the decoder receives any bytes, a failed prefetch can fall back to a fresh stream.
        if self.can_probe_parallel && self.parallel_version.take().is_some() {
            self.size = None;
        }
        self.can_probe_parallel = false;
        let response = self.request_at(position, None)?;
        if position > 0 && response.status() != StatusCode::PARTIAL_CONTENT {
            return Err("media gateway source does not support byte-range seeking".to_string());
        }
        if self.parallel_version.is_some() {
            let size = self.size.expect("parallel reader recorded the full content length");
            validate_range_response(
                response.status(),
                response.headers(),
                ByteRange { start: position, end: size - 1 },
                size,
            )?;
        } else if let Some(size) = response_size(&response, position)? {
            self.size = Some(size);
        }
        self.response = Some(response);
        Ok(())
    }

    fn request_at(&self, position: u64, end: Option<u64>) -> Result<BlockingResponse, String> {
        self.range_request().fetch(position, end, None)
    }

    fn range_request(&self) -> FfmpegRangeRequest {
        FfmpegRangeRequest {
            upstream: self.upstream.clone(),
            available_at: self.available_at,
            client: self.client.clone(),
            cancelled: self.cancelled.clone(),
            version: self.parallel_version.clone(),
        }
    }

    fn try_start_parallel_reader(&mut self) {
        // Old workers may still be unwinding after a seek. Use the normal stream
        // if they hold all of the prefetch slots.
        if self.parallel_slots.available_permits() == 0
            || !parallel_range_enabled()
            || is_parallel_range_excluded_url(self.upstream.url.as_str())
        {
            return;
        }
        if self.parallel_version.is_none() {
            if !self.can_probe_parallel {
                return;
            }
            let Ok(response) = self.request_at(0, Some(0)) else {
                return;
            };
            let Some(version) = RangeVersion::from_response(response.url(), response.headers()) else {
                return;
            };
            let Ok(Some(size)) = response_size(&response, 0) else {
                return;
            };
            let probe_range = ByteRange { start: 0, end: 0 };
            if size < PARALLEL_RANGE_MIN_BYTES
                || validate_range_response(response.status(), response.headers(), probe_range, size)
                    .is_err()
            {
                return;
            }
            self.size = Some(size);
            self.parallel_version = Some(version);
        }
        let size = self.size.expect("parallel reader recorded the full content length");
        self.parallel_reader = Some(ParallelRangeReader::new(
            self.range_request(),
            size,
            self.parallel_slots.clone(),
            self.download_speed_recorder.clone(),
        ));
        debug!(
            "media gateway: enabled FFmpeg AVIO parallel range prefetch url={} size={} chunk={} connections={}",
            redact_url(self.upstream.url.as_str()),
            size,
            PARALLEL_RANGE_CHUNK_BYTES,
            PARALLEL_RANGE_CONNECTIONS,
        );
    }
}

impl FfmpegRangeRequest {
    fn fetch(
        &self,
        position: u64,
        end: Option<u64>,
        reader_cancelled: Option<&AtomicBool>,
    ) -> Result<BlockingResponse, String> {
        wait_until_source_available_blocking(
            self.upstream.url.as_str(),
            self.available_at,
            &self.cancelled,
        )?;
        let range = end.map_or_else(
            || format!("bytes={position}-"),
            |end| format!("bytes={position}-{end}"),
        );
        let mut last_error = String::new();
        let mut retry_delay = FETCH_REMOTE_RETRY_DELAY;
        let cancelled = || {
            self.cancelled.load(Ordering::Acquire)
                || reader_cancelled.is_some_and(|state| state.load(Ordering::Acquire))
        };
        for attempt in 0..=FETCH_REMOTE_MAX_RETRIES {
            if cancelled() {
                return Err("FFmpeg input was cancelled".to_string());
            }
            if attempt > 0 {
                std::thread::sleep(retry_delay);
                if cancelled() {
                    return Err("FFmpeg input was cancelled".to_string());
                }
            }
            match send_blocking_http_request(
                &self.client,
                Method::GET,
                &self.upstream,
                Some(&range),
                self.version.as_ref().map(|version| &version.etag),
                UPSTREAM_READ_TIMEOUT,
                cancelled,
            ) {
                Ok(response) if response.status().is_success() => {
                    if let Some(version) = &self.version {
                        version.validate(response.status(), response.url(), response.headers())?;
                    }
                    return Ok(response);
                }
                Ok(response) => {
                    let status = response.status();
                    let retry_after = retryable_upstream_status(status)
                        .then(|| blocking_retry_after_delay(&response))
                        .flatten();
                    if attempt < FETCH_REMOTE_MAX_RETRIES && retry_after.is_some() {
                        retry_delay = retry_after.expect("checked above");
                        debug!(
                            "media gateway: honoring upstream Retry-After for FFmpeg AVIO status={} delay_ms={} url={}",
                            status,
                            retry_delay.as_millis(),
                            redact_url(self.upstream.url.as_str()),
                        );
                        continue;
                    }
                    return Err(format!(
                        "media gateway upstream returned HTTP {status} for byte range {range}",
                    ));
                }
                Err(HttpRequestError::Transport(error)) => {
                    last_error = error.to_string();
                    retry_delay = FETCH_REMOTE_RETRY_DELAY;
                    if !error.is_connect() && !error.is_request() {
                        break;
                    }
                }
                Err(error) => return Err(error.message()),
            }
        }
        Err(format!("media gateway range request failed: {last_error}"))
    }
}

impl ParallelRangeReader {
    fn new(
        request: FfmpegRangeRequest,
        size: u64,
        slots: Arc<Semaphore>,
        download_speed_recorder: DownloadSpeedRecorder,
    ) -> Self {
        let (sender, receiver) = mpsc::channel();
        Self {
            request,
            size,
            chunks: BTreeMap::new(),
            pending: HashSet::new(),
            slots,
            cancelled: Arc::new(AtomicBool::new(false)),
            receiver,
            sender,
            download_speed_recorder,
        }
    }

    fn read_at(&mut self, position: u64, buffer: &mut [u8]) -> Result<usize, String> {
        if position >= self.size {
            return Ok(0);
        }
        let chunk_start = position / PARALLEL_RANGE_CHUNK_BYTES * PARALLEL_RANGE_CHUNK_BYTES;
        self.schedule_window(chunk_start)?;
        loop {
            if let Some(chunk) = self.chunks.get(&chunk_start) {
                let chunk_offset = position.saturating_sub(chunk_start) as usize;
                if chunk_offset >= chunk.bytes.len() {
                    return Err("parallel range chunk ended before the requested offset".to_string());
                }
                let read = buffer.len().min(chunk.bytes.len() - chunk_offset);
                buffer[..read].copy_from_slice(&chunk.bytes[chunk_offset..chunk_offset + read]);
                if chunk_offset + read == chunk.bytes.len() {
                    self.chunks.remove(&chunk_start);
                }
                return Ok(read);
            }
            match self.receiver.recv_timeout(Duration::from_millis(100)) {
                Ok(result) => {
                    self.pending.remove(&result.start);
                    self.chunks.insert(result.start, result.data?);
                    self.schedule_window(chunk_start)?;
                }
                Err(mpsc::RecvTimeoutError::Timeout) if self.request.cancelled.load(Ordering::Acquire) => {
                    return Err("FFmpeg input was cancelled".to_string());
                }
                Err(mpsc::RecvTimeoutError::Timeout) => self.schedule_window(chunk_start)?,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("parallel range workers stopped unexpectedly".to_string());
                }
            }
        }
    }

    fn schedule_window(&mut self, window_start: u64) -> Result<(), String> {
        for index in 0..PARALLEL_RANGE_CONNECTIONS {
            let start = window_start.saturating_add(index as u64 * PARALLEL_RANGE_CHUNK_BYTES);
            if start >= self.size || self.chunks.contains_key(&start) || self.pending.contains(&start) {
                continue;
            }
            // A seek drops the reader, but its blocking workers can still be returning from I/O.
            let Ok(permit) = self.slots.clone().try_acquire_owned() else {
                break;
            };
            let range = ByteRange::chunk(start, self.size - 1);
            let total_size = self.size;
            let request = self.request.clone();
            let sender = self.sender.clone();
            let cancelled = self.cancelled.clone();
            let recorder = self.download_speed_recorder.clone();
            std::thread::Builder::new()
                .spawn(move || {
                    let data = fetch_blocking_parallel_range(
                        &request, range, total_size, &cancelled, &recorder,
                    )
                    .map(|bytes| ParallelRangeChunk { bytes, _permit: permit });
                    let _ = sender.send(ParallelRangeResult { start, data });
                })
                .map_err(|error| format!("failed to start an FFmpeg range worker: {error}"))?;
            self.pending.insert(start);
        }
        Ok(())
    }
}

impl Drop for ParallelRangeReader {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
    }
}

fn fetch_blocking_parallel_range(
    request: &FfmpegRangeRequest,
    range: ByteRange,
    total_size: u64,
    reader_cancelled: &AtomicBool,
    recorder: &DownloadSpeedRecorder,
) -> Result<Vec<u8>, String> {
    let check_cancelled = || {
        if reader_cancelled.load(Ordering::Acquire) || request.cancelled.load(Ordering::Acquire) {
            return Err("FFmpeg input was cancelled".to_string());
        }
        Ok(())
    };
    check_cancelled()?;
    let mut response = request.fetch(range.start, Some(range.end), Some(reader_cancelled))?;
    validate_range_response(response.status(), response.headers(), range, total_size)?;

    let expected_size = range.len() as usize;
    let mut bytes = vec![0; expected_size + 1];
    let mut received = 0;
    while received < bytes.len() {
        check_cancelled()?;
        let started_at = Instant::now();
        let read = response
            .read(&mut bytes[received..])
            .map_err(|error| format!("parallel range body read failed: {error}"))?;
        if read == 0 {
            break;
        }
        recorder.record_transfer(read, started_at, Instant::now());
        received += read;
    }
    if received != expected_size {
        return Err(format!(
            "upstream range body length differs from Content-Range: expected {expected_size} bytes, received {received}",
        ));
    }
    bytes.truncate(expected_size);
    Ok(bytes)
}

fn response_size(response: &BlockingResponse, requested_start: u64) -> Result<Option<u64>, String> {
    if response.status() == StatusCode::PARTIAL_CONTENT {
        let (start, end, total) = response
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|value| value.to_str().ok())
            .and_then(parse_content_range)
            .ok_or_else(|| "media gateway returned an invalid Content-Range header".to_string())?;
        if start != requested_start {
            return Err(format!(
                "media gateway range response started at {start}, expected {requested_start}"
            ));
        }
        validate_range_response(response.status(), response.headers(), ByteRange { start, end }, total)?;
        return Ok(Some(total));
    }
    Ok(response
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .and_then(|length| requested_start.checked_add(length)))
}

fn build_blocking_client(app_handle: &AppHandle) -> Result<BlockingClient, String> {
    let proxy_key = crate::network::proxy::current_proxy_key(app_handle)?;
    let builder = BlockingClient::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(UPSTREAM_READ_TIMEOUT)
        .pool_idle_timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .referer(false)
        .no_gzip()
        .no_brotli()
        .no_zstd()
        .no_deflate();
    let builder = if let Some(proxy_url) = proxy_key.as_deref() {
        let proxy = reqwest::Proxy::all(proxy_url).map_err(|error| error.to_string())?;
        builder.proxy(proxy)
    } else {
        builder
    };
    builder.build().map_err(|error| error.without_url().to_string())
}

pub(crate) fn start_loopback_listener(app_handle: AppHandle) -> Result<(), String> {
    initialize_parallel_range_setting(&app_handle);

    if LOOPBACK_MEDIA_BASE_URL.get().is_some() {
        return Ok(());
    }

    let listener = StdTcpListener::bind(("127.0.0.1", 0)).map_err(|error| error.to_string())?;
    let addr = listener.local_addr().map_err(|error| error.to_string())?;
    listener
        .set_nonblocking(true)
        .map_err(|error| error.to_string())?;

    let base_url = format!("http://{addr}");
    let _ = LOOPBACK_MEDIA_BASE_URL.set(base_url);

    std::thread::Builder::new()
        .name("soia-media-gateway".to_string())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_io()
                .enable_time()
                .thread_name("soia-media-gateway-worker")
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    warn!("media gateway: failed to create async runtime: {error}");
                    return;
                }
            };
            runtime.block_on(async move {
                match TcpListener::from_std(listener) {
                    Ok(listener) => serve_loopback(listener, app_handle).await,
                    Err(error) => warn!("media gateway: failed to adopt listener: {error}"),
                }
            });
        })
        .map_err(|error| error.to_string())?;

    info!("media gateway: loopback listener on http://{addr}");
    Ok(())
}

#[allow(dead_code)]
fn start_lan_listener(app_handle: AppHandle) -> Result<u16, String> {
    if let Some(port) = LAN_MEDIA_PORT.get() {
        return Ok(*port);
    }

    let listener = StdTcpListener::bind(("0.0.0.0", 0)).map_err(|error| error.to_string())?;
    let addr = listener.local_addr().map_err(|error| error.to_string())?;
    listener
        .set_nonblocking(true)
        .map_err(|error| error.to_string())?;
    let port = addr.port();
    std::thread::Builder::new()
        .name("soia-cast-media-gateway".to_string())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_io()
                .enable_time()
                .thread_name("soia-cast-media-gateway-worker")
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    warn!("media gateway: failed to create LAN runtime: {error}");
                    return;
                }
            };
            runtime.block_on(async move {
                match TcpListener::from_std(listener) {
                    Ok(listener) => {
                        tokio::spawn(async {
                            loop {
                                tokio::time::sleep(CAST_MEDIA_LEASE_CLEANUP_INTERVAL).await;
                                cleanup_expired_cast_media_leases();
                            }
                        });
                        serve_lan(listener, app_handle).await;
                    }
                    Err(error) => warn!("media gateway: failed to adopt LAN listener: {error}"),
                }
            });
        })
        .map_err(|error| error.to_string())?;
    let _ = LAN_MEDIA_PORT.set(port);
    info!("media gateway: LAN listener bound on port {port}");
    Ok(port)
}

pub(crate) fn create_loopback_https_media_url(url: &str) -> Option<String> {
    if !is_https_url(url) {
        return None;
    }
    create_loopback_http_media_url(url)
}

pub(crate) fn create_loopback_http_media_url(url: &str) -> Option<String> {
    create_loopback_http_media_url_with_options(url, HttpSourceOptions::default())
}

pub(crate) fn create_loopback_http_media_url_with_options(
    url: &str,
    options: HttpSourceOptions,
) -> Option<String> {
    let backend = HttpMediaSourceBackend::new(parse_http_url(url)?, options);
    let proxied = create_loopback_media_url_for_source(Arc::new(backend))?;
    info!("media gateway: rewrote HTTP stream url={}", redact_url(url));
    Some(proxied)
}

pub(crate) fn create_loopback_smb_media_url(open_url: &str) -> Option<String> {
    let origin = smb_media_origin(open_url)?;
    let base = LOOPBACK_MEDIA_BASE_URL.get()?;
    let mut registry = media_source_registry().lock().ok()?;
    let token = register_loopback_smb_source(&mut registry, origin, open_url);
    Some(format!("{base}/stream/{token}"))
}

fn register_loopback_smb_source(
    registry: &mut MediaSourceRegistry,
    origin: String,
    open_url: &str,
) -> String {
    let matching_token = registry.find_token_matching(|backend| {
        backend.matches_loopback_smb_source(&origin, open_url)
    });
    if let Some(token) = matching_token {
        debug!("media gateway: reused SMB backend url={}", redact_url(&origin));
        return token;
    }
    info!("media gateway: rewrote SMB stream url={}", redact_url(&origin));
    let token = uuid::Uuid::now_v7().to_string();
    registry.insert(
        token.clone(),
        Arc::new(SmbMediaSourceBackend::new(origin, open_url.to_string(), true)),
    );
    token
}

/// Registers an HTTP(S) source for one receiver and returns an opaque LAN URL. This endpoint is
/// intentionally not a general-purpose URL proxy: the source is fixed before the lease exists.
#[allow(dead_code)]
pub(crate) fn create_cast_http_media_url(
    app_handle: AppHandle,
    session_id: &str,
    receiver_ip: Ipv4Addr,
    source_url: &str,
    options: HttpSourceOptions,
) -> Result<String, String> {
    let source_url = parse_http_url(source_url)
        .ok_or_else(|| "cast media gateway only accepts HTTP(S) media sources".to_string())?;
    create_cast_media_url_for_backend(
        app_handle,
        session_id,
        receiver_ip,
        |endpoint| Arc::new(HttpMediaSourceBackend::for_cast(source_url, endpoint, options)),
    )
}

/// Creates a LAN URL for one pre-validated local video file. The request path can never select a
/// different file; the only file path remains encapsulated by the backend instance.
#[allow(dead_code)]
pub(crate) fn create_cast_local_file_media_url(
    app_handle: AppHandle,
    session_id: &str,
    receiver_ip: Ipv4Addr,
    file_path: &Path,
) -> Result<String, String> {
    let backend = LocalFileMediaSourceBackend::new(file_path)?;
    create_cast_media_url_for_backend(app_handle, session_id, receiver_ip, move |_| Arc::new(backend))
}

pub(crate) fn create_cast_hls_cmaf_media_url(
    app_handle: AppHandle,
    session_id: &str,
    receiver_ip: Ipv4Addr,
    video_url: &str,
    audio_url: &str,
    video_headers: &[(String, String)],
    audio_headers: &[(String, String)],
    video_available_at: Option<i64>,
    audio_available_at: Option<i64>,
) -> Result<String, String> {
    if parse_http_url(video_url).is_none() || parse_http_url(audio_url).is_none() {
        return Err("cast CMAF source URLs must be HTTP(S)".to_string());
    }
    let download_speed_meter = new_download_speed_meter();
    let video_input = create_ffmpeg_avio_input(
        app_handle.clone(),
        video_url,
        video_headers,
        video_available_at,
        download_speed_meter.clone(),
    )?;
    let audio_input = create_ffmpeg_avio_input(
        app_handle.clone(),
        audio_url,
        audio_headers,
        audio_available_at,
        download_speed_meter.clone(),
    )?;
    let session = backends::HlsCmafSession::new(
        video_url.to_string(),
        video_input,
        audio_input,
        download_speed_meter,
    )?;
    create_cast_media_url_for_backend(app_handle, session_id, receiver_ip, move |endpoint| {
        Arc::new(HlsCmafMediaSourceBackend::new(session, endpoint))
    })
}

pub(crate) fn create_cast_progressive_remux_media_url(
    app_handle: AppHandle,
    session_id: &str,
    receiver_ip: Ipv4Addr,
    output_format: ProgressiveRemuxFormat,
    video_url: &str,
    audio_url: &str,
    video_headers: &[(String, String)],
    audio_headers: &[(String, String)],
    video_available_at: Option<i64>,
    audio_available_at: Option<i64>,
) -> Result<String, String> {
    if parse_http_url(video_url).is_none() || parse_http_url(audio_url).is_none() {
        return Err("cast progressive remux source URLs must be HTTP(S)".to_string());
    }
    let download_speed_meter = new_download_speed_meter();
    let video_input = create_ffmpeg_avio_input(
        app_handle.clone(),
        video_url,
        video_headers,
        video_available_at,
        download_speed_meter.clone(),
    )?;
    let audio_input = create_ffmpeg_avio_input(
        app_handle.clone(),
        audio_url,
        audio_headers,
        audio_available_at,
        download_speed_meter.clone(),
    )?;
    let backend = backends::ProgressiveRemuxBackend::new(
        output_format,
        video_url.to_string(),
        video_input,
        audio_input,
        download_speed_meter,
    );
    create_cast_media_url_for_backend(app_handle, session_id, receiver_ip, move |_| {
        Arc::new(backend)
    })
}

#[allow(dead_code)]
pub(crate) fn create_cast_smb_media_url(
    app_handle: AppHandle,
    session_id: &str,
    receiver_ip: Ipv4Addr,
    open_url: &str,
) -> Result<String, String> {
    let origin = smb_media_origin(open_url)
        .ok_or_else(|| "cast media gateway only accepts SMB media sources".to_string())?;
    create_cast_media_url_for_backend(
        app_handle,
        session_id,
        receiver_ip,
        move |_| Arc::new(SmbMediaSourceBackend::new(origin, open_url.to_string(), false)),
    )
}

fn create_cast_media_url_for_backend<F>(
    app_handle: AppHandle,
    session_id: &str,
    receiver_ip: Ipv4Addr,
    create_backend: F,
) -> Result<String, String>
where
    F: FnOnce(CastMediaEndpoint) -> Arc<dyn MediaSourceBackend>,
{
    cleanup_expired_cast_media_leases();
    let port = match start_lan_listener(app_handle) {
        Ok(port) => port,
        Err(error) => return Err(error),
    };
    let local_ip = match crate::network::local_address::local_ipv4_for_target(receiver_ip) {
        Ok(ip) => ip,
        Err(error) => return Err(error),
    };
    let endpoint = CastMediaEndpoint {
        public_base_url: format!("http://{local_ip}:{port}"),
        lease_token: uuid::Uuid::new_v4().to_string(),
    };
    let source_id = register_media_source(create_backend(endpoint.clone()))
        .ok_or_else(|| "failed to register cast media source".to_string())?;
    let lease = CastMediaLease::new_with_token(
        endpoint.lease_token,
        session_id.to_string(),
        source_id.clone(),
        IpAddr::V4(receiver_ip),
        CAST_MEDIA_LEASE_TTL,
    );
    let media_path = lease.media_path();
    if let Err(error) = cast_media_leases()
        .lock()
        .map_err(|error| error.to_string())?
        .insert(lease)
    {
        remove_media_sources(vec![source_id]);
        return Err(error);
    }
    Ok(format!("{}{media_path}", endpoint.public_base_url))
}

/// Revokes every LAN URL and source backend belonging to a cast session.
#[allow(dead_code)]
pub(crate) fn revoke_cast_media_session(session_id: &str) {
    let revoked = cast_media_leases()
        .lock()
        .map(|mut leases| leases.revoke_session(session_id))
        .unwrap_or_default();
    release_cast_media_leases(revoked);
}

/// Observes completed byte delivery for the active lease's primary local MP4 source.
/// The token changes when a new GET begins and can be checked against later observations.
pub(crate) fn cast_local_file_tail_delivery(session_id: &str) -> Option<u64> {
    let leases = cast_media_leases().lock().ok()?;
    let source_id = leases.active_primary_source(session_id)?;
    let backend = media_source_registry().lock().ok()?.get(source_id)?;
    backend.local_file_tail_delivery()
}

fn parse_http_url(raw: &str) -> Option<Url> {
    let url = Url::parse(raw).ok()?;
    matches!(url.scheme(), "http" | "https").then_some(url)
}

fn is_https_url(raw: &str) -> bool {
    let Ok(url) = Url::parse(raw) else {
        return false;
    };
    url.scheme() == "https"
}

fn smb_media_origin(open_url: &str) -> Option<String> {
    let mut url = Url::parse(open_url).ok()?;
    if url.scheme() != "smb" {
        return None;
    }
    url.set_password(None).ok()?;
    url.set_username("").ok()?;
    Some(url.to_string())
}

fn media_source_registry() -> &'static Mutex<MediaSourceRegistry> {
    MEDIA_SOURCE_REGISTRY.get_or_init(|| Mutex::new(MediaSourceRegistry::new()))
}

fn remove_media_sources(source_ids: impl IntoIterator<Item = String>) {
    let removed_backends = {
        let Ok(mut sources) = media_source_registry().lock() else {
            return;
        };
        source_ids
            .into_iter()
            .filter_map(|source_id| sources.remove(&source_id))
            .collect::<Vec<_>>()
    };
    for backend in &removed_backends {
        backend.shutdown();
    }
}

fn release_cast_media_leases(leases: impl IntoIterator<Item = CastMediaLease>) {
    let source_ids = leases
        .into_iter()
        .flat_map(|lease| lease.source_ids().to_vec())
        .collect::<Vec<_>>();
    remove_media_sources(source_ids);
}

fn cleanup_expired_cast_media_leases() {
    let expired = cast_media_leases()
        .lock()
        .map(|mut leases| leases.purge_expired(Instant::now()))
        .unwrap_or_default();
    release_cast_media_leases(expired);
}

#[allow(dead_code)]
fn cast_media_leases() -> &'static Mutex<CastMediaLeaseRegistry> {
    CAST_MEDIA_LEASES.get_or_init(|| Mutex::new(CastMediaLeaseRegistry::new()))
}

pub(crate) fn download_speed_bps() -> f64 {
    ACTIVE_MEDIA_SOURCES
        .get_or_init(|| Mutex::new(None))
        .lock()
        .ok()
        .and_then(|backends| backends.as_ref().cloned())
        .map(|backends| {
            backends
                .iter()
                .filter_map(|backend| {
                    backend
                        .download_speed_meter()
                        .lock()
                        .ok()
                        .map(|meter| meter.speed_bps())
                })
                .sum()
        })
        .unwrap_or(0.0)
}

pub(crate) fn begin_download_speed_activation(url: &str) -> DownloadSpeedActivation {
    let backends = media_sources_for_playback_url(url);
    let previous_meters = backends
        .iter()
        .filter_map(|backend| {
            let meter = backend.download_speed_meter().clone();
            let previous_meter = meter.lock().ok().map(|mut current_meter| {
                let previous_meter = current_meter.clone();
                current_meter.begin_generation();
                previous_meter
            });
            previous_meter.map(|previous_meter| (meter, previous_meter))
        })
        .collect();
    let previous_backends = ACTIVE_MEDIA_SOURCES
        .get_or_init(|| Mutex::new(None))
        .lock()
        .ok()
        .and_then(|mut active_backends| {
            std::mem::replace(&mut *active_backends, (!backends.is_empty()).then_some(backends))
        });
    DownloadSpeedActivation {
        previous_backends,
        previous_meters,
        committed: false,
    }
}

pub(crate) fn begin_download_speed_generation() -> Option<DownloadSpeedGeneration> {
    let backends = ACTIVE_MEDIA_SOURCES
        .get_or_init(|| Mutex::new(None))
        .lock()
        .ok()
        .and_then(|backends| backends.as_ref().cloned())?;
    let previous_meters = backends
        .iter()
        .filter_map(|backend| {
            let meter = backend.download_speed_meter().clone();
            let previous_meter = meter.lock().ok().map(|mut current_meter| {
                let previous_meter = current_meter.clone();
                current_meter.begin_generation();
                previous_meter
            });
            previous_meter.map(|previous_meter| (meter, previous_meter))
        })
        .collect::<Vec<_>>();
    if previous_meters.is_empty() {
        return None;
    }
    Some(DownloadSpeedGeneration {
        previous_meters,
        committed: false,
    })
}

pub(crate) fn is_loopback_media_url(url: &str) -> bool {
    let Some(base_url) = LOOPBACK_MEDIA_BASE_URL.get() else {
        return false;
    };
    let (Ok(base), Ok(candidate)) = (Url::parse(base_url), Url::parse(url)) else {
        return false;
    };
    base.scheme() == candidate.scheme()
        && base.host_str() == candidate.host_str()
        && base.port_or_known_default() == candidate.port_or_known_default()
        && candidate.path().starts_with("/stream/")
}

fn create_loopback_media_url_for_source(backend: Arc<dyn MediaSourceBackend>) -> Option<String> {
    let base = LOOPBACK_MEDIA_BASE_URL.get()?;
    let token = register_media_source(backend)?;
    Some(format!("{base}/stream/{token}"))
}

fn register_media_source(backend: Arc<dyn MediaSourceBackend>) -> Option<String> {
    let token = uuid::Uuid::now_v7().to_string();
    media_source_registry().lock().ok()?.insert(token.clone(), backend);
    Some(token)
}

pub(crate) fn network_disc_device(url: &str) -> Option<(&'static str, &str)> {
    [("dvd://longest/", "soia-dvd"), ("bluray://longest/", "soia-bluray")]
        .into_iter()
        .find_map(|(prefix, protocol)| {
            let device_url = url.strip_prefix(prefix)?;
            is_loopback_media_url(device_url).then_some((protocol, device_url))
        })
}

fn media_sources_for_playback_url(url: &str) -> Vec<Arc<dyn MediaSourceBackend>> {
    let urls = if url.starts_with("edl://") {
        edl_stream_urls(url)
    } else if let Some((_, device_url)) = network_disc_device(url) {
        vec![device_url]
    } else {
        vec![url]
    };
    urls.into_iter()
        .filter_map(media_source_for_loopback_url)
        .fold(Vec::new(), |mut backends, backend| {
            if !backends.iter().any(|existing| Arc::ptr_eq(existing, &backend)) {
                backends.push(backend);
            }
            backends
        })
}

fn media_source_for_loopback_url(url: &str) -> Option<Arc<dyn MediaSourceBackend>> {
    let target = Url::parse(url).ok()?.path().to_string();
    let token = target.strip_prefix("/stream/")?.trim();
    (!token.is_empty()).then(|| media_source_registry().lock().ok()?.get(token))?
}

fn edl_stream_urls(value: &str) -> Vec<&str> {
    let mut urls = Vec::new();
    let mut rest = value.strip_prefix("edl://").unwrap_or(value);
    while let Some(marker_start) = rest.find('%') {
        rest = &rest[marker_start + 1..];
        let Some(length_end) = rest.find('%') else {
            break;
        };
        let Ok(length) = rest[..length_end].parse::<usize>() else {
            continue;
        };
        rest = &rest[length_end + 1..];
        if rest.len() < length {
            break;
        }
        let (url, remaining) = rest.split_at(length);
        urls.push(url);
        rest = remaining;
    }
    urls
}

fn lookup_media_source(target: &str) -> Option<Arc<dyn MediaSourceBackend>> {
    if let Some(remote_url) = parse_remote_url(target) {
        return Some(Arc::new(HttpMediaSourceBackend::new(
            parse_http_url(&remote_url)?,
            HttpSourceOptions::default(),
        )));
    }
    let path = target.split_once('?').map(|(path, _)| path).unwrap_or(target);
    let token = path.strip_prefix("/stream/")?.trim();
    if token.is_empty() {
        return None;
    }
    media_source_registry().lock().ok()?.get(token)
}

fn redact_url(raw: &str) -> String {
    let Ok(mut url) = Url::parse(raw) else {
        return raw.to_string();
    };
    clear_url_userinfo(&mut url);
    url.set_query(None);
    url.set_fragment(None);
    url.to_string()
}

fn is_client_disconnect_error(error: &str) -> bool {
    error.contains("Broken pipe")
        || error.contains("Connection reset by peer")
        || error.contains("connection reset by peer")
}

async fn serve_loopback(listener: TcpListener, app_handle: AppHandle) {
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                let app_handle = app_handle.clone();
                tokio::spawn(async move {
                    if let Err(error) = handle_connection(stream, &app_handle).await {
                        if is_client_disconnect_error(&error) {
                            debug!("media gateway: client disconnected: {error}");
                        } else {
                            warn!("media gateway: request failed: {error}");
                        }
                    }
                });
            }
            Err(error) => warn!("media gateway: accept failed: {error}"),
        }
    }
}

#[allow(dead_code)]
async fn serve_lan(listener: TcpListener, app_handle: AppHandle) {
    loop {
        match listener.accept().await {
            Ok((stream, peer_addr)) => {
                let app_handle = app_handle.clone();
                tokio::spawn(async move {
                    if let Err(error) = handle_lan_connection(stream, peer_addr.ip(), &app_handle).await {
                        if is_client_disconnect_error(&error) {
                            debug!("media gateway: LAN client disconnected: {error}");
                        } else {
                            warn!("media gateway: LAN request failed: {error}");
                        }
                    }
                });
            }
            Err(error) => warn!("media gateway: LAN accept failed: {error}"),
        }
    }
}

#[allow(dead_code)]
async fn handle_lan_connection(
    stream: TcpStream,
    client_ip: IpAddr,
    app_handle: &AppHandle,
) -> Result<(), String> {
    handle_lan_connection_with_context(stream, client_ip, Some(app_handle)).await
}

async fn handle_lan_connection_with_context(
    mut stream: TcpStream,
    client_ip: IpAddr,
    app_handle: Option<&AppHandle>,
) -> Result<(), String> {
    cleanup_expired_cast_media_leases();
    let request_bytes = match read_request_header(&mut stream).await? {
        RequestHeaderRead::Empty => return Ok(()),
        RequestHeaderRead::Complete(bytes) => bytes,
        RequestHeaderRead::TooLarge => {
            write_status(&mut stream, 431, "Request Header Fields Too Large", b"request header too large").await?;
            return Ok(());
        }
        RequestHeaderRead::Incomplete => {
            write_status(&mut stream, 400, "Bad Request", b"incomplete request header").await?;
            return Ok(());
        }
    };
    let request = String::from_utf8_lossy(&request_bytes);
    let (method, target, range) = parse_request(&request)?;
    if method != "GET" && method != "HEAD" {
        write_status(&mut stream, 405, "Method Not Allowed", b"method not allowed").await?;
        return Ok(());
    }
    let Some(route) = parse_cast_media_route(&target) else {
        write_status(&mut stream, 404, "Not Found", b"cast media not found").await?;
        return Ok(());
    };
    let source_id = cast_media_leases()
        .lock()
        .ok()
        .and_then(|mut leases| {
            let lease = leases.authorize(route.lease_token, client_ip)?;
            match route.source_id {
                Some(source_id) if lease.contains_source(source_id) => Some(source_id.to_string()),
                Some(_) => None,
                None => Some(lease.source_id.clone()),
            }
        });
    let Some(source_id) = source_id else {
        write_status(&mut stream, 404, "Not Found", b"cast media not found").await?;
        return Ok(());
    };
    let Some(backend) = media_source_registry().lock().ok().and_then(|mut backends| backends.get(&source_id)) else {
        write_status(&mut stream, 410, "Gone", b"cast media unavailable").await?;
        return Ok(());
    };
    backend
        .handle(app_handle, &mut stream, &method, range.as_deref())
        .await
}

#[allow(dead_code)]
fn parse_cast_media_token(target: &str) -> Option<&str> {
    match parse_cast_media_route(target)? {
        CastMediaRoute {
            lease_token,
            source_id: None,
        } => Some(lease_token),
        CastMediaRoute { source_id: Some(_), .. } => None,
    }
}

struct CastMediaRoute<'a> {
    lease_token: &'a str,
    source_id: Option<&'a str>,
}

fn parse_cast_media_route(target: &str) -> Option<CastMediaRoute<'_>> {
    if target.contains('?') {
        return None;
    }
    let value = target.strip_prefix("/cast/")?;
    if let Some(token) = value.strip_suffix("/media") {
        return (!token.is_empty() && !token.contains('/')).then_some(CastMediaRoute {
            lease_token: token,
            source_id: None,
        });
    }
    let (token, source_id) = value.split_once("/resource/")?;
    (!token.is_empty() && !source_id.is_empty() && !token.contains('/') && !source_id.contains('/'))
        .then_some(CastMediaRoute {
            lease_token: token,
            source_id: Some(source_id),
        })
}

async fn handle_connection(mut stream: TcpStream, app_handle: &AppHandle) -> Result<(), String> {
    let request_bytes = match read_request_header(&mut stream).await? {
        RequestHeaderRead::Empty => return Ok(()),
        RequestHeaderRead::Complete(bytes) => bytes,
        RequestHeaderRead::TooLarge => {
            write_status(
                &mut stream,
                431,
                "Request Header Fields Too Large",
                b"request header too large",
            )
            .await?;
            return Ok(());
        }
        RequestHeaderRead::Incomplete => {
            write_status(&mut stream, 400, "Bad Request", b"incomplete request header").await?;
            return Ok(());
        }
    };

    let request = String::from_utf8_lossy(&request_bytes);
    let (method, target, range) = parse_request(&request)?;
    if method != "GET" && method != "HEAD" {
        write_status(&mut stream, 405, "Method Not Allowed", b"method not allowed").await?;
        return Ok(());
    }

    let Some(backend) = lookup_media_source(&target) else {
        write_status(&mut stream, 400, "Bad Request", b"missing stream source").await?;
        return Ok(());
    };

    debug!(
        "media gateway: dispatch backend={} origin={}",
        backend.label(),
        redact_url(backend.origin())
    );
    backend
        .handle(Some(app_handle), &mut stream, &method, range.as_deref())
        .await
}

async fn handle_http_stream_source(
    app_handle: Option<&AppHandle>,
    stream: &mut TcpStream,
    method: &str,
    range: Option<&str>,
    backend: &HttpMediaSourceBackend,
) -> Result<(), String> {
    let upstream = &backend.upstream;
    let remote_url = upstream.url.as_str();
    let download_speed_recorder = DownloadSpeedRecorder::new(backend.download_speed_meter.clone());
    debug!("media gateway: fetch {}", redact_url(remote_url));

    let fetched = async {
        wait_until_source_available(remote_url, backend.available_at).await;
        let client = build_client(app_handle, upstream.tls_certificate.as_deref())?;
        let response = fetch_remote(&client, upstream, range).await?;
        Ok::<_, String>((client, response))
    };
    let (client, response) = match fetched.await {
        Ok(upstream) => upstream,
        Err(error) => {
            warn!(
                "media gateway: upstream fetch failed url={} error={error}",
                redact_url(remote_url)
            );
            write_status(stream, 502, "Bad Gateway", b"upstream fetch failed").await?;
            return Ok(());
        }
    };
    let status = response.status();
    if !status.is_success() {
        let code = status.as_u16();
        let reason = status.canonical_reason().unwrap_or("Upstream Error").to_string();
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("<missing>")
            .to_string();
        let body = response.bytes().await.map_err(|error| error.without_url().to_string())?;
        warn!(
            "media gateway: upstream rejected request host={} status={} reason={:?} proxy_configured={} range_requested={} request_headers={:?} response_content_type={:?} response_body_bytes={} response_body_summary={:?}",
            diagnostic_host(remote_url),
            code,
            reason,
            app_handle.is_some_and(|app| crate::network::proxy::current_proxy_key(app).ok().flatten().is_some()),
            range.is_some(),
            diagnostic_request_header_names(upstream, range),
            content_type,
            body.len(),
            diagnostic_error_body_summary(&body),
        );
        write_status(stream, code, &reason, &body).await?;
        return Ok(());
    }

    if should_rewrite_playlist(remote_url, &response) {
        let playlist_url = response.url().clone();
        let content_type = content_type(&response);
        let reason = status.canonical_reason().unwrap_or("OK").to_string();
        let read_started_at = Instant::now();
        let bytes = response.bytes().await.map_err(|error| error.without_url().to_string())?;
        download_speed_recorder.record_transfer(
            bytes.len(),
            read_started_at,
            Instant::now(),
        );
        let text = String::from_utf8_lossy(&bytes);
        let body = match rewrite_playlist_for_endpoint(backend, &playlist_url, &text) {
            Ok(body) => body.into_bytes(),
            Err(error) => {
                warn!("media gateway: failed to register HLS child resource: {error}");
                write_status(stream, 502, "Bad Gateway", b"cast HLS resource unavailable").await?;
                return Ok(());
            }
        };
        write_response(
            stream,
            status.as_u16(),
            &reason,
            &content_type,
            Some(body.len() as u64),
            None,
            None,
        )
        .await?;
        if method != "HEAD" {
            stream
                .write_all(&body)
                .await
                .map_err(|error| error.to_string())?;
        }
        return Ok(());
    }

    stream_response(
        &client,
        stream,
        method,
        upstream,
        range,
        response,
        &download_speed_recorder,
    )
    .await
}

fn diagnostic_host(remote_url: &str) -> String {
    Url::parse(remote_url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_string))
        .unwrap_or_else(|| "<invalid>".to_string())
}

fn diagnostic_request_header_names(upstream: &HttpUpstream, range: Option<&str>) -> Vec<String> {
    let mut names = vec!["accept-encoding".to_string(), "user-agent".to_string()];
    if range.is_some() {
        names.push("range".to_string());
    }
    if upstream.basic_auth.is_some() {
        names.push("authorization".to_string());
    }
    names.extend(upstream.headers.iter().map(|(name, _)| name.to_ascii_lowercase()));
    names.sort();
    names.dedup();
    names
}

/// Classifies an upstream error body without emitting it.  Response bodies can echo cookies,
/// signed Googlevideo URLs, or other credentials, so the diagnostics intentionally log only
/// recognized access-denial hints and byte length.
fn diagnostic_error_body_summary(body: &[u8]) -> &'static str {
    if body.is_empty() {
        return "empty";
    }
    let text = String::from_utf8_lossy(&body[..body.len().min(8 * 1024)]).to_ascii_lowercase();
    if text.contains("po token") {
        "mentions PO token"
    } else if text.contains("not a bot") || text.contains("unusual traffic") {
        "mentions bot verification"
    } else if text.contains("sign in") || text.contains("login") {
        "mentions sign-in"
    } else if text.contains("access denied") || text.contains("forbidden") {
        "mentions access denied"
    } else if text.trim_start().starts_with('{') || text.trim_start().starts_with('[') {
        "unrecognized JSON response"
    } else if text.contains("<html") {
        "unrecognized HTML response"
    } else {
        "unrecognized response"
    }
}

async fn handle_smb_stream_source(
    backend: &SmbMediaSourceBackend,
    stream: &mut TcpStream,
    method: &str,
    remote_url: &str,
    range: Option<&str>,
) -> Result<(), String> {
    let download_speed_recorder =
        DownloadSpeedRecorder::new(backend.download_speed_meter.clone());
    debug!("media gateway: fetch {}", redact_url(remote_url));
    let total_size = match backend.file_size().await {
        Ok(Some(size)) => size,
        Ok(None) => {
            write_status(stream, 502, "Bad Gateway", b"SMB file size unavailable").await?;
            return Ok(());
        }
        Err(error) => {
            warn!(
                "media gateway: SMB metadata failed url={} error={error}",
                redact_url(remote_url)
            );
            return Err(error);
        }
    };

    let (status, response_start, response_end, content_range) = if let Some(range) = range {
        let parsed_range = parse_open_ended_range(Some(range))
            .and_then(|start| {
                (start < total_size).then(|| {
                    let end = total_size.saturating_sub(1);
                    (start, end)
                })
            })
            .or_else(|| parse_single_byte_range(range, total_size));
        let Some((start, end)) = parsed_range else {
            write_response(
                stream,
                StatusCode::RANGE_NOT_SATISFIABLE.as_u16(),
                StatusCode::RANGE_NOT_SATISFIABLE
                    .canonical_reason()
                    .unwrap_or("Range Not Satisfiable"),
                "text/plain; charset=utf-8",
                Some(0),
                Some(&format!("bytes */{total_size}")),
                Some("bytes"),
            )
            .await?;
            return Ok(());
        };
        (
            StatusCode::PARTIAL_CONTENT,
            start,
            end,
            Some(format!("bytes {start}-{end}/{total_size}")),
        )
    } else {
        let end = total_size.saturating_sub(1);
        (StatusCode::OK, 0, end, None)
    };

    let content_length = if total_size == 0 {
        0
    } else {
        response_end.saturating_sub(response_start).saturating_add(1)
    };
    write_response(
        stream,
        status.as_u16(),
        status.canonical_reason().unwrap_or("OK"),
        "application/octet-stream",
        Some(content_length),
        content_range.as_deref(),
        Some("bytes"),
    )
    .await?;

    if method == "HEAD" || content_length == 0 {
        return Ok(());
    }

    let chunk_size = {
        backend.ensure_open().await?;
        SmbMediaSourceBackend::smb_chunk_size(&backend.file)
    };
    let mut next = response_start;
    while next <= response_end {
        // Build a batch of pipeline requests (up to SMB_PIPELINE_DEPTH chunks)
        let mut requests: Vec<(u64, u32)> = Vec::with_capacity(SMB_PIPELINE_DEPTH);
        let mut batch_next = next;
        for _ in 0..SMB_PIPELINE_DEPTH {
            if batch_next > response_end {
                break;
            }
            let length = response_end
                .saturating_sub(batch_next)
                .saturating_add(1)
                .min(chunk_size) as u32;
            requests.push((batch_next, length));
            batch_next = batch_next.saturating_add(length as u64);
        }

        if requests.len() <= 1 {
            // Single chunk: use the simpler read_range path
            let length = requests.first().map(|r| r.1 as usize).unwrap_or(0);
            let read_started_at = Instant::now();
            let chunk = match backend.read_range(next, length).await {
                Ok(chunk) => chunk,
                Err(error) => {
                    warn!(
                        "media gateway: SMB read failed url={} offset={} length={} error={error}",
                        redact_url(remote_url),
                        next,
                        length
                    );
                    return Err(error);
                }
            };
            if chunk.data.is_empty() {
                break;
            }
            download_speed_recorder.record_transfer(
                chunk.data.len(),
                read_started_at,
                Instant::now(),
            );
            stream
                .write_all(&chunk.data)
                .await
                .map_err(|error| error.to_string())?;
            next = next.saturating_add(chunk.data.len() as u64);
        } else {
            // Multiple chunks: use pipeline read for better throughput
            let read_started_at = Instant::now();
            let batch = match backend.read_pipeline(&requests).await {
                Ok(batch) => batch,
                Err(error) => {
                    warn!(
                        "media gateway: SMB pipeline read failed url={} offset={} count={} error={error}",
                        redact_url(remote_url),
                        next,
                        requests.len()
                    );
                    return Err(error);
                }
            };
            if batch.data.is_empty() {
                break;
            }
            download_speed_recorder.record_transfer(
                batch.data.len(),
                read_started_at,
                Instant::now(),
            );
            stream
                .write_all(&batch.data)
                .await
                .map_err(|error| error.to_string())?;
            next = next.saturating_add(batch.data.len() as u64);
        }
    }

    Ok(())
}

async fn read_request_header(stream: &mut TcpStream) -> Result<RequestHeaderRead, String> {
    let mut bytes = Vec::with_capacity(16 * 1024);
    let mut buffer = [0_u8; 4096];
    loop {
        let read = stream
            .read(&mut buffer)
            .await
            .map_err(|error| error.to_string())?;
        if read == 0 {
            return if bytes.is_empty() {
                Ok(RequestHeaderRead::Empty)
            } else {
                Ok(RequestHeaderRead::Incomplete)
            };
        }
        bytes.extend_from_slice(&buffer[..read]);
        if request_header_end(&bytes).is_some() {
            return Ok(RequestHeaderRead::Complete(bytes));
        }
        if bytes.len() > MAX_REQUEST_HEADER_BYTES {
            return Ok(RequestHeaderRead::TooLarge);
        }
    }
}

fn request_header_end(bytes: &[u8]) -> Option<usize> {
    bytes
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|index| index + 4)
        .or_else(|| {
            bytes.windows(2)
                .position(|window| window == b"\n\n")
                .map(|index| index + 2)
        })
}

fn parse_request(request: &str) -> Result<(String, String, Option<String>), String> {
    let mut lines = request.lines();
    let request_line = lines.next().ok_or_else(|| "missing request line".to_string())?;
    let mut request_parts = request_line.split_whitespace();
    let method = request_parts.next().unwrap_or_default().to_string();
    let target = request_parts.next().unwrap_or_default().to_string();
    let range = lines.find_map(|line| {
        line.split_once(':').and_then(|(name, value)| {
            name.eq_ignore_ascii_case("range")
                .then(|| value.trim().to_string())
        })
    });
    Ok((method, target, range))
}

fn parse_remote_url(target: &str) -> Option<String> {
    let query = target.split_once('?')?.1;
    query.split('&').find_map(|part| {
        let (name, value) = part.split_once('=')?;
        if name == "url" {
            Some(percent_decode_str(value).decode_utf8_lossy().to_string())
        } else {
            None
        }
    })
}

#[derive(Debug)]
pub(crate) enum HttpRequestError {
    Transport(reqwest::Error),
    Policy(&'static str),
}

impl HttpRequestError {
    pub(crate) fn message(self) -> String {
        match self {
            Self::Transport(error) => error.to_string(),
            Self::Policy(reason) => reason.to_string(),
        }
    }
}

impl From<reqwest::Error> for HttpRequestError {
    fn from(error: reqwest::Error) -> Self {
        Self::Transport(error.without_url())
    }
}

struct HttpRedirect {
    url: Url,
    forward_credentials: bool,
    hops: usize,
}

impl HttpRedirect {
    fn new(url: &Url) -> Self {
        let mut url = url.clone();
        clear_url_userinfo(&mut url);
        Self { url, forward_credentials: true, hops: 0 }
    }

    fn follow(
        &mut self,
        status: StatusCode,
        headers: &HeaderMap,
        pinned: bool,
    ) -> Result<bool, HttpRequestError> {
        if !matches!(status, StatusCode::MOVED_PERMANENTLY | StatusCode::FOUND | StatusCode::SEE_OTHER
            | StatusCode::TEMPORARY_REDIRECT | StatusCode::PERMANENT_REDIRECT)
        {
            return Ok(false);
        }
        let Some(mut next) = headers.get(LOCATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|location| self.url.join(location).ok())
        else {
            return Ok(false);
        };
        if self.hops >= MAX_HTTP_REDIRECTS {
            return Err(HttpRequestError::Policy("too many upstream redirects"));
        }
        if !matches!(next.scheme(), "http" | "https") {
            return Err(HttpRequestError::Policy("upstream redirected outside HTTP(S)"));
        }
        if self.url.scheme() == "https" && next.scheme() != "https" {
            return Err(HttpRequestError::Policy("HTTPS server redirected to an insecure URL"));
        }
        let same_origin = self.url.origin() == next.origin();
        if pinned && !same_origin {
            return Err(HttpRequestError::Policy("pinned HTTPS server redirected to another origin"));
        }

        // A later hop can reuse public headers, but cannot regain stripped credentials.
        self.forward_credentials &= same_origin;
        clear_url_userinfo(&mut next);
        self.url = next;
        self.hops += 1;
        Ok(true)
    }
}

fn clear_url_userinfo(url: &mut Url) {
    let _ = url.set_username("");
    let _ = url.set_password(None);
}

pub(crate) fn send_blocking_http_request(
    client: &BlockingClient,
    method: Method,
    upstream: &HttpUpstream,
    range: Option<&str>,
    if_range: Option<&HeaderValue>,
    headers_timeout: Duration,
    cancelled: impl Fn() -> bool,
) -> Result<BlockingResponse, HttpRequestError> {
    let mut redirect = HttpRedirect::new(&upstream.url);
    let deadline = Instant::now() + headers_timeout;
    loop {
        if cancelled() {
            return Err(HttpRequestError::Policy("upstream request was cancelled"));
        }
        if Instant::now() >= deadline {
            return Err(HttpRequestError::Policy("upstream response headers timed out"));
        }
        let mut request = client.request(method.clone(), redirect.url.clone())
            .headers(upstream.request_headers(redirect.forward_credentials));
        if let Some((username, password)) = upstream.basic_auth.as_ref().filter(|_| redirect.forward_credentials) {
            request = request.basic_auth(username, Some(password));
        }
        if let Some(range) = range {
            request = request.header(RANGE, range);
        }
        if let Some(if_range) = if_range {
            request = request.header(IF_RANGE, if_range);
        }
        // A per-request reqwest timeout would also limit the lifetime of the streaming body.
        // The client bounds each blocking call, and this deadline only checks response headers.
        let response = request.send()?;
        if Instant::now() >= deadline {
            return Err(HttpRequestError::Policy("upstream response headers timed out"));
        }
        if !redirect.follow(response.status(), response.headers(), upstream.tls_certificate.is_some())? {
            return Ok(response);
        }
    }
}

async fn send_http_request(
    client: &Client,
    upstream: &HttpUpstream,
    range: Option<&str>,
    if_range: Option<&HeaderValue>,
) -> Result<Response, HttpRequestError> {
    let mut redirect = HttpRedirect::new(&upstream.url);
    loop {
        let mut request = client.get(redirect.url.clone())
            .headers(upstream.request_headers(redirect.forward_credentials));
        if let Some((username, password)) = upstream.basic_auth.as_ref().filter(|_| redirect.forward_credentials) {
            request = request.basic_auth(username, Some(password));
        }
        if let Some(range) = range {
            request = request.header(RANGE, range);
        }
        if let Some(if_range) = if_range {
            request = request.header(IF_RANGE, if_range);
        }
        let response = request.send().await?;
        if !redirect.follow(response.status(), response.headers(), upstream.tls_certificate.is_some())? {
            return Ok(response);
        }
    }
}

async fn fetch_remote(
    client: &Client,
    upstream: &HttpUpstream,
    range: Option<&str>,
) -> Result<Response, String> {
    let mut last_error = String::new();
    let mut retry_delay = FETCH_REMOTE_RETRY_DELAY;
    for attempt in 0..=FETCH_REMOTE_MAX_RETRIES {
        if attempt > 0 {
            debug!(
                "media gateway: retrying fetch attempt={} delay_ms={} url={}",
                attempt,
                retry_delay.as_millis(),
                redact_url(upstream.url.as_str())
            );
            tokio::time::sleep(retry_delay).await;
        }
        match send_http_request(client, upstream, range, None).await {
            Ok(response) => {
                let status = response.status();
                let retry_after = retryable_upstream_status(status)
                    .then(|| retry_after_delay(&response))
                    .flatten();
                if attempt < FETCH_REMOTE_MAX_RETRIES && retry_after.is_some() {
                    let delay = retry_after.expect("checked above");
                    retry_delay = delay;
                    debug!(
                        "media gateway: honoring upstream Retry-After status={} delay_ms={} url={}",
                        status,
                        retry_delay.as_millis(),
                        redact_url(upstream.url.as_str()),
                    );
                    continue;
                }
                return Ok(response);
            }
            Err(HttpRequestError::Transport(error)) => {
                last_error = error.to_string();
                retry_delay = FETCH_REMOTE_RETRY_DELAY;
                // Only retry on connection-level errors, not on HTTP-level errors.
                if !error.is_connect() && !error.is_request() {
                    break;
                }
            }
            Err(error) => return Err(error.message()),
        }
    }
    Err(last_error)
}

async fn wait_until_source_available(remote_url: &str, available_at: Option<i64>) {
    let Some(available_at) = available_at else {
        return;
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(i64::MAX);
    let delay_seconds = available_at.saturating_sub(now);
    if delay_seconds <= 0 {
        return;
    }
    let delay = Duration::from_secs(delay_seconds as u64).min(UPSTREAM_RETRY_AFTER_MAX_DELAY);
    info!(
        "media gateway: delaying yt-dlp stream request until source availability delay_ms={} url={}",
        delay.as_millis(),
        redact_url(remote_url),
    );
    tokio::time::sleep(delay).await;
}

fn wait_until_source_available_blocking(
    remote_url: &str,
    available_at: Option<i64>,
    cancelled: &AtomicBool,
) -> Result<(), String> {
    let Some(available_at) = available_at else {
        return Ok(());
    };
    let mut logged = false;
    loop {
        if cancelled.load(Ordering::Acquire) {
            return Err("FFmpeg input was cancelled".to_string());
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs() as i64)
            .unwrap_or(i64::MAX);
        let delay_seconds = available_at.saturating_sub(now);
        if delay_seconds <= 0 {
            return Ok(());
        }
        let delay = Duration::from_secs(delay_seconds as u64);
        if !logged {
            info!(
                "media gateway: delaying FFmpeg AVIO request until source availability delay_ms={} url={}",
                delay.as_millis(),
                redact_url(remote_url),
            );
            logged = true;
        }
        std::thread::sleep(delay.min(Duration::from_millis(250)));
    }
}

fn retryable_upstream_status(status: StatusCode) -> bool {
    status == StatusCode::FORBIDDEN || status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
}

fn retry_after_delay(response: &Response) -> Option<Duration> {
    let value = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?;
    retry_after_delay_value(value)
}

fn blocking_retry_after_delay(response: &BlockingResponse) -> Option<Duration> {
    let value = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?;
    retry_after_delay_value(value)
}

fn retry_after_delay_value(value: &str) -> Option<Duration> {
    let seconds = value.trim().parse::<u64>().ok()?;
    Some(Duration::from_secs(seconds).min(UPSTREAM_RETRY_AFTER_MAX_DELAY))
}

fn build_client(app_handle: Option<&AppHandle>, certificate: Option<&str>) -> Result<Client, String> {
    let builder = Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(UPSTREAM_READ_TIMEOUT)
        .pool_idle_timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .referer(false)
        .no_gzip()
        .no_brotli()
        .no_zstd()
        .no_deflate();
    if let Some(certificate) = certificate {
        let mut cached = MEDIA_GATEWAY_PINNED_CLIENT
            .lock()
            .map_err(|error| error.to_string())?;
        if let Some((_, client)) = cached.as_ref().filter(|(pin, _)| pin == certificate) {
            return Ok(client.clone());
        }
        let client = crate::network::tls::configure_pinned_client_builder(builder, Some(certificate))?
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| error.without_url().to_string())?;
        *cached = Some((certificate.to_owned(), client.clone()));
        return Ok(client);
    }
    let proxy_key = app_handle
        .map(crate::network::proxy::current_proxy_key)
        .transpose()?
        .flatten();
    let client_cache = MEDIA_GATEWAY_CLIENT.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = client_cache.lock() {
        if let Some(cached) = guard.as_ref() {
            if cached.proxy_key == proxy_key {
                return Ok(cached.client.clone());
            }
        }
    }

    let client = configure_client_builder_with_proxy_key(builder, proxy_key.as_deref())?
        .build()
        .map_err(|error| error.without_url().to_string())?;

    if let Ok(mut guard) = client_cache.lock() {
        *guard = Some(CachedClient {
            proxy_key,
            client: client.clone(),
        });
    }
    Ok(client)
}

fn configure_client_builder_with_proxy_key(
    builder: reqwest::ClientBuilder,
    proxy_key: Option<&str>,
) -> Result<reqwest::ClientBuilder, String> {
    let Some(proxy_url) = proxy_key else {
        return Ok(builder);
    };
    let proxy = reqwest::Proxy::all(proxy_url).map_err(|error| error.to_string())?;
    Ok(builder.proxy(proxy))
}

fn has_userinfo(url: &Url) -> bool {
    !url.username().is_empty() || url.password().is_some()
}

fn url_basic_auth(url: &Url) -> Option<BasicAuth> {
    if !has_userinfo(url) {
        return None;
    }
    let username = percent_decode_str(url.username())
        .decode_utf8().ok()?.into_owned();
    let password = percent_decode_str(url.password().unwrap_or_default())
        .decode_utf8().ok()?.into_owned();
    Some((username, password))
}

fn is_private_header(name: &str) -> bool {
    name.eq_ignore_ascii_case("cookie") || name.eq_ignore_ascii_case("referer")
}

fn normalize_headers(headers: &[(String, String)]) -> ProxyHeaders {
    headers
        .iter()
        .filter_map(|(name, value)| {
            let name = name.trim();
            let value = value.trim();
            if name.is_empty() || value.is_empty() || !should_forward_registered_header(name) {
                return None;
            }
            Some((name.to_string(), value.to_string()))
        })
        .collect()
}

fn should_forward_registered_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "user-agent"
            | "referer"
            | "cookie"
            | "origin"
            | "accept"
            | "accept-language"
            | "sec-fetch-mode"
            | "sec-fetch-site"
            | "sec-fetch-dest"
    )
}

fn should_rewrite_playlist(remote_url: &str, response: &Response) -> bool {
    remote_url.to_ascii_lowercase().contains(".m3u8")
        || response.url().path().to_ascii_lowercase().ends_with(".m3u8")
        || content_type(response).to_ascii_lowercase().contains("mpegurl")
}

fn content_type(response: &Response) -> String {
    response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("application/octet-stream")
        .to_string()
}

fn rewrite_playlist_for_endpoint(
    backend: &HttpMediaSourceBackend,
    base_url: &Url,
    text: &str,
) -> Result<String, String> {
    text.lines()
        .map(|line| rewrite_playlist_line(backend, base_url, line))
        .collect::<Result<Vec<_>, _>>()
        .map(|lines| lines.join("\n"))
}

fn rewrite_playlist_line(
    backend: &HttpMediaSourceBackend,
    base: &Url,
    line: &str,
) -> Result<String, String> {
    if line.trim().is_empty() {
        return Ok(line.to_string());
    }
    if line.starts_with('#') {
        return rewrite_uri_attributes(backend, base, line);
    }
    Ok(rewrite_playlist_url(backend, base, line)?
        .unwrap_or_else(|| line.to_string()))
}

fn rewrite_uri_attributes(
    backend: &HttpMediaSourceBackend,
    base: &Url,
    line: &str,
) -> Result<String, String> {
    let mut rewritten = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(index) = rest.find("URI=\"") {
        let (before, after_prefix) = rest.split_at(index);
        rewritten.push_str(before);
        rewritten.push_str("URI=\"");
        let uri_start = &after_prefix[5..];
        let Some(end) = uri_start.find('"') else {
            rewritten.push_str(uri_start);
            return Ok(rewritten);
        };
        let uri = &uri_start[..end];
        rewritten.push_str(
            &rewrite_playlist_url(backend, base, uri)?
                .unwrap_or_else(|| uri.to_string()),
        );
        rest = &uri_start[end..];
    }
    rewritten.push_str(rest);
    Ok(rewritten)
}

fn rewrite_playlist_url(
    backend: &HttpMediaSourceBackend,
    base: &Url,
    value: &str,
) -> Result<Option<String>, String> {
    let Ok(resolved) = Url::parse(value).or_else(|_| base.join(value)) else {
        return Ok(None);
    };
    if !matches!(resolved.scheme(), "http" | "https") {
        return Ok(None);
    }
    let uses_own_credentials = has_userinfo(&resolved);
    let upstream = backend.upstream.hls_child(base, resolved);
    let mut child = HttpMediaSourceBackend {
        upstream,
        available_at: None,
        download_speed_meter: backend.download_speed_meter.clone(),
        cast_endpoint: backend.cast_endpoint.clone(),
    };
    if let Some(cast_endpoint) = &backend.cast_endpoint {
        let resource_key = child.upstream.hls_resource_key();
        if let Some(source_id) = cast_media_leases()
            .lock()
            .ok()
            .and_then(|leases| leases.resource_source(&cast_endpoint.lease_token, &resource_key))
        {
            return Ok(Some(format!(
                "{}/cast/{}/resource/{source_id}",
                cast_endpoint.public_base_url, cast_endpoint.lease_token,
            )));
        }
        if uses_own_credentials {
            child.upstream.credential_scope = Some(uuid::Uuid::new_v4());
        }
        let source_id = register_media_source(Arc::new(child))
            .ok_or_else(|| "failed to register cast HLS resource".to_string())?;
        let registration = cast_media_leases()
            .lock()
            .ok()
            .map(|mut leases| leases.register_resource(
                &cast_endpoint.lease_token,
                resource_key,
                source_id.clone(),
            ))
            .unwrap_or(ResourceRegistration::LeaseUnavailable);
        match registration {
            ResourceRegistration::Registered => {}
            ResourceRegistration::Existing(existing_source_id) => {
                remove_media_sources(vec![source_id]);
                return Ok(Some(format!(
                    "{}/cast/{}/resource/{existing_source_id}",
                    cast_endpoint.public_base_url, cast_endpoint.lease_token,
                )));
            }
            ResourceRegistration::LeaseUnavailable => {
                remove_media_sources(vec![source_id]);
                return Err("cast media lease is no longer available".to_string());
            }
            ResourceRegistration::AtCapacity => {
                remove_media_sources(vec![source_id]);
                return Err("cast HLS resource limit reached".to_string());
            }
        }
        return Ok(Some(format!(
            "{}/cast/{}/resource/{source_id}",
            cast_endpoint.public_base_url, cast_endpoint.lease_token,
        )));
    }
    Ok(create_loopback_media_url_for_source(Arc::new(child)))
}

fn parse_open_ended_range(value: Option<&str>) -> Option<u64> {
    let value = value?;
    let range = value.trim();
    let bytes = range.strip_prefix("bytes=")?;
    let (start, end) = bytes.split_once('-')?;
    if !end.trim().is_empty() {
        return None;
    }
    start.trim().parse::<u64>().ok()
}

fn parse_single_byte_range(value: &str, total_size: u64) -> Option<(u64, u64)> {
    let range = value.trim();
    let bytes = range.strip_prefix("bytes=")?;
    if bytes.contains(',') {
        return None;
    }
    let (start, end) = bytes.split_once('-')?;
    let start = start.trim();
    let end = end.trim();
    if total_size == 0 {
        return None;
    }
    if start.is_empty() {
        let suffix_len = end.parse::<u64>().ok()?;
        if suffix_len == 0 {
            return None;
        }
        let range_start = total_size.saturating_sub(suffix_len);
        return Some((range_start, total_size - 1));
    }

    let range_start = start.parse::<u64>().ok()?;
    if range_start >= total_size {
        return None;
    }
    let range_end = if end.is_empty() {
        total_size - 1
    } else {
        end.parse::<u64>().ok()?.min(total_size - 1)
    };
    if range_end < range_start {
        return None;
    }
    Some((range_start, range_end))
}

fn parse_content_range(value: &str) -> Option<(u64, u64, u64)> {
    let value = value.trim();
    let range = value.strip_prefix("bytes ")?;
    let (range, total) = range.split_once('/')?;
    if total == "*" {
        return None;
    }
    let (start, end) = range.split_once('-')?;
    let start = start.trim().parse::<u64>().ok()?;
    let end = end.trim().parse::<u64>().ok()?;
    let total = total.trim().parse::<u64>().ok()?;
    (start <= end && end < total).then_some((start, end, total))
}

fn is_parallel_range_excluded_url(remote_url: &str) -> bool {
    let Ok(url) = Url::parse(remote_url) else {
        return true;
    };
    let path = url.path().to_ascii_lowercase();
    path.ends_with(".m3u8")
}

fn parallel_range_plan(
    remote_url: &str,
    request_range: Option<&str>,
    status: StatusCode,
    content_length: Option<u64>,
    content_range: Option<&str>,
    accept_ranges: &str,
    version: RangeVersion,
) -> Option<ParallelRangePlan> {
    if !accept_ranges
        .split(',')
        .any(|value| value.trim().eq_ignore_ascii_case("bytes"))
    {
        return None;
    }
    if is_parallel_range_excluded_url(remote_url) {
        return None;
    }

    let plan = if status == StatusCode::OK && request_range.is_none() {
        let content_length = content_length?;
        ParallelRangePlan {
            response_start: 0,
            response_end: content_length.checked_sub(1)?,
            total_size: content_length,
            content_length,
            version,
        }
    } else if status == StatusCode::PARTIAL_CONTENT {
        let requested_start = parse_open_ended_range(request_range)?;
        let (response_start, response_end, total_size) = parse_content_range(content_range?)?;
        let range_length = response_end - response_start + 1;
        if response_start != requested_start
            || content_length.is_some_and(|length| length != range_length)
        {
            return None;
        }
        ParallelRangePlan {
            response_start,
            response_end,
            total_size,
            content_length: range_length,
            version,
        }
    } else {
        return None;
    };

    if plan.content_length < PARALLEL_RANGE_MIN_BYTES {
        return None;
    }
    Some(plan)
}

fn prefetch_parallel_ranges<F, T>(
    start: u64,
    end: u64,
    mut fetch: impl FnMut(ByteRange) -> F,
) -> impl Stream<Item = (ByteRange, T)>
where
    F: Future<Output = T>,
{
    let ranges = std::iter::successors(
        (start <= end).then(|| ByteRange::chunk(start, end)),
        move |range| {
            let next_start = range.end.checked_add(1)?;
            (next_start <= end).then(|| ByteRange::chunk(next_start, end))
        },
    );
    // buffered counts in-flight and completed-but-unconsumed futures in the same window.
    stream::iter(ranges)
        .map(move |range| {
            let future = fetch(range);
            async move { (range, future.await) }
        })
        .buffered(PARALLEL_RANGE_CONNECTIONS)
}

fn validate_range_response(
    status: StatusCode,
    headers: &HeaderMap,
    range: ByteRange,
    total_size: u64,
) -> Result<(), String> {
    if status != StatusCode::PARTIAL_CONTENT {
        return Err(format!(
            "upstream returned {status} instead of 206 for bytes={}-{}",
            range.start, range.end,
        ));
    }
    let content_range = headers
        .get(CONTENT_RANGE)
        .and_then(|value| value.to_str().ok())
        .and_then(parse_content_range);
    if content_range != Some((range.start, range.end, total_size)) {
        return Err(format!(
            "upstream Content-Range {content_range:?} does not match bytes {}-{}/{}",
            range.start, range.end, total_size,
        ));
    }
    if headers.get(CONTENT_LENGTH).is_some_and(|value| {
        value.to_str().ok().and_then(|value| value.parse::<u64>().ok()) != Some(range.len())
    }) {
        return Err("upstream range Content-Length does not match Content-Range".to_string());
    }
    if !is_identity_content_encoding(headers) {
        return Err("upstream returned an encoded range".to_string());
    }
    Ok(())
}

fn is_identity_content_encoding(headers: &HeaderMap) -> bool {
    headers.get(CONTENT_ENCODING).is_none_or(|value| {
        value.as_bytes().eq_ignore_ascii_case(b"identity")
    })
}

async fn read_http_chunk(
    response: &mut Response,
    recorder: &DownloadSpeedRecorder,
) -> Result<Option<impl std::ops::Deref<Target = [u8]>>, String> {
    let started_at = Instant::now();
    let chunk = response
        .chunk()
        .await
        .map_err(|error| error.without_url().to_string())?;
    if let Some(chunk) = &chunk {
        recorder.record_transfer(chunk.len(), started_at, Instant::now());
    }
    Ok(chunk)
}

async fn fetch_validated_range(
    client: &Client,
    upstream: &HttpUpstream,
    range: ByteRange,
    total_size: u64,
    version: &RangeVersion,
) -> Result<Response, String> {
    let range_header = format!("bytes={}-{}", range.start, range.end);
    let response = send_http_request(client, upstream, Some(&range_header), Some(&version.etag))
        .await
        .map_err(HttpRequestError::message)?;
    validate_range_response(response.status(), response.headers(), range, total_size)?;
    version.validate(response.status(), response.url(), response.headers())?;
    Ok(response)
}

async fn fetch_range_bytes(
    client: &Client,
    upstream: &HttpUpstream,
    range: ByteRange,
    total_size: u64,
    version: &RangeVersion,
    download_speed_recorder: &DownloadSpeedRecorder,
) -> Result<Vec<u8>, String> {
    let mut response = fetch_validated_range(client, upstream, range, total_size, version).await?;
    let expected_len = range.len() as usize;
    let mut bytes = Vec::with_capacity(expected_len);
    while let Some(chunk) = read_http_chunk(&mut response, download_speed_recorder).await? {
        if chunk.len() > expected_len - bytes.len() {
            return Err("upstream range body exceeds Content-Range".to_string());
        }
        bytes.extend_from_slice(&chunk);
    }
    if bytes.len() != expected_len {
        return Err(format!(
            "upstream range body ended early: expected {expected_len} bytes, received {}",
            bytes.len(),
        ));
    }
    Ok(bytes)
}

async fn stream_parallel_range_response(
    client: &Client,
    stream: &mut TcpStream,
    upstream: &HttpUpstream,
    plan: ParallelRangePlan,
    mut response: Response,
    download_speed_recorder: &DownloadSpeedRecorder,
) -> Result<(), String> {
    let mut forwarded = 0;
    // Deliver the first bytes from the original request before opening more ranges.
    // Keep that response available until the first separate range validates.
    let prefix_error = loop {
        if forwarded >= PARALLEL_RANGE_CHUNK_BYTES {
            break None;
        }
        let chunk = match read_http_chunk(&mut response, download_speed_recorder).await {
            Ok(Some(chunk)) => chunk,
            Ok(None) => break Some("upstream response ended before the first range could be read".to_string()),
            Err(error) => break Some(error),
        };
        let length = chunk.len() as u64;
        if length > plan.content_length - forwarded {
            return Err("upstream response body exceeds its advertised length".to_string());
        }
        stream.write_all(&chunk).await.map_err(|error| error.to_string())?;
        forwarded += length;
    };
    let start = plan.response_start + forwarded;
    if start > plan.response_end {
        return Ok(());
    }
    let remaining = ByteRange { start, end: plan.response_end };
    if let Some(error) = prefix_error {
        drop(response);
        return recover_http_range(
            client, stream, upstream, remaining, plan.total_size, &plan.version,
            None, &error, download_speed_recorder,
        ).await;
    }

    info!(
        "media gateway: prefetching parallel ranges url={} start={} end={} total={} chunk={} connections={}",
        redact_url(upstream.url.as_str()),
        start,
        plan.response_end,
        plan.total_size,
        PARALLEL_RANGE_CHUNK_BYTES,
        PARALLEL_RANGE_CONNECTIONS
    );

    stream_parallel_ranges(
        client,
        stream,
        upstream,
        remaining,
        plan.total_size,
        &plan.version,
        Some(response),
        download_speed_recorder,
    )
    .await
}

async fn stream_parallel_ranges(
    client: &Client,
    stream: &mut TcpStream,
    upstream: &HttpUpstream,
    remaining: ByteRange,
    total_size: u64,
    version: &RangeVersion,
    mut original_response: Option<Response>,
    download_speed_recorder: &DownloadSpeedRecorder,
) -> Result<(), String> {
    let (failed_range, range_error) = {
        let chunks = prefetch_parallel_ranges(remaining.start, remaining.end, |range| {
            fetch_range_bytes(client, upstream, range, total_size, version, download_speed_recorder)
        });
        futures_util::pin_mut!(chunks);
        loop {
            let Some((range, result)) = chunks.next().await else {
                return Ok(());
            };
            match result {
                Ok(bytes) => {
                    drop(original_response.take());
                    stream.write_all(&bytes).await.map_err(|error| error.to_string())?;
                }
                Err(error) => break (range, error),
            }
        }
    };

    let remaining = ByteRange { start: failed_range.start, end: remaining.end };
    recover_http_range(
        client, stream, upstream, remaining, total_size, version,
        original_response, &range_error, download_speed_recorder,
    ).await
}

async fn recover_http_range(
    client: &Client,
    stream: &mut TcpStream,
    upstream: &HttpUpstream,
    remaining: ByteRange,
    total_size: u64,
    version: &RangeVersion,
    original_response: Option<Response>,
    range_error: &str,
    download_speed_recorder: &DownloadSpeedRecorder,
) -> Result<(), String> {
    // Headers are already committed. Resume from the first unwritten byte using one request.
    // If the origin cannot serve that exact suffix, let the caller close the truncated response.
    debug!(
        "media gateway: resuming response as a single range url={} offset={} error={range_error}",
        redact_url(upstream.url.as_str()),
        remaining.start,
    );
    let mut response = match original_response {
        Some(response) => response,
        None => fetch_validated_range(client, upstream, remaining, total_size, version)
            .await
            .map_err(|error| format!("parallel range failed: {range_error}; resume failed: {error}"))?,
    };
    let mut bytes_left = remaining.len();
    while let Some(chunk) = read_http_chunk(&mut response, download_speed_recorder).await? {
        if chunk.len() as u64 > bytes_left {
            return Err("upstream resume body exceeds Content-Range".to_string());
        }
        stream.write_all(&chunk).await.map_err(|error| error.to_string())?;
        bytes_left -= chunk.len() as u64;
    }
    if bytes_left != 0 {
        return Err(format!("upstream resume body ended {bytes_left} bytes early"));
    }
    Ok(())
}

async fn stream_response(
    client: &Client,
    stream: &mut TcpStream,
    method: &str,
    upstream: &HttpUpstream,
    request_range: Option<&str>,
    mut response: Response,
    download_speed_recorder: &DownloadSpeedRecorder,
) -> Result<(), String> {
    let status = response.status();
    let content_type = content_type(&response);
    let content_length = response
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());
    let content_range = response
        .headers()
        .get(CONTENT_RANGE)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.to_string());
    let accept_ranges = response
        .headers()
        .get(ACCEPT_RANGES)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.to_string())
        .unwrap_or_else(|| "bytes".to_string());
    let parallel_plan = if method == "GET"
        && parallel_range_enabled()
        && is_identity_content_encoding(response.headers())
    {
        RangeVersion::from_response(response.url(), response.headers()).and_then(|version| {
            parallel_range_plan(
                upstream.url.as_str(),
                request_range,
                status,
                content_length,
                content_range.as_deref(),
                &accept_ranges,
                version,
            )
        })
    } else {
        None
    };
    write_response(
        stream,
        status.as_u16(),
        status.canonical_reason().unwrap_or("OK"),
        &content_type,
        parallel_plan.as_ref().map(|plan| plan.content_length).or(content_length),
        content_range.as_deref(),
        Some(&accept_ranges),
    )
    .await?;

    if method == "HEAD" {
        return Ok(());
    }

    if let Some(plan) = parallel_plan {
        return stream_parallel_range_response(
            client,
            stream,
            upstream,
            plan,
            response,
            download_speed_recorder,
        )
        .await;
    }

    while let Some(chunk) = read_http_chunk(&mut response, download_speed_recorder).await? {
        stream
            .write_all(&chunk)
            .await
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

async fn write_status(
    stream: &mut TcpStream,
    code: u16,
    reason: &str,
    body: &[u8],
) -> Result<(), String> {
    write_response(
        stream,
        code,
        reason,
        "text/plain; charset=utf-8",
        Some(body.len() as u64),
        None,
        None,
    )
    .await?;
    stream
        .write_all(body)
        .await
        .map_err(|error| error.to_string())
}

async fn write_response(
    stream: &mut TcpStream,
    code: u16,
    reason: &str,
    content_type: &str,
    content_length: Option<u64>,
    content_range: Option<&str>,
    accept_ranges: Option<&str>,
) -> Result<(), String> {
    let mut header = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: {content_type}\r\nConnection: close\r\n"
    );
    if let Some(length) = content_length {
        header.push_str(&format!("Content-Length: {length}\r\n"));
    }
    if let Some(range) = content_range {
        header.push_str(&format!("Content-Range: {range}\r\n"));
    }
    if let Some(accept_ranges) = accept_ranges {
        header.push_str(&format!("Accept-Ranges: {accept_ranges}\r\n"));
    }
    header.push_str("\r\n");
    stream
        .write_all(header.as_bytes())
        .await
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    mod blocking_http;
    mod http_hls;

    use super::{
        cast_media_leases, cleanup_expired_cast_media_leases, edl_stream_urls,
        handle_lan_connection_with_context,
        lookup_media_source, media_source_registry, parse_content_range, parse_request,
        infer_media_mime, parse_cast_media_token, parse_cast_media_route, parse_single_byte_range,
        prefetch_parallel_ranges, retry_after_delay_value, retryable_upstream_status,
        rewrite_playlist_for_endpoint, revoke_cast_media_session,
        stream_parallel_range_response, stream_parallel_ranges, validate_range_response, ByteRange, CastMediaEndpoint,
        FfmpegByteStream, ParallelRangePlan, ParallelRangeReader, RangeVersion, ResourceRegistration,
        new_download_speed_meter, DownloadSpeedMeter, DownloadSpeedMeterHandle, DownloadSpeedRecorder,
        HttpMediaSourceBackend, HttpSourceOptions, HttpUpstream, LocalFileMediaSourceBackend,
        MediaSourceBackend,
        register_loopback_smb_source, smb_media_origin, SmbMediaSourceBackend,
        LOOPBACK_MEDIA_BASE_URL, PARALLEL_RANGE_CHUNK_BYTES, PARALLEL_RANGE_CONNECTIONS,
    };
    use super::lease::CastMediaLease;
    use super::registry::{MediaSourceRegistry, MEDIA_SOURCE_IDLE_TIMEOUT};
    use futures_util::future::BoxFuture;
    use futures_util::stream::Stream;
    use reqwest::header::{HeaderMap, HeaderValue, CONTENT_LENGTH, CONTENT_RANGE, ETAG};
    use reqwest::{Client, StatusCode};
    use std::cell::Cell;
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll};
    use std::time::{Duration, Instant};
    use tauri::AppHandle;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::Semaphore;
    use url::Url;

    struct TestBackend {
        origin: String,
        meter: DownloadSpeedMeterHandle,
    }

    impl TestBackend {
        fn new(origin: &str) -> Self {
            Self {
                origin: origin.to_string(),
                meter: Arc::new(Mutex::new(DownloadSpeedMeter::default())),
            }
        }
    }

    impl MediaSourceBackend for TestBackend {
        fn label(&self) -> &'static str { "test" }

        fn origin(&self) -> &str { &self.origin }

        fn download_speed_meter(&self) -> &DownloadSpeedMeterHandle { &self.meter }

        fn handle<'a>(
            &'a self,
            _app_handle: Option<&'a AppHandle>,
            _stream: &'a mut TcpStream,
            _method: &'a str,
            _range: Option<&'a str>,
        ) -> BoxFuture<'a, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
    }

    async fn send_lan_media_request(client_ip: IpAddr, request: &str) -> String {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let mut client = TcpStream::connect(address).await.unwrap();
        let (server_stream, _) = listener.accept().await.unwrap();
        let server = tokio::spawn(async move {
            handle_lan_connection_with_context(server_stream, client_ip, None).await
        });

        client.write_all(request.as_bytes()).await.unwrap();
        client.shutdown().await.unwrap();
        let mut response = Vec::new();
        client.read_to_end(&mut response).await.unwrap();
        server.await.unwrap().unwrap();
        String::from_utf8(response).unwrap()
    }

    #[test]
    fn download_speed_meter_uses_a_bounded_rolling_window() {
        let start = Instant::now();
        let mut meter = DownloadSpeedMeter::default();
        let generation = meter.begin_generation_at(start);
        meter.record_transfer_at(
            generation,
            64 * 1024,
            start,
            start + Duration::from_millis(100),
        );
        assert_eq!(
            meter.speed_bps_at(start + Duration::from_millis(100)),
            256.0 * 1024.0,
        );

        meter.record_transfer_at(
            generation,
            64 * 1024,
            start + Duration::from_millis(100),
            start + Duration::from_millis(1100),
        );
        let speed = meter.speed_bps_at(start + Duration::from_millis(1100));
        assert!(speed > 100.0 * 1024.0);
        assert!(speed < 130.0 * 1024.0);
        assert_eq!(meter.speed_bps_at(start + Duration::from_millis(3201)), 0.0);
    }

    #[test]
    fn download_speed_meter_ignores_reads_from_an_old_generation() {
        let start = Instant::now();
        let mut meter = DownloadSpeedMeter::default();
        let old_generation = meter.begin_generation_at(start);
        let current_generation = meter.begin_generation_at(start + Duration::from_secs(1));
        meter.record_transfer_at(
            old_generation,
            64 * 1024,
            start + Duration::from_secs(1),
            start + Duration::from_millis(1100),
        );
        assert_eq!(meter.speed_bps_at(start + Duration::from_millis(1100)), 0.0);

        meter.record_transfer_at(
            current_generation,
            64 * 1024,
            start + Duration::from_millis(1100),
            start + Duration::from_millis(1200),
        );
        assert!(meter.speed_bps_at(start + Duration::from_millis(1200)) > 0.0);
    }

    #[test]
    fn download_speed_meter_starts_a_new_burst_after_becoming_stale() {
        let start = Instant::now();
        let mut meter = DownloadSpeedMeter::default();
        let generation = meter.begin_generation_at(start);
        meter.record_transfer_at(
            generation,
            64 * 1024,
            start,
            start + Duration::from_millis(100),
        );
        meter.record_transfer_at(
            generation,
            64 * 1024,
            start + Duration::from_millis(2101),
            start + Duration::from_millis(2201),
        );

        assert_eq!(
            meter.speed_bps_at(start + Duration::from_millis(2201)),
            256.0 * 1024.0,
        );
    }

    #[test]
    fn download_speed_meter_weights_transfers_crossing_the_window_boundary() {
        let start = Instant::now();
        let mut meter = DownloadSpeedMeter::default();
        let generation = meter.begin_generation_at(start);
        meter.record_transfer_at(
            generation,
            2 * 1024 * 1024,
            start + Duration::from_millis(400),
            start + Duration::from_millis(1300),
        );
        meter.record_transfer_at(
            generation,
            2 * 1024 * 1024,
            start + Duration::from_millis(1300),
            start + Duration::from_millis(2100),
        );

        let speed = meter.speed_bps_at(start + Duration::from_millis(2800));
        assert!(speed > 1.5 * 1024.0 * 1024.0);
        assert!(speed < 1.6 * 1024.0 * 1024.0);
    }

    #[test]
    fn edl_stream_urls_extracts_each_embedded_proxy_url() {
        let video = "http://127.0.0.1:31000/stream/video-token";
        let audio = "http://127.0.0.1:31000/stream/audio-token";
        let edl = format!(
            "edl://!new_stream;%{}%{};!new_stream;%{}%{}",
            video.len(),
            video,
            audio.len(),
            audio,
        );

        assert_eq!(edl_stream_urls(&edl), vec![video, audio]);
    }

    #[test]
    fn range_parser_characterizes_single_range_semantics() {
        assert_eq!(parse_single_byte_range("bytes=0-9", 100), Some((0, 9)));
        assert_eq!(parse_single_byte_range("bytes=90-", 100), Some((90, 99)));
        assert_eq!(parse_single_byte_range("bytes=-10", 100), Some((90, 99)));
        assert_eq!(parse_single_byte_range("bytes=-200", 100), Some((0, 99)));
        assert_eq!(parse_single_byte_range("bytes=100-", 100), None);
        assert_eq!(parse_single_byte_range("bytes=9-8", 100), None);
        assert_eq!(parse_single_byte_range("bytes=0-1,3-4", 100), None);
    }

    #[test]
    fn slow_first_chunk_bounds_the_number_of_prefetched_ranges() {
        let scheduled = Cell::new(0);
        let completed = Cell::new(0);
        let (release, first) = tokio::sync::oneshot::channel();
        let mut first = Some(first);
        let completed = &completed;
        let chunks = prefetch_parallel_ranges(0, u64::MAX - 1, |range| {
            scheduled.set(scheduled.get() + 1);
            let first = if range.start == 0 { first.take() } else { None };
            async move {
                if let Some(wait) = first {
                    wait.await.unwrap();
                }
                completed.set(completed.get() + 1);
            }
        });
        futures_util::pin_mut!(chunks);
        let mut context = Context::from_waker(futures_util::task::noop_waker_ref());

        for _ in 0..4 {
            assert!(chunks.as_mut().poll_next(&mut context).is_pending());
            assert_eq!(scheduled.get(), PARALLEL_RANGE_CONNECTIONS);
            assert_eq!(completed.get(), PARALLEL_RANGE_CONNECTIONS - 1);
        }

        release.send(()).unwrap();
        let Poll::Ready(Some((range, ()))) = chunks.as_mut().poll_next(&mut context) else {
            panic!("the first range should be ready after release");
        };
        assert_eq!(range.start, 0);
        assert_eq!(range.end, PARALLEL_RANGE_CHUNK_BYTES - 1);
    }

    #[test]
    fn range_headers_must_match_both_offsets_and_total_size() {
        let range = ByteRange { start: 10, end: 19 };
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_LENGTH, HeaderValue::from_static("10"));
        for value in ["bytes 9-18/100", "bytes 10-19/101", "bytes 10-18/100", "bytes 19-10/100", "bytes 10-19/19"] {
            headers.insert(CONTENT_RANGE, HeaderValue::from_static(value));
            assert!(validate_range_response(StatusCode::PARTIAL_CONTENT, &headers, range, 100).is_err());
        }
        headers.insert(CONTENT_RANGE, HeaderValue::from_static("bytes 10-19/100"));
        assert!(validate_range_response(StatusCode::PARTIAL_CONTENT, &headers, range, 100).is_ok());
        headers.insert(CONTENT_LENGTH, HeaderValue::from_static("9"));
        assert!(validate_range_response(StatusCode::PARTIAL_CONTENT, &headers, range, 100).is_err());
    }

    #[test]
    fn parallel_ranges_require_a_strong_etag_for_the_same_resolved_resource() {
        let url = Url::parse("https://example.test/video").unwrap();
        let mut headers = HeaderMap::new();
        assert!(RangeVersion::from_response(&url, &headers).is_none());
        for invalid in ["W/\"v1\"", "unquoted", "\"v1\", \"v2\""] {
            headers.insert(ETAG, HeaderValue::from_static(invalid));
            assert!(RangeVersion::from_response(&url, &headers).is_none());
        }
        headers.insert(ETAG, HeaderValue::from_static("\"v1\""));
        let version = RangeVersion::from_response(&url, &headers).unwrap();
        assert!(version.validate(StatusCode::PARTIAL_CONTENT, &url, &headers).is_ok());
        assert!(version.validate(StatusCode::OK, &url, &headers).is_err());
        let other_url = url.join("other-video").unwrap();
        assert!(version.validate(StatusCode::PARTIAL_CONTENT, &other_url, &headers).is_err());
        headers.insert(ETAG, HeaderValue::from_static("\"v2\""));
        assert!(version.validate(StatusCode::PARTIAL_CONTENT, &url, &headers).is_err());
        headers.remove(ETAG);
        assert!(version.validate(StatusCode::PARTIAL_CONTENT, &url, &headers).is_err());
    }

    #[tokio::test]
    async fn ffmpeg_first_parallel_read_can_fall_back_without_an_etag() {
        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/video", origin.local_addr().unwrap());
        let origin_task = tokio::spawn(async move {
            let (mut first, _) = origin.accept().await.unwrap();
            let request = read_origin_request(&mut first).await;
            assert!(request.contains("\r\nrange: bytes=0-2\r\n"));
            assert!(request.contains("\r\nif-range: \"v1\"\r\n"));
            first.write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-2/3\r\nContent-Length: 3\r\nConnection: close\r\n\r\nabc")
                .await.unwrap();
            drop(first);

            let (mut fallback, _) = origin.accept().await.unwrap();
            let request = read_origin_request(&mut fallback).await;
            assert!(request.contains("\r\nrange: bytes=0-\r\n"));
            assert!(!request.contains("\r\nif-range:"));
            fallback.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n4\r\nabcd\r\n0\r\n\r\n")
                .await.unwrap();
        });
        let read = tokio::task::spawn_blocking(move || {
            let version = RangeVersion {
                resolved_url: Url::parse(&url).unwrap(),
                etag: HeaderValue::from_static("\"v1\""),
            };
            let mut avio = FfmpegByteStream {
                upstream: Arc::new(HttpUpstream::new(version.resolved_url.clone(), HttpSourceOptions::default())),
                available_at: None,
                client: reqwest::blocking::Client::builder()
                    .no_proxy()
                    .timeout(Duration::from_secs(2))
                    .build().unwrap(),
                response: None,
                position: 0,
                size: Some(3),
                parallel_reader: None,
                parallel_slots: Arc::new(Semaphore::new(PARALLEL_RANGE_CONNECTIONS)),
                parallel_version: Some(version),
                can_probe_parallel: true,
                cancelled: Arc::new(AtomicBool::new(false)),
                download_speed_recorder: DownloadSpeedRecorder::new(new_download_speed_meter()),
            };
            // Start with a successful probe so the first read exercises the real worker and fallback.
            avio.parallel_reader = Some(ParallelRangeReader::new(
                avio.range_request(), 3, avio.parallel_slots.clone(), avio.download_speed_recorder.clone(),
            ));
            let mut bytes = Vec::new();
            let mut byte = [0];
            while avio.read(&mut byte).unwrap() != 0 {
                bytes.push(byte[0]);
            }
            assert!(avio.parallel_version.is_none());
            bytes
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            let bytes = read.await.unwrap();
            origin_task.await.unwrap();
            assert_eq!(bytes, b"abcd");
        }).await.unwrap();
    }

    #[tokio::test]
    async fn invalid_parallel_range_resumes_at_the_first_unwritten_byte() {
        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/video", origin.local_addr().unwrap());
        let origin_task = tokio::spawn(async move {
            for (content_range, body) in [("bytes 0-2/4", "abc"), ("bytes 1-3/4", "bcd")] {
                let (mut socket, _) = tokio::time::timeout(Duration::from_secs(2), origin.accept())
                    .await.unwrap().unwrap();
                let request = read_origin_request(&mut socket).await;
                assert!(request.contains("\r\nrange: bytes=1-3\r\n"));
                assert!(request.contains("\r\nif-range: \"v1\"\r\n"));
                let response = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: {content_range}\r\nContent-Length: 3\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n{body}",
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut playback = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let (mut gateway, _) = listener.accept().await.unwrap();
        let http = Client::builder().no_proxy().read_timeout(Duration::from_secs(2)).build().unwrap();
        let recorder = DownloadSpeedRecorder::new(new_download_speed_meter());
        let version = RangeVersion {
            resolved_url: Url::parse(&url).unwrap(),
            etag: HeaderValue::from_static("\"v1\""),
        };
        let upstream = HttpUpstream::new(Url::parse(&url).unwrap(), HttpSourceOptions::default());
        gateway.write_all(b"a").await.unwrap();
        stream_parallel_ranges(
            &http, &mut gateway, &upstream, ByteRange { start: 1, end: 3 }, 4, &version, None, &recorder,
        ).await.unwrap();
        drop(gateway);
        let mut bytes = Vec::new();
        playback.read_to_end(&mut bytes).await.unwrap();
        assert_eq!(bytes, b"abcd");
        origin_task.await.unwrap();
    }

    async fn read_origin_request(socket: &mut TcpStream) -> String {
        read_origin_request_raw(socket).await.to_ascii_lowercase()
    }

    async fn read_origin_request_raw(socket: &mut (impl tokio::io::AsyncRead + Unpin)) -> String {
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            request.push(socket.read_u8().await.unwrap());
        }
        String::from_utf8(request).unwrap()
    }

    #[tokio::test]
    async fn parallel_stream_forwards_the_original_prefix_before_requesting_ranges() {
        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/video", origin.local_addr().unwrap());
        let (first_byte_read, wait_for_first_byte) = tokio::sync::oneshot::channel();
        let total_size = PARALLEL_RANGE_CHUNK_BYTES + 3;
        let origin_task = tokio::spawn(async move {
            let (mut original, _) = origin.accept().await.unwrap();
            assert!(!read_origin_request(&mut original).await.contains("\r\nrange:"));
            let headers = format!("HTTP/1.1 200 OK\r\nContent-Length: {total_size}\r\nETag: \"v1\"\r\n\r\na");
            original.write_all(headers.as_bytes()).await.unwrap();
            wait_for_first_byte.await.unwrap();
            original.write_all(&vec![b'a'; PARALLEL_RANGE_CHUNK_BYTES as usize - 1]).await.unwrap();

            let (mut extra, _) = origin.accept().await.unwrap();
            let expected = format!("\r\nrange: bytes={}-{}\r\n", PARALLEL_RANGE_CHUNK_BYTES, total_size - 1);
            let request = read_origin_request(&mut extra).await;
            assert!(request.contains(&expected));
            assert!(request.contains("\r\nif-range: \"v1\"\r\n"));
            extra.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
            original.write_all(b"bcd").await.unwrap();
        });

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut playback = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let (mut gateway, _) = listener.accept().await.unwrap();
        let http = Client::builder().no_proxy().read_timeout(Duration::from_secs(2)).build().unwrap();
        let recorder = DownloadSpeedRecorder::new(new_download_speed_meter());
        let forward = async {
            let response = http.get(&url).send().await.unwrap();
            let plan = ParallelRangePlan {
                response_start: 0,
                response_end: total_size - 1,
                total_size,
                content_length: total_size,
                version: RangeVersion::from_response(response.url(), response.headers()).unwrap(),
            };
            let upstream = HttpUpstream::new(Url::parse(&url).unwrap(), HttpSourceOptions::default());
            stream_parallel_range_response(&http, &mut gateway, &upstream, plan, response, &recorder)
                .await.unwrap();
            gateway.shutdown().await.unwrap();
        };
        let read = async {
            assert_eq!(playback.read_u8().await.unwrap(), b'a');
            first_byte_read.send(()).unwrap();
            let mut bytes = Vec::new();
            playback.read_to_end(&mut bytes).await.unwrap();
            assert_eq!(bytes.len() as u64, total_size - 1);
            let (prefix, suffix) = bytes.split_at(PARALLEL_RANGE_CHUNK_BYTES as usize - 1);
            assert!(prefix.iter().all(|byte| *byte == b'a'));
            assert_eq!(suffix, b"bcd");
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(forward, read);
            origin_task.await.unwrap();
        }).await.unwrap();
    }

    #[tokio::test]
    async fn early_prefix_eof_resumes_at_the_first_unwritten_range_byte() {
        let (result, bytes) = resume_after_prefix_failure(true, "v1").await;
        assert!(result.is_ok());
        assert_eq!(bytes, b"abcdef");
    }

    #[tokio::test]
    async fn prefix_read_error_does_not_splice_a_replacement_resource() {
        let (result, bytes) = resume_after_prefix_failure(false, "v2").await;
        assert!(result.unwrap_err().contains("upstream resource changed"));
        assert_eq!(bytes, b"abc");
    }

    async fn resume_after_prefix_failure(
        chunked_prefix: bool,
        resumed_tag: &'static str,
    ) -> (Result<(), String>, Vec<u8>) {
        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/video", origin.local_addr().unwrap());
        let origin_task = tokio::spawn(async move {
            let (mut first, _) = origin.accept().await.unwrap();
            assert!(read_origin_request(&mut first).await.contains("\r\nrange: bytes=10-\r\n"));
            let prefix = if chunked_prefix {
                "Transfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\n"
            } else {
                "Content-Length: 6\r\n\r\nabc"
            };
            let initial = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 10-15/16\r\nETag: \"v1\"\r\nConnection: close\r\n{prefix}",
            );
            first.write_all(initial.as_bytes()).await.unwrap();
            drop(first);

            let (mut second, _) = origin.accept().await.unwrap();
            let request = read_origin_request(&mut second).await;
            assert!(request.contains("\r\nrange: bytes=13-15\r\n"));
            assert!(request.contains("\r\nif-range: \"v1\"\r\n"));
            let resumed = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 13-15/16\r\nContent-Length: 3\r\nETag: \"{resumed_tag}\"\r\nConnection: close\r\n\r\ndef",
            );
            second.write_all(resumed.as_bytes()).await.unwrap();
        });

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut playback = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let (mut gateway, _) = listener.accept().await.unwrap();
        let http = Client::builder().no_proxy().read_timeout(Duration::from_secs(2)).build().unwrap();
        let recorder = DownloadSpeedRecorder::new(new_download_speed_meter());
        let response = http.get(&url).header("range", "bytes=10-").send().await.unwrap();
        let plan = ParallelRangePlan {
            response_start: 10,
            response_end: 15,
            total_size: 16,
            content_length: 6,
            version: RangeVersion::from_response(response.url(), response.headers()).unwrap(),
        };
        let upstream = HttpUpstream::new(Url::parse(&url).unwrap(), HttpSourceOptions::default());
        let result = stream_parallel_range_response(&http, &mut gateway, &upstream, plan, response, &recorder)
            .await;
        drop(gateway);
        let mut bytes = Vec::new();
        playback.read_to_end(&mut bytes).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), origin_task).await.unwrap().unwrap();
        (result, bytes)
    }

    #[test]
    fn request_parser_keeps_head_and_range_contract() {
        let request = "HEAD /stream/token HTTP/1.1\r\nHost: 127.0.0.1\r\nRange: bytes=10-\r\n\r\n";
        assert_eq!(
            parse_request(request).unwrap(),
            ("HEAD".to_string(), "/stream/token".to_string(), Some("bytes=10-".to_string()))
        );
        assert_eq!(parse_content_range("bytes 10-99/100"), Some((10, 99, 100)));
    }

    #[test]
    fn retry_after_honors_seconds_and_limits_untrusted_delays() {
        assert_eq!(retry_after_delay_value("5"), Some(Duration::from_secs(5)));
        assert_eq!(retry_after_delay_value("120"), Some(Duration::from_secs(30)));
        assert_eq!(retry_after_delay_value("Wed, 21 Oct 2015 07:28:00 GMT"), None);
        assert_eq!(retry_after_delay_value("invalid"), None);
        assert!(retryable_upstream_status(reqwest::StatusCode::FORBIDDEN));
        assert!(retryable_upstream_status(reqwest::StatusCode::TOO_MANY_REQUESTS));
        assert!(retryable_upstream_status(reqwest::StatusCode::BAD_GATEWAY));
        assert!(!retryable_upstream_status(reqwest::StatusCode::NOT_FOUND));
    }

    #[test]
    fn cast_route_accepts_only_an_exact_opaque_media_path() {
        assert_eq!(
            parse_cast_media_token("/cast/01234567-89ab-cdef-0123-456789abcdef/media"),
            Some("01234567-89ab-cdef-0123-456789abcdef")
        );
        assert_eq!(parse_cast_media_token("/stream/source-token"), None);
        assert_eq!(parse_cast_media_token("/cast/token/media?url=https://example.test"), None);
        assert_eq!(parse_cast_media_token("/cast/token/other"), None);
        assert_eq!(parse_cast_media_token("/cast/token/nested/media"), None);
        let resource = parse_cast_media_route("/cast/lease-token/resource/source-token").unwrap();
        assert_eq!(resource.lease_token, "lease-token");
        assert_eq!(resource.source_id, Some("source-token"));
        assert!(parse_cast_media_route("/cast/lease-token/resource/source-token/extra").is_none());
    }

    #[test]
    fn local_file_backend_binds_one_file_and_detects_size_changes() {
        let path = std::env::temp_dir().join(format!("soia-cast-{}.mkv", uuid::Uuid::new_v4()));
        std::fs::write(&path, b"initial-media-bytes").unwrap();
        let backend = LocalFileMediaSourceBackend::new(&path).unwrap();

        assert_eq!(backend.label(), "local-file");
        assert_eq!(infer_media_mime(&path), "video/x-matroska");
        assert!(!backend.origin().contains(path.to_string_lossy().as_ref()));
        assert!(backend.validate_file_state().is_ok());

        std::fs::write(&path, b"replacement-media-with-a-different-size").unwrap();
        assert!(backend.validate_file_state().is_err());
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn lan_local_file_endpoint_enforces_lease_and_range_contract() {
        let media_path = std::env::temp_dir().join(format!("soia-cast-{}.mp4", uuid::Uuid::new_v4()));
        std::fs::write(&media_path, b"0123456789abcdef").unwrap();
        let source_id = uuid::Uuid::new_v4().to_string();
        let session_id = format!("test-session-{}", uuid::Uuid::new_v4());
        let receiver_ip = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 20));
        media_source_registry()
            .lock()
            .unwrap()
            .insert(source_id.clone(), Arc::new(LocalFileMediaSourceBackend::new(&media_path).unwrap()));
        let lease = CastMediaLease::new(
            session_id.clone(),
            source_id.clone(),
            receiver_ip,
            Duration::from_secs(60),
        );
        let media_path_url = lease.media_path();
        cast_media_leases().lock().unwrap().insert(lease).unwrap();

        let head = send_lan_media_request(
            receiver_ip,
            &format!("HEAD {media_path_url} HTTP/1.1\r\nHost: receiver\r\n\r\n"),
        )
        .await;
        assert!(head.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(head.contains("Content-Length: 16\r\n"));
        assert!(head.ends_with("\r\n\r\n"));

        let range = send_lan_media_request(
            receiver_ip,
            &format!("GET {media_path_url} HTTP/1.1\r\nHost: receiver\r\nRange: bytes=4-7\r\n\r\n"),
        )
        .await;
        assert!(range.starts_with("HTTP/1.1 206 Partial Content\r\n"));
        assert!(range.contains("Content-Range: bytes 4-7/16\r\n"));
        assert!(range.ends_with("\r\n\r\n4567"));

        let unsatisfiable = send_lan_media_request(
            receiver_ip,
            &format!("GET {media_path_url} HTTP/1.1\r\nHost: receiver\r\nRange: bytes=16-\r\n\r\n"),
        )
        .await;
        assert!(unsatisfiable.starts_with("HTTP/1.1 416 Range Not Satisfiable\r\n"));
        assert!(unsatisfiable.contains("Content-Range: bytes */16\r\n"));

        let rejected = send_lan_media_request(
            IpAddr::V4(Ipv4Addr::new(192, 0, 2, 21)),
            &format!("GET {media_path_url} HTTP/1.1\r\nHost: receiver\r\n\r\n"),
        )
        .await;
        assert!(rejected.starts_with("HTTP/1.1 404 Not Found\r\n"));

        cast_media_leases().lock().unwrap().revoke_session(&session_id);
        media_source_registry().lock().unwrap().remove(&source_id);
        std::fs::remove_file(media_path).unwrap();
    }

    #[test]
    fn hls_rewrite_keeps_relative_segments_and_key_uris_behind_tokens() {
        LOOPBACK_MEDIA_BASE_URL
            .get_or_init(|| "http://127.0.0.1:39001".to_string());
        let base = Url::parse("https://media.example.test/live/master.m3u8").unwrap();
        let backend = HttpMediaSourceBackend::new(base.clone(), HttpSourceOptions::default());
        let playlist = rewrite_playlist_for_endpoint(
            &backend,
            &base,
            "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"keys/session.key\"\nsegments/0001.ts",
        ).unwrap();
        let rewritten = playlist.lines().collect::<Vec<_>>();
        let key_url = rewritten[1]
            .split("URI=\"")
            .nth(1)
            .unwrap()
            .trim_end_matches('"');
        let segment_url = rewritten[2];

        assert!(key_url.starts_with("http://127.0.0.1:39001/stream/"));
        assert!(segment_url.starts_with("http://127.0.0.1:39001/stream/"));
        let key_target = url::Url::parse(key_url).unwrap().path().to_string();
        let segment_target = url::Url::parse(segment_url).unwrap().path().to_string();
        assert_eq!(
            lookup_media_source(&key_target).unwrap().origin(),
            "https://media.example.test/live/keys/session.key"
        );
        assert_eq!(
            lookup_media_source(&segment_target).unwrap().origin(),
            "https://media.example.test/live/segments/0001.ts"
        );
    }

    #[test]
    fn cast_hls_rewrite_keeps_child_resources_inside_the_same_lease() {
        let lease_token = uuid::Uuid::new_v4().to_string();
        let session_id = format!("test-session-{}", uuid::Uuid::new_v4());
        let source_id = uuid::Uuid::new_v4().to_string();
        let receiver_ip = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 20));
        cast_media_leases()
            .lock()
            .unwrap()
            .insert(CastMediaLease::new_with_token(
                lease_token.clone(),
                session_id.clone(),
                source_id,
                receiver_ip,
                Duration::from_secs(60),
            ))
            .unwrap();
        let endpoint = CastMediaEndpoint {
            public_base_url: "http://192.0.2.10:39002".to_string(),
            lease_token: lease_token.clone(),
        };
        let base = Url::parse("https://media.example.test/live/master.m3u8").unwrap();
        let backend = HttpMediaSourceBackend::for_cast(base.clone(), endpoint, HttpSourceOptions::default());
        let manifest = "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"keys/session.key\"\nsegments/0001.ts";
        let playlist = rewrite_playlist_for_endpoint(&backend, &base, manifest).unwrap();
        let repeated = rewrite_playlist_for_endpoint(&backend, &base, manifest).unwrap();
        assert_eq!(playlist, repeated);
        let rewritten = playlist.lines().collect::<Vec<_>>();
        let key_url = rewritten[1]
            .split("URI=\"")
            .nth(1)
            .unwrap()
            .trim_end_matches('"');
        let segment_url = rewritten[2];
        for url in [key_url, segment_url] {
            let parsed = url::Url::parse(url).unwrap();
            assert_eq!(parsed.scheme(), "http");
            assert_eq!(parsed.host_str(), Some("192.0.2.10"));
            let route = parse_cast_media_route(parsed.path()).unwrap();
            assert_eq!(route.lease_token, lease_token);
            let child_source_id = route.source_id.unwrap();
            assert!(cast_media_leases()
                .lock()
                .unwrap()
                .authorize(&lease_token, receiver_ip)
                .unwrap()
                .contains_source(child_source_id));
            media_source_registry().lock().unwrap().remove(child_source_id);
        }
        cast_media_leases().lock().unwrap().revoke_session(&session_id);
    }

    #[test]
    fn cast_session_revocation_releases_primary_and_child_media_sources() {
        let primary_source = uuid::Uuid::new_v4().to_string();
        let child_source = uuid::Uuid::new_v4().to_string();
        let session_id = format!("test-session-{}", uuid::Uuid::new_v4());
        let receiver_ip = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 20));
        {
            let mut sources = media_source_registry().lock().unwrap();
            sources.insert(primary_source.clone(), Arc::new(TestBackend::new("https://example.test/master.m3u8")));
            sources.insert(child_source.clone(), Arc::new(TestBackend::new("https://example.test/segment.ts")));
        }
        let lease = CastMediaLease::new(
            session_id.clone(),
            primary_source.clone(),
            receiver_ip,
            Duration::from_secs(60),
        );
        let lease_token = lease.token.clone();
        cast_media_leases().lock().unwrap().insert(lease).unwrap();
        assert!(matches!(cast_media_leases()
            .lock()
            .unwrap()
            .register_resource(
                &lease_token,
                "https://example.test/segment.ts".to_string(),
                child_source.clone(),
            ),
            ResourceRegistration::Registered,
        ));

        revoke_cast_media_session(&session_id);

        let mut sources = media_source_registry().lock().unwrap();
        assert!(sources.get(&primary_source).is_none());
        assert!(sources.get(&child_source).is_none());
    }

    #[test]
    fn expired_cast_lease_releases_its_media_source() {
        let source_id = uuid::Uuid::new_v4().to_string();
        let session_id = format!("test-session-{}", uuid::Uuid::new_v4());
        let receiver_ip = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 20));
        media_source_registry()
            .lock()
            .unwrap()
            .insert(source_id.clone(), Arc::new(TestBackend::new("https://example.test/expired.mp4")));
        cast_media_leases()
            .lock()
            .unwrap()
            .insert(CastMediaLease::new(
                session_id,
                source_id.clone(),
                receiver_ip,
                Duration::ZERO,
            ))
            .unwrap();

        cleanup_expired_cast_media_leases();

        assert!(media_source_registry().lock().unwrap().get(&source_id).is_none());
    }

    #[test]
    fn backend_registry_reuses_origin_and_removes_idle_entries() {
        let mut registry = MediaSourceRegistry::new();
        registry.insert("token-a".to_string(), Arc::new(TestBackend::new("https://example.test/a.mp4")));

        assert_eq!(
            registry
                .find_token_matching(|backend| backend.origin() == "https://example.test/a.mp4")
                .as_deref(),
            Some("token-a")
        );
        assert_eq!(registry.get("token-a").unwrap().label(), "test");

        let now = Instant::now();
        registry.entries.get_mut("token-a").unwrap().last_access = now - MEDIA_SOURCE_IDLE_TIMEOUT - Duration::from_secs(1);
        registry.cleanup_idle(now);
        assert!(registry.get("token-a").is_none());
    }

    #[test]
    fn loopback_smb_reuses_only_matching_credentials_and_excludes_cast_backends() {
        let origin = "smb://nas.test/share/file.mkv";
        let authenticated = "smb://fixture:secret@nas.test/share/file.mkv";
        let mut registry = MediaSourceRegistry::new();
        registry.insert(
            "cast-token".to_string(),
            Arc::new(SmbMediaSourceBackend::new(
                origin.to_string(),
                authenticated.to_string(),
                false,
            )),
        );

        let mut tokens = std::collections::HashSet::new();
        for open_url in [
            authenticated,
            origin,
            "smb://fixture:new-secret@nas.test/share/file.mkv",
            "smb://other:secret@nas.test/share/file.mkv",
            "smb://fixture:@nas.test/share/file.mkv",
        ] {
            let safe_origin = smb_media_origin(open_url).unwrap();
            assert_eq!(safe_origin, origin);
            let token = register_loopback_smb_source(&mut registry, safe_origin.clone(), open_url);
            assert_ne!(token, "cast-token");
            assert!(tokens.insert(token.clone()));
            assert_eq!(registry.get(&token).unwrap().origin(), origin);
            assert_eq!(
                register_loopback_smb_source(&mut registry, safe_origin, open_url),
                token,
            );
        }
        for token in tokens {
            assert!(registry.get(&token).is_some());
        }
    }
}
