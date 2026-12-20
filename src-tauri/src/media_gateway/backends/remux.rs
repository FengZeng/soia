use crate::ffmpeg::remux::RemuxEnd;
use log::{info, warn};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::sync::Notify;

const CMAF_SEGMENT_DURATION_SECONDS: u32 = 2;
const CMAF_READY_TIMEOUT: Duration = Duration::from_secs(15);
const CMAF_READY_POLL_INTERVAL: Duration = Duration::from_millis(100);
const CMAF_TEMP_DIR_PREFIX: &str = "soia-cast-cmaf-";
const CMAF_TEMP_DIR_MAX_AGE: Duration = Duration::from_secs(6 * 60 * 60);
const PLAYLIST_FILE_NAME: &str = "playlist.m3u8";
const INIT_FILE_NAME: &str = "init.mp4";
const SEGMENT_FILE_PREFIX: &str = "segment-";
static NEXT_REMUX_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_REMUX_SOURCE: AtomicU64 = AtomicU64::new(1);

// `video/mp2t` is the registered MPEG transport-stream type, but the verified DLNA renderer
// rejects it for this progressive remux path and accepts `video/mpeg`.
pub(crate) const MPEGTS_MIME_TYPE: &str = "video/mpeg";
pub(crate) const FMP4_MIME_TYPE: &str = "video/mp4";

/// Direct, single-URL remux formats for receivers that cannot consume separate DASH streams.
/// CMAF/HLS remains a distinct experimental transport because it requires playlist support.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProgressiveRemuxFormat {
    MpegTs,
    FragmentedMp4,
}

impl ProgressiveRemuxFormat {
    pub(crate) fn selected_for_cast() -> Self {
        match std::env::var("SOIA_CAST_REMUX_FORMAT") {
            Ok(value) => Self::from_setting(&value).unwrap_or_else(|| {
                warn!(
                    "casting: unknown SOIA_CAST_REMUX_FORMAT={value:?}; using MPEG-TS"
                );
                Self::MpegTs
            }),
            Err(_) => Self::MpegTs,
        }
        // Self::FragmentedMp4
    }

    fn from_setting(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "mpegts" | "mpeg-ts" | "ts" => Some(Self::MpegTs),
            "fmp4" | "fragmented-mp4" | "fragmented_mp4" => Some(Self::FragmentedMp4),
            _ => None,
        }
    }

    pub(crate) fn mime_type(self) -> &'static str {
        match self {
            Self::MpegTs => MPEGTS_MIME_TYPE,
            Self::FragmentedMp4 => FMP4_MIME_TYPE,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::MpegTs => "MPEG-TS",
            Self::FragmentedMp4 => "fragmented MP4",
        }
    }

    fn backend_label(self) -> &'static str {
        match self {
            Self::MpegTs => "mpegts-remux",
            Self::FragmentedMp4 => "fmp4-remux",
        }
    }
}

enum RemuxOutcome {
    Tail(i64),
    ProducerFailed,
}

/// Only the newest GET may publish its outcome, and no GET may still be writing.
#[derive(Default)]
struct RemuxDelivery {
    latest_get: u64,
    active_gets: usize,
    outcome: Option<RemuxOutcome>,
}

impl RemuxDelivery {
    fn completed_tail(&self) -> Option<(u64, i64)> {
        match self.outcome {
            Some(RemuxOutcome::Tail(us)) if self.active_gets == 0 => Some((self.latest_get, us)),
            _ => None,
        }
    }

    fn failed_get(&self) -> Option<u64> {
        (self.active_gets == 0 && matches!(self.outcome, Some(RemuxOutcome::ProducerFailed)))
            .then_some(self.latest_get)
    }
}

/// Each GET owns a separate worker. The router may drop its future on lease
/// revocation, and another GET for the same URL must not inherit its cancellation.
struct ProgressiveTransfer<'a> {
    id: u64,
    delivery: &'a Mutex<RemuxDelivery>,
    whole_request: bool,
    started: Instant,
    cancelled: Arc<AtomicBool>,
    bytes_written: u64,
    end: TransferEnd,
    tail_us: Option<i64>,
}

