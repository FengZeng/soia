//! Only record numeric transfer metadata and error categories. Request URLs,
//! headers and arbitrary error messages may contain signed media credentials.
use axum::body::Bytes;
use axum::http::{header, HeaderMap, StatusCode};
use std::error::Error;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

static NEXT_REQUEST: AtomicUsize = AtomicUsize::new(1);

// One lock orders request handoffs, terminal errors and their recovery stats.
// Never held across an await or acquired on ordinary body chunks.
#[derive(Clone, Default)]
pub(super) struct RelayState(Arc<Mutex<Session>>);

#[derive(Default)]
struct Session {
    pending_media: Vec<usize>,
    active_media: Option<usize>,
    failed_request: Option<usize>,
    interruptions: u64,
    attempts: u64,
    recovered: u64,
    failed: u64,
    recovery_time: Duration,
}

impl RelayState {
    fn session(&self) -> std::sync::MutexGuard<'_, Session> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn failed_request(&self) -> Option<usize> {
        let session = self.session();
        // Allow a newer seek to finish opening before retiring the player.
        session.failed_request.filter(|failed| !session.pending_media.iter().any(|id| id > failed))
    }

    fn interrupted(&self) { self.session().interruptions += 1; }
    pub fn attempted(&self) { self.session().attempts += 1; }

    pub fn recovered(&self, elapsed: Duration) {
        let mut counts = self.session();
        counts.recovered += 1;
        counts.recovery_time += elapsed;
    }
}

impl std::fmt::Display for RelayState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let c = self.session();
        // Stop and seek may cancel an in-flight retry. Exclude unfinished
        // recoveries from the rate and only average successful recoveries.
        let completed = c.recovered + c.failed;
        let cancelled = c.interruptions - completed;
        write!(f, "interruptions={} recovered={} failed={} cancelled={cancelled} attempts={} success_rate=",
            c.interruptions, c.recovered, c.failed, c.attempts)?;
        if completed == 0 { write!(f, "n/a")?; }
        else { write!(f, "{:.1}%", c.recovered as f64 * 100.0 / completed as f64)?; }
        write!(f, " avg_recovery_ms=")?;
        if c.recovered == 0 { write!(f, "n/a") }
        else { write!(f, "{}", c.recovery_time.as_millis() / c.recovered as u128) }
    }
}

pub(super) fn error_kind(error: &reqwest::Error) -> String {
    if error.is_timeout() { return "timeout".into(); }
    let mut cause = error.source();
    while let Some(err) = cause {
        if let Some(io) = err.downcast_ref::<std::io::Error>() {
            return format!("io_{:?} os_code={:?}", io.kind(), io.raw_os_error());
        }
        if let Some(http) = err.downcast_ref::<hyper::Error>() {
            if http.is_incomplete_message() { return "incomplete_message".into(); }
            if http.is_closed() { return "connection_closed".into(); }
            if http.is_canceled() { return "cancelled".into(); }
        }
        cause = err.source();
    }
    if error.is_connect() { "connect" } else if error.is_body() { "body" }
    else if error.is_decode() { "decode" } else { "request" }.into()
}

fn range_start(headers: &HeaderMap, key: header::HeaderName, prefix: &str) -> Option<u64> {
    headers.get(key)?.to_str().ok()?.strip_prefix(prefix)?.split_once('-')?.0.parse().ok()
}

#[derive(Clone)]
pub(super) struct Transfer {
    pub id: usize,
    pub stage: &'static str,
    pub resumable: bool,
    pub timed_out: bool,
    stats: RelayState,
    interrupted_at: Option<Instant>,
    started: Instant,
    last_chunk: Instant,
    max_idle: Duration,
    received: u64,
    start: Option<u64>,
    length: Option<u64>,
    status: u16,
}

// A cancelled open or a 416 probe must leave the previous reader in charge.
// The guard holds no lock while the HTTP request is in flight.
pub(super) struct PendingMedia<'a>(&'a Transfer);

impl PendingMedia<'_> {
    pub fn activate(self) {
        let mut session = self.0.stats.session();
        // Responses can arrive out of order. A late response cannot retake ownership.
        if session.active_media.is_none_or(|active| active < self.0.id) {
            session.active_media = Some(self.0.id);
            session.failed_request = None;
        }
    }
}

