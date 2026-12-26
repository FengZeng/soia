//! End-to-end checks for overlapping seeks and recovery before the first frame.
use super::*;
use reqwest::ResponseBuilderExt;
use tokio::sync::Notify;

const URL: &str = "https://media.example/clip.mp4";
const CLIP: &[u8] = b"\0\0\0\x18ftypisom123456789abcdefghijklmnopqrstuvwxyz";

fn client() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(5)).build().unwrap()
}

#[tokio::test]
async fn a_late_failure_after_a_seek_cannot_stop_the_new_range() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let fetch: Fetch = {
        let started = started.clone();
        let release = release.clone();
        Arc::new(move |url, headers, _| {
            let started = started.clone();
            let release = release.clone();
            Box::pin(async move {
                let builder = Response::builder().url(url).header(header::ETAG, "\"original\"");
                let len = CLIP.len();
                let response = match headers.get(header::RANGE).map(|v| v.as_bytes()) {
                    None => builder.header(header::CONTENT_LENGTH, len).body(&CLIP[..16]),
                    Some(b"bytes=16-") => {
                        started.notify_one();
                        release.notified().await;
                        return Err(());
                    }
                    Some(b"bytes=32-") => builder.status(206)
                        .header(header::CONTENT_RANGE, format!("bytes 32-{}/{len}", len - 1))
                        .header(header::CONTENT_LENGTH, len - 32).body(&CLIP[32..]),
                    _ => panic!("unexpected range"),
                };
                Ok(response.unwrap().into())
            })
        })
    };
    let relay = Relay::with_fetch(URL.parse().unwrap(), false, fetch).unwrap();
    let http = client();
    let old = http.get(&relay.url).send().await.unwrap();
    timeout(Duration::from_secs(2), started.notified()).await.unwrap();
    let current = http.get(&relay.url).header(header::RANGE, "bytes=32-").send().await.unwrap();
    assert_eq!(current.bytes().await.unwrap().as_ref(), &CLIP[32..]);
    release.notify_one();
    assert!(old.bytes().await.is_err());
    assert_eq!(relay.failed_request(), None);
    assert!(relay.stats.to_string().starts_with("interruptions=1 recovered=0 failed=0 cancelled=1 attempts=1 "));
}

#[tokio::test]
async fn a_different_file_of_the_same_length_is_rejected_before_forwarding_new_bytes() {
    let fetch: Fetch = Arc::new(|url, headers, _| Box::pin(async move {
        let len = CLIP.len();
        let builder = Response::builder().url(url).header(header::CONTENT_LENGTH, len);
        if let Some(range) = headers.get(header::RANGE) {
            assert_eq!(range, "bytes=0-");
            let mut replacement = CLIP.to_vec();
            replacement[15] ^= 1;
            return Ok(builder.status(206).header(header::CONTENT_RANGE, format!("bytes 0-{}/{len}", len - 1))
                .body(replacement).unwrap().into());
        }
        Ok(builder.body(&CLIP[..16]).unwrap().into())
    }));
    let relay = Relay::with_fetch(URL.parse().unwrap(), false, fetch).unwrap();
    let mut response = client().get(&relay.url).send().await.unwrap();
    let mut received = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(data)) => received.extend_from_slice(&data),
            Ok(None) => panic!("accepted a changed resource"),
            Err(_) => break,
        }
    }
    assert_eq!(received, &CLIP[..16]);
    assert!(relay.failed_request().is_some());
    assert!(relay.stats.to_string().starts_with("interruptions=1 recovered=0 failed=1 cancelled=0 attempts=1 "));
}

#[tokio::test]
#[ignore = "waits for the production 12-second read timeout"]
async fn stalled_media_prefix_gets_a_fresh_reconnect_deadline() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/clip.mp4", listener.local_addr().unwrap()).parse().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = [0; 1024];
        stream.read_exact(&mut request[..4]).await.unwrap();
        let header = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", CLIP.len());
        stream.write_all(header.as_bytes()).await.unwrap();
        stream.write_all(&CLIP[..8]).await.unwrap();
        std::future::pending::<()>().await;
    });
    let fetch: Fetch = Arc::new(|url, headers, _| Box::pin(async move {
        if let Some(range) = headers.get(header::RANGE) {
            assert_eq!(range, "bytes=0-");
            let len = CLIP.len();
            return Ok(Response::builder().url(url).status(206)
                .header(header::CONTENT_RANGE, format!("bytes 0-{}/{len}", len - 1))
                .header(header::CONTENT_LENGTH, len).body(CLIP).unwrap().into());
        }
        reqwest::Client::builder().no_proxy().read_timeout(TIMEOUT)
            .build().unwrap().get(url).send().await.map_err(|_| ())
    }));
    let relay = Relay::with_fetch(url, false, fetch).unwrap();
    let response = client().get(&relay.url).timeout(TIMEOUT + Duration::from_secs(5)).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.bytes().await.unwrap().as_ref(), CLIP);
    assert_eq!(relay.failed_request(), None);
    assert!(relay.stats.to_string().starts_with("interruptions=1 recovered=1 failed=0 cancelled=0 attempts=1 "));
    server.abort();
}

#[test]
fn overlapping_opens_keep_the_newest_reader_and_cancelled_probes_release_their_guard() {
    let state = RelayState::default();
    let mut first = Transfer::new(&HeaderMap::new(), &state);
    let mut second = Transfer::new(&HeaderMap::new(), &state);
    let earlier = first.pending_media();
    second.pending_media().activate();
    earlier.activate();
    assert!(!first.mark_failed());
    assert!(second.mark_failed());
    let seek = Transfer::new(&HeaderMap::new(), &state);
    let pending = seek.pending_media();
    assert_eq!(state.failed_request(), None);
    drop(pending);
    assert_eq!(state.failed_request(), Some(second.id));
    seek.pending_media().activate();
    assert_eq!(state.failed_request(), None);
}

#[tokio::test]
async fn range_not_satisfiable_probe_does_not_cancel_recovery() {
    let probe_done = Arc::new(Notify::new());
    let ready = probe_done.clone();
    let fetch: Fetch = Arc::new(move |url, headers, _| {
        let ready = ready.clone();
        Box::pin(async move {
            let len = CLIP.len();
            let builder = Response::builder().url(url).header(header::ETAG, "\"v1\"");
            let response = match headers.get(header::RANGE).map(|v| v.as_bytes()) {
                None => builder.header(header::CONTENT_LENGTH, len).body(&CLIP[..16]),
                Some(b"bytes=9999-") => builder.status(416).body(&CLIP[..0]),
                Some(b"bytes=16-") => {
                    ready.notified().await;
                    builder.status(206).header(header::CONTENT_RANGE, format!("bytes 16-{}/{len}", len - 1))
                        .header(header::CONTENT_LENGTH, len - 16).body(&CLIP[16..])
                }
                _ => panic!("unexpected range"),
            };
            Ok(response.unwrap().into())
        })
    });
    let relay = Relay::with_fetch(URL.parse().unwrap(), false, fetch).unwrap();
    let http = client();
    let current = http.get(&relay.url).send().await.unwrap();
    let probe = http.get(&relay.url).header(header::RANGE, "bytes=9999-").send().await.unwrap();
    assert_eq!(probe.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    probe_done.notify_one();
    assert_eq!(current.bytes().await.unwrap().as_ref(), CLIP);
    assert_eq!(relay.failed_request(), None);
}