#[derive(Debug, PartialEq, Eq)]
enum TransferEnd {
    Dropped,
    Cancelled,
    HeadersFailed,
    WriteFailed,
    ProducerFailed,
    Eof,
}

impl<'a> ProgressiveTransfer<'a> {
    fn new(delivery: &'a Mutex<RemuxDelivery>, range: Option<&str>) -> Self {
        let mut state = delivery.lock().unwrap_or_else(|error| error.into_inner());
        let id = NEXT_REMUX_ID.fetch_add(1, Ordering::Relaxed);
        state.latest_get = id;
        state.active_gets += 1;
        state.outcome = None;
        Self {
            id,
            delivery,
            // Even a ranged probe currently receives a 200 from this backend.
            // Only an explicit request from the beginning can establish delivery.
            whole_request: range.is_none_or(|value| value.trim().eq_ignore_ascii_case("bytes=0-")),
            started: Instant::now(),
            cancelled: Arc::new(AtomicBool::new(false)),
            bytes_written: 0,
            end: TransferEnd::Dropped,
            tail_us: None,
        }
    }

    /// Called only after every output packet has been written to the socket.
    fn finish(mut self, result: Result<RemuxEnd, String>) -> Result<(), String> {
        self.end = match &result {
            Ok(RemuxEnd::Eof { tail_us }) => {
                self.tail_us = *tail_us;
                TransferEnd::Eof
            }
            Ok(RemuxEnd::Cancelled) => TransferEnd::Cancelled,
            Err(_) => TransferEnd::ProducerFailed,
        };
        result.map(|_| ())
    }
}

impl Drop for ProgressiveTransfer<'_> {
    fn drop(&mut self) {
        if matches!(self.end, TransferEnd::Dropped | TransferEnd::Cancelled | TransferEnd::WriteFailed) {
            self.cancelled.store(true, Ordering::Release);
        }
        {
            let mut state = self.delivery.lock().unwrap_or_else(|error| error.into_inner());
            state.active_gets -= 1;
            if state.latest_get == self.id && self.whole_request {
                state.outcome = match self.end {
                    TransferEnd::Eof if self.bytes_written > 0 => self.tail_us.map(RemuxOutcome::Tail),
                    // Opening either input can fail before the first packet.
                    TransferEnd::ProducerFailed => Some(RemuxOutcome::ProducerFailed),
                    _ => None,
                };
            }
        }
        info!(
            "casting: remux_id={} transfer={:?} bytes_written={} elapsed_ms={} tail_us={:?}",
            self.id, self.end, self.bytes_written, self.started.elapsed().as_millis(), self.tail_us,
        );
    }
}

/// A compatibility-first cast transport. Unlike HLS, it needs no playlist support from the
/// receiver and forwards a single progressive remux stream directly from the FFmpeg API.
pub(crate) struct ProgressiveRemuxBackend {
    source_number: u64,
    origin: String,
    input: CmafInput,
    output_format: ProgressiveRemuxFormat,
    delivery: Mutex<RemuxDelivery>,
    cancelled: Arc<AtomicBool>,
    cancel_notify: Arc<Notify>,
    download_speed_meter: crate::media_gateway::DownloadSpeedMeterHandle,
}

impl ProgressiveRemuxBackend {
    pub(crate) fn new(
        output_format: ProgressiveRemuxFormat,
        origin: String,
        video_input: crate::media_gateway::FfmpegAvioInput,
        audio_input: crate::media_gateway::FfmpegAvioInput,
        download_speed_meter: crate::media_gateway::DownloadSpeedMeterHandle,
    ) -> Self {
        Self {
            source_number: NEXT_REMUX_SOURCE.fetch_add(1, Ordering::Relaxed),
            origin,
            input: CmafInput {
                video: video_input,
                audio: audio_input,
            },
            output_format,
            delivery: Mutex::default(),
            cancelled: Arc::new(AtomicBool::new(false)),
            cancel_notify: Arc::new(Notify::new()),
            download_speed_meter,
        }
    }

