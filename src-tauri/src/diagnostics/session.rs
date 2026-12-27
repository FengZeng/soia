use super::{source_kind, PlaybackDiagnostics, State, Timeline};
use super::sampling::{Activity, DisplaySample, FrameDrops};
use super::outcome::SeekHealth;
use super::seek::{Seek, SeekStats};
use super::gateway::SourceWait;
use serde_json::{json, Value};
use std::time::Instant;

#[derive(Default)]
pub(crate) struct MediaEnd {
    pub reason: i32,
    pub error: i32,
    pub error_name: &'static str,
    pub position: f64,
    pub synthetic: bool,
    pub retrying: bool,
    pub mirror: bool,
    pub inserted: i32,
}

pub(super) struct Session {
    pub root: u64,
    pub cycle: u32,
    pub generation: u64,
    pub playback_id: Option<String>,
    pub entry: Option<i64>,
    playlist_remaining: u64,
    pub output: &'static str,
    pub source: &'static str,
    pub stage: &'static str,
    started: Instant,
    retry_started: Option<Instant>,
    retries: u32,
    recovered: u32,
    startup_ms: Option<u128>,
    resolve_ms: Option<u128>,
    prepare_ms: Option<u128>,
    load_ms: Option<u128>,
    ready_ms: Option<u128>,
    pub buffering: Option<Instant>,
    pub stalls: u32,
    pub buffering_ms: u128,
    pub seeks: SeekStats,
    pub health: SeekHealth,
    pub live: bool,
    pub seeking: Option<Seek>,
    pub seek_intent: Option<Seek>,
    pub activity: Activity,
    pub drops: FrameDrops,
    pub desync_count: u64,
    pub desync_pending: bool,
    pub speed: Option<f64>,
    pub source_fps: Option<f64>,
    pub display: DisplaySample,
    pub decoder_drops: Option<u64>,
    pub max_abs_avsync_ms: Option<f64>,
    pub source_wait: SourceWait,
    pub probe_failures: Vec<&'static str>,
    pub signals: Vec<&'static str>,
    pub last_read_error: Option<Instant>,
    eof_anomaly: Option<(&'static str, Option<u64>)>,
    pub gateway_retries: u64,
    pub retry_delay_ms: u128,
    pub failed_track: Option<&'static str>,
    pub last_error_kind: Option<&'static str>,
    pub gateway_status: Option<u16>,
    pub requests: u64,
    pub request_failures: u64,
    pub position: Option<f64>,
    pub duration: Option<f64>,
    pub paused: Option<bool>,
    pub hwdec: Option<&'static str>,
    pub video: Option<Value>,
}

impl Session {
    pub(super) fn new(generation: u64, source: &'static str) -> Self {
        Self {
            root: generation, cycle: 1, generation, source, output: "local", stage: "requested", started: Instant::now(),
            playback_id: None, entry: None, playlist_remaining: 0, startup_ms: None, resolve_ms: None, prepare_ms: None,
            load_ms: None, ready_ms: None, retry_started: None, retries: 0, recovered: 0,
            stalls: 0, buffering: None, buffering_ms: 0, seeking: None, seeks: SeekStats::default(), position: None,
            seek_intent: None, duration: None, paused: None,
            health: SeekHealth::default(), live: false,
            activity: Activity::default(), drops: FrameDrops::default(), source_wait: SourceWait::default(),
            desync_count: 0, desync_pending: false, speed: None, source_fps: None, display: DisplaySample::default(),
            decoder_drops: None,
            max_abs_avsync_ms: None,
            probe_failures: Vec::new(),
            signals: Vec::new(), last_read_error: None, eof_anomaly: None, gateway_retries: 0, retry_delay_ms: 0,
            failed_track: None, last_error_kind: None, gateway_status: None,
            requests: 0, request_failures: 0, hwdec: None, video: None,
        }
    }

    pub(super) fn replay(&mut self, out: &mut Timeline) {
        self.started = Instant::now();
        self.stage = "replaying";
        out.write(Some(self), "playback.replayed", json!({"source":self.source}));
    }

