mod hls;

use self::hls::{rewrite_playlist_for_endpoint, should_rewrite_playlist};
use super::MediaSourceBackend;
use crate::media_gateway::cast::CastMediaEndpoint;
use crate::media_gateway::http::client::build_client;
use crate::media_gateway::http::request::{fetch_remote, wait_until_source_available};
use crate::media_gateway::http::stream::stream_response;
use crate::media_gateway::http::{content_type, redact_url};
use crate::media_gateway::metrics::DownloadSpeedRecorder;
use crate::media_gateway::wire::{write_response, write_status};
use crate::media_gateway::{new_download_speed_meter, DownloadSpeedMeterHandle, HttpSourceOptions, HttpUpstream};
use futures_util::future::BoxFuture;
use log::{debug, warn};
use reqwest::header::CONTENT_TYPE;
use std::time::Instant;
use tauri::AppHandle;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use url::Url;

pub(in crate::media_gateway) struct HttpMediaSourceBackend {
    upstream: HttpUpstream,
    pub(in crate::media_gateway) available_at: Option<i64>,
    download_speed_meter: DownloadSpeedMeterHandle,
    cast_endpoint: Option<CastMediaEndpoint>,
}

impl HttpMediaSourceBackend {
    pub(in crate::media_gateway) fn new(url: Url, options: HttpSourceOptions) -> Self {
        Self {
            upstream: HttpUpstream::new(url, options),
            available_at: None,
            download_speed_meter: new_download_speed_meter(),
            cast_endpoint: None,
        }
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
