use super::{session::Session, timing::SeekTiming, CommandStamp, PlaybackDiagnostics, State, Timeline, SEEK_TIMEOUT};
use serde_json::{json, Value};
use soia_protocol::PlaybackCommandDto;
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct SeekStats {
    next_id: u64,
    pub started: u64,
    pub last_started_id: u64,
    pub completed: u64,
    pub total_ms: u128,
    pub max_ms: Option<u128>,
    pub hits: u64,
    pub misses: u64,
    // An internal jump can finish while user progress is still pending.
    pub user_timing: Option<SeekTiming>,
    pub internal_timing: Option<SeekTiming>,
    pub resume_target: Option<f64>,
    // Only the most recent completion is eligible for late log evidence.
    late_hr: Option<(i64, u64, f64, Instant)>,
}

impl SeekStats {
    fn complete(&mut self, elapsed: u128, hit: Option<bool>) {
        self.completed += 1;
        self.total_ms += elapsed;
        self.max_ms = Some(self.max_ms.unwrap_or(0).max(elapsed));
        match hit {
            Some(true) => self.hits += 1,
            Some(false) => self.misses += 1,
            None => {}
        }
    }

    pub fn average_ms(&self) -> Option<f64> {
        (self.completed > 0).then(|| self.total_ms as f64 / self.completed as f64)
    }
}

// Allocate an ID at dispatch. Gateway GETs can precede the mpv SEEK event,
// and coalesced or rejected commands must never donate reads to the next seek.
pub(super) struct Seek {
    pub id: u64,
    pub intent: Option<Value>,
    pub timing: SeekTiming,
    target_in_cache: Option<bool>,
    adjustment: Option<(f64, f64)>,
    precision: Option<&'static str>,
    hr_target: Option<f64>,
    pub reads: u32,
    pub gateway_failed: bool,
    timed_out: bool,
    pub video_ttfb: Option<u128>,
    pub audio_ttfb: Option<u128>,
}

impl Seek {
    fn new(stats: &mut SeekStats, intent: Option<Value>, request: Option<CommandStamp>, at: Instant) -> Self {
        stats.next_id += 1;
        let resume = stats.resume_target.take();
        let target = intent.as_ref().and_then(|v| v["target_s"].as_f64()).or(resume);
        Self {
            id: stats.next_id, intent, timing: SeekTiming::new(stats.next_id, target, request, at),
            target_in_cache: None, precision: None, adjustment: None,
            hr_target: None, reads: 0, video_ttfb: None, audio_ttfb: None, gateway_failed: false, timed_out: false,
        }
    }

    pub fn target(&self) -> Option<f64> {
        self.intent.as_ref()?["target_s"].as_f64()
    }

    fn cache_hit(&self) -> Option<bool> {
        // The demuxer's pre-seek ranges are evidence about the target.
        // A concurrent new read despite coverage can also be prefetch.
        match (self.target_in_cache, self.reads) {
            (Some(true), 0) => Some(true),
            (Some(false), _) => Some(false),
            _ => None,
        }
    }
}

impl Session {
    pub fn current_seek(&mut self) -> Option<&mut Seek> {
        self.seek_intent.as_mut().or(self.seeking.as_mut())
    }

    fn check_timeout(&mut self, out: &mut Timeline, at: Instant) {
        let Some(seek) = self.seeking.as_mut() else { return };
        let elapsed = at.saturating_duration_since(seek.timing.started);
        if seek.timed_out || elapsed < SEEK_TIMEOUT { return; }
        seek.timed_out = true;
        self.health.timeouts += 1;
        let details = json!({"seek_id":seek.id, "target_s":seek.target(), "elapsed_ms":elapsed.as_millis(),
            "threshold_ms":SEEK_TIMEOUT.as_millis(), "gateway_reads":seek.reads, "gateway_failed":seek.gateway_failed,
            "timing":seek.timing.json(out)});
        out.write(Some(self), "seek.timeout", details);
    }