    pub(super) fn metrics(&self, result: &str) -> Value {
        let now = Instant::now();
        let pending_ms = self.buffering.map_or(0, |at| now.duration_since(at).as_millis());
        let (playing_ms, paused_ms) = self.activity.totals(now);
        let mut summary = json!({
            "result":result, "source":self.source, "stage":self.stage, "elapsed_ms":self.started.elapsed().as_millis(),
            "startup_ms":self.startup_ms, "resolve_ms":self.resolve_ms, "prepare_ms":self.prepare_ms,
            "load_ms":self.load_ms, "ready_ms":self.ready_ms, "position_s":self.position,
            "duration_s":self.duration, "paused":self.paused,
            "buffering_count":self.stalls, "buffering_ms":self.buffering_ms + pending_ms,
            "buffering":self.buffering.is_some(), "seeking":self.seeking.is_some(),
            "seek_count":self.seeks.started, "seek_completed_count":self.seeks.completed,
            "seek_avg_ms":self.seeks.average_ms(), "seek_max_ms":self.seeks.max_ms,
            "seek_cache_hit_count":self.seeks.hits, "seek_cache_miss_count":self.seeks.misses,
            "seek_cache_unknown_count":self.seeks.completed - self.seeks.hits - self.seeks.misses,
            "retry_count":self.retries, "recovery_count":self.recovered,
            "playing_ms":playing_ms, "paused_ms":paused_ms, "source_wait_ms":self.source_wait.total_ms(now),
            "dropped_frames":self.drops.total, "decoder_probe_failures":self.probe_failures,
            "av_desync_count":self.desync_count, "max_abs_avsync_ms":self.max_abs_avsync_ms,
            "speed":self.speed, "source_fps":self.source_fps, "display_fps":self.display.fps,
            "gateway_requests":self.requests, "gateway_failures":self.request_failures,
            "hwdec":self.hwdec, "video":self.video,
        });
        summary["display_fps_source"] = json!(self.display.source);
        summary["display_max_fps"] = json!(self.display.maximum());
        summary["last_decoder_frame_drop_count"] = json!(self.decoder_drops);
        summary["user_seek_count"] = json!(self.health.user_count);
        summary["seek_resumed_count"] = json!(self.health.resumed);
        summary["seek_unconfirmed_count"] = json!(self.health.unconfirmed);
        summary["seek_timeout_count"] = json!(self.health.timeouts);
        summary["seek_aborted_count"] = json!(self.health.aborted);
        summary["seek_superseded_count"] = json!(self.health.superseded);
        summary["seek_superseded_max_ms"] = json!(self.health.superseded_max_ms);
        summary["seek_wait_ms"] = json!(self.health.wait_ms);
        summary["seek_wait_max_ms"] = json!(self.health.max_wait_ms);
        summary["seek_position_error_max_s"] = json!(self.health.max_error);
        summary["seek_mismatch_count"] = json!(self.health.mismatches);
        summary["gateway_retry_count"] = json!(self.gateway_retries);
        summary["gateway_retry_delay_ms"] = json!(self.retry_delay_ms);
        summary["last_failed_track"] = json!(self.failed_track);
        summary["last_gateway_error"] = json!(self.last_error_kind);
        summary["gateway_status"] = json!(self.gateway_status);
        summary["mpv_signals"] = json!(self.signals);
        if let Some((evidence, seek_id)) = self.eof_anomaly {
            summary["eof_evidence"] = json!(evidence);
            summary["eof_seek_id"] = json!(seek_id);
        }
        summary
    }

    pub(super) fn finish(mut self, out: &mut Timeline, result: &'static str, reason: &'static str) {
        self.end_seek(out, Instant::now(), reason);
        self.close_restart(out, reason);
        let event = match result {
            "failed" => "playback.failed",
            "ended" => "playback.ended",
            "interrupted" => "playback.interrupted",
            "superseded" => "playback.superseded",
            "cancelled" => "playback.cancelled",
            _ => "playback.stopped",
        };
        out.write(Some(&self), event, json!({"reason":reason,"stage":self.stage,"position_s":self.position}));
        let mut summary = self.metrics(result);
        summary["reason"] = json!(reason);
        out.write(Some(&self), "playback.summary", summary);
    }
}

impl PlaybackDiagnostics {
    // A request can be announced several times as its source is resolved. A
    // retry changes generation but retains the original session and counters.
    pub(crate) fn requested(&self, generation: u64, key: &str, request: Option<&str>, parent: Option<u64>) {
        let mut state = self.lock();
        if generation <= state.latest { return; }
        state.latest = generation;
        if let Some(old) = state.pending.take() {
            old.finish(&mut state.output, "superseded", "new_request");
        }
        let mut s = if parent.is_some() && state.active.as_ref().map(|s| s.generation) == parent {
            let mut s = state.active.take().unwrap();
            s.end_seek(&mut state.output, Instant::now(), "retry");
            s.close_restart(&mut state.output, "retry");
            s.generation = generation;
            s.stage = "retrying";
            s.entry = None;
            s.playlist_remaining = 0;
            s.retries += 1;
            s.retry_started = Some(Instant::now());
            if let Some(start) = s.buffering.take() { s.buffering_ms += start.elapsed().as_millis(); }
            s.update_activity(Instant::now());
            s.source_wait.stop(Instant::now());
            s.seek_intent = None;
            s
        } else {
            Session::new(generation, source_kind(key))
        };
        if s.source == "dlna_receiver" { s.output = "receiver"; }
        let request_id = request.map(|id| state.output.alias(id));
        let event = if parent.is_some() { "playback.retrying" } else { "playback.requested" };
        state.output.write(Some(&s), event, json!({
            "request_id":request_id, "source":s.source, "continuation_of":parent,
        }));
        state.pending = Some(s);
    }

