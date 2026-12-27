use super::{clear_url_userinfo, has_userinfo, HttpUpstream};
use crate::logging::safe_origin;
use crate::playback_source::bilibili;
use log::{debug, info};
use reqwest::blocking::{Client as BlockingClient, Response as BlockingResponse};
use reqwest::header::{HeaderMap, HeaderValue, IF_RANGE, LOCATION, RANGE, REFERER};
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
    // Never serialize a transport error or its source chain: they can include
    // URLs, credentials and machine-specific information.
    fn diagnostic_kind(&self) -> &'static str {
        use std::error::Error;
        use std::io::ErrorKind;
        let Self::Transport(error) = self else { return "policy" };
        if error.is_timeout() { return "timeout"; }
        let mut cause = error.source();
        while let Some(inner) = cause {
            if let Some(io) = inner.downcast_ref::<std::io::Error>() {
                match io.kind() {
                    ErrorKind::ConnectionRefused => return "connection_refused",
                    ErrorKind::ConnectionReset => return "connection_reset",
                    ErrorKind::ConnectionAborted => return "connection_aborted",
                    ErrorKind::BrokenPipe => return "broken_pipe",
                    ErrorKind::TimedOut => return "timeout",
                    ErrorKind::UnexpectedEof => return "unexpected_eof",
                    _ => {}
                }
            }
            cause = inner.source();
        }
        if error.is_connect() { "connect" } else if error.is_request() { "request" } else { "transport" }
    }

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
    bilibili_referer: Option<HeaderValue>,
    hops: usize,
}

impl HttpRedirect {
    fn new(upstream: &HttpUpstream) -> Self {
        let mut url = upstream.url.clone();
        let bilibili_referer = if bilibili::is_video_cdn(&url) {
            upstream.public_bilibili_referer()
        } else { None };
        clear_url_userinfo(&mut url);
        Self { url, forward_credentials: true, bilibili_referer, hops: 0 }
    }

    fn request_headers(&self, upstream: &HttpUpstream) -> HeaderMap {
        let mut headers = upstream.request_headers(self.forward_credentials);
        if !self.forward_credentials {
            if let Some(page) = &self.bilibili_referer {
                headers.insert(REFERER, page.clone());
            }
        }
        headers
    }

