use super::ffi::{
    mpv_event_id, mpv_request_log_messages, mpv_wait_event, mpv_wakeup, MpvEventLogMessage,
};
use log::warn;
use std::collections::hash_map::RandomState;
use std::ffi::{c_void, CStr};
use std::hash::BuildHasher;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{Builder, JoinHandle};
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct YoutubeBufferLog {
    next_sample: Option<Instant>,
    video_secs: Option<f64>,
    audio_secs: Option<f64>,
    buffering: bool,
}

impl YoutubeBufferLog {
    pub(super) fn enabled() -> bool {
        log::log_enabled!(log::Level::Trace)
    }

    pub(super) fn update(&mut self, state: &serde_json::Value) {
        let duration = |kind| {
            state.get("ts-per-stream")?.as_array()?.iter()
                .find(|entry| entry.get("type").and_then(|v| v.as_str()) == Some(kind))?
                .get("cache-duration")?.as_f64().filter(|v| v.is_finite() && *v >= 0.0)
        };
        self.video_secs = duration("video");
        self.audio_secs = duration("audio");
    }

    pub(super) fn sample(&mut self, now: Instant, generation: u64, position: f64, buffering: bool,
        entries: &crate::media_gateway::PlaybackEntries,
    ) {
        if self.buffering == buffering && self.next_sample.is_some_and(|deadline| now < deadline) {
            return;
        }
        self.next_sample = Some(now + Duration::from_secs(2));
        self.buffering = buffering;
        let (video, audio) = entries.youtube_kbps();
        let metric = |value: Option<f64>| value.map_or_else(|| "-".into(), |n| format!("{n:.2}"));
        log::trace!("YouTube buffer generation={generation} pos_s={position:.3} buffering={buffering} video_s={} audio_s={} video_kbps={} audio_kbps={}",
            metric(self.video_secs), metric(self.audio_secs), metric(video), metric(audio));
    }
}

// START_FILE begins a separate sample for each redirect or retry. Keep the
// original start through PLAYBACK_RESTART so a later failure still has a time.
#[derive(Default)]
pub(super) struct FileTiming {
    started: Option<Instant>,
    loaded: Option<Instant>,
}

impl FileTiming {
    pub(super) fn opening(now: Instant) -> Self {
        Self { started: Some(now), loaded: None }
    }

    pub(super) fn loaded(&mut self, now: Instant) -> Option<u128> {
        self.loaded = Some(now);
        self.started.map(|start| now.duration_since(start).as_millis())
    }

    pub(super) fn ready(&mut self, now: Instant) -> Option<u128> {
        self.loaded.take().map(|loaded| now.duration_since(loaded).as_millis())
    }

    pub(super) fn reached_eof(&mut self) {
        // With keep-open, a seek can resume this file without a new START_FILE.
        self.loaded = None;
    }

    pub(super) fn end(&mut self, now: Instant) -> Option<u128> {
        std::mem::take(self).started.map(|start| now.duration_since(start).as_millis())
    }
}

// Stable names from libmpv's mpv_error enum. Preserve the numeric code too,
// including for new error codes introduced by a newer runtime.
fn error_name(code: i32) -> &'static str {
    match code {
        -1 => "event_queue_full",
        -2 => "nomem",
        -3 => "uninitialized",
        -4 => "invalid_parameter",
        -5 => "option_not_found",
        -6 => "option_format",
        -7 => "option_error",
        -8 => "property_not_found",
        -9 => "property_format",
        -10 => "property_unavailable",
        -11 => "property_error",
        -12 => "command",
        -13 => "loading_failed",
        -14 => "ao_init_failed",
        -15 => "vo_init_failed",
        -16 => "nothing_to_play",
        -17 => "unknown_format",
        -18 => "unsupported",
        -19 => "not_implemented",
        -20 => "generic",
        _ => "unknown",
    }
}

pub(super) fn failure_line(generation: Option<u64>, elapsed_ms: Option<u128>, code: i32, retry: bool) -> String {
    let generation = generation.map_or_else(|| "unknown".to_owned(), |n| n.to_string());
    let elapsed = elapsed_ms.map_or_else(|| "unknown".to_owned(), |n| n.to_string());
    let reason = error_name(code);
    let suffix = if retry { " retry=online" } else { "" };
    format!("Playback failed generation={generation} elapsed_ms={elapsed} error={code} reason={reason}{suffix}")
}

