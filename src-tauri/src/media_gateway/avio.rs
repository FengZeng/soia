mod audio;
mod parallel;

pub(crate) use audio::RemuxReader;

use self::parallel::ParallelRangeReader;
use super::http::client::build_blocking_client;
use super::http::request::{
    blocking_retry_after_delay, retryable_upstream_status, wait_until_source_available_blocking,
    FETCH_REMOTE_MAX_RETRIES, FETCH_REMOTE_RETRY_DELAY,
};
use super::http::{parse_http_url, AudioUpstream};
use super::metrics::DownloadSpeedRecorder;
use super::range::{
    is_parallel_range_excluded_url, parallel_range_enabled, parse_content_range, validate_range_response,
    ByteRange, RangeVersion, RangeVersionMismatch, PARALLEL_RANGE_CHUNK_BYTES, PARALLEL_RANGE_CONNECTIONS,
    PARALLEL_RANGE_MIN_BYTES,
};
use super::{
    send_blocking_http_request, DownloadSpeedMeterHandle, HttpRequestError, HttpSourceOptions,
    HttpUpstream, UPSTREAM_READ_TIMEOUT,
};
use log::{debug, warn};
use reqwest::blocking::{Client as BlockingClient, Response as BlockingResponse};
use reqwest::header::{CONTENT_LENGTH, CONTENT_RANGE};
use reqwest::{Method, StatusCode};
use std::collections::VecDeque;
use std::io::{ErrorKind, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;
use tauri::AppHandle;
use tokio::sync::Semaphore;

/// A direct, seekable byte source for FFmpeg custom AVIO inputs.  It deliberately bypasses the
/// loopback HTTP listener while retaining the gateway's request policy (proxy, headers, retries
/// and Range requests).
#[derive(Clone)]
pub(crate) struct FfmpegAvioInput {
    upstream: Arc<HttpUpstream>,
    available_at: Option<i64>,
    audio_fallbacks: VecDeque<AudioUpstream>,
    app_handle: AppHandle,
    download_speed_meter: DownloadSpeedMeterHandle,
}

pub(crate) struct FfmpegByteStream {
    trace: Arc<str>,
    upstream: Arc<HttpUpstream>,
    available_at: Option<i64>,
    audio_fallbacks: VecDeque<AudioUpstream>,
    client: BlockingClient,
    response: Option<SequentialResponse>,
    sequential_version: Option<RangeVersion>,
    position: u64,
    size: Option<u64>,
    read_failure: Option<String>,
    parallel_reader: Option<ParallelRangeReader>,
    parallel_slots: Arc<Semaphore>,
    parallel_version: Option<RangeVersion>,
    can_probe_parallel: bool,
    cancelled: Arc<AtomicBool>,
    download_speed_recorder: DownloadSpeedRecorder,
}

struct SequentialResponse {
    body: BlockingResponse,
    remaining: Option<u64>,
}

impl SequentialResponse {
    fn read(&mut self, buffer: &mut [u8], cancelled: &AtomicBool) -> Result<usize, AvioFailure> {
        let check_end = self.body.headers().get(CONTENT_LENGTH).is_none();
        let mut read = |bytes: &mut [u8]| {
            let result = self.body.read(bytes);
            if cancelled.load(Ordering::Acquire) {
                return Err(AvioFailure::Cancelled);
            }
            result.map_err(|error| AvioFailure::Body(BodyFailure::from_io(&error)))
        };
        let Some(remaining) = &mut self.remaining else {
            return read(buffer);
        };
        let limit = (*remaining).min(buffer.len() as u64) as usize;
        let count = read(&mut buffer[..limit])?;
        *remaining -= count as u64;
        // Without Content-Length, HTTP framing does not enforce the declared 206 span.
        // Check even the last range before the caller reports a clean resource EOF.
        if *remaining == 0 && check_end && read(&mut [0])? != 0 {
            return Err(AvioFailure::InvalidRange);
        }
        Ok(count)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BodyFailure {
    Io(ErrorKind),
    Decode,
    Response,
    Request,
}

impl BodyFailure {
    fn from_io(error: &std::io::Error) -> Self {
        // Blocking reqwest wraps timeouts and response failures in io::ErrorKind::Other.
        // Inspect the source chain without formatting any error (it can contain the URL).
        let mut cause: &(dyn std::error::Error + 'static) = error;
        let mut fallback = Self::Io(error.kind());
        loop {
            if let Some(io) = cause.downcast_ref::<std::io::Error>() {
                if io.kind() != ErrorKind::Other {
                    return Self::Io(io.kind());
                }
                if let Some(inner) = io.get_ref() {
                    cause = inner;
                    continue;
                }
            }
            if let Some(request) = cause.downcast_ref::<reqwest::Error>() {
                if request.is_timeout() {
                    return Self::Io(ErrorKind::TimedOut);
                }
                fallback = if request.is_body() {
                    Self::Response
                } else if request.is_decode() {
                    Self::Decode
                } else {
                    Self::Request
                };
            }
            let Some(inner) = cause.source() else { return fallback };
            cause = inner;
        }
    }

    fn kind(self) -> ErrorKind {
        match self {
            Self::Io(kind) => kind,
            _ => ErrorKind::Other,
        }
    }
}

#[derive(Clone)]
struct FfmpegRangeRequest {
    trace: Arc<str>,
    upstream: Arc<HttpUpstream>,
    available_at: Option<i64>,
    client: BlockingClient,
    cancelled: Arc<AtomicBool>,
    version: Option<RangeVersion>,
}

// Only these safe values cross from the request layer into AVIO diagnostics.
#[derive(Clone, Copy, Debug)]
enum AvioFailure {
    Cancelled,
    Http(u16),
    Timeout,
    Connect,
    Transport,
    Policy,
    VersionChanged(RangeVersionMismatch),
    SizeChanged,
    InvalidRange,
    UnsupportedRange,
    Body(BodyFailure),
}

impl std::fmt::Display for AvioFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::VersionChanged(reason) => write!(f, "VersionChanged reason={reason:?}"),
            Self::Body(cause) => write!(f, "Body reason={cause:?}"),
            _ => write!(f, "{self:?}"),
        }
    }
}

impl AvioFailure {
    fn kind(self) -> ErrorKind {
        match self {
            Self::Cancelled => ErrorKind::Interrupted,
            Self::Timeout => ErrorKind::TimedOut,
            Self::Http(401 | 403) => ErrorKind::PermissionDenied,
            Self::Http(404) => ErrorKind::NotFound,
            Self::VersionChanged(_) | Self::SizeChanged | Self::InvalidRange => ErrorKind::InvalidData,
            Self::UnsupportedRange => ErrorKind::Unsupported,
            Self::Body(cause) => cause.kind(),
            _ => ErrorKind::Other,
        }
    }
}

/// Creates the input passed to FFmpeg's custom AVIO bridge.  Unlike
/// a loopback proxy URL, this does not start or use the loopback listener.
pub(crate) fn create_ffmpeg_avio_input(
    app_handle: AppHandle,
    source_url: &str,
    options: HttpSourceOptions,
    download_speed_meter: DownloadSpeedMeterHandle,
) -> Result<FfmpegAvioInput, String> {
    let url = parse_http_url(source_url)
        .ok_or_else(|| "FFmpeg AVIO only accepts HTTP(S) sources".to_string())?;
    Ok(FfmpegAvioInput {
        available_at: options.available_at,
        upstream: Arc::new(HttpUpstream::new(url, options)),
        audio_fallbacks: VecDeque::new(),
        app_handle,
        download_speed_meter,
    })
}

impl FfmpegAvioInput {
    pub(super) fn with_audio_fallbacks(mut self, tracks: &[crate::ytdlp::AudioFallback]) -> Self {
        self.audio_fallbacks = tracks.iter().map(|track| self.upstream.audio_fallback(track)).collect();
        self
    }

    pub(crate) fn open(
        &self,
        cancelled: Arc<AtomicBool>,
        remux_id: u64,
        track: &'static str,
    ) -> Result<FfmpegByteStream, String> {
        Ok(FfmpegByteStream {
            trace: format!("remux_id={remux_id} track={track}").into(),
            upstream: self.upstream.clone(),
            available_at: self.available_at,
            audio_fallbacks: self.audio_fallbacks.clone(),
            client: build_blocking_client(&self.app_handle, self.upstream.public_only)?,
            response: None,
            sequential_version: None,
            position: 0,
            size: None,
            read_failure: None,
            parallel_reader: None,
            parallel_slots: Arc::new(Semaphore::new(PARALLEL_RANGE_CONNECTIONS)),
            parallel_version: None,
            can_probe_parallel: true,
            cancelled,
            download_speed_recorder: DownloadSpeedRecorder::new(self.download_speed_meter.clone()),
        })
    }
}

const AVSEEK_SIZE: i32 = 0x10000;

fn seek_position(
    offset: i64,
    whence: i32,
    current: u64,
    size: impl FnOnce() -> Result<u64, String>,
) -> Result<u64, String> {
    let base = match whence & 0xffff {
        0 => 0,       // SEEK_SET
        1 => current, // SEEK_CUR
        2 => size()?, // SEEK_END
        _ => return Err("FFmpeg requested an unsupported seek mode".into()),
    };
    base.checked_add_signed(offset)
        .ok_or_else(|| "FFmpeg requested an invalid input seek position".to_string())
}

impl FfmpegByteStream {
    /// Return the length learned from previous responses without probing the origin.
    pub(crate) fn known_size(&self) -> Option<u64> {
        self.size
    }

    /// A demuxer can turn a failed AVIO read into an EOF or even a partial packet.
    /// Remember terminal errors only, after retry and parallel fallback have run.
    pub(crate) fn read_failure(&self) -> Option<&str> {
        self.read_failure.as_deref()
    }

    pub(crate) fn read(&mut self, buffer: &mut [u8]) -> Result<usize, ErrorKind> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err(ErrorKind::Interrupted);
        }
        if self.read_failure.is_some() {
            return Err(ErrorKind::Other);
        }
        if buffer.is_empty() {
            return Ok(0);
        }
        if self.size.is_some_and(|size| self.position >= size) {
            return Ok(0);
        }
        match self.read_inner(buffer) {
            Ok(read) => Ok(read),
            Err(AvioFailure::Cancelled) => Err(ErrorKind::Interrupted),
            Err(error) => {
                let failure = format!(
                    "AVIO {} read failed kind={error} offset={} size={:?}",
                    self.trace, self.position, self.size,
                );
                // Log at the failure site even if the gateway drops the worker result later.
                warn!("{failure}");
                self.read_failure = Some(failure);
                Err(error.kind())
            }
        }
    }

    fn read_inner(&mut self, buffer: &mut [u8]) -> Result<usize, AvioFailure> {
        if self.parallel_reader.is_none() && self.response.is_none() {
            self.try_start_parallel_reader();
        }
        if let Some(reader) = self.parallel_reader.as_mut() {
            match reader.read_at(self.position, buffer) {
                Ok(read) => {
                    if read > 0 {
                        self.can_probe_parallel = false;
                        self.audio_fallbacks.clear();
                    }
                    self.position = self.position.saturating_add(read as u64);
                    return Ok(read);
                }
                Err(_) => {
                    if self.cancelled.load(Ordering::Acquire) {
                        return Err(AvioFailure::Cancelled);
                    }
                    warn!(
                        "disabling FFmpeg AVIO parallel range prefetch {} offset={}",
                        self.trace, self.position
                    );
                    self.parallel_reader = None;
                }
            }
        }
        for attempt in 0..=FETCH_REMOTE_MAX_RETRIES {
            if self.cancelled.load(Ordering::Acquire) {
                return Err(AvioFailure::Cancelled);
            }
            // Continue a short 206 at the next byte without consuming a retry or
            // restarting a parallel reader that has already fallen back.
            if self.response.as_ref().is_none_or(|response| response.remaining == Some(0)) {
                self.open_at(self.position)?;
            }
            let started_at = Instant::now();
            let response = self.response.as_mut().expect("response was opened above");
            let cause = match response.read(buffer, &self.cancelled) {
                Ok(0) if self.size.is_some_and(|size| self.position < size) => BodyFailure::Io(ErrorKind::UnexpectedEof),
                Ok(read) => {
                    self.download_speed_recorder
                        .record_transfer(read, started_at, Instant::now());
                    self.position = self.position.saturating_add(read as u64);
                    return Ok(read);
                }
                Err(AvioFailure::Body(cause)) => cause,
                Err(error) => return Err(error),
            };
            if attempt == FETCH_REMOTE_MAX_RETRIES {
                return Err(AvioFailure::Body(cause));
            }
            debug!(
                "restarting FFmpeg AVIO range read {} offset={} kind={cause:?} retry={}",
                self.trace, self.position, attempt + 1
            );
            self.response = None;
            if cause.kind() != ErrorKind::UnexpectedEof || attempt > 0 {
                std::thread::sleep(FETCH_REMOTE_RETRY_DELAY);
            }
        }
        unreachable!("the retry loop always returns")
    }

    pub(crate) fn seek(&mut self, offset: i64, whence: i32) -> Result<i64, String> {
        if whence == AVSEEK_SIZE {
            return self
                .size()
                .map(|size| size.min(i64::MAX as u64) as i64);
        }
        if self.cancelled.load(Ordering::Acquire) {
            return Err("FFmpeg input was cancelled".to_string());
        }
        let position = seek_position(offset, whence, self.position, || self.size())?;
        self.position = position;
        self.response = None;
        self.parallel_reader = None;
        Ok(position.min(i64::MAX as u64) as i64)
    }

    fn size(&mut self) -> Result<u64, String> {
        if let Some(size) = self.size {
            return Ok(size);
        }
        let response = self.request_at(0, Some(0)).map_err(|error| error.to_string())?;
        let (size, _) = response_bounds(&response, 0)?;
        let size = size
            .ok_or_else(|| "media gateway source did not report a content length".to_string())?;
        self.audio_fallbacks.clear();
        self.size = Some(size);
        Ok(size)
    }

    fn open_at(&mut self, position: u64) -> Result<(), AvioFailure> {
        // Before the decoder receives any bytes, a failed prefetch can fall back to a fresh stream.
        if self.can_probe_parallel && self.parallel_version.take().is_some() {
            self.size = None;
        }
        self.can_probe_parallel = false;
        let response = self.request_at(position, None)?;
        self.audio_fallbacks.clear();
        if position > 0 && response.status() != StatusCode::PARTIAL_CONTENT {
            return Err(AvioFailure::UnsupportedRange);
        }
        let (size, range) = response_bounds(&response, position).map_err(|reason| {
            // response_bounds reports only fixed messages and parsed numeric bounds.
            warn!("FFmpeg AVIO {} invalid range offset={position} reason={reason}", self.trace);
            AvioFailure::InvalidRange
        })?;
        if let Some(size) = size {
            if let Some(known) = self.size.filter(|known| size != *known) {
                warn!("FFmpeg AVIO {} size changed offset={position} expected={known} received={size}", self.trace);
                return Err(AvioFailure::SizeChanged);
            }
            self.size = Some(size);
        }
        // Pin actual 206 data independently of prefetch eligibility. An ordinary
        // 200 may ignore Range, including when FFmpeg reopens it from byte zero.
        if range.is_some() && self.parallel_version.is_none() && self.sequential_version.is_none() {
            self.sequential_version = RangeVersion::from_response(response.url(), response.headers());
        }
        self.response = Some(SequentialResponse { body: response, remaining: range.map(ByteRange::len) });
        Ok(())
    }

    fn request_at(&mut self, position: u64, end: Option<u64>) -> Result<BlockingResponse, AvioFailure> {
        // A speculative parallel probe does not expose a size to the demuxer.
        // A successful AVSEEK_SIZE, sequential open or parallel read locks the
        // representation, even if FFmpeg later seeks back to byte zero.
        let mut result = self.range_request().fetch(position, end, None);
        if position != 0 || self.position != 0 || self.size.is_some() {
            return result;
        }
        while matches!(result, Err(AvioFailure::Http(403))) {
            let Some(track) = self.audio_fallbacks.pop_front() else { break; };
            warn!(
                "FFmpeg AVIO {} initial audio request rejected status=403 trying fallback remaining={}",
                self.trace, self.audio_fallbacks.len()
            );
            self.upstream = track.upstream;
            self.available_at = track.available_at;
            result = self.range_request().fetch(position, end, None);
            if let Ok(response) = &result {
                log::info!("FFmpeg AVIO {} audio fallback accepted status={}", self.trace, response.status().as_u16());
            }
        }
        result
    }

    fn range_request(&self) -> FfmpegRangeRequest {
        FfmpegRangeRequest {
            trace: self.trace.clone(),
            upstream: self.upstream.clone(),
            available_at: self.available_at,
            client: self.client.clone(),
            cancelled: self.cancelled.clone(),
            version: self.parallel_version.as_ref().or(self.sequential_version.as_ref()).cloned(),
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
            let Ok((Some(size), _)) = response_bounds(&response, 0) else {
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
            "enabled FFmpeg AVIO parallel range prefetch {} size={} chunk={} connections={}",
            self.trace,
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
    ) -> Result<BlockingResponse, AvioFailure> {
        wait_until_source_available_blocking(
            self.upstream.url.as_str(),
            self.available_at,
            &self.cancelled,
        ).map_err(|_| AvioFailure::Cancelled)?;
        let range = end.map_or_else(
            || format!("bytes={position}-"),
            |end| format!("bytes={position}-{end}"),
        );
        let mut last_error = AvioFailure::Transport;
        let mut retry_delay = FETCH_REMOTE_RETRY_DELAY;
        let mut if_range = self.version.as_ref().map(|version| &version.etag);
        let cancelled = || {
            self.cancelled.load(Ordering::Acquire)
                || reader_cancelled.is_some_and(|state| state.load(Ordering::Acquire))
        };
        for attempt in 0..=FETCH_REMOTE_MAX_RETRIES {
            if cancelled() {
                return Err(AvioFailure::Cancelled);
            }
            if attempt > 0 {
                std::thread::sleep(retry_delay);
                if cancelled() {
                    return Err(AvioFailure::Cancelled);
                }
            }
            match send_blocking_http_request(
                &self.client,
                Method::GET,
                &self.upstream,
                Some(&range),
                if_range,
                UPSTREAM_READ_TIMEOUT,
                cancelled,
            ) {
                _ if cancelled() => return Err(AvioFailure::Cancelled),
                Ok(response) if response.status().is_success() => {
                    if let Some(version) = &self.version {
                        if let Err(reason) = version.check(response.status(), response.url(), response.headers()) {
                            // Some origins ignore conditional Range or omit its ETag. Discard
                            // that response and try one plain Range within the same budget.
                            // The pinned version and open_at's byte/size checks still apply.
                            let retry = end.is_none() && if_range.is_some()
                                && attempt < FETCH_REMOTE_MAX_RETRIES
                                && matches!(reason, RangeVersionMismatch::UnexpectedStatus(_) | RangeVersionMismatch::MissingEtag);
                            warn!(
                                "FFmpeg AVIO {} rejected range offset={position} status={} if_range={} reason={reason:?} retry_without_if_range={retry}",
                                self.trace, response.status().as_u16(), if_range.is_some(),
                            );
                            if retry {
                                if_range = None;
                                retry_delay = FETCH_REMOTE_RETRY_DELAY;
                                continue;
                            }
                            return Err(AvioFailure::VersionChanged(reason));
                        }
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
                            "honoring upstream Retry-After for FFmpeg AVIO {} status={} delay_ms={}",
                            self.trace, status.as_u16(), retry_delay.as_millis(),
                        );
                        continue;
                    }
                    debug!("FFmpeg AVIO {} range request rejected status={} offset={position}", self.trace, status.as_u16());
                    return Err(AvioFailure::Http(status.as_u16()));
                }
                Err(HttpRequestError::Transport(error)) => {
                    last_error = if error.is_timeout() {
                        AvioFailure::Timeout
                    } else if error.is_connect() {
                        AvioFailure::Connect
                    } else {
                        AvioFailure::Transport
                    };
                    retry_delay = FETCH_REMOTE_RETRY_DELAY;
                    if !error.is_connect() && !error.is_request() {
                        break;
                    }
                }
                Err(_) => return Err(AvioFailure::Policy),
            }
        }
        Err(last_error)
    }
}

