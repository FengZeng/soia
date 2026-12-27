use super::{session::Session, PlaybackDiagnostics, State, Timeline};
use serde_json::json;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

// One logical fetch, including bounded range probes and ordinary fallback.
// Count retry sleeps locally, without locking the timeline on each attempt.
#[derive(Default)]
pub(crate) struct FetchStats {
    pub retries: u64,
    pub delay_ms: u128,
    pub last_retry: Option<&'static str>,
    pub error: Option<&'static str>,
    pub gateway_status: Option<u16>,
}

impl FetchStats {
    pub(crate) fn retry(&mut self, delay: Duration) {
        self.retries += 1;
        self.delay_ms += delay.as_millis();
        self.last_retry = self.error.take().or(Some("retry_after"));
    }
}

// Count wall time once even when the audio and video readers wait together.
#[derive(Default)]
pub(super) struct SourceWait {
    since: Option<Instant>,
    readers: u32,
    total: Duration,
}

impl SourceWait {
    fn begin(&mut self, now: Instant) {
        self.readers += 1;
        self.since.get_or_insert(now);
    }

    fn end(&mut self, now: Instant) {
        self.readers = self.readers.saturating_sub(1);
        if self.readers == 0 { self.stop(now); }
    }

    pub fn stop(&mut self, now: Instant) {
        if let Some(start) = self.since.take() { self.total += now.duration_since(start); }
        self.readers = 0;
    }

    pub fn total_ms(&self, now: Instant) -> u128 {
        (self.total + self.since.map_or(Duration::ZERO, |start| now.duration_since(start))).as_millis()
    }
}

pub(crate) struct Waiting {
    trace: GatewayTrace,
    cycle: u32,
}

impl Drop for Waiting {
    fn drop(&mut self) {
        let Some(d) = self.trace.diagnostics.upgrade() else { return };
        let mut state = d.lock();
        if let Some((_, s)) = self.trace.session(&mut state) {
            if s.cycle == self.cycle { s.source_wait.end(Instant::now()); }
        }
    }
}

struct SeekRead {
    cycle: u32,
    id: u64,
    read_id: u32,
    track: Option<&'static str>,
    started: Instant,
    headers: AtomicBool,
    received: AtomicBool,
}

impl SeekRead {
    fn matches(&self, s: &Session) -> bool {
        self.cycle == s.cycle && s.seeking.iter().chain(&s.seek_intent).any(|seek| seek.id == self.id)
    }
}

// Bind each reader at loadfile dispatch. A late reply must never be
// attributed to the next video, even if it has exactly the same URL.
#[derive(Clone)]
pub(crate) struct GatewayTrace {
    diagnostics: Weak<PlaybackDiagnostics>,
    generation: u64,
    cycle: Option<u32>,
    read: Option<Arc<SeekRead>>,
}

impl PlaybackDiagnostics {
    pub(crate) fn gateway(self: &Arc<Self>, generation: u64) -> GatewayTrace {
        GatewayTrace { diagnostics: Arc::downgrade(self), generation, cycle: None, read: None }
    }
}

