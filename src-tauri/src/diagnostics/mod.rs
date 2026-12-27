//! A per-player timeline, independent of the UI, mpv handles and file system.
//! Only typed observations enter this module. Never serialize an entire command,
//! snapshot, property map, error message or media key into a diagnostic record.
mod controls;
pub(crate) use controls::VideoInfo;
mod gateway;
pub(crate) use gateway::{GatewayTrace, FetchStats};
mod seek;
mod timing;
pub(crate) use timing::{CommandStamp, SeekMilestone};
mod outcome;
pub(crate) use outcome::SEEK_TIMEOUT;
mod sampling;
pub(crate) use sampling::{Sample, SampleSchedule};
mod session;
pub(crate) use session::MediaEnd;
#[cfg(test)]
mod tests;

use chrono::{SecondsFormat, Utc};
use serde_json::{json, Value};
use session::Session;
use std::collections::hash_map::RandomState;
#[cfg(test)]
use std::collections::VecDeque;
use std::hash::BuildHasher;
use std::fmt::Write;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

#[cfg(test)]
const REPORT_LINES: usize = 2048;

pub(crate) struct PlaybackDiagnostics {
    state: Mutex<State>,
    // The player loop can check for a pending sample without locking the timeline.
    desync_pending: AtomicBool,
}

struct State {
    output: Timeline,
    display: sampling::DisplayRates,
    // A new request can still fail while the old file continues to play.
    pending: Option<Session>,
    active: Option<Session>,
    // mpv keep-open may replay the same entry without a new START_FILE.
    replay: Option<Session>,
    latest: u64,
    casting: Option<Value>,
}

pub(crate) struct DiagnosticRecord {
    pub line: Arc<str>,
    pub link: Option<String>,
    pub level: &'static str,
}

struct Timeline {
    sink: Box<dyn Fn(DiagnosticRecord) + Send + Sync>,
    run_id: uuid::Uuid,
    started: Instant,
    ids: RandomState,
    seq: u64,
    #[cfg(test)]
    header: Arc<str>,
    #[cfg(test)]
    recent: VecDeque<Arc<str>>,
}

impl Timeline {
    // Client-supplied IDs are opaque and can contain private data. Aliases are
    // stable only within this run, including across automatic retries.
    fn alias(&self, id: &str) -> String {
        format!("{:016x}", self.ids.hash_one(id))
    }

    fn write(&mut self, session: Option<&Session>, event: &'static str, row: Value) {
        self.write_at(session, event, row, Instant::now());
    }

    fn write_at(&mut self, session: Option<&Session>, event: &'static str, mut row: Value, at: Instant) {
        self.seq += 1;
        row["schema"] = json!(1);
        row["run_id"] = json!(self.run_id.to_string());
        row["seq"] = json!(self.seq);
        row["ts"] = json!(Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true));
        let mono_ms = at.saturating_duration_since(self.started).as_millis();
        row["mono_ms"] = json!(mono_ms);
        row["event"] = json!(event);
        let level = match event {
            "playback.failed" => "error",
            "playback.retrying" | "mirror.failed" | "resolver.failed" | "gateway.failed" | "gateway.range_recovery"
            | "seek.timeout" | "seek.aborted" | "playback.unexpected_eof"
            | "command.rejected" | "decoder.fallback" | "surface.failed" | "mpv.signal" | "playback.interrupted" => "warn",
            "seek.completed" if row["landing"] == "mismatch" => "warn",
            _ => "info",
        };
        row["level"] = json!(level);
        if let Some(s) = session {
            row["session"] = json!(s.root);
            row["cycle"] = json!(s.cycle);
            row["generation"] = json!(s.generation);
            row["output"] = json!(s.output);
            if let Some(id) = &s.playback_id { row["playback_session_id"] = json!(id); }
            if let Some(id) = s.entry { row["entry_id"] = json!(id); }
        }
        // Link the two independently rotated files at boundaries. Never label
        // arbitrary raw messages with a global "current" session: loads overlap.
        let link = (level != "info" || matches!(event, "run.started" | "run.ended" | "playback.requested"
            | "media.opening" | "playback.ready" | "playback.replayed" | "playback.recovered" | "playback.summary"
            | "seek.started" | "seek.completed" | "seek.resumed" | "seek.unconfirmed" | "seek.superseded"
            | "buffering.started" | "buffering.ended" | "media.end")
            || (event == "playback.sample" && row["trigger"] == "speed_changed")).then(|| {
            let mut link = format!("run_id={} seq={} mono_ms={mono_ms} event={event}", self.run_id, self.seq);
            if event == "playback.sample" { link.push_str(" trigger=speed_changed"); }
            for key in ["session", "cycle", "generation", "entry_id", "seek_id"] {
                if let Some(n) = row[key].as_i64() { let _ = write!(link, " {key}={n}"); }
            }
            link
        });
        let line: Arc<str> = row.to_string().into();
        #[cfg(test)]
        if self.seq == 1 {
            self.header = line.clone();
        } else {
            if self.recent.len() == REPORT_LINES { self.recent.pop_front(); }
            self.recent.push_back(line.clone());
        }
        (self.sink)(DiagnosticRecord { line, link, level });
    }
}

