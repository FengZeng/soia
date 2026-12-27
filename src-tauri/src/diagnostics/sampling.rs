use super::{session::Session, PlaybackDiagnostics};
use serde_json::json;
use std::time::{Duration, Instant};

// The host polls this schedule from its existing player loop. No UI timers,
// background task or per-frame cross-thread calls are needed.
#[derive(Default)]
pub(crate) struct SampleSchedule {
    ready: Option<Instant>,
    next: Option<Instant>,
}

impl SampleSchedule {
    pub(crate) fn ready(&mut self, now: Instant, buffering: bool) {
        self.ready = Some(now);
        self.schedule(now, buffering);
    }

    pub(crate) fn schedule(&mut self, now: Instant, buffering: bool) {
        let Some(ready) = self.ready else { return };
        let seconds = if buffering { 2 }
            else if now.saturating_duration_since(ready) < Duration::from_secs(30) { 5 }
            else { 30 };
        self.next = Some(now + Duration::from_secs(seconds));
    }

    pub(crate) fn due(&mut self, now: Instant, paused: bool, buffering: bool) -> bool {
        if (paused && !buffering) || self.next.is_none_or(|next| now < next) { return false; }
        self.schedule(now, buffering);
        true
    }
}

#[derive(Default)]
pub(crate) struct Sample {
    pub position: f64,
    pub buffered: Option<f64>,
    pub bytes_per_sec: Option<f64>,
    pub drops: Option<u64>,
    pub speed: Option<f64>,
    pub source_fps: Option<f64>,
    pub display_fps: Option<f64>,
    pub estimated_display_fps: Option<f64>,
    pub decoder_drops: Option<u64>,
    pub avsync_s: Option<f64>,
    pub rates: (Option<f64>, Option<f64>),
    pub cache: (Option<f64>, Option<f64>),
}

#[derive(Default, Clone, Copy, PartialEq)]
pub(super) struct DisplayRates {
    mode: Option<f64>,
    maximum: Option<f64>,
}

#[derive(Default, Clone, Copy)]
pub(super) struct DisplaySample {
    pub fps: Option<f64>,
    pub source: Option<&'static str>,
    pub rates: DisplayRates,
}

impl DisplaySample {
    fn update(&mut self, rates: DisplayRates, reported: Option<f64>, estimated: Option<f64>) {
        if self.rates != rates { *self = Self { rates, ..Default::default() }; }
        // Neither the panel ceiling nor the video frame rate is a reading.
        if let Some((fps, source)) = reported.map(|v| (v, "mpv"))
            .or_else(|| rates.mode.map(|v| (v, "system_mode")))
            .or_else(|| estimated.map(|v| (v, "mpv_estimated"))) {
            self.fps = Some(fps);
            self.source = Some(source);
        }
    }

    pub fn maximum(&self) -> Option<f64> { self.rates.maximum }
}

#[derive(Default)]
pub(super) struct FrameDrops {
    last: Option<u64>,
    pub before_seek: Option<u64>,
    sampled: Option<(u64, Instant)>,
    pub total: Option<u64>,
}

impl FrameDrops {
    pub fn reset_counter(&mut self, baseline: Option<u64>) {
        self.last = baseline;
        self.before_seek = None;
        self.sampled = None;
    }

    pub fn last(&self) -> Option<u64> { self.last }

    fn observe(&mut self, count: u64) {
        let delta = match self.last.replace(count) {
            Some(previous) if previous <= count => count - previous,
            _ => count,
        };
        self.total = Some(self.total.unwrap_or(0).saturating_add(delta));
    }

    fn interval(&mut self, count: Option<u64>, now: Instant) -> Option<(u64, u128)> {
        let previous = self.sampled.take();
        self.observe(count?);
        let total = self.total?;
        self.sampled = Some((total, now));
        previous.map(|(start, at)| (total - start, now.saturating_duration_since(at).as_millis()))
    }
}

#[derive(Default, Clone, Copy)]
pub(super) struct Activity {
    since: Option<Instant>,
    paused: bool,
    pub playing_time: Duration,
    pub paused_time: Duration,
}

impl Activity {
    fn transition(&mut self, now: Instant, paused: Option<bool>) {
        if let Some(since) = self.since {
            let elapsed = now.saturating_duration_since(since);
            if self.paused { self.paused_time += elapsed; } else { self.playing_time += elapsed; }
        }
        self.since = paused.map(|_| now);
        self.paused = paused.unwrap_or(false);
    }

    pub fn stopped(mut self) -> Self {
        self.transition(Instant::now(), None);
        self
    }