// FFmpeg can repeat diagnostics for every keyframe, and cplayer can report
// video EOF on every tick while audio drains. Keep the first line per input.
#[derive(Default)]
struct RepeatedMessages {
    keys: RandomState,
    entries: Vec<MessageEntry>,
    deadline: Option<Instant>,
    revision: usize,
}

struct MessageEntry {
    fingerprint: u64,
    level: String,
    prefix: String,
    text: String,
    repeats: usize,
}

impl RepeatedMessages {
    const WINDOW: Duration = Duration::from_secs(120);
    const CAPACITY: usize = 16;
    const MAX_BYTES: usize = 2048;

    // Counts collected under a previous filter must not appear in a newly
    // enabled destination or suppress the first warning after a level change.
    fn discard_stale(&mut self) {
        let revision = crate::logging::filter_revision();
        if self.revision != revision {
            self.entries.clear();
            self.deadline = None;
            self.revision = revision;
        }
    }

    fn record(&mut self, level: &str, prefix: &str, text: &str, now: Instant, emit: &impl Fn(&str, &str, &str)) {
        let decoder_warning = level == "warn" && (prefix == "ffmpeg" || prefix.starts_with("ffmpeg/"));
        let video_eof = matches!(level, "v" | "debug" | "trace")
            && prefix == "cplayer" && text == "video EOF (status=4)";
        if !(decoder_warning || video_eof) || prefix.len() + text.len() > Self::MAX_BYTES {
            emit(level, prefix, text);
            return;
        }
        self.discard_stale();
        // Different URLs can redact to the same origin. Compare the original
        // input with a per-reader random key, and retain only sanitized strings.
        let fingerprint = self.keys.hash_one((level, prefix, text));
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.fingerprint == fingerprint) {
            entry.repeats += 1;
            return;
        }
        let prefix = crate::logging::sanitize(prefix);
        let text = crate::logging::sanitize(text);
        emit(level, &prefix, &text);
        // Reserve room for the fixed EOF message even after a burst of distinct warnings.
        if (video_eof || self.entries.len() < Self::CAPACITY) && prefix.len() + text.len() <= Self::MAX_BYTES {
            self.deadline.get_or_insert(now + Self::WINDOW);
            self.entries.push(MessageEntry {
                fingerprint,
                level: level.to_owned(),
                prefix: prefix.into_owned(),
                text: text.into_owned(),
                repeats: 0,
            });
        }
    }

    fn flush(&mut self, emit: &impl Fn(&str, &str, &str)) {
        self.discard_stale();
        for entry in self.entries.drain(..) {
            if entry.repeats > 0 {
                emit(&entry.level, &entry.prefix, &format!("repeats={} {}", entry.repeats, entry.text));
            }
        }
        self.deadline = None;
    }
}

// Playback observes a separate event_loop_client. The main handle's queue is
// reserved for this reader so verbose logging cannot delay playback events.
pub(super) struct MpvLogReader {
    ctx: *mut c_void,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl MpvLogReader {
    // The caller must drop the reader before destroying ctx and must not
    // otherwise call mpv_wait_event on this handle.
    pub(super) unsafe fn subscribe(ctx: *mut c_void) -> Option<Self> {
        let result = unsafe { mpv_request_log_messages(ctx, c"terminal-default".as_ptr()) };
        if result < 0 {
            warn!("Failed to subscribe to mpv logs: {result}");
            return None;
        }
        Some(Self {
            ctx,
            stop: Arc::new(AtomicBool::new(false)),
            worker: None,
        })
    }

    // Avoid concurrent access to an uninitialized libmpv handle. The subscription
    // buffers messages from config parsing and initialization until this point.
    pub(super) fn start(&mut self, emit: impl Fn(&str, &str, &str) + Send + 'static) {
        if self.worker.is_some() {
            return;
        }
        let ctx = self.ctx as usize;
        let stop = self.stop.clone();
        let result = Builder::new().name("mpv-log".into()).spawn(move || {
            unsafe { read_logs(ctx as *mut c_void, &stop, emit) };
        });
        match result {
            Ok(worker) => self.worker = Some(worker),
            Err(error) => {
                warn!("Failed to start mpv log reader: {error}");
                unsafe { mpv_request_log_messages(self.ctx, c"no".as_ptr()) };
            }
        }
    }
}

impl Drop for MpvLogReader {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            unsafe { mpv_wakeup(self.ctx) };
            let _ = worker.join();
        } else {
            // Initialization may have failed before the reader thread started.
            unsafe { read_logs(self.ctx, &self.stop, crate::logging::mpv_message) };
        }
    }
}