    fn cancel(&self) {
        if self.cancelled.swap(true, Ordering::AcqRel) {
            return;
        }
        // The router can drop individual transfers before shutdown reaches us.
        info!("casting: remux_source={} shutdown", self.source_number);
        self.cancel_notify.notify_waiters();
    }

    fn active_delivery(&self) -> Option<std::sync::MutexGuard<'_, RemuxDelivery>> {
        let delivery = self.delivery.lock().unwrap_or_else(|error| error.into_inner());
        (!self.cancelled.load(Ordering::Acquire)).then_some(delivery)
    }

    async fn stream(
        &self,
        stream: &mut tokio::net::TcpStream,
        range: Option<&str>,
        mut transfer: ProgressiveTransfer<'_>,
    ) -> Result<(), String> {
        let shutdown = self.cancel_notify.notified();
        if self.cancelled.load(Ordering::Acquire) {
            return Ok(());
        }
        let (packets, mut receiver) = tokio::sync::mpsc::channel(8);
        let input = ffmpeg_remux_input(&self.input, transfer.id);
        info!(
            "casting: remux_source={} remux_id={} {} GET started range_requested={} open_range_start={:?}",
            self.source_number, input.id, self.output_format.label(), range.is_some(),
            crate::media_gateway::range::parse_open_ended_range(range),
        );
        if let Err(error) = write_progressive_remux_headers(stream, self.output_format).await {
            transfer.end = TransferEnd::HeadersFailed;
            return Err(error);
        }
        let output_format = match self.output_format {
            ProgressiveRemuxFormat::MpegTs => crate::ffmpeg::remux::ProgressiveFormat::MpegTs,
            ProgressiveRemuxFormat::FragmentedMp4 => crate::ffmpeg::remux::ProgressiveFormat::FragmentedMp4,
        };
        let cancelled = transfer.cancelled.clone();
        let producer = tokio::task::spawn_blocking(move || {
            crate::ffmpeg::remux::remux_progressive(input, output_format, cancelled, packets)
        });
        tokio::select! {
            _ = shutdown => {
                transfer.end = TransferEnd::Cancelled;
                return Ok(());
            }
            result = async {
                while let Some(packet) = receiver.recv().await {
                    stream.write_all(&packet).await?;
                    transfer.bytes_written += packet.len() as u64;
                }
                Ok::<_, std::io::Error>(())
            } => if let Err(error) = result {
                transfer.end = TransferEnd::WriteFailed;
                return Err(error.to_string());
            }
        }
        let result = match producer.await {
            Ok(result) => result,
            Err(error) if error.is_cancelled() => Ok(RemuxEnd::Cancelled),
            Err(_) => Err("FFmpeg remux worker failed".to_string()),
        };
        transfer.finish(result)
    }
}

impl crate::media_gateway::MediaSourceBackend for ProgressiveRemuxBackend {
    fn label(&self) -> &'static str {
        self.output_format.backend_label()
    }

    fn origin(&self) -> &str {
        &self.origin
    }

    fn download_speed_meter(&self) -> &crate::media_gateway::DownloadSpeedMeterHandle {
        &self.download_speed_meter
    }

    fn remux_tail_delivery(&self) -> Option<(u64, i64)> {
        self.active_delivery()?.completed_tail()
    }

    fn remux_failure(&self) -> Option<u64> {
        self.active_delivery()?.failed_get()
    }

    fn shutdown(&self) {
        self.cancel();
    }

    fn handle<'a>(
        &'a self,
        _app_handle: Option<&'a tauri::AppHandle>,
        stream: &'a mut tokio::net::TcpStream,
        method: &'a str,
        range: Option<&'a str>,
    ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
        if method == "GET" {
            // Invalidate previous evidence before the router can drop an unpolled GET.
            let transfer = ProgressiveTransfer::new(&self.delivery, range);
            Box::pin(self.stream(stream, range, transfer))
        } else {
            Box::pin(write_progressive_remux_headers(stream, self.output_format))
        }
    }
}

