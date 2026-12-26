//! Recover the upstream side of one finite media response. The loopback status,
//! headers and byte stream seen by mpv stay unchanged, including across seeks.
use super::{Fetch, Transfer, TIMEOUT};
use crate::media_gateway::{is_identity_content_encoding, parse_content_range, strong_etag};
use axum::body::Bytes;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use reqwest::Response;
use std::time::Duration;
use tokio::time::{sleep, timeout};
use url::Url;

const BACKOFF_MS: [u64; 3] = [200, 500, 1000];
// A long movie may encounter many independent disconnects. A server that
// repeatedly sends a few bytes before dropping must still exhaust the budget.
const RESET_AFTER_BYTES: u64 = 1024 * 1024;
const OVERLAP_BYTES: usize = 4096;

pub(super) struct Resume {
    fetch: Fetch,
    url: Url,
    etag: Option<HeaderValue>,
    modified: Option<HeaderValue>,
    if_range: Option<HeaderValue>,
    next: u64,
    end: u64,
    total: u64,
    attempts: usize,
    resumed_at: u64,
    tail: Vec<u8>,
    overlap_left: usize,
}

fn bounds(response: &Response) -> Option<(u64, u64, u64)> {
    let headers = response.headers();
    if !is_identity_content_encoding(headers) { return None; }
    for key in [header::CONTENT_RANGE, header::CONTENT_LENGTH, header::CONTENT_ENCODING, header::ETAG, header::LAST_MODIFIED] {
        if headers.get_all(key).iter().nth(1).is_some() { return None; }
    }
    let length = match headers.get(header::CONTENT_LENGTH) {
        Some(value) => Some(value.to_str().ok()?.parse::<u64>().ok()?),
        None => None,
    };
    match response.status() {
        StatusCode::PARTIAL_CONTENT => {
            let (start, end, total) = parse_content_range(headers.get(header::CONTENT_RANGE)?.to_str().ok()?)?;
            if length.is_some_and(|n| n != end - start + 1) { return None; }
            Some((start, end, total))
        }
        StatusCode::OK if !headers.contains_key(header::CONTENT_RANGE) => {
            let total = length?;
            Some((0, total.checked_sub(1)?, total))
        }
        _ => None,
    }
}

impl Resume {
    pub fn new(response: &Response, fetch: &Fetch) -> Option<Self> {
        let (next, end, total) = bounds(response)?;
        Some(Self {
            fetch: fetch.clone(), url: response.url().clone(),
            etag: response.headers().get(header::ETAG).cloned(),
            modified: response.headers().get(header::LAST_MODIFIED).cloned(),
            if_range: strong_etag(response.headers()).cloned(),
            next, end, total, attempts: 0, resumed_at: next, tail: Vec::new(), overlap_left: 0,
        })
    }

    // With no strong validator, replay the last bytes of this response and
    // verify them before forwarding anything new. Never cross the original
    // range start, even on an early disconnect during header sniffing.
    fn restart_at(&self) -> u64 { self.next - self.tail.len() as u64 }

