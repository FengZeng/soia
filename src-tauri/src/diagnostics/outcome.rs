//! Separate mpv's restart notification from a user seek actually resuming.
//! Detection is observational only. Never retry, cancel or seek from here.
use super::{session::Session, Timeline};
use serde_json::json;
use std::time::{Duration, Instant};

pub(crate) const SEEK_TIMEOUT: Duration = Duration::from_secs(5);
const LANDING_TOLERANCE_S: f64 = 2.0;

#[derive(Default)]
pub(super) struct SeekHealth {
    pub user_count: u64,
    pub superseded: u64,
    pub superseded_max_ms: Option<u128>,
    pub aborted: u64,
    pub timeouts: u64,
    pub wait_ms: u128,
    pub max_wait_ms: Option<u128>,
    pub max_error: Option<f64>,
    pub mismatches: u64,
    pub resumed: u64,
    pub unconfirmed: u64,
    pending: Option<Restart>,
}

struct Restart {
    id: u64,
    target: f64,
    landed: Option<f64>,
    at: Instant,
    gateway_failed: bool,
}

impl SeekHealth {
    pub fn waited(&mut self, ms: u128) {
        self.wait_ms += ms;
        self.max_wait_ms = Some(self.max_wait_ms.unwrap_or(0).max(ms));
    }

    pub fn landing(&mut self, id: u64, target: Option<f64>, adjusted: Option<f64>,
        position: Option<f64>, at: Instant, gateway_failed: bool,
    ) -> &'static str {
        let Some(target) = target else { return "internal" };
        self.pending = Some(Restart { id, target: adjusted.unwrap_or(target), landed: position, at, gateway_failed });
        let Some(actual) = position else { return "unknown" };
        let error = (actual - target).abs();
        self.max_error = Some(self.max_error.unwrap_or(0.0).max(error));
        if error <= LANDING_TOLERANCE_S { return "on_target"; }
        if adjusted.is_some_and(|v| (actual - v).abs() <= LANDING_TOLERANCE_S) { return "adjusted"; }
        self.mismatches += 1;
        "mismatch"
    }

    // A position at duration can be mpv's keep-open jump to the last frame.
    // Only accept forward movement near the observed landing, while playing.
    pub fn progress(&mut self, position: f64, duration: f64) -> Option<u64> {
        let restart = self.pending.as_ref()?;
        let advanced = position - restart.landed.unwrap_or(restart.target);
        if !(0.05..=5.0).contains(&advanced) || (duration > 0.0 && position >= duration - 0.05) {
            return None;
        }
        self.resumed += 1;
        self.pending.take().map(|r| r.id)
    }
}

impl Session {
    pub fn close_restart(&mut self, out: &mut Timeline, reason: &'static str) {
        if let Some(restart) = self.health.pending.take() {
            self.health.unconfirmed += 1;
            out.write(Some(self), "seek.unconfirmed", json!({
                "seek_id":restart.id, "reason":reason, "target_s":restart.target,
                "position_s":restart.landed, "paused":self.paused,
            }));
        }
    }

    // An internal seek to the last frame must not replace evidence from
    // the user seek. Ignore old failures and deliberate seeks to the end.
    pub fn unexpected_eof(&self, now: Instant, position: f64) -> Option<(&'static str, Option<u64>)> {
        let duration = self.duration.filter(|v| *v > 0.0)?;
        if self.live { return None; }
        let far = |target: f64| target + LANDING_TOLERANCE_S < duration;
        if let Some(seek) = &self.seeking {
            if let Some(target) = seek.target() {
                return far(target).then_some(("seek_pending", Some(seek.id)));
            }
        }
        if let Some(r) = &self.health.pending {
            if !far(r.target) { return None; }
            if now.saturating_duration_since(r.at) <= SEEK_TIMEOUT {
                let jump = r.landed.is_some_and(|p| p >= duration - 0.5);
                let impossible = duration - r.target > self.speed.unwrap_or(1.0)
                    * now.saturating_duration_since(r.at).as_secs_f64() + LANDING_TOLERANCE_S;
                if jump || (impossible && (r.gateway_failed || position >= duration - 0.5)) {
                    let reason = if r.gateway_failed { "gateway_failure_after_seek" } else { "seek_to_eof" };
                    return Some((reason, Some(r.id)));
                }
            }
        }
        if far(position) && self.last_read_error.is_some_and(|at| now.saturating_duration_since(at) <= SEEK_TIMEOUT) {
            return Some(("read_error_before_end", None));
        }
        None
    }
}
