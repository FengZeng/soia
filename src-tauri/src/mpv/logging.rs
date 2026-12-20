use super::ffi::{
    mpv_event_id, mpv_request_log_messages, mpv_wait_event, mpv_wakeup, MpvEventLogMessage,
};
use log::warn;
use std::ffi::{c_void, CStr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{Builder, JoinHandle};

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
    loop {
        let stopping = stop.load(Ordering::Acquire);
        if stopping {
            if drain_budget == 0 {
                break;
            }
            drain_budget -= 1;
        }
        let timeout = if stopping { 0.0 } else { -1.0 };
        let Some(event) = (unsafe { mpv_wait_event(ctx, timeout).as_ref() }) else { break };
        match event.event_id {
            mpv_event_id::MPV_EVENT_NONE if stopping => break,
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
                emit(&level, &prefix, text.trim_end_matches(['\r', '\n']));
            }
            _ => {}
        }
    }
}