impl GatewayTrace {
    fn session<'a>(&self, state: &'a mut State) -> Option<(&'a mut Timeline, &'a mut Session)> {
        // keep-open can issue a replay GET before the event thread sees SEEK.
        // Do not let delayed callbacks reopen the already finished cycle.
        let session = state.pending.iter_mut().chain(&mut state.active)
            .chain(state.replay.iter_mut().filter(|s| s.seek_intent.is_some()))
            .find(|s| s.generation == self.generation && self.cycle.is_none_or(|c| c == s.cycle))?;
        Some((&mut state.output, session))
    }

    pub(crate) fn wait(&self, delay: Duration) -> Option<Waiting> {
        let d = self.diagnostics.upgrade()?;
        let mut state = d.lock();
        let (out, s) = self.session(&mut state)?;
        s.source_wait.begin(Instant::now());
        out.write(Some(s), "gateway.wait", json!({"reason":"source_availability","delay_ms":delay.as_millis()}));
        Some(Waiting { trace:self.clone(), cycle:s.cycle })
    }

    // Bind once per new downstream GET. Existing streams keep their original
    // identity when prefetching further upstream ranges during a later seek.
    pub(crate) fn begin_read(&mut self, track: Option<&'static str>) {
        let started = Instant::now();
        let Some(d) = self.diagnostics.upgrade() else { return };
        let mut state = d.lock();
        let Some((out, s)) = self.session(&mut state) else { return };
        self.cycle = Some(s.cycle);
        self.read = None;
        let Some(seek) = s.current_seek() else { return };
        seek.reads += 1;
        seek.timing.read(track, started, None);
        let details = json!({"seek_id":seek.id, "read_id":seek.reads, "track":track,
            "offset_ms":seek.timing.offset(started)});
        self.read = Some(Arc::new(SeekRead {
            id: seek.id, read_id: seek.reads, cycle: s.cycle, track, started,
            headers: AtomicBool::new(false), received: AtomicBool::new(false),
        }));
        out.write(Some(s), "gateway.read_started", details);
    }

    // Capture the first body byte as it arrives. A large range often finishes
    // after PLAYBACK_RESTART, too late to explain that seek's latency.
    pub(crate) fn received(&self, at: Instant) {
        let Some(read) = &self.read else { return };
        if read.received.load(Ordering::Relaxed) || read.received.swap(true, Ordering::Relaxed) { return; }
        let Some(d) = self.diagnostics.upgrade() else { return };
        let mut state = d.lock();
        let Some((out, s)) = self.session(&mut state) else { return };
        let Some(seek) = s.seeking.iter_mut().chain(&mut s.seek_intent).find(|seek| seek.id == read.id) else { return };
        let ms = at.saturating_duration_since(read.started).as_millis();
        match read.track {
            Some("video") => { seek.video_ttfb.get_or_insert(ms); }
            Some("audio") => { seek.audio_ttfb.get_or_insert(ms); }
            _ => {}
        }
        seek.timing.read(read.track, read.started, Some(at));
        let offset = seek.timing.offset(at);
        out.write(Some(s), "gateway.first_byte", json!({"track":read.track,"seek_id":read.id,
            "read_id":read.read_id,"offset_ms":offset,"ttfb_ms":ms}));
    }

    pub(crate) fn response(&self, track: Option<&'static str>, range: Option<&str>, status: Option<u16>,
        elapsed: Duration, audio_fallback: usize, stats: FetchStats,
    ) {
        let Some(d) = self.diagnostics.upgrade() else { return };
        let mut state = d.lock();
        let Some((out, s)) = self.session(&mut state) else { return };
        let failed = !status.is_some_and(|code| (200..400).contains(&code));
        // Keep opening probes and all failures, slow replies and fallbacks.
        // A long HLS stream should not fill the timeline with routine 200s.
        s.requests += 1;
        let seek = self.read.as_ref().filter(|read| read.matches(s));
        s.gateway_retries += stats.retries;
        s.retry_delay_ms += stats.delay_ms;
        let reason = if failed {
            s.request_failures += 1;
            s.last_read_error = Some(Instant::now());
            s.failed_track = track;
            s.gateway_status = stats.gateway_status;
            s.last_error_kind = stats.error.or(Some(if status.is_some() { "http_status" } else { "transport" }));
            if let Some(read) = seek {
                if let Some(active) = s.seeking.iter_mut().chain(&mut s.seek_intent).find(|v| v.id == read.id) {
                    active.gateway_failed = true;
                }
            }
            s.last_error_kind
        } else { None };
        let first_response = seek.is_some_and(|read| !read.headers.swap(true, Ordering::Relaxed));
        if !first_response && !failed && stats.retries == 0 && s.requests > 6
            && elapsed < Duration::from_secs(2) && audio_fallback == 0 { return; }
        let start = range.and_then(|r| r.strip_prefix("bytes=")?.split_once('-')?.0.parse::<u64>().ok());
        let event = if failed { "gateway.failed" } else { "gateway.response" };
        out.write(Some(s), event, json!({"track":track,"seek_id":seek.map(|read| read.id),"range":range.is_some(),"range_start":start,
            "read_id":seek.map(|read| read.read_id),
            "error_kind":reason, "retry_count":stats.retries, "retry_delay_ms":stats.delay_ms,
            "last_retry_reason":stats.last_retry, "gateway_status":stats.gateway_status,
            "status":status, "headers_ms":elapsed.as_millis(), "audio_fallback":audio_fallback}));
    }

    pub(crate) fn range_recovery(&self, track: &'static str, offset: u64, action: &'static str, reason: Option<&'static str>) {
        let Some(d) = self.diagnostics.upgrade() else { return };
        if let Some((out, s)) = self.session(&mut d.lock()) {
            let seek_id = self.read.as_ref().filter(|r| r.matches(s)).map(|r| r.id);
            out.write(Some(s), "gateway.range_recovery", json!({"track":track,"seek_id":seek_id,
                "range_start":offset,"action":action,"reason":reason}));
        };
    }

    pub(crate) fn youtube_range(&self, track: &'static str, offset: u64, bytes: u64,
        ttfb: Option<u128>, elapsed: u128, resume: bool, failed: bool,
    ) {
        if !failed && !resume && offset > 0 && ttfb.is_some_and(|ms| ms < 2000) { return; }
        let Some(d) = self.diagnostics.upgrade() else { return };
        if let Some((out, s)) = self.session(&mut d.lock()) {
            let seek_id = self.read.as_ref().filter(|r| r.matches(s)).map(|r| r.id);
            out.write(Some(s), "gateway.range", json!({"track":track,"seek_id":seek_id,"range_start":offset,"bytes":bytes,
                "ttfb_ms":ttfb,"elapsed_ms":elapsed,"resumed":resume,"failed":failed}));
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_source_waits_count_wall_time_once() {
        let mut wait = SourceWait::default();
        let start = Instant::now();
        let at = |s| start + Duration::from_secs(s);
        wait.begin(at(0));
        wait.begin(at(1));
        wait.end(at(2));
        assert_eq!(wait.total_ms(at(3)), 3000);
        wait.end(at(3));
        wait.begin(at(4));
        wait.stop(at(5));
        assert_eq!(wait.total_ms(at(10)), 4000);
    }
}