    pub fn end_seek(&mut self, out: &mut Timeline, at: Instant, reason: &'static str) {
        self.check_timeout(out, at);
        let Some(old) = self.seeking.take() else { return };
        let elapsed = at.saturating_duration_since(old.timing.started).as_millis();
        self.health.waited(elapsed);
        let event = if reason == "superseded" {
            self.health.superseded += 1;
            self.health.superseded_max_ms = Some(self.health.superseded_max_ms.unwrap_or(0).max(elapsed));
            "seek.superseded"
        } else {
            self.health.aborted += 1;
            "seek.aborted"
        };
        out.write(Some(self), event, json!({
            "seek_id":old.id, "intent":old.intent, "reason":reason, "elapsed_ms":elapsed,
            "timed_out":old.timed_out, "gateway_failed":old.gateway_failed, "gateway_reads":old.reads,
            "hr_seek":old.precision, "hr_seek_observed":old.hr_target.map(|_| true),
            "video_ttfb_ms":old.video_ttfb, "audio_ttfb_ms":old.audio_ttfb,
            "timing":old.timing.json(out),
        }));
    }
}

impl PlaybackDiagnostics {
    pub(crate) fn seek_waiting(&self, generation: u64, at: Instant) {
        if let Some((out, s)) = self.lock().session(generation) { s.check_timeout(out, at); }
    }

    pub(crate) fn dispatch_seek(&self, command: &PlaybackCommandDto, client: &str, id: &str, from: f64, stamp: CommandStamp) {
        let (mode, target) = match command {
            PlaybackCommandDto::SeekAbsolute { position } => ("absolute", *position),
            PlaybackCommandDto::SeekRelative { seconds } => ("relative", (from + seconds).max(0.0)),
            _ => return,
        };
        let mut state = self.lock();
        let State { output, active, replay, .. } = &mut *state;
        if let Some(s) = active.as_mut().or(replay.as_mut()) {
            s.seeks.late_hr = None;
            let intent = json!({"command_id":output.alias(id), "client_id":output.alias(client),
                "mode":mode, "target_s":target, "from_s":from});
            s.seek_intent = Some(Seek::new(&mut s.seeks, Some(intent), Some(stamp), Instant::now()));
        }
    }

    pub(crate) fn seek(&self, generation: u64, position: f64, ranges: &[(f64, f64)], hr_seek: Option<&str>, at: Instant) {
        let mut state = self.lock();
        if state.active.is_none() && state.replay.as_ref().is_some_and(|s| s.generation == generation) {
            let mut replay = state.replay.take().unwrap();
            replay.replay(&mut state.output);
            state.active = Some(replay);
        }
        if let Some((out, s)) = state.session(generation) {
            s.seeks.late_hr = None;
            s.end_seek(out, at, "superseded");
            if s.seek_intent.is_some() {
                s.close_restart(out, "next_seek");
                s.health.user_count += 1;
            }
            let mut seek = s.seek_intent.take().unwrap_or_else(|| Seek::new(&mut s.seeks, None, None, at));
            seek.timing.started = at;
            seek.target_in_cache = seek.target().filter(|_| !ranges.is_empty())
                .map(|target| ranges.iter().any(|&(start, end)| start <= target && target <= end));
            // Record mpv's configured policy, never assume an exact landing.
            seek.precision = match hr_seek {
                Some("default") => Some("default"),
                Some("yes") => Some("yes"),
                Some("no") => Some("no"),
                Some("absolute") => Some("absolute"),
                Some("always") => Some("always"),
                _ => None,
            };
            s.seeks.started += 1;
            s.seeks.last_started_id = seek.id;
            out.write(Some(s), "seek.started", json!({"from_s":position,"seek_id":seek.id,"intent":seek.intent,
                "hr_seek":seek.precision,"target_in_cache":seek.target_in_cache}));
            s.seeking = Some(seek);
            s.update_activity(at);
        }
    }

