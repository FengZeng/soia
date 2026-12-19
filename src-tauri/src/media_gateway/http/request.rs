use super::{clear_url_userinfo, redact_url, HttpUpstream};
use log::{debug, info};
use reqwest::blocking::{Client as BlockingClient, Response as BlockingResponse};
use reqwest::header::{HeaderMap, HeaderValue, IF_RANGE, LOCATION, RANGE};
use reqwest::{Client, Method, Response, StatusCode};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use url::Url;

pub(in crate::media_gateway) const FETCH_REMOTE_MAX_RETRIES: usize = 2;
const MAX_HTTP_REDIRECTS: usize = 10;
pub(in crate::media_gateway) const FETCH_REMOTE_RETRY_DELAY: Duration = Duration::from_millis(500);
const UPSTREAM_RETRY_AFTER_MAX_DELAY: Duration = Duration::from_secs(30);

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

// The final URL alone cannot distinguish a same-origin redirect from A -> B -> A.
#[derive(Clone, Copy)]
pub(in crate::media_gateway) struct CredentialsStripped;

pub(in crate::media_gateway) async fn send_http_request(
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
        let mut response = request.send().await?;
        if !redirect.follow(response.status(), response.headers(), upstream.tls_certificate.is_some())? {
            if !redirect.forward_credentials {
                response.extensions_mut().insert(CredentialsStripped);
            }
            return Ok(response);
        }
    }
}

pub(in crate::media_gateway) async fn fetch_remote(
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

pub(in crate::media_gateway) async fn wait_until_source_available(remote_url: &str, available_at: Option<i64>) {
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

pub(in crate::media_gateway) fn wait_until_source_available_blocking(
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

pub(in crate::media_gateway) fn retryable_upstream_status(status: StatusCode) -> bool {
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

pub(in crate::media_gateway) fn blocking_retry_after_delay(response: &BlockingResponse) -> Option<Duration> {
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