impl Drop for PendingMedia<'_> {
    fn drop(&mut self) {
        self.0.stats.session().pending_media.retain(|id| *id != self.0.id);
    }
}

impl Transfer {
    pub fn new(headers: &HeaderMap, stats: &RelayState) -> Self {
        let now = Instant::now();
        let id = NEXT_REQUEST.fetch_add(1, Ordering::Relaxed).max(1);
        let requested = range_start(headers, header::RANGE, "bytes=");
        log::debug!("DLNA relay request id={id} requested_start={requested:?}");
        Self {
            id, stage: "request", resumable: false, timed_out: false, stats: stats.clone(), interrupted_at: None,
            started: now, last_chunk: now, max_idle: Duration::ZERO,
            received: 0, start: None, length: None, status: 0,
        }
    }

    pub fn pending_media(&self) -> PendingMedia<'_> {
        self.stats.session().pending_media.push(self.id);
        PendingMedia(self)
    }

    pub fn superseded(&self) -> bool {
        self.stats.session().active_media.is_some_and(|id| id != self.id)
    }

    pub fn recovering(&self) -> bool { self.interrupted_at.is_some() }

    pub fn interrupted(&mut self) {
        if self.interrupted_at.is_none() {
            self.interrupted_at = Some(Instant::now());
            self.stats.interrupted();
        }
    }

    pub fn attempted(&self) { self.stats.attempted(); }

    // A validated 206 alone does not guarantee that any bytes arrived.
    pub fn recovered(&mut self, attempt: usize, offset: u64, end: u64) {
        if let Some(start) = self.interrupted_at.take() {
            let elapsed = start.elapsed();
            self.stats.recovered(elapsed);
            log::info!("DLNA relay reconnected id={} attempt={attempt} offset={offset} end={end} recovery_ms={}",
                self.id, elapsed.as_millis());
        }
    }

    pub fn mark_failed(&mut self) -> bool {
        let mut session = self.stats.session();
        if session.active_media.is_some_and(|id| id != self.id) { return false; }
        if self.interrupted_at.take().is_some() { session.failed += 1; }
        session.failed_request.get_or_insert(self.id);
        true
    }

    pub fn response(&mut self, response: &reqwest::Response) {
        self.status = response.status().as_u16();
        self.start = if response.status() == StatusCode::OK { Some(0) }
            else { range_start(response.headers(), header::CONTENT_RANGE, "bytes ") };
        self.length = response.content_length();
        self.last_chunk = Instant::now();
        log::debug!("DLNA relay response id={} http={} start={:?} length={:?} headers_ms={}",
            self.id, self.status, self.start, self.length, self.started.elapsed().as_millis());
    }

    pub async fn read(&mut self, response: &mut reqwest::Response, overlap: usize) -> Result<Option<Bytes>, ()> {
        // A long gap between polls may be downstream backpressure. Only the
        // time inside chunk() measures waiting for the next upstream chunk.
        let before = Instant::now();
        let idle = before.duration_since(self.last_chunk);
        self.max_idle = self.max_idle.max(idle);
        let result = response.chunk().await;
        self.last_chunk = Instant::now();
        let wait = self.last_chunk.duration_since(before);
        let chunk = result.map_err(|error| {
            let level = if self.resumable { log::Level::Debug } else { log::Level::Warn };
            log::log!(level, "DLNA relay read failed id={} stage={} kind={} http={} start={:?} length={:?} received={} next_offset={:?} elapsed_ms={} idle_before_read_ms={} max_idle_ms={} read_wait_ms={} timeout_ms={}",
                self.id, self.stage, error_kind(&error), self.status, self.start, self.length, self.received,
                self.start.and_then(|start| start.checked_add(self.received)), self.started.elapsed().as_millis(),
                idle.as_millis(), self.max_idle.as_millis(), wait.as_millis(), super::TIMEOUT.as_millis());
        })?;
        if let Some(data) = &chunk {
            self.received += data.len().saturating_sub(overlap) as u64;
            if idle >= Duration::from_secs(5) || wait >= Duration::from_secs(5) {
                log::debug!("DLNA relay resumed id={} received={} idle_before_read_ms={} read_wait_ms={}",
                    self.id, self.received, idle.as_millis(), wait.as_millis());
            }
        } else {
            log::debug!("DLNA relay EOF id={} received={} length={:?} elapsed_ms={}",
                self.id, self.received, self.length, self.started.elapsed().as_millis());
        }
        Ok(chunk)
    }
}

