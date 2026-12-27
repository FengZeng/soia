//! One monotonic origin per seek. Capture timestamps at the observation site,
//! never infer a missing frame from a restart or the end of a network read.
use super::{PlaybackDiagnostics, State, Timeline};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

#[derive(Clone, Copy)]
pub(crate) struct CommandStamp {
    pub(super) at: Instant,
    pub(super) seq: u64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum SeekMilestone {
    TimelineDone,
    FirstFrame,
}

#[derive(Default)]
struct Track {
    requested: Option<Instant>,
    first_byte: Option<Instant>,
}

pub(super) struct SeekTiming {
    pub id: u64,
    target: Option<f64>,
    request: Option<CommandStamp>,
    dispatched: Instant,
    pub started: Instant,
    video: Track,
    audio: Track,
    timeline_done: Option<Instant>,
    first_frame: Option<Instant>,
    pub restarted: Option<Instant>,
    pub resumed: Option<Instant>,
}

impl SeekTiming {
    pub fn new(id: u64, target: Option<f64>, request: Option<CommandStamp>, at: Instant) -> Self {
        Self {
            id, target, request, dispatched: at, started: at,
            video: Track::default(), audio: Track::default(),
            timeline_done: None, first_frame: None, restarted: None, resumed: None,
        }
    }

    fn origin(&self) -> Instant {
        self.request.map_or(self.started, |stamp| stamp.at)
    }

    pub fn offset(&self, at: Instant) -> Option<u128> {
        at.checked_duration_since(self.origin()).map(|d| d.as_millis())
    }

    pub fn read(&mut self, track: Option<&str>, started: Instant, first_byte: Option<Instant>) {
        let track = match track {
            Some("video") => &mut self.video,
            Some("audio") => &mut self.audio,
            _ => return,
        };
        // Multiple GETs on a track can overlap. When data arrives use the
        // start of the GET that actually provided the first byte.
        if track.requested.is_none() || (first_byte.is_some() && track.first_byte.is_none()) {
            track.requested = Some(started);
            track.first_byte = first_byte;
        }
    }

    pub fn json(&self, out: &Timeline) -> Value {
        let ms = |at: Option<Instant>| at.and_then(|t| self.offset(t));
        json!({
            "basis": if self.request.is_some() { "command" } else { "native_seek" },
            "origin_mono_ms":self.origin().saturating_duration_since(out.started).as_millis(),
            "command_seq":self.request.map(|v| v.seq),
            "dispatch_ms":ms(self.request.map(|_| self.dispatched)),
            "seek_start_ms":self.offset(self.started),
            "video_request_ms":ms(self.video.requested), "audio_request_ms":ms(self.audio.requested),
            "video_first_byte_ms":ms(self.video.first_byte), "audio_first_byte_ms":ms(self.audio.first_byte),
            "timeline_done_ms":ms(self.timeline_done), "first_frame_ms":ms(self.first_frame),
            "restart_ms":ms(self.restarted), "resumed_ms":ms(self.resumed),
        })
    }

    fn observe(&mut self, target: f64, queued: Instant, kind: SeekMilestone, at: Instant) -> bool {
        if self.target.is_none_or(|v| (target - v).abs() > 0.25)
            || (self.request.is_some() && queued < self.dispatched)
            || at < self.origin() || at < queued
            || self.restarted.is_some_and(|t| at.saturating_duration_since(t) > Duration::from_secs(2)) {
            return false;
        }
        let slot = match kind {
            SeekMilestone::TimelineDone => &mut self.timeline_done,
            SeekMilestone::FirstFrame => &mut self.first_frame,
        };
        if slot.is_some() { return false; }
        *slot = Some(at);
        true
    }
}

impl PlaybackDiagnostics {
    // The mpv log queue is independent of the event loop. Require the original
    // queue target and entry, and never let a late observation open a session.
    pub(crate) fn seek_milestone(&self, entry: i64, target: f64, queued: Instant,
        kind: SeekMilestone, at: Instant,
    ) {
        let mut state = self.lock();
        let State { active, replay, output, .. } = &mut *state;
        let Some(s) = active.as_mut().or(replay.as_mut()).filter(|s| s.entry == Some(entry)) else { return };
        if let Some(seek) = s.current_seek() {
            seek.timing.observe(target, queued, kind, at);
        } else if let Some(timing) = s.seeks.user_timing.iter_mut().chain(&mut s.seeks.internal_timing)
            .find(|t| t.id == s.seeks.last_started_id) {
            if timing.observe(target, queued, kind, at) {
                let details = json!({"seek_id":timing.id, "timing":timing.json(output)});
                output.write(Some(s), "seek.timing_updated", details);
            }
        }
    }
}