    pub(crate) fn resolving(&self, generation: u64, kind: &'static str, backend: &'static str) {
        if let Some((out, s)) = self.lock().session(generation) {
            s.stage = "resolving";
            out.write(Some(s), "resolver.started", json!({"kind":kind, "backend":backend}));
        }
    }

    pub(crate) fn resolved(&self, generation: u64, kind: &'static str, backend: &'static str,
        elapsed: u128, result: Result<usize, &'static str>,
    ) {
        if let Some((out, s)) = self.lock().session(generation) {
            if s.startup_ms.is_none() {
                *s.resolve_ms.get_or_insert(0) += elapsed;
            }
            let (event, stage) = match result {
                Ok(_) => ("resolver.completed", "resolved"),
                Err("not_configured") => ("resolver.skipped", "resolver_skipped"),
                Err(_) => ("resolver.failed", "resolver_failed"),
            };
            s.stage = stage;
            out.write(Some(s), event, json!({"kind":kind, "backend":backend, "elapsed_ms":elapsed,
                "count":result.ok(), "reason":result.err()}));
        }
    }

    pub(crate) fn prepared(&self, generation: u64, key: &str, elapsed: u128, fallback: bool, local_download: bool) {
        if let Some((out, s)) = self.lock().session(generation) {
            s.source = source_kind(key);
            s.stage = "prepared";
            if s.startup_ms.is_none() { s.prepare_ms = Some(elapsed); }
            out.write(Some(s), "source.prepared", json!({"source":s.source, "elapsed_ms":elapsed,
                "original_url_fallback":fallback, "local_download":local_download}));
        }
    }

    pub(crate) fn committed(&self, generation: u64, entry: Option<i64>, session_id: Option<&str>,
        revision: u64, position: f64, autoplay: bool, mirror: bool, live: bool,
    ) {
        let mut state = self.lock();
        if !state.pending.as_ref().is_some_and(|s| s.generation == generation) { return; }
        state.replay = None;
        if let Some(old) = state.active.take() {
            old.finish(&mut state.output, "superseded", "replacement_committed");
        }
        let mut s = state.pending.take().unwrap();
        s.playback_id = session_id.map(|id| state.output.alias(id));
        s.stage = "committed";
        s.seeks.resume_target = (position > 0.0).then_some(position);
        s.live = live;
        s.entry = entry;
        if mirror { s.output = "local_mirror"; }
        state.output.write(Some(&s), "playback.committed", json!({
            "revision":revision, "resume_s":position, "auto_play":autoplay, "live":live,
        }));
        state.active = Some(s);
    }

    pub(crate) fn finish(&self, generation: u64, result: &'static str, reason: &'static str) {
        let mut state = self.lock();
        let slot = if state.pending.as_ref().is_some_and(|s| s.generation == generation) {
            &mut state.pending
        } else { &mut state.active };
        if slot.as_ref().is_some_and(|s| s.generation == generation) {
            slot.take().unwrap().finish(&mut state.output, result, reason);
        }
    }

    pub(crate) fn cancel_pending(&self, generation: u64) {
        let mut state = self.lock();
        state.latest = state.latest.max(generation);
        if state.pending.as_ref().is_some_and(|s| s.generation <= generation) {
            state.pending.take().unwrap().finish(&mut state.output, "cancelled", "stop");
        }
    }

    pub(crate) fn opening(&self, generation: u64, entry: Option<i64>) {
        if let Some((out, s)) = self.lock().session(generation) {
            s.entry = entry;
            s.stage = "opening";
            s.seeks.user_timing = None;
            s.seeks.internal_timing = None;
            s.last_read_error = None;
            s.update_activity(Instant::now());
            s.drops.reset_counter(None);
            s.desync_pending = false;
            s.speed = None;
            s.source_fps = None;
            s.display = DisplaySample::default();
            s.decoder_drops = None;
            s.duration = None;
            s.paused = None;
            s.playlist_remaining = s.playlist_remaining.saturating_sub(1);
            out.write(Some(s), "media.opening", json!({}));
        }
    }