#[test]
fn summary_excludes_cancelled_retries_and_averages_only_recovered_interruptions() {
    let stats = RelayState::default();
    assert_eq!(stats.to_string(), "interruptions=0 recovered=0 failed=0 cancelled=0 attempts=0 success_rate=n/a avg_recovery_ms=n/a");
    for ms in [210, 310] {
        stats.interrupted();
        stats.attempted();
        stats.recovered(Duration::from_millis(ms));
    }
    let mut failed = Transfer::new(&HeaderMap::new(), &stats);
    failed.interrupted();
    failed.attempted();
    failed.mark_failed();
    let mut cancelled = Transfer::new(&HeaderMap::new(), &stats);
    cancelled.interrupted();
    drop(cancelled);
    assert_eq!(stats.to_string(), "interruptions=4 recovered=2 failed=1 cancelled=1 attempts=3 success_rate=66.7% avg_recovery_ms=260");
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux", target_os = "windows")))]
#[tokio::test]
async fn distinguishes_truncated_and_stalled_range_responses() {
    use super::{Fetch, Relay};
    use std::sync::Arc;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    // Isolate the process-wide logger and exercise the real log formatter.
    const CHILD: &str = "SOIA_TEST_RELAY_LOG";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["distinguishes_truncated_and_stalled_range_responses", "--nocapture"])
            .env(CHILD, "1").env("RUST_LOG", "info,soia_lib::cast_receiver=debug").output().unwrap();
        let log = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{log}");
        for expected in ["id=1 stage=body kind=io_UnexpectedEof", "id=2 stage=body kind=timeout",
            "http=206 start=Some(128) length=Some(64) received=32 next_offset=Some(160)"] {
            assert!(log.contains(expected), "{log}");
        }
        assert!(!log.lines().any(|line| line.contains("[w]") && line.contains("DLNA")), "{log}");
        assert_eq!(log.matches("[i] [soia] DLNA relay reconnected").count(), 2, "{log}");
        assert_eq!(log.matches("[i] [soia] DLNA receiver session summary interruptions=1 recovered=1 failed=0 cancelled=0 attempts=1 success_rate=100.0% avg_recovery_ms=").count(), 2, "{log}");
        assert!(!log.contains("private"));
        return;
    }

    crate::logging::init();
    for id in [1, 2] {
        let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/private", upstream.local_addr().unwrap()).parse().unwrap();
        let server = tokio::spawn(async move {
            let mut stalled = None;
            for offset in [128, 160] {
                let (stream, _) = upstream.accept().await.unwrap();
                let mut reader = BufReader::new(stream);
                let mut request = String::new();
                while !request.ends_with("\r\n\r\n") {
                    assert_ne!(reader.read_line(&mut request).await.unwrap(), 0);
                }
                let request = request.to_ascii_lowercase();
                assert!(request.contains(&format!("range: bytes={offset}-191\r\n")));
                assert_eq!(request.contains("if-range: \"v1\"\r\n"), offset == 160);
                let headers = format!("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {offset}-191/256\r\nContent-Length: {}\r\nETag: \"v1\"\r\n\r\n", 192 - offset);
                let mut data = headers.into_bytes();
                data.extend(offset..offset + 32);
                reader.get_mut().write_all(&data).await.unwrap();
                if id == 2 && offset == 128 { stalled = Some(reader); }
            }
            drop(stalled);
        });
        let fetch: Fetch = Arc::new(|url, headers, _| Box::pin(async move {
            reqwest::Client::builder().no_proxy().read_timeout(Duration::from_millis(300))
                .build().unwrap().get(url).headers(headers).send().await.map_err(|_| ())
        }));
        let relay = Relay::with_fetch(url, false, fetch).unwrap();
        let client = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(3)).build().unwrap();
        let response = client.get(&relay.url).header(header::RANGE, "bytes=128-191").send().await.unwrap();
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(response.headers()[header::CONTENT_RANGE], "bytes 128-191/256");
        assert_eq!(response.content_length(), Some(64));
        assert_eq!(response.bytes().await.unwrap().as_ref(), (128..192).collect::<Vec<u8>>());
        assert_eq!(relay.failed_request(), None);
        server.await.unwrap();
    }
    log::logger().flush();
}