    fn consume(&mut self, data: Bytes) -> Result<Bytes, &'static str> {
        let skip = self.overlap_left.min(data.len());
        let checked = self.tail.len() - self.overlap_left;
        if data[..skip] != self.tail[checked..checked + skip] { return Err("overlap_mismatch"); }
        self.overlap_left -= skip;
        let data = data.slice(skip..);
        if data.len() as u64 > self.end - self.next + 1 { return Err("oversized_chunk"); }
        if self.if_range.is_none() && !data.is_empty() {
            let keep = OVERLAP_BYTES.saturating_sub(data.len());
            self.tail.drain(..self.tail.len().saturating_sub(keep));
            self.tail.extend_from_slice(&data[data.len().saturating_sub(OVERLAP_BYTES)..]);
        }
        self.next += data.len() as u64;
        if self.next - self.resumed_at >= RESET_AFTER_BYTES { self.attempts = 0; }
        Ok(data)
    }

    fn headers(&self) -> HeaderMap {
        let mut headers = HeaderMap::new();
        let start = self.restart_at();
        let range = if self.end == self.total - 1 { format!("bytes={start}-") }
            else { format!("bytes={start}-{}", self.end) };
        headers.insert(header::RANGE, range.parse().unwrap());
        if let Some(tag) = &self.if_range { headers.insert(header::IF_RANGE, tag.clone()); }
        headers
    }

    fn matches(&self, response: &Response) -> bool {
        response.status() == StatusCode::PARTIAL_CONTENT
            && response.url() == &self.url
            && bounds(response) == Some((self.restart_at(), self.end, self.total))
            && self.etag.as_ref().is_none_or(|v| response.headers().get(header::ETAG) == Some(v))
            && self.modified.as_ref().is_none_or(|v| response.headers().get(header::LAST_MODIFIED) == Some(v))
    }

    async fn reconnect(&mut self, transfer: &mut Transfer) -> Result<Response, ()> {
        let id = transfer.id;
        if transfer.superseded() { return Err(()); }
        transfer.interrupted();
        while let Some(&delay) = BACKOFF_MS.get(self.attempts) {
            self.attempts += 1;
            log::debug!("DLNA relay reconnecting id={id} attempt={} offset={} overlap={} delay_ms={delay}", self.attempts, self.next, self.tail.len());
            sleep(Duration::from_millis(delay)).await;
            // Re-run the receiver's DNS, address and redirect checks on every attempt.
            if transfer.superseded() { return Err(()); }
            transfer.attempted();
            let request = (self.fetch)(self.url.clone(), self.headers(), id);
            let result = timeout(TIMEOUT, request).await;
            if transfer.superseded() { return Err(()); }
            let Ok(Ok(response)) = result else {
                log::debug!("DLNA relay reconnect failed id={id} attempt={}", self.attempts);
                continue;
            };
            let status = response.status().as_u16();
            if matches!(status, 408 | 429 | 500 | 502 | 503 | 504) {
                log::debug!("DLNA relay transient HTTP error id={id} http={status}");
                continue;
            }
            if !self.matches(&response) {
                log::warn!("DLNA relay rejected resume id={id} http={status} offset={} bounds={:?}", self.next, bounds(&response));
                return Err(());
            }
            self.resumed_at = self.next;
            self.overlap_left = self.tail.len();
            return Ok(response);
        }
        log::warn!("DLNA relay reconnect exhausted id={id} offset={}", self.next);
        Err(())
    }
}

