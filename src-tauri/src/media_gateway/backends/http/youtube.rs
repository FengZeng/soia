//! Bounded, sequential requests for resolved YouTube VOD. mpv still sees a
//! single seekable resource. Never relax the generic parallel relay's ETag rule.
use super::{content_type, write_response, DownloadSpeedRecorder, HttpMediaSourceBackend, HttpUpstream};
use crate::media_gateway::http::request::fetch_remote;
use crate::media_gateway::range::{parse_single_byte_range, validate_range_response, ByteRange};
use log::{debug, trace, warn};
use reqwest::header::{CONTENT_RANGE, ETAG, LAST_MODIFIED};
use reqwest::{Client, Response};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use url::Url;

const VIDEO_BYTES: u64 = 3 * 1024 * 1024;
const AUDIO_BYTES: u64 = 256 * 1024;

pub(super) struct Track {
    pub(super) kind: &'static str,
    itag: u32,
    size: u64,
    chunk: u64,
}

impl Track {
    // Only called when the source page was identified as a YouTube VOD.
    // Require a concrete, fixed-size representation, not a manifest or a
    // pre-ranged URL. Never log the signed URL or any opaque query values.
    pub(super) fn from_url(url: &Url) -> Option<Self> {
        if url.scheme() != "https" || !url.host_str()?.ends_with(".googlevideo.com")
            || url.path() != "/videoplayback" || url.port().is_some()
            || !url.username().is_empty() || url.password().is_some()
        {
            return None;
        }
        let mut id = false;
        let mut size = None;
        let mut itag = None;
        let mut mime = None;
        for (key, value) in url.query_pairs() {
            match key.as_ref() {
                "id" => id = !value.is_empty(),
                "itag" => itag = value.parse().ok(),
                "clen" => size = value.parse::<u64>().ok().filter(|v| *v > 0),
                "mime" => mime = Some(value),
                "range" | "sq" | "live" | "playlist_type" => return None,
                _ => {}
            }
        }
        if !id { return None; }
        let (kind, chunk) = match mime?.as_ref() {
            "video/mp4" | "video/webm" => ("video", VIDEO_BYTES),
            "audio/mp4" | "audio/webm" => ("audio", AUDIO_BYTES),
            _ => return None,
        };
        Some(Self { kind, itag: itag?, size: size?, chunk })
    }

    pub(super) fn plan(&self, method: &str, range: Option<&str>) -> Option<Plan<'_>> {
        if method != "GET" { return None; }
        let (start, end) = match range {
            None => (0, self.size - 1),
            Some(value) => {
                let (start, end) = parse_single_byte_range(value, self.size)?;
                // Keep small explicit probes and suffix requests untouched.
                if value.starts_with("bytes=-") || (!value.ends_with('-') && end - start < self.chunk) {
                    return None;
                }
                (start, end)
            }
        };
        Some(Plan { track: self, requested: ByteRange { start, end }, partial: range.is_some(), started: Instant::now() })
    }
}

pub(super) struct Plan<'a> {
    track: &'a Track,
    requested: ByteRange,
    partial: bool,
    started: Instant,
}

fn header(range: ByteRange) -> String {
    format!("bytes={}-{}", range.start, range.end)
}