    pub(crate) fn loaded(&self, generation: u64, elapsed: Option<u128>) {
        if let Some((out, s)) = self.lock().session(generation) {
            s.stage = "loaded";
            if s.startup_ms.is_none() { s.load_ms = elapsed; }
            out.write(Some(s), "media.loaded", json!({"elapsed_ms":elapsed}));
        }
    }

    pub(crate) fn ready(&self, generation: u64, elapsed: u128, paused: bool) {
        if let Some((out, s)) = self.lock().session(generation) {
            let total = s.started.elapsed().as_millis();
            s.stage = "ready";
            s.paused = Some(paused);
            s.update_activity(Instant::now());
            if s.startup_ms.is_none() {
                s.startup_ms = Some(total);
                s.ready_ms = Some(elapsed);
            }
            out.write(Some(s), "playback.ready", json!({"elapsed_ms":elapsed,"total_ms":total,"paused":paused}));
            if let Some(start) = s.retry_started.take() {
                s.recovered += 1;
                out.write(Some(s), "playback.recovered", json!({"elapsed_ms":start.elapsed().as_millis()}));
            }
        }
    }

    pub(crate) fn interrupted(&self, generation: u64, reason: &'static str, status: Option<u16>, resume: f64) {
        if let Some((out, s)) = self.lock().session(generation) {
            s.stage = "interrupted";
            s.update_activity(Instant::now());
            s.position = Some(resume);
            out.write(Some(s), "playback.interrupted", json!({"reason":reason,"status":status,"resume_s":resume}));
        }
    }

    pub(crate) fn media_end(&self, generation: u64, end: MediaEnd) {
        let MediaEnd { reason, error, error_name, position, synthetic, retrying, mirror, inserted } = end;
        let mut state = self.lock();
        let Some((out, s)) = state.session(generation) else { return };
        s.activity = s.activity.stopped();
        s.position = Some(position);
        // A native playlist can expand into several entries, including
        // nested playlists. An item's EOF/error does not finish its siblings.
        if reason == 5 {
            s.playlist_remaining = s.playlist_remaining.saturating_add(inserted.max(0) as u64);
        }
        let continuing = s.playlist_remaining > 0 && !matches!(reason, 2 | 3);
        out.write(Some(s), "media.end", json!({"mpv_reason":reason,"mpv_error":error,
            "error_name":(reason == 4).then_some(error_name),"position_s":position,"retrying":retrying,
            "synthetic":synthetic, "duration_s":s.duration, "playlist_remaining":s.playlist_remaining}));
        if retrying || continuing {
            let cause = if retrying { "retry" } else { "next_entry" };
            s.end_seek(out, Instant::now(), cause);
            s.close_restart(out, cause);
            return;
        }
        if mirror || (s.output == "local_mirror" && reason != 4) {
            if reason == 4 { out.write(Some(s), "mirror.failed", json!({"mpv_error":error})); }
            return;
        }
        let anomaly = if reason == 0 { s.unexpected_eof(Instant::now(), position) } else { None };
        if let Some((evidence, seek_id)) = anomaly {
            s.eof_anomaly = anomaly;
            out.write(Some(s), "playback.unexpected_eof", json!({
                "evidence":evidence, "seek_id":seek_id, "position_s":position, "duration_s":s.duration,
                "synthetic":synthetic,
            }));
        }
        let (result, cause) = match reason {
            0 if anomaly.is_some() => ("interrupted", "unexpected_eof"),
            0 => ("ended", "eof"),
            2 => ("stopped", "stop"),
            3 => ("stopped", "quit"),
            4 => ("failed", error_name),
            5 => ("ended", "empty_playlist"),
            _ => ("stopped", "unknown"),
        };
        let State { active, output, replay, .. } = &mut *state;
        if active.as_ref().is_some_and(|s| s.generation == generation) {
            let s = active.take().unwrap();
            if reason == 0 {
                let mut next = Session::new(generation, s.source);
                next.root = s.root;
                next.cycle = s.cycle + 1;
                next.playback_id = s.playback_id.clone();
                next.entry = s.entry;
                next.duration = s.duration;
                next.live = s.live;
                next.drops.reset_counter(s.drops.last());
                next.speed = s.speed;
                next.source_fps = s.source_fps;
                next.display = s.display;
                next.video = s.video.clone();
                next.hwdec = s.hwdec;
                next.output = s.output;
                *replay = Some(next);
            }
            s.finish(output, result, cause);
        }
    }
}