impl State {
    fn session(&mut self, generation: u64) -> Option<(&mut Timeline, &mut Session)> {
        let session = self.pending.iter_mut().chain(&mut self.active)
            .find(|s| s.generation == generation)?;
        Some((&mut self.output, session))
    }
}

fn version(raw: Option<&str>) -> Option<&str> {
    raw?.split_whitespace().map(|s| s.trim_start_matches(['v', 'n']))
        .find(|s| s.len() <= 32 && s.contains('.') && s.bytes().all(|b| b.is_ascii_digit() || b == b'.'))
}

fn source_kind(key: &str) -> &'static str {
    if key.is_empty() { return "pending"; }
    let Some((scheme, rest)) = key.split_once("://") else { return "local" };
    match scheme.to_ascii_lowercase().as_str() {
        "http" | "https" => {
            let host = rest.split(['/', '?', '#']).next().unwrap_or_default()
                .rsplit('@').next().unwrap_or_default().split(':').next().unwrap_or_default().to_ascii_lowercase();
            match host.as_str() {
                "youtube.com" | "youtu.be" => "youtube",
                "bilibili.com" | "b23.tv" => "bilibili",
                _ if host.ends_with(".youtube.com") => "youtube",
                _ if host.ends_with(".bilibili.com") => "bilibili",
                _ => "http",
            }
        }
        "smb" | "soia-smb" => "smb",
        "soia-webdav" => "webdav",
        "soia-dlna" => "dlna",
        "soia-receiver" => "dlna_receiver",
        "file" => "local",
        "content" => "content",
        "rtsp" | "rtsps" => "rtsp",
        _ => "other",
    }
}

impl PlaybackDiagnostics {
    pub(crate) fn new(
        sink: impl Fn(DiagnosticRecord) + Send + Sync + 'static,
        app_version: &str, mpv: Option<&str>, ffmpeg: Option<&str>,
    ) -> Self {
        let mut output = Timeline {
            sink: Box::new(sink), run_id: uuid::Uuid::new_v4(), started: Instant::now(), ids: RandomState::new(),
            seq: 0,
            #[cfg(test)]
            header: "".into(),
            #[cfg(test)]
            recent: VecDeque::new(),
        };
        output.write(None, "run.started", json!({
            "app_version":version(Some(app_version)), "mpv_version":version(mpv), "ffmpeg_version":version(ffmpeg),
            "os":std::env::consts::OS, "arch":std::env::consts::ARCH,
        }));
        Self {
            state: Mutex::new(State { output, display: Default::default(), pending: None, active: None,
                replay: None, latest: 0, casting: None }),
            desync_pending: AtomicBool::new(false),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    // Only tests retain a second copy in memory while report export is disabled.
    #[cfg(test)]
    pub(crate) fn report(&self) -> String {
        let lines = {
            let mut state = self.lock();
            let State { output, pending, active, .. } = &mut *state;
            for session in active.iter().chain(pending.iter()) {
                output.write(Some(session), "playback.checkpoint", session.metrics("in_progress"));
            }
            std::iter::once(output.header.clone()).chain(output.recent.iter().cloned()).collect::<Vec<_>>()
        };
        let mut report = String::new();
        for line in lines {
            report.push_str(&line);
            report.push('\n');
        }
        report
    }

    pub(crate) fn shutdown(&self) {
        let mut state = self.lock();
        if let Some(s) = state.pending.take() { s.finish(&mut state.output, "cancelled", "shutdown"); }
        if let Some(s) = state.active.take() { s.finish(&mut state.output, "stopped", "shutdown"); }
        state.output.write(None, "run.ended", json!({}));
    }
}