impl Plan<'_> {
    fn part(&self, start: u64) -> ByteRange {
        ByteRange { start, end: start.saturating_add(self.track.chunk - 1).min(self.requested.end) }
    }

    fn first_header(&self) -> String {
        header(self.part(self.requested.start))
    }

    // The first bounded GET is also the probe. An uncooperative origin can
    // still use the ordinary relay before we have sent any headers to mpv.
    pub(super) async fn open(
        self, client: &Client, upstream: &HttpUpstream, original: Option<&str>,
        trace: Option<&crate::diagnostics::GatewayTrace>, stats: &mut crate::diagnostics::FetchStats,
    ) -> Result<(Response, Option<Self>), String> {
        let request = self.first_header();
        let reason = match HttpMediaSourceBackend::fetch_track(client, upstream, Some(&request), 0, stats).await {
            Ok(response) if matches!(response.status().as_u16(), 401 | 403 | 410) => {
                return Ok((response, None));
            }
            Ok(response) => match self.validate_first(&response, upstream) {
                Ok(()) => return Ok((response, Some(self))),
                Err(error) => error,
            },
            Err(error) => error,
        };
        warn!("YouTube range fallback track={} itag={} request={request} reason={reason}", self.track.kind, self.track.itag);
        if let Some(trace) = trace {
            trace.range_recovery(self.track.kind, self.requested.start, "fallback", stats.error.or(Some("range_rejected")));
        }
        let response = HttpMediaSourceBackend::fetch_track(client, upstream, original, 0, stats).await?;
        Ok((response, None))
    }

    fn validate(&self, response: &Response, upstream: &HttpUpstream, range: ByteRange) -> Result<(), String> {
        // The exact resolved URL locks the id, itag and other version fields
        // even on GoogleVideo responses without an ETag. Do not join redirects.
        if response.url() != &upstream.url {
            return Err("resolved URL changed".into());
        }
        let headers = response.headers();
        validate_range_response(response.status(), headers, range, self.track.size)?;
        if headers.get_all(CONTENT_RANGE).iter().count() != 1
            || headers.get_all(ETAG).iter().count() > 1 || headers.get_all(LAST_MODIFIED).iter().count() > 1
        {
            return Err("ambiguous range or validator".into());
        }
        Ok(())
    }

    fn validate_first(&self, response: &Response, upstream: &HttpUpstream) -> Result<(), String> {
        self.validate(response, upstream, self.part(self.requested.start))?;
        let mime = content_type(response);
        let media = mime.split(';').next().unwrap_or_default().trim();
        if media != "application/octet-stream" && media.split_once('/').map(|v| v.0) != Some(self.track.kind) {
            return Err("unexpected media type".into());
        }
        Ok(())
    }

    pub(super) async fn stream(
        &self, stream: &mut TcpStream, client: &Client, upstream: &HttpUpstream,
        response: Response, recorder: &DownloadSpeedRecorder,
    ) -> Result<(), String> {
        let track = self.track.kind;
        let itag = self.track.itag;
        let total = self.track.size;
        let ByteRange { start, end } = self.requested;
        let mime = content_type(&response);
        let etag = response.headers().get(ETAG).cloned();
        let modified = response.headers().get(LAST_MODIFIED).cloned();
        let (status, reason) = if self.partial { (206, "Partial Content") } else { (200, "OK") };
        let content_range = self.partial.then(|| format!("bytes {start}-{end}/{total}"));
        debug!("YouTube segmented track={track} itag={itag} range={start}-{end} total={total} chunk_bytes={}", self.track.chunk);
        write_response(stream, status, reason, &mime, Some(self.requested.len()), content_range.as_deref(), Some("bytes")).await?;

        let mut first = Some((response, self.started));
        let mut offset = start;
        let mut resume = false;
        while offset <= end {
            let part = if resume { ByteRange { start: offset, end } } else { self.part(offset) };
            let result = if let Some(initial) = first.take() {
                Ok(initial)
            } else {
                let request = if resume && end == total - 1 { format!("bytes={offset}-") } else { header(part) };
                let started = Instant::now();
                // The opening request already logged the resolver track. Internal
                // chunks only need the range trace and final status observation.
                let mut stats = crate::diagnostics::FetchStats::default();
                let result = fetch_remote(client, upstream, Some(&request), &mut stats).await;
                if let Some(trace) = &recorder.trace {
                    trace.response(Some(track), Some(&request), result.as_ref().ok().map(|r| r.status().as_u16()), started.elapsed(), 0, stats);
                }
                if let Ok(response) = &result {
                    upstream.observe_final_status(response);
                    if matches!(response.status().as_u16(), 401 | 403 | 410) {
                        return Err(format!("YouTube track={track} itag={itag} offset={offset} denied status={}", response.status()));
                    }
                }
                result.and_then(|response| {
                    self.validate(&response, upstream, part)?;
                    if content_type(&response) != mime || response.headers().get(ETAG) != etag.as_ref()
                        || response.headers().get(LAST_MODIFIED) != modified.as_ref()
                    {
                        return Err("media type or validator changed".into());
                    }
                    Ok((response, started))
                })
            };
            let failure = match result {
                Ok((response, started)) => {
                    let transfer = Transfer { part, started, resume, track: self.track };
                    transfer.forward(response, stream, recorder, &mut offset).await?
                }
                Err(error) => Some(error),
            };
            if let Some(reason) = failure {
                // Headers are already committed. Resume once at the first
                // unwritten byte, or close a truncated response for FFmpeg.
                if let Some(trace) = &recorder.trace {
                    let action = if resume || offset > end { "exhausted" } else { "reconnect" };
                    trace.range_recovery(track, offset, action, None);
                }
                if resume || offset > end {
                    return Err(format!("YouTube track={track} itag={itag} offset={offset} failed: {reason}"));
                }
                warn!("YouTube range reconnect track={track} itag={itag} offset={offset} reason={reason}");
                resume = true;
            }
        }
        Ok(())
    }
}

