mod parallel;

use self::parallel::ParallelRangeReader;
use super::http::client::build_blocking_client;
use super::http::request::{
    blocking_retry_after_delay, retryable_upstream_status, wait_until_source_available_blocking,
    FETCH_REMOTE_MAX_RETRIES, FETCH_REMOTE_RETRY_DELAY,
};
use super::http::{parse_http_url, redact_url};
use super::metrics::DownloadSpeedRecorder;
use super::range::{
    is_parallel_range_excluded_url, parallel_range_enabled, parse_content_range, validate_range_response,
    ByteRange, RangeVersion, PARALLEL_RANGE_CHUNK_BYTES, PARALLEL_RANGE_CONNECTIONS,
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
use std::io::Read;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media_gateway::new_download_speed_meter;
    use crate::media_gateway::tests::read_origin_request;
    use reqwest::header::HeaderValue;
    use std::time::Duration;
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;
    use url::Url;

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
}