    pub fn totals(mut self, now: Instant) -> (u128, u128) {
        self.transition(now, None);
        (self.playing_time.as_millis(), self.paused_time.as_millis())
    }
}

impl Session {
    pub fn update_activity(&mut self, now: Instant) {
        let paused = if !matches!(self.stage, "ready" | "replaying") { None }
            else if self.paused == Some(true) { Some(true) }
            else if self.buffering.is_some() || self.seeking.is_some() { None }
            else { self.paused };
        self.activity.transition(now, paused);
    }
}

impl PlaybackDiagnostics {
    // Native hosts can provide nominal rates at setup and on display changes.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) fn set_display_rates(&self, mode: Option<f64>, maximum: Option<f64>) {
        let valid = |v: &f64| v.is_finite() && *v > 0.0;
        let rates = DisplayRates { mode:mode.filter(valid), maximum:maximum.filter(valid) };
        let mut state = self.lock();
        if state.display == rates { return; }
        state.display = rates;
        if let Some(s) = state.active.as_mut() { s.display.update(rates, None, None); }
        if let Some(s) = state.replay.as_mut() { s.display.update(rates, None, None); }
    }

    // The counter has often reset by SEEK. Save the pre-command value, but
    // let earlier asynchronous samples finish before folding it into the total.
    pub(crate) fn before_seek(&self, count: Option<u64>) {
        if let Some(s) = self.lock().active.as_mut().filter(|s| matches!(s.stage, "ready" | "replaying")) {
            s.drops.before_seek = count;
        }
    }

    pub(crate) fn sample(&self, generation: u64, trigger: &'static str, sample: Sample) {
        let mut state = self.lock();
        let rates_hint = state.display;
        let Some((out, s)) = state.session(generation) else { return };
        let Sample { position, buffered, bytes_per_sec, drops, rates, cache, speed, source_fps,
            display_fps, estimated_display_fps, decoder_drops, avsync_s } = sample;
        s.position = Some(position);
        let drops = if trigger == "seek_start" { s.drops.before_seek.take().or(drops) } else { drops };
        let interval = s.drops.interval(drops, Instant::now());
        let positive = |n: &f64| n.is_finite() && *n > 0.0;
        let avsync_ms = avsync_s.map(|n| n * 1000.0).filter(|n| n.is_finite());
        if let Some(ms) = avsync_ms {
            s.max_abs_avsync_ms = Some(s.max_abs_avsync_ms.unwrap_or(0.0).max(ms.abs()));
        }
        if let Some(value) = speed.filter(positive) { s.speed = Some(value); }
        if let Some(value) = source_fps.filter(positive) { s.source_fps = Some(value); }
        if matches!(trigger, "ready" | "periodic" | "av_desync") || s.display.rates != rates_hint {
            s.display.update(rates_hint, display_fps.filter(positive), estimated_display_fps.filter(positive));
        }
        if decoder_drops.is_some() { s.decoder_drops = decoder_drops; }
        let seek = matches!(trigger, "seek_start" | "seek_end").then_some(s.seeks.last_started_id);
        out.write(Some(s), "playback.sample", json!({
            "trigger":trigger, "seek_id":seek, "position_s":position, "paused":s.paused,
            "buffered_s":buffered.map(|end| (end-position).max(0.0)), "buffering":s.buffering.is_some(),
            "download_bytes_per_sec":bytes_per_sec, "frame_drop_count":drops, "dropped_frames":s.drops.total,
            "dropped_frames_delta":interval.map(|v| v.0), "sample_interval_ms":interval.map(|v| v.1),
            "speed":s.speed, "source_fps":s.source_fps, "display_fps":s.display.fps, "avsync_ms":avsync_ms,
            "display_fps_source":s.display.source, "display_mode_fps":rates_hint.mode,
            "display_max_fps":rates_hint.maximum, "decoder_frame_drop_count":decoder_drops,
            "video_kbps":rates.0,"audio_kbps":rates.1,"video_buffered_s":cache.0,"audio_buffered_s":cache.1,
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activity_excludes_startup_seek_stalls_and_recovery() {
        let mut s = Session::new(1, "local");
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        s.update_activity(start);
        s.stage = "ready";
        s.paused = Some(false);
        s.update_activity(at(1000));
        s.paused = Some(true);
        s.update_activity(at(1500));
        s.paused = Some(false);
        s.buffering = Some(at(2000));
        s.update_activity(at(2000));
        s.buffering = None;
        s.update_activity(at(2500));
        s.stage = "retrying";
        s.update_activity(at(3000));
        assert_eq!(s.activity.totals(at(4000)), (1000, 500));
    }
}