// Count the sniffed prefix exactly once. Read only when the downstream body
// is polled, so dropping a seek or session also cancels any pending retry.
pub(super) async fn read(
    response: &mut Response,
    transfer: &mut Transfer,
    resume: &mut Option<Resume>,
) -> Result<Option<Bytes>, ()> {
    let Some(state) = resume else { return transfer.read(response, 0).await; };
    while state.next <= state.end {
        match transfer.read(response, state.overlap_left).await {
            Ok(Some(data)) => {
                if transfer.recovering() && transfer.superseded() { return Err(()); }
                let offset = state.next;
                let attempt = state.attempts;
                let data = state.consume(data).map_err(|reason| {
                    log::warn!("DLNA relay rejected data id={} offset={offset} reason={reason}", transfer.id);
                })?;
                if data.is_empty() { continue; }
                transfer.recovered(attempt, offset, state.end);
                return Ok(Some(data));
            }
            Ok(None) => log::debug!("DLNA relay short response id={} offset={} end={}", transfer.id, state.next, state.end),
            Err(()) => {} // Transfer already logged the specific read error.
        }
        *response = state.reconnect(transfer).await?;
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cast_receiver::relay::Relay;
    use axum::http::Response as HttpResponse;
    use reqwest::ResponseBuilderExt;
    use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};

    const URL: &str = "https://media.example/clip.mp4";

    #[tokio::test]
    async fn retries_a_short_prefix_and_multiple_interruptions_without_replaying_bytes() {
        const DATA: &[u8] = b"\0\0\0\x18ftypisom123456789abcdefghijklmnopqrstuvwxyz";
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let fetch: Fetch = Arc::new(move |url, headers, _| {
            let call = count.fetch_add(1, Ordering::Relaxed);
            Box::pin(async move {
                assert!(!headers.contains_key(header::IF_RANGE));
                let builder = HttpResponse::builder().url(url);
                let len = DATA.len();
                let response = match call {
                    0 => builder.header(header::CONTENT_LENGTH, len).body(&DATA[..8]),
                    1 => {
                        assert_eq!(headers[header::RANGE], "bytes=0-");
                        builder.status(503).body(&DATA[..0])
                    }
                    2 | 3 => {
                        let (start, end) = (0, if call == 2 { 23 } else { len });
                        assert_eq!(headers[header::RANGE], format!("bytes={start}-"));
                        builder.status(206).header(header::CONTENT_RANGE, format!("bytes {start}-{}/{len}", len - 1))
                            .header(header::CONTENT_LENGTH, len - start).body(&DATA[start..end])
                    }
                    _ => panic!("unexpected retry"),
                };
                Ok(response.unwrap().into())
            })
        });
        let relay = Relay::with_fetch(URL.parse().unwrap(), false, fetch).unwrap();
        let response = reqwest::Client::builder().no_proxy().build().unwrap().get(&relay.url).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.content_length(), Some(DATA.len() as u64));
        assert_eq!(response.bytes().await.unwrap().as_ref(), DATA);
        assert_eq!(calls.load(Ordering::Relaxed), 4);
        assert!(relay.stats.to_string().starts_with("interruptions=2 recovered=2 failed=0 cancelled=0 attempts=3 success_rate=100.0%"));
        assert_eq!(relay.failed_request(), None);
    }

    #[test]
    fn overlap_is_bounded_and_verified_across_chunk_boundaries() {
        let fetch: Fetch = Arc::new(|_, _, _| panic!("no network needed"));
        let response = HttpResponse::builder().url(URL.parse().unwrap()).status(206)
            .header(header::CONTENT_RANGE, "bytes 100-9999/20000")
            .header(header::ETAG, "W/\"weak\"").body("").unwrap().into();
        let mut state = Resume::new(&response, &fetch).unwrap();
        let original = Bytes::from((0..6000).map(|i| (i % 251) as u8).collect::<Vec<_>>());
        state.consume(original.slice(..4500)).unwrap();
        state.consume(original.slice(4500..5000)).unwrap();
        assert_eq!(state.next, 5100);
        assert_eq!(state.headers()[header::RANGE], "bytes=1004-9999");
        assert!(!state.headers().contains_key(header::IF_RANGE));

        state.overlap_left = state.tail.len();
        assert!(state.consume(original.slice(904..2000)).unwrap().is_empty());
        assert_eq!(state.next, 5100);
        // Losing the connection during verification must replay the whole overlap.
        assert_eq!(state.restart_at(), 1004);
        state.overlap_left = state.tail.len();
        assert!(state.consume(original.slice(904..4999)).unwrap().is_empty());
        assert_eq!(state.consume(original.slice(4999..)).unwrap(), original.slice(5000..));
        assert_eq!(state.next, 6100);
        assert_eq!(state.tail, original[1904..]);
    }

    #[test]
    fn rejects_wrong_ranges_versions_encodings_and_ignored_range_requests() {
        let fetch: Fetch = Arc::new(|_, _, _| panic!("no network needed"));
        let original = HttpResponse::builder().url(URL.parse().unwrap()).header(header::CONTENT_LENGTH, 100)
            .header(header::ETAG, "\"v1\"").body("").unwrap().into();
        let mut state = Resume::new(&original, &fetch).unwrap();
        state.next = 40;
        let valid = || -> Response {
            HttpResponse::builder().url(URL.parse().unwrap()).status(206)
                .header(header::CONTENT_RANGE, "bytes 40-99/100").header(header::CONTENT_LENGTH, 60)
                .header(header::ETAG, "\"v1\"").body("").unwrap().into()
        };
        assert!(state.matches(&valid()));
        assert!(!state.matches(&original));
        for (key, value) in [
            (header::CONTENT_RANGE, "bytes 39-98/100"),
            (header::CONTENT_RANGE, "bytes 40-99/101"),
            (header::CONTENT_LENGTH, "59"),
            (header::CONTENT_ENCODING, "gzip"),
            (header::ETAG, "\"v2\""),
        ] {
            let mut response = valid();
            response.headers_mut().insert(key, value.parse().unwrap());
            assert!(!state.matches(&response));
        }
        let mut response = valid();
        response.headers_mut().remove(header::ETAG);
        assert!(!state.matches(&response));
        let live = HttpResponse::builder().url(URL.parse().unwrap()).body("").unwrap().into();
        assert!(Resume::new(&live, &fetch).is_none());
    }

    #[tokio::test]
    async fn repeated_disconnects_without_progress_stop_after_the_retry_budget() {
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let fetch: Fetch = Arc::new(move |url, _, _| {
            let call = count.fetch_add(1, Ordering::Relaxed);
            Box::pin(async move {
                if call > 0 { return Err(()); }
                Ok(HttpResponse::builder().url(url).header(header::CONTENT_LENGTH, 100)
                    .body("\0\0\0\x18ftypisom123456789").unwrap().into())
            })
        });
        let relay = Relay::with_fetch(URL.parse().unwrap(), false, fetch).unwrap();
        let client = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(5)).build().unwrap();
        let response = client.get(&relay.url).send().await.unwrap();
        assert!(relay.failed_request().is_none());
        assert!(response.bytes().await.is_err());
        assert!(relay.failed_request().is_some());
        assert_eq!(calls.load(Ordering::Relaxed), 1 + BACKOFF_MS.len());
        assert_eq!(relay.stats.to_string(), "interruptions=1 recovered=0 failed=1 cancelled=0 attempts=3 success_rate=0.0% avg_recovery_ms=n/a");
    }
}
