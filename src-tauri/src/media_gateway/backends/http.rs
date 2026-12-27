mod hls;
mod youtube;

use self::hls::{playlist_base, rewrite_playlist_for_endpoint};
use super::MediaSourceBackend;
use crate::logging::safe_origin;
use crate::diagnostics::FetchStats;
use crate::media_gateway::cast::CastMediaEndpoint;
use crate::media_gateway::http::client::build_client;
use crate::media_gateway::http::request::{fetch_remote, wait_until_source_available, RedirectHops};
use crate::media_gateway::http::stream::{read_http_chunk, stream_response};
use crate::media_gateway::http::{content_type, AudioUpstream};
use crate::media_gateway::metrics::DownloadSpeedRecorder;
use crate::media_gateway::wire::{write_response, write_status};
use crate::media_gateway::{new_download_speed_meter, DownloadSpeedMeterHandle, HttpSourceOptions, HttpUpstream};
use futures_util::future::BoxFuture;
use log::{debug, warn};
use reqwest::header::{ACCEPT_RANGES, CONTENT_RANGE, CONTENT_TYPE};
use reqwest::{Client, Response, StatusCode};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tauri::AppHandle;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use url::Url;

const FETCH_FAILURE_STATUS: u16 = 502;
const MAX_ERROR_BODY_BYTES: usize = 8 * 1024;
const ERROR_BODY_TIMEOUT: Duration = Duration::from_secs(2);

pub(in crate::media_gateway) struct HttpMediaSourceBackend {
    upstream: HttpUpstream,
    pub(in crate::media_gateway) available_at: Option<i64>,
    audio: Option<AudioChoices>,
    youtube: Option<youtube::Track>,
    download_speed_meter: DownloadSpeedMeterHandle,
    cast_endpoint: Option<CastMediaEndpoint>,
    loopback_playlist: OnceLock<hls::LoopbackPlaylist>,
    // A master and all renditions fetched for this playback share the same evidence.
    hls_live: Arc<Mutex<Option<bool>>>,
}

struct AudioChoices {
    fallbacks: Vec<AudioUpstream>,
    // Zero is the original track. Publish one selection to all overlapping
    // HEAD/GET requests before returning even a Content-Length to mpv.
    selected: tokio::sync::Mutex<Option<usize>>,
}

fn starts_at_zero(range: Option<&str>) -> bool {
    let Some(value) = range else { return true; };
    let Some(end) = value.trim().strip_prefix("bytes=0-") else { return false; };
    end.is_empty() || end.parse::<u64>().is_ok()
}

impl HttpMediaSourceBackend {
    pub(in crate::media_gateway) fn new(url: Url, options: HttpSourceOptions) -> Self {
        Self {
            available_at: options.available_at,
            upstream: HttpUpstream::new(url, options),
            audio: None,
            youtube: None,
            download_speed_meter: new_download_speed_meter(),
            cast_endpoint: None,
            loopback_playlist: OnceLock::new(),
            hls_live: Default::default(),
        }
    }

    pub(in crate::media_gateway) fn with_audio_fallbacks(mut self, tracks: &[crate::ytdlp::AudioFallback]) -> Self {
        if !tracks.is_empty() {
            self.audio = Some(AudioChoices {
                fallbacks: tracks.iter().map(|track| self.upstream.audio_fallback(track)).collect(),
                selected: Default::default(),
            });
        }
        self
    }

    pub(in crate::media_gateway) fn with_youtube_vod(mut self) -> Self {
        if self.audio.is_none() && self.cast_endpoint.is_none() {
            self.youtube = youtube::Track::from_url(&self.upstream.url);
            if self.youtube.is_none() {
                debug!("YouTube VOD using standard relay: no eligible GoogleVideo track");
            }
        }
        self
    }

    async fn fetch_track(
        client: &Client, upstream: &HttpUpstream, range: Option<&str>, index: usize, stats: &mut FetchStats,
    ) -> Result<Response, String> {
        let start = std::time::Instant::now();
        let result = fetch_remote(client, upstream, range, stats).await;
        if let Some(track) = &upstream.resolver_track {
            let response = result.as_ref().ok();
            let host = response.and_then(|r| r.url().host_str()).unwrap_or("unknown");
            let redirects = response.map(|r| r.extensions().get::<RedirectHops>().map_or(0, |h| h.0));
            let range = if range.is_none() { "none" } else if starts_at_zero(range) { "initial" } else { "partial" };
            track.response(response.map(|r| r.status().as_u16()), host, redirects,
                range, start.elapsed(), index);
        }
        result
    }