    // An optional mpv trace can arrive on either side of SEEK. Require both
    // the matching entry and a close target (the snapshot can be a frame old).
    pub(crate) fn seek_adjusted(&self, entry: i64, target: f64, adjusted: f64) {
        let mut state = self.lock();
        let State { active, replay, .. } = &mut *state;
        let Some(s) = active.as_mut().or(replay.as_mut()).filter(|s| s.entry == Some(entry)) else { return };
        let Some(seek) = s.current_seek() else { return };
        if seek.target().is_some_and(|v| (v - target).abs() <= 0.25) {
            seek.adjustment = Some((target, adjusted));
        }
    }

    // A positive trace is evidence of the operation mpv actually performed.
    // No trace (e.g. debug logs disabled) says nothing about its precision.
    pub(crate) fn hr_seek_observed(&self, entry: i64, target: f64) {
        let mut state = self.lock();
        let State { output, active, replay, .. } = &mut *state;
        let Some(s) = active.as_mut().or(replay.as_mut()).filter(|s| s.entry == Some(entry)) else { return };
        if let Some(seek) = s.current_seek() {
            if seek.target().is_some_and(|v| (v - target).abs() <= 0.25) {
                seek.hr_target = Some(target);
            }
        } else if let Some((owner, id, expected, at)) = s.seeks.late_hr {
            if owner == entry && at.elapsed() <= Duration::from_secs(2) && (expected - target).abs() <= 0.25 {
                s.seeks.late_hr = None;
                output.write(Some(s), "seek.hr_observed", json!({
                    "seek_id":id, "hr_seek_observed":true, "hr_seek_target_s":target,
                }));
            }
        }
    }

    pub(crate) fn restarted(&self, generation: u64, position: Option<f64>, paused: bool, at: Instant) {
        if let Some((out, s)) = self.lock().session(generation) {
            s.check_timeout(out, at);
            let Some(mut seek) = s.seeking.take() else { return };
            let elapsed = at.saturating_duration_since(seek.timing.started).as_millis();
            seek.timing.restarted = Some(at);
            s.health.waited(elapsed);
            let landing = s.health.landing(seek.id, seek.target(), seek.adjustment.map(|v| v.1),
                position, at, seek.gateway_failed);
            let hit = seek.cache_hit();
            let network = match (hit, seek.reads) {
                (Some(false), 1..) => Some(true),
                (Some(true), 0) => Some(false),
                _ => None,
            };
            let delta = position.zip(seek.target()).map(|(actual, target)| actual - target);
            s.position = position;
            s.seeks.complete(elapsed, hit);
            if seek.hr_target.is_none() {
                s.seeks.late_hr = s.entry.zip(seek.target()).map(|(entry, target)| (entry, seek.id, target, at));
            }
            s.paused = Some(paused);
            s.update_activity(at);
            out.write(Some(s), "seek.completed", json!({
                "position_s":position, "seek_id":seek.id, "intent":seek.intent, "elapsed_ms":elapsed,
                "landing":landing, "paused":paused, "timed_out":seek.timed_out, "gateway_failed":seek.gateway_failed,
                "position_error_s":delta, "hr_seek":seek.precision, "target_in_cache":seek.target_in_cache,
                "hr_seek_observed":seek.hr_target.map(|_| true), "hr_seek_target_s":seek.hr_target,
                "mpv_target_s":seek.adjustment.map(|v| v.0), "mpv_adjusted_target_s":seek.adjustment.map(|v| v.1),
                "cache_hit":hit, "network_required":network, "gateway_reads":seek.reads,
                "video_ttfb_ms":seek.video_ttfb, "audio_ttfb_ms":seek.audio_ttfb,
                "timing":seek.timing.json(out),
            }));
            if seek.intent.is_some() {
                s.seeks.user_timing = Some(seek.timing);
            } else {
                s.seeks.internal_timing = Some(seek.timing);
            }
        }
    }
}