/// The media-gateway-facing CMAF session contract. It deliberately knows nothing about HTTP or
/// DLNA: replacing the command-line producer with an FFmpeg API implementation only changes
/// `run_cmaf_producer`, while the cast URLs and lease lifecycle stay untouched.
pub(crate) struct HlsCmafSession {
    origin: String,
    input: CmafInput,
    output_dir: PathBuf,
    started: AtomicBool,
    cancelled: Arc<AtomicBool>,
    state: Mutex<CmafProducerState>,
    ready_notify: Notify,
    download_speed_meter: crate::media_gateway::DownloadSpeedMeterHandle,
}

#[derive(Clone)]
struct CmafInput {
    video: crate::media_gateway::FfmpegAvioInput,
    audio: crate::media_gateway::FfmpegAvioInput,
}

fn ffmpeg_remux_input(input: &CmafInput, id: u64) -> crate::ffmpeg::remux::RemuxInput {
    crate::ffmpeg::remux::RemuxInput {
        id,
        video: crate::ffmpeg::remux::StreamInput {
            source: input.video.clone(),
        },
        audio: crate::ffmpeg::remux::StreamInput {
            source: input.audio.clone(),
        },
    }
}

#[derive(Debug, PartialEq, Eq)]
enum CmafProducerState {
    Pending,
    Running,
    Finished,
    Cancelled,
    Failed(String),
}

impl From<Result<RemuxEnd, String>> for CmafProducerState {
    fn from(result: Result<RemuxEnd, String>) -> Self {
        match result {
            Ok(RemuxEnd::Eof { .. }) => Self::Finished,
            Ok(RemuxEnd::Cancelled) => Self::Cancelled,
            Err(error) => Self::Failed(error),
        }
    }
}