    async fn fetch(
        &self,
        app_handle: Option<&AppHandle>,
        method: &str,
        range: Option<&str>,
        trace: Option<&crate::diagnostics::GatewayTrace>,
    ) -> Result<(&HttpUpstream, Client, Response, Option<youtube::Plan<'_>>), String> {
        let mut upstream = &self.upstream;
        let mut available_at = self.available_at;
        let mut index = 0;
        let mut selection = None;
        if let Some(audio) = &self.audio {
            let selected = audio.selected.lock().await;
            match *selected {
                Some(0) => {}
                Some(pinned) => {
                    index = pinned;
                    let chosen = &audio.fallbacks[index - 1];
                    upstream = &chosen.upstream;
                    available_at = chosen.available_at;
                }
                None => selection = Some((selected, &audio.fallbacks)),
            }
        }
        wait_until_source_available(upstream.url.as_str(), available_at, trace).await;
        let role = self.youtube_track().or_else(|| self.audio.as_ref().map(|_| "audio"))
            .or_else(|| upstream.resolver_track.as_ref().map(|t| t.role()));
        let client = build_client(app_handle, upstream.tls_certificate.as_deref(), upstream.public_only).inspect_err(|_| {
            if let Some(trace) = trace {
                trace.response(role, range, None, Duration::ZERO, index, FetchStats {
                    error: Some("client_setup"), gateway_status: Some(FETCH_FAILURE_STATUS), ..Default::default()
                });
            }
        })?;
        let started = std::time::Instant::now();
        let mut stats = FetchStats::default();
        if let Some(plan) = self.youtube.as_ref().and_then(|track| track.plan(method, range)) {
            let result = plan.open(&client, upstream, range, trace, &mut stats).await;
            if let Some(trace) = trace {
                if result.is_err() { stats.gateway_status = Some(FETCH_FAILURE_STATUS); }
                trace.response(self.youtube_track(), range, result.as_ref().ok().map(|(r, _)| r.status().as_u16()), started.elapsed(), 0, stats);
            }
            let (response, plan) = result?;
            upstream.observe_final_status(&response);
            return Ok((upstream, client, response, plan));
        }

        let result = Self::fetch_track(&client, upstream, range, index, &mut stats).await;
        if let Some(trace) = trace {
            if result.is_err() { stats.gateway_status = Some(FETCH_FAILURE_STATUS); }
            trace.response(role, range, result.as_ref().ok().map(|r| r.status().as_u16()), started.elapsed(), index, stats);
        }
        let mut response = result?;
        if let Some((mut selected, fallbacks)) = selection {
            if starts_at_zero(range) {
                for track in fallbacks {
                    if response.status() != StatusCode::FORBIDDEN {
                        break;
                    }
                    drop(response);
                    index += 1;
                    warn!("loopback initial audio request rejected status=403 trying fallback={index}");
                    upstream = &track.upstream;
                    wait_until_source_available(upstream.url.as_str(), track.available_at, trace).await;
                    let started = std::time::Instant::now();
                    let mut stats = FetchStats::default();
                    let result = Self::fetch_track(&client, upstream, range, index, &mut stats).await;
                    if let Some(trace) = trace {
                        if result.is_err() { stats.gateway_status = Some(FETCH_FAILURE_STATUS); }
                        trace.response(Some("audio"), range, result.as_ref().ok().map(|r| r.status().as_u16()), started.elapsed(), index, stats);
                    }
                    response = result?;
                }
            }
            if response.status().is_success() {
                *selected = Some(index);
                if index > 0 {
                    log::info!("loopback audio fallback={index} accepted status={}", response.status().as_u16());
                }
            }
        }
        upstream.observe_final_status(&response);
        Ok((upstream, client, response, None))
    }

    pub(in crate::media_gateway) fn for_cast(
        url: Url,
        cast_endpoint: CastMediaEndpoint,
        options: HttpSourceOptions,
    ) -> Self {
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

    fn youtube_track(&self) -> Option<&'static str> {
        self.youtube.as_ref().map(|track| track.kind)
    }

    fn playlist_children(&self) -> Vec<String> {
        self.loopback_playlist.get().map_or_else(Vec::new, hls::LoopbackPlaylist::children)
    }