struct Transfer<'a> {
    part: ByteRange,
    started: Instant,
    resume: bool,
    track: &'a Track,
}

impl Transfer<'_> {
    // An upstream failure is recoverable at offset. A downstream write error
    // (typically a seek or stop) must end this request without another GET.
    async fn forward(
        &self, mut response: Response, stream: &mut TcpStream, recorder: &DownloadSpeedRecorder, offset: &mut u64,
    ) -> Result<Option<String>, String> {
        let tracing = log::log_enabled!(log::Level::Trace);
        let mut first_byte = None;
        let mut write_time = Duration::ZERO;
        let failure = loop {
            let before = Instant::now();
            let chunk = match response.chunk().await {
                Ok(Some(chunk)) => chunk,
                Ok(None) if *offset > self.part.end => break None,
                Ok(None) => break Some("early EOF".to_string()),
                Err(error) => break Some(body_error(&error)),
            };
            if chunk.len() as u64 > self.part.end + 1 - *offset {
                break Some("body exceeds declared range".into());
            }
            let received = Instant::now();
            if first_byte.is_none() {
                first_byte = Some(received.duration_since(self.started).as_millis());
            }
            recorder.record_transfer(chunk.len(), before, received);
            stream.write_all(&chunk).await.map_err(|error| error.to_string())?;
            if tracing {
                write_time += received.elapsed();
            }
            *offset += chunk.len() as u64;
        };
        if let Some(trace) = &recorder.trace {
            trace.youtube_range(self.track.kind, self.part.start, *offset - self.part.start,
                first_byte, self.started.elapsed().as_millis(), self.resume, failure.is_some());
        }
        if !tracing { return Ok(failure); }
        let elapsed = self.started.elapsed();
        let bytes = *offset - self.part.start;
        // Exclude time blocked on mpv's receive window from network throughput.
        let network_secs = elapsed.saturating_sub(write_time).as_secs_f64().max(0.000001);
        trace!("YouTube range track={} itag={} range={}-{} status=206 bytes={bytes} ttfb_ms={} elapsed_ms={} write_ms={} kbps={:.1} resume={}",
            self.track.kind, self.track.itag, self.part.start, self.part.end,
            first_byte.map_or_else(|| "-".into(), |ms| ms.to_string()),
            elapsed.as_millis(), write_time.as_millis(), bytes as f64 * 0.008 / network_secs, self.resume);
        Ok(failure)
    }
}

// The outer reqwest error often only says "error decoding response body".
// Classify the cause without printing URLs, signed query strings or headers.
fn body_error(error: &reqwest::Error) -> String {
    if error.is_timeout() { return "read timeout".into(); }
    let mut cause: &(dyn std::error::Error + 'static) = error;
    while let Some(inner) = cause.source() {
        if let Some(io) = inner.downcast_ref::<std::io::Error>() {
            return format!("read {:?}", io.kind());
        }
        if let Some(http) = inner.downcast_ref::<hyper::Error>() {
            if http.is_incomplete_message() { return "incomplete HTTP body".into(); }
            if http.is_closed() { return "HTTP connection closed".into(); }
        }
        cause = inner;
    }
    "response body error".into()
}

#[cfg(test)]
mod tests;