impl HlsCmafSession {
    pub(crate) fn new(
        origin: String,
        video_input: crate::media_gateway::FfmpegAvioInput,
        audio_input: crate::media_gateway::FfmpegAvioInput,
        download_speed_meter: crate::media_gateway::DownloadSpeedMeterHandle,
    ) -> Result<Arc<Self>, String> {
        remove_stale_cmaf_directories();
        let output_dir = std::env::temp_dir().join(format!(
            "{CMAF_TEMP_DIR_PREFIX}{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir(&output_dir)
            .map_err(|error| format!("could not create CMAF temp directory: {error}"))?;
        Ok(Arc::new(Self {
            origin,
            input: CmafInput {
                video: video_input,
                audio: audio_input,
            },
            output_dir,
            started: AtomicBool::new(false),
            cancelled: Arc::new(AtomicBool::new(false)),
            state: Mutex::new(CmafProducerState::Pending),
            ready_notify: Notify::new(),
            download_speed_meter,
        }))
    }

    pub(crate) fn origin(&self) -> &str {
        &self.origin
    }

    pub(crate) fn download_speed_meter(&self) -> &crate::media_gateway::DownloadSpeedMeterHandle {
        &self.download_speed_meter
    }

    pub(crate) fn start(self: &Arc<Self>) {
        if self
            .started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let session = self.clone();
        tokio::spawn(async move {
            session.set_state(CmafProducerState::Running);
            let result = run_cmaf_producer(session.clone()).await;
            session.set_state(result.into());
            // A lease revoked while joining the producer only affects cleanup.
            if session.cancelled.load(Ordering::Acquire) {
                let _ = std::fs::remove_dir_all(&session.output_dir);
            }
            session.ready_notify.notify_waiters();
        });
    }

    pub(crate) async fn wait_until_ready(self: &Arc<Self>) -> Result<(), String> {
        self.start();
        let deadline = Instant::now() + CMAF_READY_TIMEOUT;
        loop {
            if let Some(error) = self.failure() {
                return Err(error);
            }
            if self.cancelled.load(Ordering::Acquire) {
                return Err("CMAF cast session was cancelled".to_string());
            }
            if self.playlist_is_ready() {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err("CMAF playlist did not become ready in time".to_string());
            }
            tokio::select! {
                _ = self.ready_notify.notified() => {}
                _ = tokio::time::sleep(CMAF_READY_POLL_INTERVAL) => {}
            }
        }
    }

    pub(crate) fn playlist(&self) -> Result<String, String> {
        std::fs::read_to_string(self.output_dir.join(PLAYLIST_FILE_NAME))
            .map_err(|error| format!("CMAF playlist is unavailable: {error}"))
    }

    /// Only FFmpeg-generated init and completed CMAF segment files can become cast resources.
    pub(crate) fn resource_path(&self, name: &str) -> Option<PathBuf> {
        let path = Path::new(name);
        if path.file_name()?.to_str()? != name {
            return None;
        }
        let allowed = name == INIT_FILE_NAME
            || (name.starts_with(SEGMENT_FILE_PREFIX) && name.ends_with(".m4s"));
        if !allowed {
            return None;
        }
        let path = self.output_dir.join(name);
        path.is_file().then_some(path)
    }

    pub(crate) fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.ready_notify.notify_waiters();
        let producer_is_running = self
            .state
            .lock()
            .map(|state| matches!(*state, CmafProducerState::Running))
            .unwrap_or(true);
        if !producer_is_running {
            let _ = std::fs::remove_dir_all(&self.output_dir);
        }
    }

    fn playlist_is_ready(&self) -> bool {
        let Ok(playlist) = self.playlist() else {
            return false;
        };
        playlist.contains("#EXTINF:") && self.resource_path(INIT_FILE_NAME).is_some()
    }

    fn failure(&self) -> Option<String> {
        self.state.lock().ok().and_then(|state| match &*state {
            CmafProducerState::Failed(error) => Some(error.clone()),
            _ => None,
        })
    }

    fn set_state(&self, next: CmafProducerState) {
        if let Ok(mut state) = self.state.lock() {
            *state = next;
        }
    }
}

/// The media-gateway-facing session remains independent of transport details; this producer uses
/// the same in-process FFmpeg API as progressive remuxing.
async fn run_cmaf_producer(session: Arc<HlsCmafSession>) -> Result<RemuxEnd, String> {
    if session.cancelled.load(Ordering::Acquire) {
        return Ok(RemuxEnd::Cancelled);
    }
    let id = NEXT_REMUX_ID.fetch_add(1, Ordering::Relaxed);
    let input = ffmpeg_remux_input(&session.input, id);
    let output_dir = session.output_dir.clone();
    let cancelled = session.cancelled.clone();
    info!("casting: remux_id={id} FFmpeg API CMAF producer started");
    let producer = tokio::task::spawn_blocking(move || {
        crate::ffmpeg::remux::remux_hls(
            input,
            &output_dir,
            CMAF_SEGMENT_DURATION_SECONDS,
            cancelled,
        )
    });
    producer
        .await
        .map_err(|error| format!("FFmpeg CMAF worker failed: {error}"))?
}

async fn write_progressive_remux_headers(
    stream: &mut tokio::net::TcpStream,
    output_format: ProgressiveRemuxFormat,
) -> Result<(), String> {
    let headers = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nConnection: close\r\nAccept-Ranges: none\r\nCache-Control: no-cache\r\n\r\n",
        output_format.mime_type(),
    );
    stream
        .write_all(headers.as_bytes())
        .await
        .map_err(|error| error.to_string())
}