unsafe fn read_logs(ctx: *mut c_void, stop: &AtomicBool, emit: impl Fn(&str, &str, &str)) {
    // Drain already queued diagnostics on exit, but bound the work even if a
    // still-playing source produces a continuous stream of trace messages.
    let mut drain_budget = 1024;
    let mut messages = RepeatedMessages::default();
    loop {
        let stopping = stop.load(Ordering::Acquire);
        if stopping {
            if drain_budget == 0 {
                break;
            }
            drain_budget -= 1;
        }
        let timeout = if stopping {
            0.0
        } else {
            messages.deadline.map_or(-1.0, |end| end.saturating_duration_since(Instant::now()).as_secs_f64())
        };
        let Some(event) = (unsafe { mpv_wait_event(ctx, timeout).as_ref() }) else { break };
        let now = Instant::now();
        if messages.deadline.is_some_and(|end| now >= end) {
            messages.flush(&emit);
        }
        match event.event_id {
            mpv_event_id::MPV_EVENT_NONE if stopping => break,
            mpv_event_id::MPV_EVENT_START_FILE | mpv_event_id::MPV_EVENT_END_FILE => messages.flush(&emit),
            // libmpv delivers shutdown ahead of any remaining log messages.
            mpv_event_id::MPV_EVENT_SHUTDOWN => stop.store(true, Ordering::Release),
            mpv_event_id::MPV_EVENT_LOG_MESSAGE => {
                let Some(msg) = (unsafe { event.data.cast::<MpvEventLogMessage>().as_ref() }) else {
                    continue;
                };
                if msg.level.is_null() || msg.prefix.is_null() || msg.text.is_null() {
                    continue;
                }
                // All three strings expire at the next mpv_wait_event call.
                let level = unsafe { CStr::from_ptr(msg.level) }.to_string_lossy();
                let prefix = unsafe { CStr::from_ptr(msg.prefix) }.to_string_lossy();
                let text = unsafe { CStr::from_ptr(msg.text) }.to_string_lossy();
                let text = text.trim_end_matches(['\r', '\n']);
                messages.record(&level, &prefix, text, now, &emit);
            }
            _ => {}
        }
    }
    messages.flush(&emit);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn youtube_samples_distinguish_empty_cache_from_unknown_and_log_stall_transitions() {
        let mut buffer = YoutubeBufferLog::default();
        buffer.update(&serde_json::json!({"ts-per-stream": [
            {"type":"audio","cache-duration":0}, {"type":"video","cache-duration":12.5}
        ]}));
        assert_eq!((buffer.video_secs, buffer.audio_secs), (Some(12.5), Some(0.0)));
        buffer.update(&serde_json::json!({"ts-per-stream": [{"type":"audio","cache-duration":-1}]}));
        assert_eq!((buffer.video_secs, buffer.audio_secs), (None, None));
        let now = Instant::now();
        let entries = crate::media_gateway::PlaybackEntries::default();
        buffer.sample(now, 1, 2.0, false, &entries);
        let next = buffer.next_sample;
        let later = now + Duration::from_millis(500);
        buffer.sample(later, 1, 2.5, false, &entries);
        assert_eq!(buffer.next_sample, next);
        buffer.sample(later, 1, 2.5, true, &entries);
        assert_eq!(buffer.next_sample, Some(later + Duration::from_secs(2)));
    }

    #[test]
    fn video_eof_keeps_the_first_debug_line_and_counts_repeats_at_the_same_level() {
        let now = Instant::now();
        let mut messages = RepeatedMessages::default();
        let lines = std::cell::RefCell::new(Vec::new());
        let emit = |level: &str, prefix: &str, text: &str| {
            lines.borrow_mut().push(format!("{level} {prefix} {text}"));
        };
        let eof = "video EOF (status=4)";
        for _ in 0..1278 {
            messages.record("debug", "cplayer", eof, now, &emit);
        }
        assert_eq!(lines.borrow().len(), 1);
        for _ in 0..2 {
            messages.record("warn", "cplayer", eof, now, &emit);
            messages.record("debug", "cplayer", "video EOF (status=3)", now, &emit);
        }
        messages.flush(&emit);
        messages.record("debug", "cplayer", eof, now, &emit);
        assert_eq!(*lines.borrow(), [
            "debug cplayer video EOF (status=4)",
            "warn cplayer video EOF (status=4)",
            "debug cplayer video EOF (status=3)",
            "warn cplayer video EOF (status=4)",
            "debug cplayer video EOF (status=3)",
            "debug cplayer repeats=1277 video EOF (status=4)",
            "debug cplayer video EOF (status=4)",
        ]);
    }

    #[test]
    fn counts_interleaved_warnings_per_decoder_and_resets_between_files() {
        let late_sei = concat!(
            "h264: Late SEI is not implemented. Update your FFmpeg version to the newest one from Git. ",
            "If the problem still occurs, it means that your file has a feature which has not been implemented.",
        );
        let help = concat!(
            "h264: If you want to help, upload a sample of this file to https://streams.videolan.org/upload/ ",
            "and contact the ffmpeg-devel mailing list. (ffmpeg-devel@ffmpeg.org)",
        );
        let safe_help = help.replace("videolan.org/upload/", "videolan.org");
        let now = Instant::now();
        let mut warnings = RepeatedMessages::default();
        let lines = std::cell::RefCell::new(Vec::new());
        let emit = |_: &str, prefix: &str, text: &str| lines.borrow_mut().push(format!("{prefix} {text}"));
        for _ in 0..7 {
            warnings.record("warn", "ffmpeg/video", late_sei, now, &emit);
            warnings.record("warn", "ffmpeg/video", help, now, &emit);
        }
        warnings.record("warn", "ffmpeg/audio", help, now, &emit);
        assert_eq!(lines.borrow().len(), 3);
        assert_eq!(warnings.deadline, Some(now + RepeatedMessages::WINDOW));
        warnings.flush(&emit);
        assert!(warnings.deadline.is_none());
        warnings.record("warn", "ffmpeg/video", late_sei, now, &emit);
        assert_eq!(*lines.borrow(), [
            format!("ffmpeg/video {late_sei}"),
            format!("ffmpeg/video {safe_help}"),
            format!("ffmpeg/audio {safe_help}"),
            format!("ffmpeg/video repeats=6 {late_sei}"),
            format!("ffmpeg/video repeats=6 {safe_help}"),
            format!("ffmpeg/video {late_sei}"),
        ]);
    }

    #[test]
    fn distinguishes_private_urls_without_storing_or_emitting_their_secrets() {
        let now = Instant::now();
        let mut warnings = RepeatedMessages::default();
        let lines = std::cell::RefCell::new(Vec::new());
        let emit = |_: &str, _: &str, text: &str| lines.borrow_mut().push(text.to_owned());
        for path in ["one", "two", "two", "one", "two"] {
            let text = format!("failed https://private:pass@host/live/{path}?token=private");
            warnings.record("warn", "ffmpeg", &text, now, &emit);
        }
        assert_eq!(warnings.entries.len(), 2);
        assert!(warnings.entries.iter().all(|entry| entry.text == "failed https://host"));
        warnings.flush(&emit);
        assert_eq!(*lines.borrow(), [
            "failed https://host", "failed https://host",
            "repeats=1 failed https://host", "repeats=2 failed https://host",
        ]);
    }

    #[test]
    fn changed_filters_discard_repeat_counts_on_next_warning_or_flush() {
        let now = Instant::now();
        let mut warnings = RepeatedMessages::default();
        let lines = std::cell::RefCell::new(Vec::new());
        let emit = |_: &str, _: &str, text: &str| lines.borrow_mut().push(text.to_owned());
        for _ in 0..2 {
            warnings.record("warn", "ffmpeg", "first", now, &emit);
        }
        // Simulate a stale cache without changing process-wide filters.
        warnings.revision = warnings.revision.wrapping_sub(1);
        let later = now + Duration::from_secs(1);
        for _ in 0..2 {
            warnings.record("warn", "ffmpeg", "first", later, &emit);
        }
        assert_eq!(warnings.deadline, Some(later + RepeatedMessages::WINDOW));
        warnings.revision = warnings.revision.wrapping_sub(1);
        warnings.flush(&emit);
        assert_eq!(*lines.borrow(), ["first", "first"]);
    }

    #[test]
    fn errors_other_modules_and_overflow_are_never_coalesced() {
        let now = Instant::now();
        let mut warnings = RepeatedMessages::default();
        let count = std::cell::Cell::new(0);
        let emit = |_: &str, _: &str, _: &str| count.set(count.get() + 1);
        let long = "x".repeat(RepeatedMessages::MAX_BYTES);
        for _ in 0..2 {
            warnings.record("error", "ffmpeg/video", "error", now, &emit);
            warnings.record("warn", "cplayer", "warning", now, &emit);
            warnings.record("warn", "ffmpeg", &long, now, &emit);
        }
        assert_eq!(count.get(), 6);
        assert!(warnings.entries.is_empty());
        for i in 0..RepeatedMessages::CAPACITY {
            warnings.record("warn", "ffmpeg", &i.to_string(), now, &emit);
        }
        for _ in 0..2 {
            warnings.record("warn", "ffmpeg", "overflow", now, &emit);
        }
        assert_eq!(warnings.entries.len(), RepeatedMessages::CAPACITY);
        assert_eq!(count.get(), 8 + RepeatedMessages::CAPACITY);
    }

    #[test]
    fn failure_time_runs_from_file_start_even_after_the_first_restart() {
        let start = Instant::now();
        let end = start + Duration::from_millis(18598);
        let mut timing = FileTiming::opening(start);
        assert_eq!(failure_line(Some(1), timing.end(end), -17, false),
            "Playback failed generation=1 elapsed_ms=18598 error=-17 reason=unknown_format");
        assert_eq!(timing.end(end), None);
        timing = FileTiming::opening(start);
        assert_eq!(timing.loaded(start + Duration::from_secs(1)), Some(1000));
        assert_eq!(timing.ready(start + Duration::from_millis(1100)), Some(100));
        assert_eq!(failure_line(Some(2), timing.end(end), -13, true),
            "Playback failed generation=2 elapsed_ms=18598 error=-13 reason=loading_failed retry=online");
        assert_eq!(failure_line(None, None, -99, false),
            "Playback failed generation=unknown elapsed_ms=unknown error=-99 reason=unknown");
    }

    #[test]
    fn keep_open_eof_cancels_pending_readiness_but_preserves_failure_time() {
        let start = Instant::now();
        let mut timing = FileTiming::opening(start);
        timing.loaded(start + Duration::from_millis(60));
        timing.reached_eof();
        assert_eq!(timing.ready(start + Duration::from_millis(200)), None);
        assert_eq!(timing.end(start + Duration::from_secs(2)), Some(2000));
    }

    #[test]
    fn measures_open_and_first_restart_separately() {
        let start = Instant::now();
        let loaded = start + Duration::from_millis(83);
        let ready = loaded + Duration::from_millis(24);
        let mut timing = FileTiming::opening(start);
        assert_eq!(timing.loaded(loaded), Some(83));
        assert_eq!(timing.ready(ready), Some(24));
        assert_eq!(timing.ready(ready + Duration::from_secs(5)), None);
    }

    #[test]
    fn unmatched_load_and_replacement_do_not_reuse_other_file_times() {
        let now = Instant::now();
        let mut timing = FileTiming::default();
        assert_eq!(timing.loaded(now), None);
        timing = FileTiming::opening(now + Duration::from_millis(12));
        assert_eq!(timing.ready(now + Duration::from_millis(20)), None);
        assert_eq!(timing.loaded(now + Duration::from_millis(50)), Some(38));
    }
}