fn response_bounds(
    response: &BlockingResponse,
    requested_start: u64,
) -> Result<(Option<u64>, Option<ByteRange>), String> {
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
        let range = ByteRange { start, end };
        validate_range_response(response.status(), response.headers(), range, total)?;
        return Ok((Some(total), Some(range)));
    }
    let size = response
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .and_then(|length| requested_start.checked_add(length));
    Ok((size, None))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media_gateway::new_download_speed_meter;
    use crate::media_gateway::tests::audio::origin as audio_origin;
    use crate::media_gateway::tests::read_origin_request;
    use reqwest::header::HeaderValue;
    use std::time::Duration;
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;
    use url::Url;

    pub(super) fn test_stream(url: Url) -> FfmpegByteStream {
        FfmpegByteStream {
            trace: "remux_id=7 track=audio".into(),
            upstream: Arc::new(HttpUpstream::new(url, HttpSourceOptions::default())),
            available_at: None,
            audio_fallbacks: VecDeque::new(),
            client: reqwest::blocking::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(2))
                .build().unwrap(),
            response: None,
            sequential_version: None,
            position: 0,
            size: None,
            read_failure: None,
            parallel_reader: None,
            parallel_slots: Arc::new(Semaphore::new(PARALLEL_RANGE_CONNECTIONS)),
            parallel_version: None,
            can_probe_parallel: false,
            cancelled: Arc::new(AtomicBool::new(false)),
            download_speed_recorder: DownloadSpeedRecorder::new(new_download_speed_meter()),
        }
    }

    #[tokio::test]
    async fn ffmpeg_first_real_audio_get_can_fall_back_after_an_unpublished_probe() {
        let (url, tracks, server) = audio_origin(&[
            ("high", "0-0", 206), ("high", "0-", 403), ("medium", "0-", 206),
            ("medium", "1-", 206), ("medium", "0-", 403),
        ]).await;
        tokio::task::spawn_blocking(move || {
            let mut source = test_stream(url);
            source.audio_fallbacks = tracks.iter().map(|track| source.upstream.audio_fallback(track)).collect();
            // An internal prefetch probe can succeed while the real open fails.
            drop(source.request_at(0, Some(0)).unwrap());
            let mut data = [0; 3];
            assert_eq!(source.read(&mut data), Ok(3));
            assert_eq!(&data, b"MID");
            assert_eq!(source.seek(0, AVSEEK_SIZE), Ok(3));
            assert!(source.read_failure().is_none());
            assert_eq!(source.seek(1, 0), Ok(1));
            assert_eq!(source.read(&mut data), Ok(2));
            assert_eq!(&data[..2], b"ID");
            // A later 403 at byte zero cannot switch to a different encoding.
            assert_eq!(source.seek(0, 0), Ok(0));
            assert_eq!(source.read(&mut data), Err(ErrorKind::PermissionDenied));
            assert!(source.read_failure().unwrap().contains("Http(403)"));
        }).await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn ffmpeg_size_request_can_choose_audio_but_published_size_pins_it() {
        let (url, tracks, server) = audio_origin(&[
            ("high", "0-0", 403), ("medium", "0-0", 206), ("medium", "0-", 403),
        ]).await;
        tokio::task::spawn_blocking(move || {
            let mut source = test_stream(url);
            source.audio_fallbacks = tracks.iter().map(|track| source.upstream.audio_fallback(track)).collect();
            assert_eq!(source.seek(0, AVSEEK_SIZE), Ok(3));
            assert_eq!(source.read(&mut [0]), Err(ErrorKind::PermissionDenied));
            assert_eq!(source.known_size(), Some(3));
        }).await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn ffmpeg_first_read_after_a_nonzero_seek_is_not_an_audio_open() {
        let (url, tracks, server) = audio_origin(&[("high", "2-", 403)]).await;
        tokio::task::spawn_blocking(move || {
            let mut source = test_stream(url);
            source.audio_fallbacks = tracks.iter().map(|track| source.upstream.audio_fallback(track)).collect();
            assert_eq!(source.seek(2, 0), Ok(2));
            assert_eq!(source.read(&mut [0]), Err(ErrorKind::PermissionDenied));
            assert!(source.read_failure().unwrap().contains("offset=2"));
        }).await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn ffmpeg_audio_exhaustion_and_non_403_errors_preserve_the_terminal_failure() {
        for (steps, expected) in [
            (&[("high", "0-", 403), ("medium", "0-", 403), ("low", "0-", 403)][..], ErrorKind::PermissionDenied),
            (&[("high", "0-", 404)][..], ErrorKind::NotFound),
        ] {
            let (url, tracks, server) = audio_origin(steps).await;
            tokio::task::spawn_blocking(move || {
                let mut source = test_stream(url);
                source.audio_fallbacks = tracks.iter().map(|track| source.upstream.audio_fallback(track)).collect();
                assert_eq!(source.read(&mut [0]), Err(expected));
                assert!(source.read_failure().unwrap().contains("offset=0"));
            }).await.unwrap();
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn ffmpeg_continues_short_ranges_at_the_next_byte() {
        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}/video?token=private", origin.local_addr().unwrap())).unwrap();
        let origin_task = tokio::spawn(async move {
            for (start, part) in [(0, "abc"), (3, "def"), (6, "ghi"), (9, "jkl")] {
                let (mut stream, _) = origin.accept().await.unwrap();
                let request = read_origin_request(&mut stream).await;
                assert!(request.contains(&format!("\r\nrange: bytes={start}-\r\n")));
                assert!(!request.contains("\r\nif-range:"));
                let body = if start == 3 {
                    format!("ETag: W/\"weak\"\r\nTransfer-Encoding: chunked\r\n\r\n3\r\n{part}\r\n0\r\n\r\n")
                } else {
                    format!("Content-Length: 3\r\n\r\n{part}")
                };
                let response = format!("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{}/12\r\nConnection: close\r\n{body}", start + 2);
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });
        tokio::task::spawn_blocking(move || {
            let mut avio = test_stream(url);
            let mut data = [0];
            for expected in b"abcdefghijkl" {
                assert_eq!(avio.read(&mut data), Ok(1));
                assert_eq!(data[0], *expected);
            }
            assert_eq!(avio.read(&mut data), Ok(0));
            assert!(avio.read_failure().is_none());
        }).await.unwrap();
        origin_task.await.unwrap();
    }

    #[tokio::test]
    async fn ffmpeg_sequential_ranges_reject_a_changed_strong_etag_even_at_the_same_size() {
        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}/video", origin.local_addr().unwrap())).unwrap();
        let origin_task = tokio::spawn(async move {
            for (start, tag, part) in [(0, "v1", "abc"), (3, "v1", "def"), (6, "v2", "XYZ")] {
                let (mut stream, _) = origin.accept().await.unwrap();
                let request = read_origin_request(&mut stream).await;
                assert!(request.contains(&format!("\r\nrange: bytes={start}-\r\n")));
                assert_eq!(request.contains("\r\nif-range: \"v1\"\r\n"), start > 0);
                let response = format!("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{}/9\r\nETag: \"{tag}\"\r\nContent-Length: 3\r\nConnection: close\r\n\r\n{part}", start + 2);
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });
        tokio::task::spawn_blocking(move || {
            let mut avio = test_stream(url);
            let mut byte = [0];
            for expected in b"abcdef" {
                assert_eq!(avio.read(&mut byte), Ok(1));
                assert_eq!(byte[0], *expected);
            }
            assert_eq!(avio.read(&mut byte), Err(ErrorKind::InvalidData));
            assert!(avio.read_failure().unwrap().contains("VersionChanged reason=ChangedEtag"));
            assert_eq!(avio.position, 6);
        }).await.unwrap();
        origin_task.await.unwrap();
    }

    async fn resume_after_short_body(conditional: &'static str, plain: &'static str, failure: Option<&'static str>) {
        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}/audio?token=private", origin.local_addr().unwrap())).unwrap();
        let origin_task = tokio::spawn(async move {
            // HTTP framing is complete, but three of the six promised bytes are missing.
            let initial = "206 Partial Content\r\nContent-Range: bytes 0-5/6\r\nETag: \"v1\"\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\n";
            for (start, expected_if_range, response) in [(0, false, initial), (3, true, conditional), (3, false, plain)] {
                let (mut stream, _) = origin.accept().await.unwrap();
                let request = read_origin_request(&mut stream).await;
                assert!(request.contains(&format!("\r\nrange: bytes={start}-\r\n")));
                assert_eq!(request.contains("\r\nif-range:"), expected_if_range);
                if expected_if_range {
                    assert!(request.contains("\r\nif-range: \"v1\"\r\n"));
                }
                let (status, fields) = response.split_once("\r\n").unwrap();
                stream.write_all(format!("HTTP/1.1 {status}\r\nConnection: close\r\n{fields}").as_bytes()).await.unwrap();
            }
        });
        tokio::task::spawn_blocking(move || {
            let mut avio = test_stream(url);
            assert_eq!(avio.known_size(), None);
            let mut byte = [0];
            for expected in b"abc" {
                assert_eq!(avio.read(&mut byte), Ok(1));
                assert_eq!(byte[0], *expected);
            }
            assert_eq!(avio.known_size(), Some(6));
            if let Some(reason) = failure {
                assert_eq!(avio.read(&mut byte), Err(ErrorKind::InvalidData));
                assert_eq!(avio.position, 3);
                assert_eq!(avio.known_size(), Some(6));
                let error = avio.read_failure().unwrap();
                assert!(error.contains(reason), "{error}");
                assert!(!error.contains("private"));
                assert!(!error.contains("http://"));
            } else {
                for expected in b"def" {
                    assert_eq!(avio.read(&mut byte), Ok(1));
                    assert_eq!(byte[0], *expected);
                }
                assert_eq!(avio.read(&mut byte), Ok(0));
                assert!(avio.read_failure().is_none());
            }
        }).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), origin_task).await.unwrap().unwrap();
    }

    const IGNORED_RANGE: &str = "200 OK\r\nETag: \"v1\"\r\nContent-Length: 6\r\n\r\nXXXXXX";
    const MISSING_ETAG: &str = "206 Partial Content\r\nContent-Range: bytes 3-5/6\r\nContent-Length: 3\r\n\r\nXXX";

    #[tokio::test]
    async fn ffmpeg_revalidates_plain_range_after_ignored_if_range_or_missing_etag() {
        let valid = "206 Partial Content\r\nContent-Range: bytes 3-5/6\r\nETag: \"v1\"\r\nContent-Length: 3\r\n\r\ndef";
        tokio::join!(
            resume_after_short_body(IGNORED_RANGE, valid, None),
            resume_after_short_body(MISSING_ETAG, valid, None),
        );
    }

    #[tokio::test]
    async fn ffmpeg_plain_retry_must_prove_the_same_version_and_bounds() {
        let changed = "206 Partial Content\r\nContent-Range: bytes 3-5/6\r\nETag: \"private\"\r\nContent-Length: 3\r\n\r\nXXX";
        let resized = "206 Partial Content\r\nContent-Range: bytes 3-5/7\r\nETag: \"v1\"\r\nContent-Length: 3\r\n\r\nXXX";
        let shifted = "206 Partial Content\r\nContent-Range: bytes 2-4/6\r\nETag: \"v1\"\r\nContent-Length: 3\r\n\r\nXXX";
        tokio::join!(
            resume_after_short_body(IGNORED_RANGE, changed, Some("ChangedEtag")),
            resume_after_short_body(IGNORED_RANGE, resized, Some("SizeChanged")),
            resume_after_short_body(IGNORED_RANGE, shifted, Some("InvalidRange")),
            resume_after_short_body(IGNORED_RANGE, IGNORED_RANGE, Some("UnexpectedStatus(200)")),
            resume_after_short_body(MISSING_ETAG, MISSING_ETAG, Some("MissingEtag")),
        );
    }

    #[tokio::test]
    async fn ffmpeg_body_timeout_is_distinct_from_other_reqwest_failures() {
        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/audio?token=private", origin.local_addr().unwrap());
        let origin_task = tokio::spawn(async move {
            let (mut stream, _) = origin.accept().await.unwrap();
            read_origin_request(&mut stream).await;
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\n").await.unwrap();
            std::future::pending::<()>().await;
        });
        tokio::task::spawn_blocking(move || {
            let client = BlockingClient::builder().no_proxy().timeout(Duration::from_millis(500)).build().unwrap();
            let body = client.get(url).send().unwrap();
            let mut response = SequentialResponse { body, remaining: None };
            let error = response.read(&mut [0], &AtomicBool::new(false)).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::TimedOut);
            assert!(!format!("{error:?}").contains("private"));
        }).await.unwrap();
        origin_task.abort();
    }

    #[tokio::test]
    async fn ffmpeg_rejects_chunked_bytes_past_the_declared_range_including_at_resource_end() {
        for total in [6, 3] {
            let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = Url::parse(&format!("http://{}/video", origin.local_addr().unwrap())).unwrap();
            let origin_task = tokio::spawn(async move {
                let (mut stream, _) = origin.accept().await.unwrap();
                read_origin_request(&mut stream).await;
                let response = format!("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-2/{total}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n3\r\nabc\r\n4\r\nXYZ!\r\n0\r\n\r\n");
                stream.write_all(response.as_bytes()).await.unwrap();
            });
            tokio::task::spawn_blocking(move || {
                let mut avio = test_stream(url);
                let mut data = [0; 10];
                loop {
                    match avio.read(&mut data) {
                        Ok(read) => assert!(read > 0 && avio.position <= 3),
                        Err(kind) => {
                            assert_eq!(kind, ErrorKind::InvalidData);
                            assert!(avio.read_failure().unwrap().contains("InvalidRange"));
                            break;
                        }
                    }
                }
            }).await.unwrap();
            origin_task.await.unwrap();
        }
    }

    #[tokio::test]
    async fn ffmpeg_can_reopen_an_ordinary_200_response_from_zero() {
        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}/video", origin.local_addr().unwrap())).unwrap();
        let origin_task = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut stream, _) = origin.accept().await.unwrap();
                let request = read_origin_request(&mut stream).await;
                assert!(!request.contains("\r\nif-range:"));
                stream.write_all(b"HTTP/1.1 200 OK\r\nETag: \"v1\"\r\nContent-Length: 1\r\nConnection: close\r\n\r\nx")
                    .await.unwrap();
            }
        });
        tokio::task::spawn_blocking(move || {
            let mut avio = test_stream(url);
            for _ in 0..2 {
                assert_eq!(avio.seek(0, 0), Ok(0));
                assert_eq!(avio.read(&mut [0]), Ok(1));
                assert_eq!(avio.read(&mut [0]), Ok(0));
            }
            assert!(avio.read_failure().is_none());
        }).await.unwrap();
        origin_task.await.unwrap();
    }

    #[tokio::test]
    async fn ffmpeg_no_progress_before_known_end_exhausts_retries() {
        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}/video?token=private", origin.local_addr().unwrap())).unwrap();
        let origin_task = tokio::spawn(async move {
            for _ in 0..=FETCH_REMOTE_MAX_RETRIES {
                let (mut stream, _) = origin.accept().await.unwrap();
                let request = read_origin_request(&mut stream).await;
                assert!(request.contains("\r\nrange: bytes=3-\r\n"));
                stream.write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 3-5/6\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n0\r\n\r\n")
                    .await.unwrap();
            }
        });
        tokio::task::spawn_blocking(move || {
            let mut avio = test_stream(url);
            avio.position = 3;
            avio.size = Some(6);
            let mut data = [0];
            assert_eq!(avio.read(&mut data), Err(ErrorKind::UnexpectedEof));
            let failure = avio.read_failure().unwrap().to_owned();
            assert!(failure.contains("offset=3"));
            assert!(!failure.contains("private"));
            assert!(avio.read(&mut data).is_err());
            assert_eq!(avio.read_failure(), Some(failure.as_str()));
        }).await.unwrap();
        origin_task.await.unwrap();
    }

    #[tokio::test]
    async fn ffmpeg_cancellation_before_a_late_http_rejection_is_not_an_input_error() {
        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}/video", origin.local_addr().unwrap())).unwrap();
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancel = cancelled.clone();
        let origin_task = tokio::spawn(async move {
            let (mut stream, _) = origin.accept().await.unwrap();
            read_origin_request(&mut stream).await;
            cancel.store(true, Ordering::Release);
            stream.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await.unwrap();
        });
        tokio::task::spawn_blocking(move || {
            let mut avio = test_stream(url);
            avio.cancelled = cancelled;
            assert_eq!(avio.read(&mut [0]), Err(ErrorKind::Interrupted));
            assert!(avio.read_failure().is_none());
        }).await.unwrap();
        origin_task.await.unwrap();
    }

    #[tokio::test]
    async fn ffmpeg_http_error_retains_only_safe_context_after_cancellation() {
        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}/video?token=private", origin.local_addr().unwrap())).unwrap();
        let origin_task = tokio::spawn(async move {
            let (mut stream, _) = origin.accept().await.unwrap();
            read_origin_request(&mut stream).await;
            stream.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 7\r\nConnection: close\r\n\r\nprivate")
                .await.unwrap();
        });
        tokio::task::spawn_blocking(move || {
            let mut avio = test_stream(url);
            assert_eq!(avio.read(&mut [0]), Err(ErrorKind::PermissionDenied));
            avio.cancelled.store(true, Ordering::Release);
            assert_eq!(avio.read(&mut [0]), Err(ErrorKind::Interrupted));
            let failure = avio.read_failure().unwrap();
            assert!(failure.contains("remux_id=7 track=audio"));
            assert!(failure.contains("Http(403)"));
            assert!(!failure.contains("private"));
            assert!(!failure.contains("http://"));
        }).await.unwrap();
        origin_task.await.unwrap();
    }

    #[test]
    fn ffmpeg_cancellation_and_known_eof_do_not_record_input_errors() {
        let mut avio = test_stream(Url::parse("http://127.0.0.1/video").unwrap());
        avio.size = Some(0);
        assert_eq!(avio.read(&mut [0]), Ok(0));
        avio.cancelled.store(true, Ordering::Release);
        assert_eq!(avio.read(&mut [0]), Err(std::io::ErrorKind::Interrupted));
        assert!(avio.read_failure().is_none());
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
            let mut avio = test_stream(version.resolved_url.clone());
            avio.size = Some(3);
            avio.parallel_version = Some(version);
            avio.can_probe_parallel = true;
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
            assert!(avio.read_failure().is_none());
            bytes
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            let bytes = read.await.unwrap();
            origin_task.await.unwrap();
            assert_eq!(bytes, b"abcd");
        }).await.unwrap();
    }
}