fn remove_stale_cmaf_directories() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let is_cmaf_dir = path.is_dir()
            && path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(CMAF_TEMP_DIR_PREFIX));
        if !is_cmaf_dir {
            continue;
        }
        let stale = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .map(|modified| modified.elapsed().unwrap_or_default() > CMAF_TEMP_DIR_MAX_AGE)
            .unwrap_or(false);
        if stale {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CmafProducerState, Mutex, Ordering, ProgressiveRemuxFormat, ProgressiveTransfer, RemuxDelivery,
        RemuxEnd, TransferEnd, FMP4_MIME_TYPE, MPEGTS_MIME_TYPE,
    };

    const EOF: RemuxEnd = RemuxEnd::Eof { tail_us: Some(550_000_000) };

    fn written_get<'a>(delivery: &'a Mutex<RemuxDelivery>, range: Option<&str>) -> ProgressiveTransfer<'a> {
        let mut transfer = ProgressiveTransfer::new(delivery, range);
        transfer.bytes_written = 188;
        transfer
    }

    #[test]
    fn only_a_whole_remux_response_with_a_known_tail_is_evidence() {
        let delivery = Mutex::<RemuxDelivery>::default();
        let tail = || delivery.lock().unwrap().completed_tail();
        for range in [None, Some("bytes=0-")] {
            let transfer = written_get(&delivery, range);
            let id = transfer.id;
            assert_eq!(tail(), None);
            transfer.finish(Ok(EOF)).unwrap();
            assert_eq!(tail(), Some((id, 550_000_000)));
        }
        for range in ["bytes=1-", "bytes=0-187", "bytes=-188", "bytes=0-,2-", "invalid"] {
            written_get(&delivery, Some(range)).finish(Ok(EOF)).unwrap();
            assert_eq!(tail(), None, "{range}");
        }
        ProgressiveTransfer::new(&delivery, None).finish(Ok(EOF)).unwrap();
        assert_eq!(tail(), None);
        written_get(&delivery, None).finish(Ok(RemuxEnd::Eof { tail_us: None })).unwrap();
        assert_eq!(tail(), None);
    }

    #[test]
    fn only_a_whole_get_can_report_a_producer_failure_even_before_the_first_packet() {
        let delivery = Mutex::<RemuxDelivery>::default();
        let failure = || delivery.lock().unwrap().failed_get();
        for range in [None, Some("bytes=0-")] {
            let transfer = ProgressiveTransfer::new(&delivery, range);
            let id = transfer.id;
            assert_eq!(failure(), None);
            transfer.finish(Err("open audio".into())).unwrap_err();
            assert_eq!(failure(), Some(id));
            assert_eq!(delivery.lock().unwrap().completed_tail(), None);
        }
        for range in ["bytes=1-", "bytes=0-187", "bytes=-188", "bytes=0-,2-", "invalid"] {
            written_get(&delivery, Some(range)).finish(Err("read audio".into())).unwrap_err();
            assert_eq!(failure(), None, "{range}");
        }
    }

    #[test]
    fn a_new_get_clears_failure_and_client_or_lease_cancellation_cannot_restore_it() {
        let delivery = Mutex::<RemuxDelivery>::default();
        let failure = || delivery.lock().unwrap().failed_get();
        for end in [TransferEnd::Dropped, TransferEnd::HeadersFailed, TransferEnd::WriteFailed] {
            written_get(&delivery, None).finish(Err("read audio".into())).unwrap_err();
            assert!(failure().is_some());
            let mut next = ProgressiveTransfer::new(&delivery, None);
            assert_eq!(failure(), None);
            next.end = end;
            drop(next);
            assert_eq!(failure(), None);
        }
        for end in [RemuxEnd::Cancelled, EOF, RemuxEnd::Eof { tail_us: None }] {
            written_get(&delivery, None).finish(Ok(end)).unwrap();
            assert_eq!(failure(), None);
        }
    }

    #[test]
    fn failed_remux_get_must_be_the_newest_and_all_writers_must_finish() {
        let delivery = Mutex::<RemuxDelivery>::default();
        let failure = || delivery.lock().unwrap().failed_get();
        let older = written_get(&delivery, None);
        let newest = written_get(&delivery, Some("bytes=0-"));
        let id = newest.id;
        newest.finish(Err("read audio".into())).unwrap_err();
        assert_eq!(failure(), None);
        older.finish(Ok(EOF)).unwrap();
        assert_eq!(failure(), Some(id));
        assert_eq!(delivery.lock().unwrap().completed_tail(), None);

        let older = written_get(&delivery, None);
        let newest = written_get(&delivery, None);
        let id = newest.id;
        newest.finish(Ok(EOF)).unwrap();
        older.finish(Err("stale failure".into())).unwrap_err();
        assert_eq!(failure(), None);
        assert_eq!(delivery.lock().unwrap().completed_tail(), Some((id, 550_000_000)));
    }

    #[test]
    fn subsequent_failed_or_abandoned_gets_clear_remux_delivery() {
        let delivery = Mutex::default();
        for end in [TransferEnd::Dropped, TransferEnd::HeadersFailed, TransferEnd::WriteFailed] {
            written_get(&delivery, None).finish(Ok(EOF)).unwrap();
            assert!(delivery.lock().unwrap().completed_tail().is_some());
            let mut next = written_get(&delivery, None);
            assert_eq!(delivery.lock().unwrap().completed_tail(), None);
            next.end = end;
            drop(next);
            assert_eq!(delivery.lock().unwrap().completed_tail(), None);
        }
        for result in [Ok(RemuxEnd::Cancelled), Err("upstream read failed".to_owned())] {
            written_get(&delivery, None).finish(Ok(EOF)).unwrap();
            let _ = written_get(&delivery, None).finish(result);
            assert_eq!(delivery.lock().unwrap().completed_tail(), None);
        }
    }

    #[test]
    fn only_the_newest_remux_get_counts_after_all_writers_finish() {
        let delivery = Mutex::default();
        let first = written_get(&delivery, None);
        let newest = written_get(&delivery, Some("bytes=0-"));
        let id = newest.id;
        newest.finish(Ok(EOF)).unwrap();
        assert_eq!(delivery.lock().unwrap().completed_tail(), None);
        first.finish(Ok(RemuxEnd::Eof { tail_us: Some(25_000_000) })).unwrap();
        assert_eq!(delivery.lock().unwrap().completed_tail(), Some((id, 550_000_000)));

        let older = written_get(&delivery, None);
        drop(ProgressiveTransfer::new(&delivery, None));
        older.finish(Ok(EOF)).unwrap();
        assert_eq!(delivery.lock().unwrap().completed_tail(), None);
    }

    #[test]
    fn dropping_a_transfer_cancels_only_its_own_worker() {
        let delivery = Mutex::default();
        let dropped = ProgressiveTransfer::new(&delivery, None);
        let completed = written_get(&delivery, None);
        let dropped_worker = dropped.cancelled.clone();
        let completed_worker = completed.cancelled.clone();
        drop(dropped);
        assert!(dropped_worker.load(Ordering::Acquire));
        assert!(!completed_worker.load(Ordering::Acquire));
        completed.finish(Ok(EOF)).unwrap();
        assert!(!completed_worker.load(Ordering::Acquire));
    }

    #[test]
    fn transfer_cleanup_does_not_cancel_a_failed_producer() {
        let delivery = Mutex::default();
        for (end, expected) in [
            (TransferEnd::ProducerFailed, false),
            (TransferEnd::WriteFailed, true),
            (TransferEnd::Cancelled, true),
        ] {
            let mut transfer = ProgressiveTransfer::new(&delivery, None);
            let cancelled = transfer.cancelled.clone();
            transfer.end = end;
            drop(transfer);
            assert_eq!(cancelled.load(Ordering::Acquire), expected);
        }
    }

    #[test]
    fn cmaf_retains_the_worker_outcome_after_join() {
        let error = "AVIO read failed".to_string();
        assert_eq!(CmafProducerState::from(Err(error.clone())), CmafProducerState::Failed(error));
        assert_eq!(CmafProducerState::from(Ok(RemuxEnd::Cancelled)), CmafProducerState::Cancelled);
        for tail_us in [None, Some(550_000_000)] {
            assert_eq!(CmafProducerState::from(Ok(RemuxEnd::Eof { tail_us })), CmafProducerState::Finished);
        }
    }

    #[test]
    fn uses_the_verified_renderer_compatible_mpegts_mime_type() {
        assert_eq!(MPEGTS_MIME_TYPE, "video/mpeg");
        assert_eq!(
            ProgressiveRemuxFormat::FragmentedMp4.mime_type(),
            FMP4_MIME_TYPE
        );
    }

    #[test]
    fn parses_progressive_remux_format_settings() {
        assert_eq!(
            ProgressiveRemuxFormat::from_setting("mpegts"),
            Some(ProgressiveRemuxFormat::MpegTs)
        );
        assert_eq!(
            ProgressiveRemuxFormat::from_setting("fmp4"),
            Some(ProgressiveRemuxFormat::FragmentedMp4)
        );
        assert_eq!(ProgressiveRemuxFormat::from_setting("hls"), None);
    }
}