    async fn require_public_target(&self) -> Result<(), HttpRequestError> {
        if !crate::ytdlp::resolver::public_page(self.url.as_str()).await {
            return Err(HttpRequestError::Policy("resolver media request requires a public HTTP(S) target"));
        }
        Ok(())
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

        // Only the original bilivideo origin and its nexitech CDN chain may
        // retain the public page. Never re-enable it after an untrusted hop.
        if self.bilibili_referer.is_some()
            && !(self.forward_credentials && same_origin && !has_userinfo(&next))
            && !bilibili::is_redirect_cdn(&next)
        {
            self.bilibili_referer = None;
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
    let mut redirect = HttpRedirect::new(upstream);
    let deadline = Instant::now() + headers_timeout;
    loop {
        if upstream.public_only {
            tauri::async_runtime::block_on(redirect.require_public_target())?;
        }
        if cancelled() {
            return Err(HttpRequestError::Policy("upstream request was cancelled"));
        }
        if Instant::now() >= deadline {
            return Err(HttpRequestError::Policy("upstream response headers timed out"));
        }
        let mut request = client.request(method.clone(), redirect.url.clone())
            .headers(redirect.request_headers(upstream));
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

#[derive(Clone, Copy)]
pub(in crate::media_gateway) struct RedirectHops(pub usize);

pub(in crate::media_gateway) async fn send_http_request(
    client: &Client,
    upstream: &HttpUpstream,
    range: Option<&str>,
    if_range: Option<&HeaderValue>,
) -> Result<Response, HttpRequestError> {
    let mut redirect = HttpRedirect::new(upstream);
    loop {
        if upstream.public_only {
            redirect.require_public_target().await?;
        }
        let mut request = client.get(redirect.url.clone())
            .headers(redirect.request_headers(upstream));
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
            if redirect.hops > 0 {
                response.extensions_mut().insert(RedirectHops(redirect.hops));
            }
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
    stats: &mut crate::diagnostics::FetchStats,
) -> Result<Response, String> {
    stats.error = None;
    let mut last_error = String::new();
    let mut retry_delay = FETCH_REMOTE_RETRY_DELAY;
    for attempt in 0..=FETCH_REMOTE_MAX_RETRIES {
        if attempt > 0 {
            stats.retry(retry_delay);
            debug!(
                "retrying fetch attempt={} delay_ms={} origin={}",
                attempt,
                retry_delay.as_millis(),
                safe_origin(upstream.url.as_str())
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
                        "honoring upstream Retry-After status={} delay_ms={} origin={}",
                        status,
                        retry_delay.as_millis(),
                        safe_origin(upstream.url.as_str()),
                    );
                    continue;
                }
                return Ok(response);
            }
            Err(error) => {
                stats.error = Some(error.diagnostic_kind());
                let HttpRequestError::Transport(error) = error else { return Err(error.message()); };
                last_error = error.to_string();
                retry_delay = FETCH_REMOTE_RETRY_DELAY;
                // Only retry on connection-level errors, not on HTTP-level errors.
                if !error.is_connect() && !error.is_request() {
                    break;
                }
            }
        }
    }
    Err(last_error)
}

pub(in crate::media_gateway) async fn wait_until_source_available(
    remote_url: &str, available_at: Option<i64>, trace: Option<&crate::diagnostics::GatewayTrace>,
) {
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
        "delaying resolved stream request until source availability delay_ms={} origin={}",
        delay.as_millis(),
        safe_origin(remote_url),
    );
    let _waiting = trace.and_then(|trace| trace.wait(delay));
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
                "delaying FFmpeg AVIO request until source availability delay_ms={} origin={}",
                delay.as_millis(),
                safe_origin(remote_url),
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
    use super::super::HttpSourceOptions;
    use reqwest::header::{AUTHORIZATION, COOKIE, USER_AGENT};

    const AUDIO: &str = "https://audio.bilivideo.com/track";
    const EDGE: &str = "https://edge.nexitech.cn/track";
    const PAGE: &str = "https://www.bilibili.com/video/BV1PY411e7J6?p=4";

    fn source(url: &str, referer: &str) -> HttpUpstream {
        HttpUpstream::new(Url::parse(url).unwrap(), HttpSourceOptions {
            basic_auth: Some(("user".into(), "password".into())),
            headers: vec![
                ("ReFeReR".into(), referer.into()),
                ("Cookie".into(), "session=private".into()),
                ("Authorization".into(), "Bearer private".into()),
                ("User-Agent".into(), "test player".into()),
            ],
            ..Default::default()
        })
    }

    fn follow(redirect: &mut HttpRedirect, location: &str) {
        let mut headers = HeaderMap::new();
        headers.insert(LOCATION, HeaderValue::from_str(location).unwrap());
        assert!(redirect.follow(StatusCode::FOUND, &headers, false).unwrap());
    }

    fn assert_cross_origin(upstream: &HttpUpstream, redirect: &HttpRedirect, expected: Option<&str>) {
        let headers = redirect.request_headers(upstream);
        assert!(!redirect.forward_credentials); // gates Basic auth and HLS inheritance
        assert!(!headers.contains_key(COOKIE));
        assert!(!headers.contains_key(AUTHORIZATION));
        assert_eq!(headers[USER_AGENT], "test player");
        assert_eq!(headers.get(REFERER).map(|value| value.to_str().unwrap()), expected);
    }

    #[test]
    fn bilibili_cdn_retains_only_a_public_page_on_trusted_redirects() {
        for page in [
            "https://www.bilibili.com/video/BV1PY411e7J6", PAGE,
            "https://www.bilibili.com/video/BV1PY411e7J6/?p=4",
        ] {
            let upstream = source("https://AUDIO.bilivideo.com:443/track", page);
            let mut redirect = HttpRedirect::new(&upstream);
            follow(&mut redirect, "/same-origin");
            assert!(redirect.forward_credentials);
            assert_eq!(redirect.request_headers(&upstream)[COOKIE], "session=private");
            follow(&mut redirect, "https://node-1.edge.nexitech.cn:443/track");
            assert_cross_origin(&upstream, &redirect, Some(page));
            follow(&mut redirect, EDGE);
            assert_cross_origin(&upstream, &redirect, Some(page));
        }
    }

    #[test]
    fn bilibili_referer_requires_credential_free_https_cdn_subdomains_on_every_hop() {
        for initial in [
            "http://audio.bilivideo.com/track", "https://audio.bilivideo.com:8443/track",
            "https://user@audio.bilivideo.com/track", "https://bilivideo.com/track",
            "https://notbilivideo.com/track", "https://audio.bilivideo.com.example.org/track",
            "https://other.nexitech.cn/track",
        ] {
            let upstream = source(initial, PAGE);
            let mut redirect = HttpRedirect::new(&upstream);
            follow(&mut redirect, EDGE);
            assert_cross_origin(&upstream, &redirect, None);
        }
        let upstream = source(AUDIO, PAGE);
        for (location, pinned) in [("http://edge.nexitech.cn/track", false), (EDGE, true)] {
            let mut redirect = HttpRedirect::new(&upstream);
            let mut headers = HeaderMap::new();
            headers.insert(LOCATION, HeaderValue::from_static(location));
            assert!(matches!(
                redirect.follow(StatusCode::FOUND, &headers, pinned),
                Err(HttpRequestError::Policy(_))
            ));
        }
        for target in [
            "https://nexitech.cn/track", "https://notnexitech.cn/track",
            "https://edge.nexitech.cn.example.org/track", "https://edge..nexitech.cn/track",
            "https://user:pass@edge.nexitech.cn/track", "https://edge.nexitech.cn:8443/track",
            "https://other.bilivideo.com/track", "https://other.example.org/track",
        ] {
            let mut redirect = HttpRedirect::new(&upstream);
            follow(&mut redirect, target);
            assert_cross_origin(&upstream, &redirect, None);
            follow(&mut redirect, EDGE);
            assert_cross_origin(&upstream, &redirect, None);
        }
        let mut redirect = HttpRedirect::new(&upstream);
        follow(&mut redirect, EDGE);
        follow(&mut redirect, "https://other.example.org/track");
        assert_cross_origin(&upstream, &redirect, None);
        follow(&mut redirect, EDGE);
        assert_cross_origin(&upstream, &redirect, None);
    }

    #[test]
    fn bilibili_cdn_rejects_custom_ambiguous_or_sensitive_referers() {
        for page in [
            "", "https://www.bilibili.com/", "https://www.bilibili.com/video/BVinvalid",
            "http://www.bilibili.com/video/BV1PY411e7J6",
            "https://www.bilibili.com.example.org/video/BV1PY411e7J6",
            "https://user@www.bilibili.com/video/BV1PY411e7J6",
            "https://www.bilibili.com:8443/video/BV1PY411e7J6",
            "https://www.bilibili.com/video/BV1PY411e7J6?p=4&token=private",
            "https://www.bilibili.com/video/BV1PY411e7J6?p=4#private",
            "https://www.bilibili.com/video/BV1PY411e7J6?p=2&p=4",
            "https://www.bilibili.com/video/BV1PY411e7J6?p=0",
        ] {
            let upstream = source(AUDIO, page);
            let mut redirect = HttpRedirect::new(&upstream);
            follow(&mut redirect, EDGE);
            assert_cross_origin(&upstream, &redirect, None);
        }
        let mut upstream = source(AUDIO, PAGE);
        upstream.headers.push(("referer".into(), "https://other.example.org/".into()));
        let mut redirect = HttpRedirect::new(&upstream);
        follow(&mut redirect, EDGE);
        assert_cross_origin(&upstream, &redirect, None);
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
}