    fn hls_live_status(&self) -> Option<bool> {
        *self.hls_live.lock().unwrap_or_else(|p| p.into_inner())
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

async fn handle_http_stream_source(
    app_handle: Option<&AppHandle>,
    stream: &mut TcpStream,
    method: &str,
    range: Option<&str>,
    backend: &HttpMediaSourceBackend,
) -> Result<(), String> {
    let remote_url = backend.upstream.url.as_str();
    let mut download_speed_recorder = DownloadSpeedRecorder::new(backend.download_speed_meter.clone());
    if method == "GET" {
        if let Some(trace) = &mut download_speed_recorder.trace {
            let track = backend.youtube_track().or_else(|| backend.audio.as_ref().map(|_| "audio"))
                .or_else(|| backend.upstream.resolver_track.as_ref().map(|t| t.role()));
            trace.begin_read(track);
        }
    }
    debug!("fetch {}", safe_origin(remote_url));

    let (upstream, client, mut response, youtube) = match backend.fetch(app_handle, method, range, download_speed_recorder.trace.as_ref()).await {
        Ok(upstream) => upstream,
        Err(error) => {
            warn!(
                "upstream fetch failed origin={} error={error}",
                safe_origin(remote_url)
            );
            write_status(stream, method, FETCH_FAILURE_STATUS, "Bad Gateway", b"upstream fetch failed").await?;
            return Ok(());
        }
    };
    let status = response.status();
    if !status.is_success() {
        let code = status.as_u16();
        let reason = status.canonical_reason().unwrap_or("Upstream Error");
        // The upstream request is a GET even for HEAD. Do not wait for its error body.
        let (body, length) = if status.is_informational() || status == StatusCode::NOT_MODIFIED {
            (Vec::new(), None)
        } else if method == "HEAD" {
            (Vec::new(), response.content_length().map(|size| size.min(MAX_ERROR_BODY_BYTES as u64)))
        } else {
            let body = read_error_body(&mut response).await;
            let length = body.len() as u64;
            (body, Some(length))
        };
        let headers = response.headers();
        let content_type = headers
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("<missing>");
        let (content_range, accept_ranges) = if status == StatusCode::RANGE_NOT_SATISFIABLE {
            (
                headers.get(CONTENT_RANGE).and_then(|value| value.to_str().ok()),
                headers.get(ACCEPT_RANGES).and_then(|value| value.to_str().ok()),
            )
        } else {
            (None, None)
        };
        warn!(
            "upstream rejected request host={} status={} reason={:?} proxy_configured={} range_requested={} request_headers={:?} response_content_type={:?} response_body_bytes={} response_body_summary={:?}",
            response.url().host_str().unwrap_or("unknown"),
            code,
            reason,
            app_handle.is_some_and(|app| crate::network::proxy::current_proxy_key(app).ok().flatten().is_some()),
            range.is_some(),
            diagnostic_request_header_names(upstream, range),
            content_type,
            body.len(),
            if method == "HEAD" { "skipped for HEAD" } else { diagnostic_error_body_summary(&body) },
        );
        write_response(
            stream,
            code,
            reason,
            "text/plain; charset=utf-8",
            length,
            content_range,
            accept_ranges,
        )
        .await?;
        return stream.write_all(&body).await.map_err(|error| error.to_string());
    }

    if let Some(plan) = youtube {
        return plan.stream(stream, &client, upstream, response, &download_speed_recorder).await;
    }

    let mut prefix = Vec::new();
    if let Some(base) = playlist_base(
        &upstream.url, &mut response, method == "HEAD", &download_speed_recorder, &mut prefix,
    ).await? {
        // A DASH audio alternative must never create HLS children inheriting
        // the original track's credential scope.
        if backend.audio.is_some() {
            return write_status(stream, method, 502, "Bad Gateway", b"expected direct audio").await;
        }
        let content_type = content_type(&response);
        // Never publish a window on HEAD. Neither the length nor the range
        // support of a rewritten playlist can be inferred from the original.
        if method == "HEAD" {
            return write_response(stream, 200, "OK", &content_type, None, None, None).await;
        }
        while let Some(chunk) = read_http_chunk(&mut response, &download_speed_recorder).await? {
            prefix.extend_from_slice(&chunk);
        }
        if base.range_total.is_some_and(|total| total != prefix.len() as u64) {
            return write_status(stream, method, 502, "Bad Gateway", b"invalid HLS range length").await;
        }
        let text = String::from_utf8_lossy(&prefix);
        let playlist = match rewrite_playlist_for_endpoint(backend, &base, &text) {
            Ok(playlist) => playlist,
            Err(error) => {
                warn!("failed to register HLS child resource: {error}");
                write_status(stream, method, 502, "Bad Gateway", b"HLS resource unavailable").await?;
                return Ok(());
            }
        };
        // Only complete representations reach this branch. The upstream byte
        // offsets no longer describe the rewritten response, including a full 206.
        write_response(stream, 200, "OK", &content_type, Some(playlist.body.len() as u64), None, None).await?;
        stream.write_all(playlist.body.as_bytes()).await.map_err(|error| error.to_string())?;
        playlist.publish();
        return Ok(());
    }

    stream_response(
        &client,
        stream,
        method,
        upstream,
        range,
        response,
        &prefix,
        &download_speed_recorder,
    )
    .await
}

/// A slow or truncated error page must not prevent relaying the status and range metadata.
async fn read_error_body(response: &mut Response) -> Vec<u8> {
    let deadline = tokio::time::Instant::now() + ERROR_BODY_TIMEOUT;
    let mut body = Vec::new();
    while body.len() < MAX_ERROR_BODY_BYTES {
        let Ok(Ok(Some(chunk))) = tokio::time::timeout_at(deadline, response.chunk()).await else {
            break;
        };
        let take = chunk.len().min(MAX_ERROR_BODY_BYTES - body.len());
        body.extend_from_slice(&chunk[..take]);
    }
    body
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
    let text = String::from_utf8_lossy(&body[..body.len().min(MAX_ERROR_BODY_BYTES)]).to_ascii_lowercase();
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
