use super::ffi::{
    mpv_event_id, mpv_request_log_messages, mpv_wait_event, mpv_wakeup, MpvEventLogMessage,
};
use log::warn;
use std::ffi::{c_void, CStr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{Builder, JoinHandle};
use std::time::{Duration, Instant};

// Each START_FILE replaces the previous sample, including redirects and retries.
pub(super) enum FileTiming {
    Idle,
    Opening(Instant),
    Loaded(Instant),
}

impl FileTiming {
    pub(super) fn loaded(&mut self, now: Instant) -> Option<u128> {
        match std::mem::replace(self, Self::Loaded(now)) {
            Self::Opening(start) => Some(now.duration_since(start).as_millis()),
            _ => None,
        }
    }

    pub(super) fn ready(&mut self, now: Instant) -> Option<u128> {
        let Self::Loaded(loaded) = self else { return None };
        let elapsed = now.duration_since(*loaded).as_millis();
        *self = Self::Idle;
        Some(elapsed)
    }
}

// FFmpeg can alternate the same diagnostic and help text for every affected
// keyframe. Keep the first occurrence and count exact repeats per input.
#[derive(Default)]
struct DecoderWarnings {
    entries: Vec<(String, String, usize)>,
    deadline: Option<Instant>,
}

impl DecoderWarnings {
    const WINDOW: Duration = Duration::from_secs(120);
    const CAPACITY: usize = 16;

    fn record(&mut self, prefix: &str, text: &str, now: Instant, emit: &impl Fn(&str, &str, &str)) {
        if let Some((_, _, count)) = self.entries.iter_mut().find(|(p, t, _)| p == prefix && t == text) {
            *count += 1;
            return;
        }
        emit("warn", prefix, text);
        // Bound retained memory and avoid caching raw secrets or merging
        // different messages that would look identical after redaction.
        if self.entries.len() < Self::CAPACITY && prefix.len() + text.len() <= 2048
            && crate::logging::sanitize(text) == text
        {
            self.deadline.get_or_insert(now + Self::WINDOW);
            self.entries.push((prefix.to_owned(), text.to_owned(), 0));
        }
    }

    fn flush(&mut self, emit: &impl Fn(&str, &str, &str)) {
        for (prefix, text, count) in self.entries.drain(..) {
            if count > 0 {
                emit("warn", &prefix, &format!("repeats={count} {text}"));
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
    let mut warnings = DecoderWarnings::default();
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
            warnings.deadline.map_or(-1.0, |end| end.saturating_duration_since(Instant::now()).as_secs_f64())
        };
        let Some(event) = (unsafe { mpv_wait_event(ctx, timeout).as_ref() }) else { break };
        if warnings.deadline.is_some_and(|end| Instant::now() >= end) {
            warnings.flush(&emit);
        }
        match event.event_id {
            mpv_event_id::MPV_EVENT_NONE if stopping => break,
            mpv_event_id::MPV_EVENT_START_FILE | mpv_event_id::MPV_EVENT_END_FILE => warnings.flush(&emit),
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
                if level == "warn" && (prefix == "ffmpeg" || prefix.starts_with("ffmpeg/")) {
                    warnings.record(&prefix, text, Instant::now(), &emit);
                } else {
                    emit(&level, &prefix, text);
                }
            }
            _ => {}
        }
    }
    warnings.flush(&emit);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_interleaved_warnings_per_decoder_and_resets_between_files() {
        let now = Instant::now();
        let mut warnings = DecoderWarnings::default();
        let lines = std::cell::RefCell::new(Vec::new());
        let emit = |_: &str, prefix: &str, text: &str| lines.borrow_mut().push(format!("{prefix} {text}"));
        for _ in 0..7 {
            warnings.record("ffmpeg/video", "Late SEI", now, &emit);
            warnings.record("ffmpeg/video", "Help", now, &emit);
        }
        warnings.record("ffmpeg/audio", "Help", now, &emit);
        assert_eq!(lines.borrow().len(), 3);
        assert_eq!(warnings.deadline, Some(now + DecoderWarnings::WINDOW));
        warnings.flush(&emit);
        assert!(warnings.deadline.is_none());
        warnings.record("ffmpeg/video", "Late SEI", now, &emit);
        assert_eq!(*lines.borrow(), [
            "ffmpeg/video Late SEI", "ffmpeg/video Help", "ffmpeg/audio Help",
            "ffmpeg/video repeats=6 Late SEI",
            "ffmpeg/video repeats=6 Help", "ffmpeg/video Late SEI",
        ]);
    }

    #[test]
    fn measures_open_and_first_restart_separately() {
        let start = Instant::now();
        let loaded = start + Duration::from_millis(83);
        let ready = loaded + Duration::from_millis(24);
        let mut timing = FileTiming::Opening(start);
        assert_eq!(timing.loaded(loaded), Some(83));
        assert_eq!(timing.ready(ready), Some(24));
        assert_eq!(timing.ready(ready + Duration::from_secs(5)), None);
    }

    #[test]
    fn unmatched_load_and_replacement_do_not_reuse_other_file_times() {
        let now = Instant::now();
        let mut timing = FileTiming::Idle;
        assert_eq!(timing.loaded(now), None);
        timing = FileTiming::Opening(now + Duration::from_millis(12));
        assert_eq!(timing.ready(now + Duration::from_millis(20)), None);
        assert_eq!(timing.loaded(now + Duration::from_millis(50)), Some(38));
    }
}
