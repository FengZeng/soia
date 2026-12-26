//! Async response streaming, ordered prefetch and recovery at the first unwritten byte.
use super::request::send_http_request;
use super::{content_type, HttpUpstream};
use crate::logging::safe_origin;
use crate::media_gateway::metrics::DownloadSpeedRecorder;
use crate::media_gateway::range::{
    is_identity_content_encoding, parallel_range_enabled, parallel_range_plan,
    validate_range_response, ByteRange, ParallelRangePlan, RangeVersion,
    PARALLEL_RANGE_CHUNK_BYTES, PARALLEL_RANGE_CONNECTIONS,
};
use crate::media_gateway::wire::write_response;
use crate::media_gateway::HttpRequestError;
use futures_util::stream::{self, Stream, StreamExt};
use log::{debug, info};
use reqwest::header::{ACCEPT_RANGES, CONTENT_LENGTH, CONTENT_RANGE};
use reqwest::{Client, Response};
use std::future::Future;
use std::time::Instant;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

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

pub(in crate::media_gateway) async fn read_http_chunk(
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

enum RangeRequest { Prefetch, Resume }

async fn fetch_validated_range(
    client: &Client,
    upstream: &HttpUpstream,
    range: ByteRange,
    total_size: u64,
    version: &RangeVersion,
    request: RangeRequest,
) -> Result<Response, String> {
    let range_header = format!("bytes={}-{}", range.start, range.end);
    let response = send_http_request(client, upstream, Some(&range_header), Some(&version.etag))
        .await
        .map_err(HttpRequestError::message)?;
    // A failed prefetch can still fall back to the original response or a single range.
    if matches!(request, RangeRequest::Resume) {
        upstream.observe_final_status(&response);
    }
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
    let mut response = fetch_validated_range(client, upstream, range, total_size, version, RangeRequest::Prefetch).await?;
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
    prefix: &[u8],
    download_speed_recorder: &DownloadSpeedRecorder,
) -> Result<(), String> {
    // A playlist probe may already have consumed the first chunk(s).
    let mut forwarded = prefix.len() as u64;
    if forwarded > plan.content_length {
        return Err("upstream response body exceeds its advertised length".to_string());
    }
    stream.write_all(prefix).await.map_err(|error| error.to_string())?;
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
        "prefetching parallel ranges origin={} start={} end={} total={} chunk={} connections={}",
        safe_origin(upstream.url.as_str()),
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
        "resuming response as a single range origin={} offset={} error={range_error}",
        safe_origin(upstream.url.as_str()),
        remaining.start,
    );
    let mut response = match original_response {
        Some(response) => response,
        None => fetch_validated_range(client, upstream, remaining, total_size, version, RangeRequest::Resume)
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

pub(in crate::media_gateway) async fn stream_response(
    client: &Client,
    stream: &mut TcpStream,
    method: &str,
    upstream: &HttpUpstream,
    request_range: Option<&str>,
    mut response: Response,
    prefix: &[u8],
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
            prefix,
            download_speed_recorder,
        )
        .await;
    }

    stream.write_all(prefix).await.map_err(|error| error.to_string())?;
    while let Some(chunk) = read_http_chunk(&mut response, download_speed_recorder).await? {
        stream
            .write_all(&chunk)
            .await
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media_gateway::tests::read_origin_request;
    use crate::media_gateway::{new_download_speed_meter, HttpSourceOptions};
    use reqwest::header::HeaderValue;
    use std::cell::Cell;
    use std::task::{Context, Poll};
    use std::time::Duration;
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;
    use url::Url;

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

    #[tokio::test]
    async fn invalid_parallel_range_resumes_at_the_first_unwritten_byte() {
        let (result, bytes, denied) = resume_after_prefetch(206, 206).await;
        result.unwrap();
        assert_eq!(bytes, b"abcd");
        assert!(!denied);
    }

    #[tokio::test]
    async fn only_a_terminal_range_denial_invalidates_resolver_media() {
        for status in [206, 401, 403, 410, 500] {
            let (result, bytes, denied) = resume_after_prefetch(403, status).await;
            assert_eq!(denied, matches!(status, 401 | 403 | 410), "resume status={status}");
            if status == 206 {
                result.unwrap();
                assert_eq!(bytes, b"abcd");
            } else {
                assert!(result.unwrap_err().contains(&format!("upstream returned {status}")));
                assert_eq!(bytes, b"a");
            }
        }
    }

    async fn resume_after_prefetch(prefetch: u16, resume: u16) -> (Result<(), String>, Vec<u8>, bool) {
        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/video", origin.local_addr().unwrap());
        let origin_task = tokio::spawn(async move {
            for (status, content_range, body) in [(prefetch, "bytes 0-2/4", "abc"), (resume, "bytes 1-3/4", "bcd")] {
                let (mut socket, _) = tokio::time::timeout(Duration::from_secs(2), origin.accept())
                    .await.unwrap().unwrap();
                let request = read_origin_request(&mut socket).await;
                assert!(request.contains("\r\nrange: bytes=1-3\r\n"));
                assert!(request.contains("\r\nif-range: \"v1\"\r\n"));
                let status = reqwest::StatusCode::from_u16(status).unwrap();
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Range: {content_range}\r\nContent-Length: 3\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n{body}",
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
        let track = crate::ytdlp::resolver::Track::test_audio();
        let upstream = HttpUpstream::new(Url::parse(&url).unwrap(), HttpSourceOptions {
            resolver_track: Some(track.clone()), ..Default::default()
        });
        gateway.write_all(b"a").await.unwrap();
        let result = stream_parallel_ranges(
            &http, &mut gateway, &upstream, ByteRange { start: 1, end: 3 }, 4, &version, None, &recorder,
        ).await;
        drop(gateway);
        let mut bytes = Vec::new();
        playback.read_to_end(&mut bytes).await.unwrap();
        origin_task.await.unwrap();
        (result, bytes, track.was_denied())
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
            let mut response = http.get(&url).send().await.unwrap();
            let plan = ParallelRangePlan {
                response_start: 0,
                response_end: total_size - 1,
                total_size,
                content_length: total_size,
                version: RangeVersion::from_response(response.url(), response.headers()).unwrap(),
            };
            let upstream = HttpUpstream::new(Url::parse(&url).unwrap(), HttpSourceOptions::default());
            let prefix = read_http_chunk(&mut response, &recorder).await.unwrap().unwrap().to_vec();
            stream_parallel_range_response(&http, &mut gateway, &upstream, plan, response, &prefix, &recorder)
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
        let result = stream_parallel_range_response(&http, &mut gateway, &upstream, plan, response, &[], &recorder)
            .await;
        drop(gateway);
        let mut bytes = Vec::new();
        playback.read_to_end(&mut bytes).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), origin_task).await.unwrap().unwrap();
        (result, bytes)
    }
}
